//! Générateur de corpus pour le banc de rappel obrain (membench-search).
//!
//! Usage :
//!   cargo run --release -p obrain-indexer --example membench_corpus -- \
//!       <repo> <out.jsonl> [--queries N]
//!
//! Construit le corpus À PARTIR DU GRAPHE DE CODE RÉEL, sans téléchargement de
//! jeu externe et sans lire la base substrate : `index_repository` renvoie un
//! `CodeGraph` EN MÉMOIRE (nœuds Function/Method/Class/File/…, arêtes
//! CALLS/DEFINES/DEFINES_METHOD…). Chaque nœud devient un passage ; les
//! requêtes sont dérivées du graphe lui-même.
//!
//! Format JSONL (auto-descriptif, une ligne = un enregistrement) :
//!   1. Passage — un par nœud du graphe (LE corpus complet) :
//!        {"type":"passage","key":"<qualified_name>","text":"<name file_path docstring/signature, ≤ ~500 car.>"}
//!   2. Pont synapse — les arêtes CALLS/DEFINES/DEFINES_METHOD du graphe,
//!      montées telles quelles dans le SynapseStore du banc :
//!        {"type":"bridge","a":"<key>","b":"<key>"}
//!   3. Requête — gold inline (key+text) pour l'auto-contenance :
//!        {"question":"...","gold_keys":["<key>",...],"hops":1,"passages":[{"key":"...","text":"..."}]}
//!
//! La clé d'un passage est son `qualified_name` (unique dans le graphe). Le
//! banc re-numérote les passages dans l'ordre du fichier (key → NodeId(i)),
//! exactement comme le mode embarqué.

use obrain_indexer::index::{IndexOptions, index_repository};
use obrain_indexer::schema::{EdgeKind, NodeKind};
use std::collections::{HashMap, HashSet};
use std::io::BufWriter;
use std::io::Write;
use std::time::Instant;

/// Troncature du texte de passage (le contrat demandait « ~500 caractères »).
const MAX_TEXT: usize = 500;

/// Symboles candidats aux requêtes « nom de symbole » / « où est défini ».
const SYMBOL_KINDS: &[NodeKind] = &[
    NodeKind::Function,
    NodeKind::Method,
    NodeKind::Struct,
    NodeKind::Class,
    NodeKind::Enum,
    NodeKind::Interface,
    NodeKind::Type,
    NodeKind::Macro,
    NodeKind::Constructor,
];

/// Mots vides identiques à ceux du banc (membench_search_baseline.rs) — un
/// nom qui est un mot vide ne matche jamais lexicalement (le banc le filtre) ;
/// l'exclure évite de générer un gold introuvable.
const STOPWORDS: &[&str] = &[
    "the", "a", "an", "of", "and", "in", "is", "was", "were", "by", "to", "for", "with", "at",
    "on", "did", "who", "what", "which", "his", "her", "their", "he", "she", "it", "its", "from",
    "as", "that", "this", "into", "later",
];

/// Tokenise en minuscules sur les frontières non alphanumériques (sans filtre
/// de mots vides — utilisé pour la fréquence documentaire d'un nom).
fn tokenize_lower(text: &str) -> HashSet<String> {
    text.to_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .collect()
}

fn truncate_chars(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Texte d'un nœud : name + file_path + docstring/signature (tronqué).
fn node_text(n: &obrain_indexer::graph::Node) -> String {
    let name = n.props.name.as_deref().unwrap_or("");
    let file = n.props.file_path.as_deref().unwrap_or("");
    let extra = ["docstring", "signature"]
        .iter()
        .find_map(|k| n.props.extra.get(*k).and_then(|v| v.as_str()))
        .unwrap_or("");
    let raw = format!("{name} {file} {extra}");
    truncate_chars(raw.trim(), MAX_TEXT).to_string()
}

struct Generated {
    passages: Vec<(String, String)>, // (key, text) — tous les nœuds
    bridges: Vec<(String, String)>,  // arêtes CALLS/DEFINES/DEFINES_METHOD
    queries: Vec<Query>,             // requêtes
    counts: HashMap<String, usize>,  // stats par type de requête
}

struct Query {
    question: String,
    gold_keys: Vec<String>,
    hops: usize,
    gold_texts: Vec<(String, String)>, // key + text inline (spec)
}

fn main() {
    let mut args = std::env::args().skip(1);
    let repo = args.next().unwrap_or_else(|| ".".to_string());
    let out = match args.next() {
        Some(o) => o,
        None => {
            eprintln!("usage: membench_corpus <repo> <out.jsonl> [--queries N]");
            std::process::exit(2);
        }
    };
    let mut target_queries: usize = 1000;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--queries" => {
                if let Some(v) = args.next() {
                    target_queries = v.parse().unwrap_or(1000);
                }
            }
            _ => {}
        }
    }

    let root = std::path::Path::new(&repo);
    let t0 = Instant::now();
    let idx = index_repository(root, &IndexOptions::default());
    let g = &idx.graph;
    let t_idx = t0.elapsed();
    eprintln!(
        "indexation : {:.2} s | {} fichiers | {} nœuds | {} arêtes",
        t_idx.as_secs_f64(),
        idx.files_scanned,
        g.node_count(),
        g.edge_count()
    );

    let generated = generate(g, target_queries);
    eprintln!(
        "génération : {} passages, {} ponts, {} requêtes en {:.2} s",
        generated.passages.len(),
        generated.bridges.len(),
        generated.queries.len(),
        t0.elapsed().as_secs_f64() - t_idx.as_secs_f64()
    );

    let f = std::fs::File::create(&out).expect("créer le fichier de sortie");
    let mut w = BufWriter::new(f);
    for (key, text) in &generated.passages {
        writeln!(
            w,
            "{}",
            serde_json::json!({"type":"passage","key":key,"text":text})
        )
        .unwrap();
    }
    for (a, b) in &generated.bridges {
        writeln!(w, "{}", serde_json::json!({"type":"bridge","a":a,"b":b})).unwrap();
    }
    for q in &generated.queries {
        let passages: Vec<serde_json::Value> = q
            .gold_texts
            .iter()
            .map(|(k, t)| serde_json::json!({"key":k,"text":t}))
            .collect();
        writeln!(
            w,
            "{}",
            serde_json::json!({
                "question": q.question,
                "gold_keys": q.gold_keys,
                "hops": q.hops,
                "passages": passages,
            })
        )
        .unwrap();
    }
    w.flush().unwrap();
    eprintln!("écrit → {out}");
    let mut stats: Vec<_> = generated.counts.iter().collect();
    stats.sort_by_key(|e| std::cmp::Reverse(e.1));
    for (k, c) in stats {
        eprintln!("  {k:<16} {c}");
    }
}

fn generate(g: &obrain_indexer::graph::CodeGraph, target_queries: usize) -> Generated {
    let n = g.node_count();

    // Clé stable par nœud : qualified_name (unique). `keys[id]` = clé.
    let mut keys: Vec<String> = vec![String::new(); n];
    let mut texts: Vec<String> = vec![String::new(); n];
    for node in g.nodes() {
        let id = node.id.0 as usize;
        keys[id] = node.qualified_name.clone();
        texts[id] = node_text(node);
    }

    // Passage : tous les nœuds du graphe.
    let passages: Vec<(String, String)> = (0..n)
        .map(|i| (keys[i].clone(), texts[i].clone()))
        .collect();

    // Ponts : CALLS + DEFINES + DEFINES_METHOD (arêtes sémantiques entre
    // symboles, et symbole↔fichier pour « où est défini X »).
    let mut bridges: Vec<(String, String)> = Vec::new();
    let mut bridge_seen: HashSet<(u64, u64)> = HashSet::new();
    for e in g.edges() {
        if !matches!(
            e.kind,
            EdgeKind::Calls | EdgeKind::Defines | EdgeKind::DefinesMethod
        ) {
            continue;
        }
        let (s, t) = (e.source.0, e.target.0);
        if s >= n as u64 || t >= n as u64 {
            continue;
        }
        let pair = (s.min(t), s.max(t));
        if bridge_seen.insert(pair) {
            bridges.push((keys[s as usize].clone(), keys[t as usize].clone()));
        }
    }

    // Inverse DEFINES : symbole → fichier (pour « où est défini X »).
    let mut def_file: HashMap<u64, u64> = HashMap::new();
    for e in g.edges() {
        if e.kind == EdgeKind::Defines {
            def_file.insert(e.target.0, e.source.0);
        }
    }

    // CALLS sortants par symbole (pour les requêtes multi-sauts).
    let mut calls_out: HashMap<u64, Vec<u64>> = HashMap::new();
    for e in g.edges() {
        if e.kind == EdgeKind::Calls {
            calls_out.entry(e.source.0).or_default().push(e.target.0);
        }
    }

    // Fréquence documentaire des noms (filtre 5 % : un nom trop fréquent rend
    // la requête triviale par recouvrement lexical, donc non mesurante).
    let df = document_frequency(&texts);
    let pct_threshold = (n as f64 * 0.05).max(1.0) as usize;

    let name_ok = |name: &str| -> bool {
        name.len() >= 2
            && !STOPWORDS.contains(&name)
            && !name.chars().all(|c| c.is_ascii_digit())
            && df.get(name).copied().unwrap_or(0) <= pct_threshold
    };

    // Candidats par type (ordre nœud = déterministe).
    let mut symbol_cands: Vec<u64> = Vec::new();
    let mut file_cands: Vec<u64> = Vec::new();
    let mut defined_cands: Vec<u64> = Vec::new();
    let mut multihop_cands: Vec<u64> = Vec::new();
    for node in g.nodes() {
        let id = node.id.0;
        let name = node.props.name.as_deref().unwrap_or("");
        let is_symbol = SYMBOL_KINDS.contains(&node.kind);
        if is_symbol && name_ok(name) {
            symbol_cands.push(id);
            if def_file.contains_key(&id) {
                defined_cands.push(id);
            }
            // Multi-sauts : 2..=5 callees distincts via CALLS.
            if let Some(callees) = calls_out.get(&id) {
                let mut uniq: HashSet<u64> = HashSet::new();
                for &c in callees {
                    uniq.insert(c);
                }
                if (2..=5).contains(&uniq.len()) {
                    multihop_cands.push(id);
                }
            }
        }
        if node.kind == NodeKind::File && node.props.file_path.is_some() {
            file_cands.push(id);
        }
    }

    // Allocation : ~1/3 multi-sauts, le reste réparti 2:1:1 (symbole : fichier
    // : où-défini). On sature sur les candidats disponibles.
    let multihop_target = (target_queries / 3).min(multihop_cands.len());
    let remaining = target_queries.saturating_sub(multihop_target);
    let sym_target = (remaining * 2 / 4).min(symbol_cands.len());
    let rem2 = remaining.saturating_sub(sym_target);
    let file_target = (rem2 / 2).min(file_cands.len());
    let def_target = (rem2.saturating_sub(file_target)).min(defined_cands.len());

    let mut queries: Vec<Query> = Vec::new();
    let mut counts: HashMap<String, usize> = HashMap::new();

    // 1. Multi-sauts : « quels symboles {name} appelle-t-il ? » — gold = callees.
    for id in strided_sample(&multihop_cands, multihop_target) {
        let name = g
            .node(obrain_indexer::graph::NodeId(id))
            .and_then(|n| n.props.name.clone())
            .unwrap_or_default();
        let mut uniq: Vec<u64> = Vec::new();
        let mut seen: HashSet<u64> = HashSet::new();
        for &c in calls_out.get(&id).map(|v| v.as_slice()).unwrap_or(&[]) {
            if seen.insert(c) {
                uniq.push(c);
            }
        }
        uniq.truncate(5);
        let gold_keys: Vec<String> = uniq.iter().map(|&c| keys[c as usize].clone()).collect();
        let gold_texts: Vec<(String, String)> = uniq
            .iter()
            .map(|&c| (keys[c as usize].clone(), texts[c as usize].clone()))
            .collect();
        queries.push(Query {
            question: format!("Which symbols does {name} call?"),
            gold_keys,
            hops: 2,
            gold_texts,
        });
        *counts.entry("multihop".into()).or_default() += 1;
    }

    // 2. Nom de symbole.
    for id in strided_sample(&symbol_cands, sym_target) {
        let name = g
            .node(obrain_indexer::graph::NodeId(id))
            .and_then(|n| n.props.name.clone())
            .unwrap_or_default();
        queries.push(Query {
            question: format!("Find the symbol named {name}."),
            gold_keys: vec![keys[id as usize].clone()],
            hops: 1,
            gold_texts: vec![(keys[id as usize].clone(), texts[id as usize].clone())],
        });
        *counts.entry("symbol".into()).or_default() += 1;
    }

    // 3. Chemin de fichier.
    for id in strided_sample(&file_cands, file_target) {
        let fp = g
            .node(obrain_indexer::graph::NodeId(id))
            .and_then(|n| n.props.file_path.clone())
            .unwrap_or_default();
        queries.push(Query {
            question: format!("Which file is {fp}?"),
            gold_keys: vec![keys[id as usize].clone()],
            hops: 1,
            gold_texts: vec![(keys[id as usize].clone(), texts[id as usize].clone())],
        });
        *counts.entry("file".into()).or_default() += 1;
    }

    // 4. « Où est défini X ? » — gold = fichier contenant la définition.
    for id in strided_sample(&defined_cands, def_target) {
        let name = g
            .node(obrain_indexer::graph::NodeId(id))
            .and_then(|n| n.props.name.clone())
            .unwrap_or_default();
        let file_id = def_file.get(&id).copied().unwrap_or(id);
        queries.push(Query {
            question: format!("In which file is {name} defined?"),
            gold_keys: vec![keys[file_id as usize].clone()],
            hops: 1,
            gold_texts: vec![(
                keys[file_id as usize].clone(),
                texts[file_id as usize].clone(),
            )],
        });
        *counts.entry("defined-in".into()).or_default() += 1;
    }

    Generated {
        passages,
        bridges,
        queries,
        counts,
    }
}

/// Sélection déterministe et dispersée de `target` éléments sur `cands`
/// (ordre des nœuds). Sans RNG : reproductible à l'identique.
fn strided_sample(cands: &[u64], target: usize) -> Vec<u64> {
    if target == 0 || cands.is_empty() {
        return Vec::new();
    }
    let target = target.min(cands.len());
    let mut out = Vec::with_capacity(target);
    for i in 0..target {
        let idx = (i as f64 * (cands.len() as f64 - 1.0) / (target as f64 - 1.0).max(1.0)).round()
            as usize;
        out.push(cands[idx.min(cands.len() - 1)]);
    }
    out
}

/// Fréquence documentaire de chaque token (lowercase) sur les textes de
/// passage : `df[name]` = nombre de passages dont le texte contient `name`
/// (en tant que token). C'est la vraie « part des passages » du filtre 5 % —
/// un nom présent dans la docstring d'autres symboles compte aussi.
fn document_frequency(texts: &[String]) -> HashMap<String, usize> {
    let mut df: HashMap<String, usize> = HashMap::new();
    for text in texts {
        for t in tokenize_lower(text) {
            *df.entry(t).or_default() += 1;
        }
    }
    df
}
