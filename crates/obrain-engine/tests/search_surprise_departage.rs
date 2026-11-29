//! `obrain.search_surprise` — DÉPARTAGE DÉTERMINISTE DES EX ÆQUO.
//!
//! Le tri de `compute_search_surprise` ne portait que sur le score (signé ou
//! absolu) : à score ÉGAL, les lignes venaient d'un `HashMap` (ordre arbitraire)
//! et `truncate(limit)` gardait des nœuds différents d'une exécution à l'autre.
//! Le contrat (repris de `search_conflicts` et `search_relief`) : départage par
//! `node_id` croissant. Ce test monte une égalité STRICTE sur 64 nœuds et
//! vérifie que la limite garde les plus petits `node_id`, pour le tri absolu
//! (défaut) ET signé.
#![cfg(all(feature = "cdc", feature = "algos"))]

use std::time::Duration;
use web_time::SystemTime;

use obrain_engine::ObrainDB;

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .expect("horloge")
        .as_millis() as u64
}

/// 64 nœuds pré-créés (degré initial 0), puis un appariement parfait de 32
/// arêtes posé DANS la fenêtre : chaque nœud reçoit exactement 1 événement
/// d'activité (l'arête compte pour ses deux extrémités). Tous partagent donc
/// la même activité (1) et le même degré de début de fenêtre (0) → surprise
/// strictement égale (0) pour les 64. Le seul signal restant est `node_id`.
#[test]
fn search_surprise_departage_ex_aequo_absolu() {
    let td = tempfile::tempdir().unwrap();
    let path = td.path().join("kb-surp-tie-abs");
    let db = ObrainDB::open_substrate(&path).expect("open_substrate");
    let n: usize = 64;
    let nodes: Vec<u64> = (0..n).map(|_| db.create_node(&["L"]).0).collect();
    std::thread::sleep(Duration::from_millis(3));
    let since = now_ms();
    // Appariement parfait : 32 arêtes, chaque nœud dans exactement 1.
    for i in (0..n).step_by(2) {
        db.create_edge(
            obrain_common::types::NodeId(nodes[i]),
            obrain_common::types::NodeId(nodes[i + 1]),
            "T",
        );
    }
    let limit = 8usize;
    let rows = db
        .search_surprise(since, limit, false)
        .expect("search_surprise");
    assert_eq!(rows.len(), limit, "limit appliquée");

    // Tous à surprise égale → le départage rend les `limit` plus petits node_id.
    let mut expected: Vec<u64> = nodes.iter().take(limit).copied().collect();
    expected.sort_unstable();
    let mut got: Vec<u64> = rows.iter().map(|r| r.node_id).collect();
    got.sort_unstable();
    assert_eq!(got, expected, "départage |surprise| par node_id croissant");
}

#[test]
fn search_surprise_departage_ex_aequo_signe() {
    let td = tempfile::tempdir().unwrap();
    let path = td.path().join("kb-surp-tie-sign");
    let db = ObrainDB::open_substrate(&path).expect("open_substrate");
    let n: usize = 64;
    let nodes: Vec<u64> = (0..n).map(|_| db.create_node(&["L"]).0).collect();
    std::thread::sleep(Duration::from_millis(3));
    let since = now_ms();
    for i in (0..n).step_by(2) {
        db.create_edge(
            obrain_common::types::NodeId(nodes[i]),
            obrain_common::types::NodeId(nodes[i + 1]),
            "T",
        );
    }
    let limit = 8usize;
    let rows = db
        .search_surprise(since, limit, true)
        .expect("search_surprise signé");
    assert_eq!(rows.len(), limit, "limit appliquée (signé)");

    let mut expected: Vec<u64> = nodes.iter().take(limit).copied().collect();
    expected.sort_unstable();
    let mut got: Vec<u64> = rows.iter().map(|r| r.node_id).collect();
    got.sort_unstable();
    assert_eq!(got, expected, "départage signé par node_id croissant");
}
