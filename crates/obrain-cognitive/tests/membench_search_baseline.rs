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

use obrain_cognitive::activation::{SpreadConfig, SynapseActivationSource, spread};
use obrain_cognitive::{SearchConfig, SearchPipeline, SearchWeights, SynapseConfig, SynapseStore};
use obrain_common::types::NodeId;

// ---------------------------------------------------------------------------
// Corpus & queries (copied verbatim from the M1 membench harness so the
// measurement is the same, except it targets search.rs instead of
// EngramRetriever).
// ---------------------------------------------------------------------------

/// One corpus passage: an id (for gold references) and its text.
///
/// Lifetime-generic so the same runner drives both the embedded `'static`
/// corpus and an external JSONL corpus borrowed from the loader's buffers.
struct Passage<'a> {
    key: &'a str,
    text: &'a str,
}

/// One evaluation query: the question text, and the keys of the passages
/// that must be retrieved to answer it (the "gold supporting facts").
struct EvalQuery<'a> {
    question: &'a str,
    gold_keys: &'a [&'a str],
    hops: usize,
}

/// Self-contained 2-hop corpus (identical to M1). The answer lives in one
/// passage but is only reachable by first identifying a bridge entity named
/// in another passage.
const CORPUS: &[Passage<'static>] = &[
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
const QUERIES: &[EvalQuery<'static>] = &[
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
    "the", "a", "an", "of", "and", "in", "is", "was", "were", "by", "to", "for", "with", "at",
    "on", "did", "who", "what", "which", "his", "her", "their", "he", "she", "it", "its", "from",
    "as", "that", "this", "into", "later",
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

fn build_key_to_node_from<'a>(passages: &[Passage<'a>]) -> HashMap<&'a str, NodeId> {
    passages
        .iter()
        .enumerate()
        .map(|(i, p)| (p.key, NodeId::new(i as u64)))
        .collect()
}

fn build_key_to_node() -> HashMap<&'static str, NodeId> {
    build_key_to_node_from(CORPUS)
}

/// Mounts a real `SynapseStore` from a set of bridges.
///
/// `SynapseKey` is canonical ((min,max)), so one `reinforce` per bridge is
/// enough — `list_synapses` already serves both endpoints.
fn build_synapse_store_from<'a>(
    bridges: &[(&'a str, &'a str)],
    key_to_node: &HashMap<&'a str, NodeId>,
) -> Arc<SynapseStore> {
    let store = SynapseStore::new(SynapseConfig::default());
    for (a, b) in bridges {
        store.reinforce(key_to_node[*a], key_to_node[*b], 1.0);
    }
    Arc::new(store)
}

/// Mounts a real `SynapseStore` from the corpus MENTIONS bridges.
fn build_synapse_store(key_to_node: &HashMap<&'static str, NodeId>) -> Arc<SynapseStore> {
    build_synapse_store_from(BRIDGES, key_to_node)
}

// ---------------------------------------------------------------------------
// Bench driver
// ---------------------------------------------------------------------------

fn run_bench<'a, F>(
    n_passages: usize,
    queries: &[EvalQuery<'a>],
    key_to_node: &HashMap<&'a str, NodeId>,
    weights: SearchWeights,
    synapse_store: Option<Arc<SynapseStore>>,
    label: &str,
    mut sim: F,
) -> Metrics
where
    F: FnMut(&str, usize) -> f64,
{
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
        // Passage i is NodeId(i) by construction of `build_key_to_node_from`.
        let mut candidates: Vec<(NodeId, f64)> = (0..n_passages)
            .map(|i| (NodeId::new(i as u64), sim(q.question, i)))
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
        let mut scored: Vec<(f64, NodeId)> = results.iter().map(|r| (r.score, r.node_id)).collect();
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
        label,
        m.n,
        m.recall_at_1,
        m.recall_at_5,
        m.recall_at_10,
        m.mrr,
        m.multihop_success,
        m.multihop_n
    );
    m
}

fn journal(corpus: &str, label: &str, variant: &str, m: &Metrics, path: &str) {
    let json = format!(
        "{{\"bench\":\"membench_search\",\"variant\":\"{}\",\"label\":\"{}\",\"corpus\":\"{}\",\"n\":{},\"recall_at_1\":{:.4},\"recall_at_5\":{:.4},\"recall_at_10\":{:.4},\"mrr\":{:.4},\"multihop_success\":{:.4},\"multihop_n\":{}}}",
        variant,
        label,
        corpus,
        m.n,
        m.recall_at_1,
        m.recall_at_5,
        m.recall_at_10,
        m.mrr,
        m.multihop_success,
        m.multihop_n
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
        CORPUS.len(),
        QUERIES,
        &key_to_node,
        SearchWeights::new(1.0, 0.0, 0.0, 0.0),
        None,
        "similarity-only",
        |q, i| lexical_similarity(q, CORPUS[i].text),
    );
    journal(
        "embedded_2hop",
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
        CORPUS.len(),
        QUERIES,
        &key_to_node,
        SearchWeights::default(),
        Some(synapse),
        "composite",
        |q, i| lexical_similarity(q, CORPUS[i].text),
    );
    journal(
        "embedded_2hop",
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
// External corpus (JSONL) — the scaled measurement
// ---------------------------------------------------------------------------
//
// A corpus produced by `obrain-indexer --example membench_corpus` is a JSONL
// with three record kinds (see that example for the exact contract):
//   {"type":"passage","key":..,"text":..}   — one per graph node (the corpus)
//   {"type":"bridge","a":..,"b":..}         — CALLS/DEFINES/DEFINES_METHOD edges
//   {"question":..,"gold_keys":[...],"hops":..,"passages":[{key,text}]}
//
// When `OBRAIN_MEMBENCH_JSONL` is set, this test loads the corpus and replays
// BOTH variants on it; when unset, it is a no-op so the embedded 6 tests stay
// the only thing that runs (and stay green).

/// FNV-1a 64-bit. The lexical surrogate below tokenizes IDENTICALLY to the
/// embedded `lexical_similarity` (lowercase, split on non-alphanumeric,
/// stopwords dropped); the only difference is that tokens are represented by
/// their FNV-1a-64 hash for memory/CPU. The TF-cosine arithmetic is unchanged
/// and the collision probability (~n²/2⁶⁵ over the corpus) is negligible.
fn fnv1a(s: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// TF over stopword-filtered tokens, keyed by FNV-1a hash.
fn hashed_tf(text: &str) -> HashMap<u64, f64> {
    let mut tf = HashMap::new();
    for t in tokenize(text) {
        *tf.entry(fnv1a(&t)).or_insert(0.0) += 1.0;
    }
    tf
}

/// Per-passage TF + L2 norm, precomputed ONCE (so 748k-passage corpora don't
/// re-tokenize every passage for every query).
struct Precomputed {
    tfs: Vec<HashMap<u64, f64>>,
    norms: Vec<f64>,
}

impl Precomputed {
    fn build(texts: &[String]) -> Self {
        let mut tfs = Vec::with_capacity(texts.len());
        let mut norms = Vec::with_capacity(texts.len());
        for t in texts {
            let tf = hashed_tf(t);
            let norm = tf.values().map(|w| w * w).sum::<f64>().sqrt();
            tfs.push(tf);
            norms.push(norm);
        }
        Self { tfs, norms }
    }
}

/// Query-memoizing similarity: the query TF is computed once per question (not
/// once per passage), then dotted against the precomputed passage TF.
struct SimCache<'p> {
    pre: &'p Precomputed,
    last_q: String,
    last_qtf: HashMap<u64, f64>,
    last_qnorm: f64,
}

impl SimCache<'_> {
    fn sim(&mut self, q: &str, i: usize) -> f64 {
        if self.last_q != q {
            self.last_q.clear();
            self.last_q.push_str(q);
            self.last_qtf = hashed_tf(q);
            self.last_qnorm = self.last_qtf.values().map(|w| w * w).sum::<f64>().sqrt();
        }
        let pnorm = self.pre.norms[i];
        if self.last_qnorm <= 0.0 || pnorm <= 0.0 {
            return 0.0;
        }
        let mut dot = 0.0;
        for (h, wq) in &self.last_qtf {
            if let Some(wp) = self.pre.tfs[i].get(h) {
                dot += wq * wp;
            }
        }
        (dot / (self.last_qnorm * pnorm)).clamp(0.0, 1.0)
    }
}

/// Owned, parsed external corpus (the loader's buffers; borrowed views are
/// built on top of it and live only as long as this struct).
struct ExternalCorpus {
    keys: Vec<String>,
    texts: Vec<String>,
    bridges: Vec<(String, String)>,
    questions: Vec<String>,
    gold_key_sets: Vec<Vec<String>>,
    hops: Vec<usize>,
}

fn load_jsonl(path: &str) -> Option<ExternalCorpus> {
    use std::io::BufRead;
    let file = std::fs::File::open(path).ok()?;
    let reader = std::io::BufReader::new(file);
    let mut keys = Vec::new();
    let mut texts = Vec::new();
    let mut bridges = Vec::new();
    let mut questions = Vec::new();
    let mut gold_key_sets = Vec::new();
    let mut hops = Vec::new();
    for line in reader.lines() {
        let line = line.ok()?;
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let v: serde_json::Value = serde_json::from_str(line).ok()?;
        if v.get("question").is_some() {
            let q = v.get("question")?.as_str()?.to_string();
            let gk: Vec<String> = v
                .get("gold_keys")?
                .as_array()?
                .iter()
                .filter_map(|x| x.as_str().map(String::from))
                .collect();
            let h = v.get("hops").and_then(|x| x.as_u64()).unwrap_or(1) as usize;
            questions.push(q);
            gold_key_sets.push(gk);
            hops.push(h);
        } else {
            match v.get("type").and_then(|t| t.as_str()) {
                Some("passage") => {
                    let k = v.get("key")?.as_str()?.to_string();
                    let t = v
                        .get("text")
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .to_string();
                    keys.push(k);
                    texts.push(t);
                }
                Some("bridge") => {
                    let a = v.get("a")?.as_str()?.to_string();
                    let b = v.get("b")?.as_str()?.to_string();
                    bridges.push((a, b));
                }
                _ => {}
            }
        }
    }
    Some(ExternalCorpus {
        keys,
        texts,
        bridges,
        questions,
        gold_key_sets,
        hops,
    })
}

/// External corpus bench. Driven by `OBRAIN_MEMBENCH_JSONL`; no-op otherwise.
#[test]
fn membench_search_external_jsonl() {
    let Ok(path) = std::env::var("OBRAIN_MEMBENCH_JSONL") else {
        println!(
            "\n=== membench-search external — OBRAIN_MEMBENCH_JSONL unset, skipping (embedded mode covers the machinery) ==="
        );
        return;
    };

    let Some(c) = load_jsonl(&path) else {
        panic!("failed to load external corpus from {path}");
    };
    let n_passages = c.keys.len();
    let n_queries = c.questions.len();
    let n_bridges = c.bridges.len();

    // Borrowed views over the loader's buffers.
    let passages: Vec<Passage> = c
        .keys
        .iter()
        .zip(&c.texts)
        .map(|(k, t)| Passage {
            key: k.as_str(),
            text: t.as_str(),
        })
        .collect();
    let key_to_node: HashMap<&str, NodeId> = build_key_to_node_from(&passages);
    let gold_slices: Vec<Vec<&str>> = c
        .gold_key_sets
        .iter()
        .map(|g| g.iter().map(|s| s.as_str()).collect())
        .collect();
    let queries: Vec<EvalQuery> = c
        .questions
        .iter()
        .zip(gold_slices.iter())
        .zip(c.hops.iter())
        .map(|((q, g), &h)| EvalQuery {
            question: q.as_str(),
            gold_keys: g.as_slice(),
            hops: h,
        })
        .collect();
    let bridges: Vec<(&str, &str)> = c
        .bridges
        .iter()
        .map(|(a, b)| (a.as_str(), b.as_str()))
        .collect();

    let precomputed = Precomputed::build(&c.texts);

    println!(
        "\n=== membench-search external ===\ncorpus: {n_passages} passages | {n_queries} queries | {n_bridges} bridges | file: {path}"
    );

    // Variant 1 — similarity floor.
    let mut floor_cache = SimCache {
        pre: &precomputed,
        last_q: String::new(),
        last_qtf: HashMap::new(),
        last_qnorm: 0.0,
    };
    let m_floor = run_bench(
        n_passages,
        &queries,
        &key_to_node,
        SearchWeights::new(1.0, 0.0, 0.0, 0.0),
        None,
        "similarity-only",
        |q, i| floor_cache.sim(q, i),
    );

    // Variant 2 — composite (default weights, synapse mounted from CALLS/
    // DEFINES/DEFINES_METHOD bridges).
    let synapse = build_synapse_store_from(&bridges, &key_to_node);
    let mut comp_cache = SimCache {
        pre: &precomputed,
        last_q: String::new(),
        last_qtf: HashMap::new(),
        last_qnorm: 0.0,
    };
    let m_comp = run_bench(
        n_passages,
        &queries,
        &key_to_node,
        SearchWeights::default(),
        Some(synapse),
        "composite",
        |q, i| comp_cache.sim(q, i),
    );

    // Delta (composite − floor), the discriminality question.
    let d = Metrics {
        n: m_comp.n,
        recall_at_1: m_comp.recall_at_1 - m_floor.recall_at_1,
        recall_at_5: m_comp.recall_at_5 - m_floor.recall_at_5,
        recall_at_10: m_comp.recall_at_10 - m_floor.recall_at_10,
        mrr: m_comp.mrr - m_floor.mrr,
        multihop_success: m_comp.multihop_success - m_floor.multihop_success,
        multihop_n: m_comp.multihop_n,
    };
    println!(
        "\n  DELTA (composite - floor): recall@1={:+.4} recall@5={:+.4} recall@10={:+.4} MRR={:+.4} multihop={:+.4}",
        d.recall_at_1, d.recall_at_5, d.recall_at_10, d.mrr, d.multihop_success
    );

    journal(
        "external",
        "similarity-only",
        "similarity_floor",
        &m_floor,
        "/tmp/membench-search-external-similarity.json",
    );
    journal(
        "external",
        "composite",
        "default_composite",
        &m_comp,
        "/tmp/membench-search-external-baseline.json",
    );

    // Monotonicity sanity on the real corpus (the only structural assertion:
    // the numbers themselves are reported, not asserted).
    assert!(
        m_floor.recall_at_10 >= m_floor.recall_at_5 && m_floor.recall_at_5 >= m_floor.recall_at_1,
        "floor recall not monotone"
    );
    assert!(
        m_comp.recall_at_10 >= m_comp.recall_at_5 && m_comp.recall_at_5 >= m_comp.recall_at_1,
        "composite recall not monotone"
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

// ---------------------------------------------------------------------------
// Diagnostic multi-sauts — où la chaîne casse-t-elle ?
// ---------------------------------------------------------------------------

/// Le gold multi-sauts est-il (a) jamais ATTEINT par l'expansion, ou (b)
/// atteint puis ÉCRASÉ par la pondération / la normalisation ?
///
/// Ne modifie RIEN : appelle le pipeline tel quel et instrumente autour.
/// Deux variables suffisent à séparer les deux causes :
///   * `limit` — dans `search.rs`, `limit` sert À LA FOIS de nombre de graines
///     (`vector_candidates.take(limit.max(5))`) et de taille de sortie. Faire
///     varier `limit` revient donc à faire varier le nombre de graines.
///   * les poids — synapse seule (0,0,0,1) dit si le gold serait trouvable
///     quand le signal synaptique n'est pas noyé par les 0,3 de similarité.
///
/// Échantillon : les N premiers multi-sauts (le parcours synaptique est O(S)
/// par voisin hors substrate ; tout le jeu prendrait des dizaines de minutes).
#[test]
fn multihop_chain_diagnostic() {
    // 30 par défaut (parcours synaptique O(S) par voisin hors substrate).
    // OBRAIN_DIAG_ALL=1 passe les 333 multi-sauts — le calcul passe de ~90 s
    // à ~15 min, à lancer en tâche de fond.
    let sample_size: usize = if std::env::var("OBRAIN_DIAG_ALL").is_ok() {
        usize::MAX
    } else {
        30
    };

    let Ok(path) = std::env::var("OBRAIN_MEMBENCH_JSONL") else {
        println!("\n=== multihop diagnostic — OBRAIN_MEMBENCH_JSONL unset, skipping ===");
        return;
    };
    let Some(c) = load_jsonl(&path) else {
        panic!("failed to load external corpus from {path}");
    };
    let n_passages = c.keys.len();

    let passages: Vec<Passage> = c
        .keys
        .iter()
        .zip(&c.texts)
        .map(|(k, t)| Passage {
            key: k.as_str(),
            text: t.as_str(),
        })
        .collect();
    let key_to_node: HashMap<&str, NodeId> = build_key_to_node_from(&passages);
    let precomputed = Precomputed::build(&c.texts);
    let bridges: Vec<(&str, &str)> = c
        .bridges
        .iter()
        .map(|(a, b)| (a.as_str(), b.as_str()))
        .collect();
    let synapse = build_synapse_store_from(&bridges, &key_to_node);

    // Indexes of the sampled multihop queries.
    let sample: Vec<usize> = c
        .hops
        .iter()
        .enumerate()
        .filter(|(_, h)| **h >= 2)
        .map(|(i, _)| i)
        .take(sample_size)
        .collect();

    println!(
        "\n=== diagnostic multi-sauts ===\ncorpus: {n_passages} passages | {} multi-sauts échantillonnés sur {}",
        sample.len(),
        c.hops.iter().filter(|&&h| h >= 2).count()
    );

    let rank_of = |ranked: &[NodeId], gold: &[NodeId]| -> (usize, usize) {
        let in10 = gold
            .iter()
            .filter(|g| ranked.iter().take(10).any(|r| r == *g))
            .count();
        (in10, gold.len())
    };

    println!(
        "\n  {:<28} {:>7} {:>9} {:>10} {:>9} {:>9}",
        "variante", "graines", "activés", "gold atteints", "gold/10", "gold tous"
    );

    for (label, weights, limit) in [
        (
            "composite   (0.3/0.3/0.3/0.1)",
            SearchWeights::default(),
            10usize,
        ),
        ("composite   graines=50", SearchWeights::default(), 50),
        ("composite   graines=200", SearchWeights::default(), 200),
        (
            "synapse-seule (0,0,0,1) g=50",
            SearchWeights::new(0.0, 0.0, 0.0, 1.0),
            50,
        ),
        // Balayage du poids synaptique à graines constantes (50) : la courbe
        // dit si le levier est une pondération ou l'architecture.
    ]
    .into_iter()
    .filter(|(label, _, _)| {
        // Les balayages coûtent un parcours synaptique complet par requête :
        // sur 333 requêtes ils sont réservés au mode complet.
        !label.starts_with("balayage") || std::env::var("OBRAIN_DIAG_ALL").is_err()
    })
    .chain(
        if std::env::var("OBRAIN_DIAG_SWEEP").is_ok() {
            vec![
                (
                    "balayage sim/syn 0.9/0.1",
                    SearchWeights::new(0.9, 0.0, 0.0, 0.1),
                    50usize,
                ),
                (
                    "balayage sim/syn 0.7/0.3",
                    SearchWeights::new(0.7, 0.0, 0.0, 0.3),
                    50,
                ),
                (
                    "balayage sim/syn 0.5/0.5",
                    SearchWeights::new(0.5, 0.0, 0.0, 0.5),
                    50,
                ),
                (
                    "balayage sim/syn 0.3/0.7",
                    SearchWeights::new(0.3, 0.0, 0.0, 0.7),
                    50,
                ),
            ]
        } else {
            vec![]
        }
        .into_iter(),
    ) {
        let mut pipeline = SearchPipeline::new().with_synapse_store(Arc::clone(&synapse));
        let cfg = SearchConfig {
            weights,
            limit,
            ..Default::default()
        };
        let spread_cfg = SpreadConfig::default()
            .with_max_hops(cfg.synapse_max_hops)
            .with_decay_factor(cfg.synapse_decay_factor);
        let source = SynapseActivationSource::new(Arc::clone(&synapse));

        let mut reached_one = 0usize;
        let mut reached_all = 0usize;
        let mut act_sizes: Vec<usize> = Vec::new();
        let mut gold_in10_total = 0usize;
        let mut gold_total = 0usize;
        let mut all_in10 = 0usize;

        for &qi in &sample {
            let gold: Vec<NodeId> = c.gold_key_sets[qi]
                .iter()
                .map(|k| key_to_node[k.as_str()])
                .collect();

            let mut cache = SimCache {
                pre: &precomputed,
                last_q: String::new(),
                last_qtf: HashMap::new(),
                last_qnorm: 0.0,
            };
            let mut candidates: Vec<(NodeId, f64)> = (0..n_passages)
                .map(|i| (NodeId::new(i as u64), cache.sim(&c.questions[qi], i)))
                .collect();
            candidates.sort_by(|a, b| {
                b.1.partial_cmp(&a.1)
                    .unwrap_or(Ordering::Equal)
                    .then(a.0.0.cmp(&b.0.0))
            });

            // (a) ATTEINT ? — expansion seule, depuis les graines que le
            // pipeline utiliserait, AVANT toute normalisation ou pondération.
            let sources: Vec<(NodeId, f64)> = candidates
                .iter()
                .take(limit.max(5))
                .map(|&(nid, s)| (nid, s.clamp(0.0, 1.0)))
                .collect();
            let act = spread(&sources, &source, &spread_cfg);
            act_sizes.push(act.len());
            let hit = gold.iter().filter(|g| act.contains_key(g)).count();
            if hit > 0 {
                reached_one += 1;
            }
            if hit == gold.len() {
                reached_all += 1;
            }

            // (b) CLASSÉ ? — le pipeline complet, tel quel.
            let results = pipeline.search(&candidates, &cfg);
            let mut scored: Vec<(f64, NodeId)> =
                results.iter().map(|r| (r.score, r.node_id)).collect();
            scored.sort_by(|a, b| {
                b.0.partial_cmp(&a.0)
                    .unwrap_or(Ordering::Equal)
                    .then(a.1.0.cmp(&b.1.0))
            });
            let ranked: Vec<NodeId> = scored.into_iter().map(|(_, id)| id).collect();
            let (in10, total) = rank_of(&ranked, &gold);
            gold_in10_total += in10;
            gold_total += total;
            if in10 == total {
                all_in10 += 1;
            }
        }

        let n = sample.len().max(1) as f64;
        act_sizes.sort_unstable();
        println!(
            "  {:<28} {:>7} {:>9} {:>10} {:>9} {:>9}",
            label,
            limit.max(5),
            format!(
                "{}/{}/{}",
                act_sizes.first().copied().unwrap_or(0),
                act_sizes.get(act_sizes.len() / 2).copied().unwrap_or(0),
                act_sizes.last().copied().unwrap_or(0)
            ),
            format!("{:.0}%", 100.0 * reached_one as f64 / n),
            format!(
                "{:.0}%",
                100.0 * gold_in10_total as f64 / gold_total.max(1) as f64
            ),
            format!("{:.0}%", 100.0 * all_in10 as f64 / n),
        );
        println!(
            "      dont TOUS les gold atteints par l'expansion : {:.0}%",
            100.0 * reached_all as f64 / n
        );
    }

    // (c) Le circuit breaker `max_activated_nodes = 1000` tronque-t-il
    // l'expansion ? Même graines (50), même profondeur, même décroissance :
    // seul le plafond change. Si le taux d'atteinte ne bouge pas, le breaker
    // est un faux coupable.
    if std::env::var("OBRAIN_DIAG_UNBOUNDED").is_ok() {
        let mut cfg_unbounded = SpreadConfig::default()
            .with_max_hops(50u32.min(2))
            .with_decay_factor(0.5);
        cfg_unbounded.max_activated_nodes = 100_000;
        let source = SynapseActivationSource::new(Arc::clone(&synapse));
        let mut one = 0usize;
        let mut all = 0usize;
        let mut sizes: Vec<usize> = Vec::new();
        for &qi in &sample {
            let gold: Vec<NodeId> = c.gold_key_sets[qi]
                .iter()
                .map(|k| key_to_node[k.as_str()])
                .collect();
            let mut cache = SimCache {
                pre: &precomputed,
                last_q: String::new(),
                last_qtf: HashMap::new(),
                last_qnorm: 0.0,
            };
            let mut cands: Vec<(NodeId, f64)> = (0..n_passages)
                .map(|i| (NodeId::new(i as u64), cache.sim(&c.questions[qi], i)))
                .collect();
            cands.sort_by(|a, b| {
                b.1.partial_cmp(&a.1)
                    .unwrap_or(Ordering::Equal)
                    .then(a.0.0.cmp(&b.0.0))
            });
            let sources: Vec<(NodeId, f64)> = cands
                .iter()
                .take(50)
                .map(|&(nid, s)| (nid, s.clamp(0.0, 1.0)))
                .collect();
            let act = spread(&sources, &source, &cfg_unbounded);
            sizes.push(act.len());
            let hit = gold.iter().filter(|g| act.contains_key(g)).count();
            if hit > 0 {
                one += 1;
            }
            if hit == gold.len() {
                all += 1;
            }
        }
        sizes.sort_unstable();
        let n = sample.len().max(1) as f64;
        println!(
            "\n  expansion SANS plafond (breaker=100k, graines=50) : activés {}/{}/{} | gold atteints {:.0}% | tous {:.0}%",
            sizes.first().copied().unwrap_or(0),
            sizes.get(sizes.len() / 2).copied().unwrap_or(0),
            sizes.last().copied().unwrap_or(0),
            100.0 * one as f64 / n,
            100.0 * all as f64 / n
        );
    }

    // (c) SIMILARITÉ HÉRITÉE — borne haute.
    //
    // `compute_synapse_signal` insère les nœuds découverts avec sim = 0.0 :
    // leur terme de similarité est structurellement absent. On ne peut pas
    // mesurer « ce qui se passerait si on l'héritait » sans toucher au
    // pipeline — mais on peut calculer une BORNE HAUTE : donner à chaque
    // nœud découvert la MEILLEURE similarité de graine de la requête. Aucune
    // règle d'héritage réaliste ne fera mieux. Si même cette borne n'améliore
    // rien, l'héritage est mort et la cause est ailleurs (normalisation,
    // ou absence de signal).
    {
        let limit = 50usize;
        let mut pipeline = SearchPipeline::new().with_synapse_store(Arc::clone(&synapse));
        let cfg = SearchConfig {
            weights: SearchWeights::default(),
            limit,
            ..Default::default()
        };
        let spread_cfg = SpreadConfig::default()
            .with_max_hops(cfg.synapse_max_hops)
            .with_decay_factor(cfg.synapse_decay_factor);
        let source = SynapseActivationSource::new(Arc::clone(&synapse));

        let mut buried = 0usize; // gold atteint mais hors top-10
        let mut would_enter = 0usize; // ... qui rentrerait avec sim héritée (borne haute)
        let mut already = 0usize; // gold déjà dans le top-10
        let mut never_reached = 0usize;

        for &qi in &sample {
            let gold: Vec<NodeId> = c.gold_key_sets[qi]
                .iter()
                .map(|k| key_to_node[k.as_str()])
                .collect();
            let mut cache = SimCache {
                pre: &precomputed,
                last_q: String::new(),
                last_qtf: HashMap::new(),
                last_qnorm: 0.0,
            };
            let mut cands: Vec<(NodeId, f64)> = (0..n_passages)
                .map(|i| (NodeId::new(i as u64), cache.sim(&c.questions[qi], i)))
                .collect();
            cands.sort_by(|a, b| {
                b.1.partial_cmp(&a.1)
                    .unwrap_or(Ordering::Equal)
                    .then(a.0.0.cmp(&b.0.0))
            });
            let seeds: Vec<(NodeId, f64)> = cands
                .iter()
                .take(limit.max(5))
                .map(|&(nid, s)| (nid, s.clamp(0.0, 1.0)))
                .collect();
            let best_seed_sim = seeds.first().map(|&(_, s)| s).unwrap_or(0.0);
            let act = spread(&seeds, &source, &spread_cfg);
            let max_act = act.values().copied().fold(0.0_f64, f64::max);

            let results = pipeline.search(&cands, &cfg);
            let mut scored: Vec<(f64, NodeId)> =
                results.iter().map(|r| (r.score, r.node_id)).collect();
            scored.sort_by(|a, b| {
                b.0.partial_cmp(&a.0)
                    .unwrap_or(Ordering::Equal)
                    .then(a.1.0.cmp(&b.1.0))
            });
            let threshold = scored.get(9).map(|x| x.0).unwrap_or(f64::INFINITY);

            for g in &gold {
                if scored.iter().take(10).any(|(_, id)| id == g) {
                    already += 1;
                    continue;
                }
                let Some(&a) = act.get(g) else {
                    never_reached += 1;
                    continue;
                };
                buried += 1;
                if max_act <= 0.0 {
                    continue;
                }
                let syn = (a / max_act).clamp(0.0, 1.0);
                // Poids par défaut normalisés : 0.3 / 0.3 / 0.3 / 0.1.
                let cf = 0.3 * best_seed_sim + 0.1 * syn;
                if cf > threshold {
                    would_enter += 1;
                }
            }
        }

        println!(
            "\n  (c) similarité héritée — BORNE HAUTE (meilleure similarité de graine) :\n      gold déjà en top-10 : {already} | atteints mais enterrés : {buried} | jamais atteints : {never_reached}\n      dont rentreraient en top-10 avec sim héritée : {would_enter}/{buried} ({:.0}% des enterrés)",
            if buried > 0 {
                100.0 * would_enter as f64 / buried as f64
            } else {
                0.0
            }
        );
    }
}
