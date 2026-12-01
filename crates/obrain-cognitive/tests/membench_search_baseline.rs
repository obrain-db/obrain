//! membench-search — recall@k / MRR baseline for the `search.rs` pipeline.
//!
//! WHY THIS EXISTS
//! ===============
//! The M1 membench harness (`obrain-rag/tests/membench_recall.rs`, another
//! repo) measures the `EngramRetriever` (BM25 + engram Hopfield recall +
//! synapse spreading). This crate's actual search pipeline is
//! `crates/obrain-cognitive/src/search.rs`: 4 normalized signals combined
//! into one bounded composite score —
//!   1. vector similarity   (provided as `vector_candidates`, normally HNSW)
//!   2. energy / recency    (`EnergyStore` + `energy_score`)
//!   3. topology            (`FabricStore`, PageRank + betweenness)
//!   4. synapse traversal   (`SynapseStore` + spreading activation)
//! plus an optional `Reranker`. Comparing `EngramRetriever` numbers to this
//! pipeline proves nothing — the baseline must be taken ON the retriever we
//! are going to modify (a composite salience score will later be added to
//! `search.rs`). This bench replays the SAME embedded 2-hop corpus, the SAME
//! questions, the SAME gold supporting-facts, and the SAME metrics
//! (recall@1/5/10, MRR, multi-hop success) on `search.rs`.
//!
//! WHAT IS MEASURED, HONESTLY
//! ==========================
//! `search.rs` does NOT compute its own similarity: it consumes
//! `vector_candidates: &[(NodeId, f64)]`. In production that seam is fed by
//! HNSW over real embeddings. **HNSW does not exist in this crate**, so the
//! similarity signal is populated by an explicit, documented *lexical*
//! stand-in (`lexical_similarity`, TF-cosine over stopword-filtered tokens).
//! This is NOT a silent simulation — it is the labelled, deterministic
//! provider for the one input `search.rs` requires, exactly analogous to the
//! `load_jsonl_corpus` seam in the M1 harness. It is weaker than real
//! embeddings, so these numbers are a *floor*, not a quality claim.
//!
//! Signals that are genuinely unavailable in this test mounting are
//! **neutralized, not faked**:
//!   - **energy**  — no recency data exists for the corpus. No `EnergyStore`
//!     is attached, so `compute_energy_signal` yields a constant 0.0.
//!   - **topology** — no GDS run has produced PageRank/betweenness. No
//!     `FabricStore` is attached, so `compute_topology_signal` yields 0.0.
//!   - **synapse** — this one IS honestly mountable: the corpus ships
//!     explicit MENTIONS bridge edges, and `SynapseStore` + spreading
//!     activation are real in-crate mechanisms. The composite variant below
//!     mounts them.
//! Energy/topology are therefore constant 0.0 in the composite; the
//! composite score reduces to `w_sim * sim + w_syn * syn`.
//!
//! FEATURES
//! ========
//! The 4 signals map to feature gates: similarity = always-on, energy =
//! `energy`, topology = `fabric`, synapse = `synapse`. The minimal feature
//! set that mounts all 4 signals is `energy, synapse, fabric` (== the
//! `cognitive` group + `fabric`). This file gates on exactly that set.
//! `cognitive-full` also covers it but is far larger; `engram`/`thinker` are
//! NOT needed here.
//!
//! VARIANTS
//! ========
//!   - `membench_search_similarity_floor`: weights (1, 0, 0, 0), no stores.
//!     Pure similarity-signal ranking — the floor, and the reference point
//!     against which any composite/salience change must move.
//!   - `membench_search_baseline`: `SearchWeights::default()` (0.3/0.3/0.3/0.1)
//!     with a `SynapseStore` mounted from the MENTIONS bridges; energy and
//!     topology stores absent (→ constant 0.0). This is "the current pipeline
//!     as honestly mountable on this corpus".

#![cfg(all(feature = "energy", feature = "synapse", feature = "fabric"))]

use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::Arc;

use obrain_common::types::NodeId;
use obrain_cognitive::{SearchConfig, SearchPipeline, SearchWeights, SynapseConfig, SynapseStore};

// ---------------------------------------------------------------------------
// Corpus & queries (copied verbatim from the M1 membench harness so the
// measurement is the same, except it targets search.rs instead of
// EngramRetriever).
// ---------------------------------------------------------------------------

/// One corpus passage: an id (for gold references) and its text.
struct Passage {
    key: &'static str,
    text: &'static str,
}

/// One evaluation query: the question text, and the keys of the passages
/// that must be retrieved to answer it (the "gold supporting facts").
struct EvalQuery {
    question: &'static str,
    gold_keys: &'static [&'static str],
    hops: usize,
}

/// Self-contained 2-hop corpus (identical to M1). The answer lives in one
/// passage but is only reachable by first identifying a bridge entity named
/// in another passage.
const CORPUS: &[Passage] = &[
    Passage {
        key: "eiffel",
        text: "The Eiffel Tower is a wrought-iron lattice tower on the Champ de Mars in Paris. It was designed by the engineer Gustave Eiffel.",
    },
    Passage {
        key: "gustave",
        text: "Gustave Eiffel was a French civil engineer. He graduated from the Ecole Centrale des Arts et Manufactures and later built many bridges.",
    },
    Passage {
        key: "ecole",
        text: "The Ecole Centrale des Arts et Manufactures is a graduate engineering school located in France, founded in 1829.",
    },
    Passage {
        key: "statue",
        text: "The internal structure of the Statue of Liberty was engineered by Gustave Eiffel using a flexible iron framework.",
    },
    Passage {
        key: "panama",
        text: "The Panama Canal is a waterway in Panama connecting the Atlantic and Pacific oceans. An early French effort involved Gustave Eiffel's company.",
    },
    Passage {
        key: "curie",
        text: "Marie Curie was a physicist who conducted pioneering research on radioactivity in Paris. She won two Nobel Prizes.",
    },
    Passage {
        key: "sorbonne",
        text: "The University of Paris, known as the Sorbonne, is where Marie Curie became the first female professor.",
    },
    Passage {
        key: "radium",
        text: "Radium is a radioactive element discovered by Marie Curie and her husband Pierre Curie in 1898.",
    },
    Passage {
        key: "nobel",
        text: "The Nobel Prize is an award established by the will of Alfred Nobel, the inventor of dynamite.",
    },
    Passage {
        key: "dynamite",
        text: "Dynamite is an explosive made using nitroglycerin, invented and patented by Alfred Nobel in 1867.",
    },
];

/// Evaluation queries (identical to M1). `hops=2` requires chaining two
/// passages via a bridge entity.
const QUERIES: &[EvalQuery] = &[
    EvalQuery {
        question: "Which engineering school did the designer of the Eiffel Tower attend?",
        gold_keys: &["eiffel", "gustave", "ecole"],
        hops: 2,
    },
    EvalQuery {
        question: "What was the nationality of the engineer of the Statue of Liberty internal structure?",
        gold_keys: &["statue", "gustave"],
        hops: 2,
    },
    EvalQuery {
        question: "At which university did the discoverer of radium become a professor?",
        gold_keys: &["radium", "curie", "sorbonne"],
        hops: 2,
    },
    EvalQuery {
        question: "What explosive did the founder of the Nobel Prize invent?",
        gold_keys: &["nobel", "dynamite"],
        hops: 2,
    },
    EvalQuery {
        question: "What oceans does the Panama Canal connect?",
        gold_keys: &["panama"],
        hops: 1,
    },
];

/// Entity bridge edges (the same "shared entity" links a KG builder would
/// extract). Used ONLY to mount the synapse store — search.rs's spreading
/// activation traverses these.
const BRIDGES: &[(&str, &str)] = &[
    ("eiffel", "gustave"),
    ("gustave", "ecole"),
    ("gustave", "statue"),
    ("gustave", "panama"),
    ("curie", "radium"),
    ("curie", "sorbonne"),
    ("nobel", "dynamite"),
];

// ---------------------------------------------------------------------------
// Metrics (identical to M1)
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Metrics {
    n: usize,
    recall_at_1: f64,
    recall_at_5: f64,
    recall_at_10: f64,
    mrr: f64,
    multihop_success: f64,
    multihop_n: usize,
}

fn recall_at_k(ranked: &[NodeId], gold: &[NodeId], k: usize) -> f64 {
    if gold.is_empty() {
        return 0.0;
    }
    let topk = &ranked[..ranked.len().min(k)];
    let hit = gold.iter().filter(|g| topk.contains(g)).count();
    hit as f64 / gold.len() as f64
}

fn reciprocal_rank(ranked: &[NodeId], gold: &[NodeId]) -> f64 {
    for (i, nid) in ranked.iter().enumerate() {
        if gold.contains(nid) {
            return 1.0 / (i as f64 + 1.0);
        }
    }
    0.0
}

// ---------------------------------------------------------------------------
// Lexical similarity stand-in for HNSW
// ---------------------------------------------------------------------------

/// Stopwords dropped from tokens so the lexical surrogate isn't swamped by
/// function words.
const STOPWORDS: &[&str] = &[
    "the", "a", "an", "of", "and", "in", "is", "was", "were", "by", "to", "for",
    "with", "at", "on", "did", "who", "what", "which", "his", "her", "their",
    "he", "she", "it", "its", "from", "as", "that", "this", "into", "later",
];

fn tokenize(text: &str) -> Vec<String> {
    text.to_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| !t.is_empty())
        .filter(|t| !STOPWORDS.contains(t))
        .map(str::to_string)
        .collect()
}

fn term_freq(tokens: &[String]) -> HashMap<String, f64> {
    let mut tf = HashMap::new();
    for t in tokens {
        *tf.entry(t.clone()).or_insert(0.0) += 1.0;
    }
    tf
}

/// TF-cosine lexical similarity.
///
/// This is the explicit, labelled stand-in for the absent HNSW vector
/// similarity. It is deterministic, dependency-free, and clearly weaker than
/// real embeddings — the resulting recall numbers are a *floor*. Every use
/// site documents that this is NOT a vector similarity.
fn lexical_similarity(query: &str, passage: &str) -> f64 {
    let q = term_freq(&tokenize(query));
    let p = term_freq(&tokenize(passage));

    let mut dot = 0.0;
    let mut norm_q = 0.0;
    for (t, wq) in &q {
        norm_q += wq * wq;
        if let Some(wp) = p.get(t) {
            dot += wq * wp;
        }
    }
    let mut norm_p = 0.0;
    for (_, wp) in &p {
        norm_p += wp * wp;
    }

    let denom = norm_q.sqrt() * norm_p.sqrt();
    if denom <= 0.0 {
        0.0
    } else {
        (dot / denom).clamp(0.0, 1.0)
    }
}

// ---------------------------------------------------------------------------
// Store mounting
// ---------------------------------------------------------------------------

fn build_key_to_node() -> HashMap<&'static str, NodeId> {
    CORPUS
        .iter()
        .enumerate()
        .map(|(i, p)| (p.key, NodeId::new(i as u64)))
        .collect()
}

/// Mounts a real `SynapseStore` from the corpus MENTIONS bridges.
///
/// `SynapseKey` is canonical ((min,max)), so one `reinforce` per bridge is
/// enough — `list_synapses` already serves both endpoints.
fn build_synapse_store(key_to_node: &HashMap<&'static str, NodeId>) -> Arc<SynapseStore> {
    let store = SynapseStore::new(SynapseConfig::default());
    for (a, b) in BRIDGES {
        store.reinforce(key_to_node[*a], key_to_node[*b], 1.0);
    }
    Arc::new(store)
}

// ---------------------------------------------------------------------------
// Bench driver
// ---------------------------------------------------------------------------

fn run_bench(
    passages: &[Passage],
    queries: &[EvalQuery],
    key_to_node: &HashMap<&'static str, NodeId>,
    weights: SearchWeights,
    synapse_store: Option<Arc<SynapseStore>>,
    label: &str,
) -> Metrics {
    let mut pipeline = SearchPipeline::new();
    if let Some(s) = synapse_store {
        pipeline = pipeline.with_synapse_store(s);
    }
    let config = SearchConfig {
        weights,
        // > corpus size, so recall@k is never truncated away (mirrors M1's
        // max_context_nodes=50).
        limit: 50,
        ..Default::default()
    };

    let mut m = Metrics::default();
    for q in queries {
        let gold: Vec<NodeId> = q.gold_keys.iter().map(|k| key_to_node[*k]).collect();

        // Feed the candidate seam with the lexical stand-in (HNSW is absent).
        let mut candidates: Vec<(NodeId, f64)> = passages
            .iter()
            .map(|p| (key_to_node[p.key], lexical_similarity(q.question, p.text)))
            .collect();
        // Deterministic candidate order before feeding (stable tie-break).
        candidates.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(Ordering::Equal)
                .then(a.0.0.cmp(&b.0.0))
        });

        let results = pipeline.search(&candidates, &config);

        // DETERMINISM: search() sorts by score only (no tie-break), so
        // equal-score ties would resolve in HashMap iteration order and make
        // recall@k flap between runs. Re-sort with a stable secondary key
        // (node_id ascending) — same convention as the M1 harness.
        let mut scored: Vec<(f64, NodeId)> =
            results.iter().map(|r| (r.score, r.node_id)).collect();
        scored.sort_by(|a, b| {
            b.0.partial_cmp(&a.0)
                .unwrap_or(Ordering::Equal)
                .then(a.1.0.cmp(&b.1.0))
        });
        let ranked: Vec<NodeId> = scored.into_iter().map(|(_, id)| id).collect();

        let r1 = recall_at_k(&ranked, &gold, 1);
        let r5 = recall_at_k(&ranked, &gold, 5);
        let r10 = recall_at_k(&ranked, &gold, 10);
        let rr = reciprocal_rank(&ranked, &gold);

        m.recall_at_1 += r1;
        m.recall_at_5 += r5;
        m.recall_at_10 += r10;
        m.mrr += rr;
        if q.hops >= 2 {
            m.multihop_n += 1;
            let topk: Vec<NodeId> = ranked.iter().take(10).copied().collect();
            if gold.iter().all(|g| topk.contains(g)) {
                m.multihop_success += 1.0;
            }
        }
        println!(
            "  [{:>4}] r@1={:.2} r@5={:.2} r@10={:.2} rr={:.2}  | {}",
            format!("{}h", q.hops),
            r1,
            r5,
            r10,
            rr,
            q.question
        );
    }

    let n = queries.len() as f64;
    m.n = queries.len();
    m.recall_at_1 /= n;
    m.recall_at_5 /= n;
    m.recall_at_10 /= n;
    m.mrr /= n;
    if m.multihop_n > 0 {
        m.multihop_success /= m.multihop_n as f64;
    }

    println!(
        "\n  [{}] AGGREGATE (n={}): recall@1={:.3} recall@5={:.3} recall@10={:.3} MRR={:.3} multihop_success={:.3} (of {} multihop)",
        label, m.n, m.recall_at_1, m.recall_at_5, m.recall_at_10, m.mrr, m.multihop_success, m.multihop_n
    );
    m
}

fn journal(label: &str, variant: &str, m: &Metrics, path: &str) {
    let json = format!(
        "{{\"bench\":\"membench_search\",\"variant\":\"{}\",\"label\":\"{}\",\"corpus\":\"embedded_2hop\",\"n\":{},\"recall_at_1\":{:.4},\"recall_at_5\":{:.4},\"recall_at_10\":{:.4},\"mrr\":{:.4},\"multihop_success\":{:.4},\"multihop_n\":{}}}",
        variant, label, m.n, m.recall_at_1, m.recall_at_5, m.recall_at_10, m.mrr, m.multihop_success, m.multihop_n
    );
    let _ = std::fs::write(path, &json);
    println!("  report → {path}");
}

// ---------------------------------------------------------------------------
// Bench tests
// ---------------------------------------------------------------------------

/// The floor: pure similarity signal (energy/topology/synapse weight 0).
#[test]
fn membench_search_similarity_floor() {
    println!("\n=== membench-search — similarity-only floor (weights 1/0/0/0) ===");
    let key_to_node = build_key_to_node();
    let m = run_bench(
        CORPUS,
        QUERIES,
        &key_to_node,
        SearchWeights::new(1.0, 0.0, 0.0, 0.0),
        None,
        "similarity-only",
    );
    journal(
        "similarity-only",
        "similarity_floor",
        &m,
        "/tmp/membench-search-similarity.json",
    );

    assert!(
        m.recall_at_10 > 0.0,
        "recall@10 is zero — the harness retrieved nothing, machinery is broken"
    );
    assert!(
        m.recall_at_5 >= m.recall_at_1,
        "recall@5 must be >= recall@1 by monotonicity — metric bug"
    );
}

/// The baseline: current pipeline defaults, synapse mounted, energy/topology
/// neutralized by store absence (constant 0.0).
#[test]
fn membench_search_baseline() {
    println!("\n=== membench-search — composite baseline (default weights, synapse mounted) ===");
    let key_to_node = build_key_to_node();
    let synapse = build_synapse_store(&key_to_node);
    let m = run_bench(
        CORPUS,
        QUERIES,
        &key_to_node,
        SearchWeights::default(),
        Some(synapse),
        "composite",
    );
    journal(
        "composite",
        "default_composite",
        &m,
        "/tmp/membench-search-baseline.json",
    );

    assert!(
        m.recall_at_10 > 0.0,
        "recall@10 is zero — the harness retrieved nothing, machinery is broken"
    );
    assert!(
        m.recall_at_5 >= m.recall_at_1,
        "recall@5 must be >= recall@1 by monotonicity — metric bug"
    );
}

// ---------------------------------------------------------------------------
// Metric self-tests (the metrics are foundational; verified before trusting
// them on real retrieval output — same as M1).
// ---------------------------------------------------------------------------

fn ids(xs: &[u64]) -> Vec<NodeId> {
    xs.iter().map(|&x| NodeId::new(x)).collect()
}

#[test]
fn metric_recall_at_k_partial_and_full() {
    let ranked = ids(&[10, 20, 30, 40, 50]);
    let gold = ids(&[20, 40, 99]);
    assert_eq!(recall_at_k(&ranked, &gold, 1), 0.0);
    assert!((recall_at_k(&ranked, &gold, 2) - 1.0 / 3.0).abs() < 1e-9);
    assert!((recall_at_k(&ranked, &gold, 4) - 2.0 / 3.0).abs() < 1e-9);
    assert!((recall_at_k(&ranked, &gold, 10) - 2.0 / 3.0).abs() < 1e-9);
}

#[test]
fn metric_recall_at_k_monotonic() {
    let ranked = ids(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10]);
    let gold = ids(&[3, 7, 10]);
    let (r1, r5, r10) = (
        recall_at_k(&ranked, &gold, 1),
        recall_at_k(&ranked, &gold, 5),
        recall_at_k(&ranked, &gold, 10),
    );
    assert!(r1 <= r5 && r5 <= r10);
    assert_eq!(r1, 0.0);
    assert!((r5 - 1.0 / 3.0).abs() < 1e-9);
    assert!((r10 - 1.0).abs() < 1e-9);
}

#[test]
fn metric_recall_empty_gold_is_zero() {
    assert_eq!(recall_at_k(&ids(&[1, 2]), &ids(&[]), 5), 0.0);
}

#[test]
fn metric_reciprocal_rank_positions() {
    let ranked = ids(&[10, 20, 30, 40]);
    assert_eq!(reciprocal_rank(&ranked, &ids(&[10])), 1.0);
    assert!((reciprocal_rank(&ranked, &ids(&[30])) - 1.0 / 3.0).abs() < 1e-9);
    assert!((reciprocal_rank(&ranked, &ids(&[40, 30])) - 1.0 / 3.0).abs() < 1e-9);
    assert_eq!(reciprocal_rank(&ranked, &ids(&[99])), 0.0);
}
