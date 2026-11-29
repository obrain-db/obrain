//! Reproduction minimale des écarts de fidélité CDC après fermeture/réouverture
//! (tâche a60ba9b2 — fenêtre CDC et classement de surprise requis par #451).
//!
//! Compare les CONTENUS exacts (multiensemble, pas les seuls comptes) entre la
//! vue chaude et la vue après close+réouverture, et signale les événements
//! manquants.
#![cfg(all(feature = "cdc", feature = "algos"))]

use std::collections::BTreeMap;

use obrain_common::types::Value;
use obrain_engine::ObrainDB;
use obrain_engine::cdc::ChangeEvent;

/// Clé canonique d'un événement (ordre indépendant, contenu exact).
fn cle(e: &ChangeEvent) -> String {
    format!(
        "{:?}|{:?}|{}|{:?}|{:?}",
        e.entity_id, e.kind, e.timestamp, e.before, e.after
    )
}

/// Multiensemble canonique : clé → nombre d'occurrences.
fn multiensemble(events: &[ChangeEvent]) -> BTreeMap<String, usize> {
    let mut m = BTreeMap::new();
    for e in events {
        *m.entry(cle(e)).or_insert(0) += 1;
    }
    m
}

fn fixture(db: &ObrainDB, n_nodes: usize) {
    for i in 0..n_nodes {
        let n = db.create_node(&["Claim"]);
        db.set_node_property(n, "status", Value::Int64((i % 3) as i64));
        for v in [1i64, 2, 1, 2, 1] {
            db.set_node_property(n, "status", Value::Int64(v));
        }
    }
    for i in 0..n_nodes {
        if i + 1 < n_nodes {
            let a = db.create_node(&["Item"]);
            let b = db.create_node(&["Item"]);
            db.create_edge(a, b, "LINK");
        }
    }
}

#[test]
fn cdc_aucune_perte_apres_close_reouverture() {
    let td = tempfile::tempdir().unwrap();
    let path = td.path().join("kb-cdc-fid");
    let (hot, hot_conflicts) = {
        let db = ObrainDB::open_substrate(&path).expect("open");
        fixture(&db, 40);
        let delta = db.search_delta(0, false, false).expect("delta");
        let conflicts = db.search_conflicts(0, 100_000).expect("conflicts");
        (multiensemble(&delta), conflicts.len())
    };
    let hot_count: usize = hot.values().sum();

    let db = ObrainDB::open_substrate(&path).expect("reopen");
    let cold_delta = db.search_delta(0, false, false).expect("delta cold");
    let cold_conflicts = db
        .search_conflicts(0, 100_000)
        .expect("conflicts cold")
        .len();
    let cold = multiensemble(&cold_delta);
    let cold_count: usize = cold.values().sum();

    eprintln!("hot_count={hot_count} cold_count={cold_count}");
    eprintln!("hot_conflicts={hot_conflicts} cold_conflicts={cold_conflicts}");

    // Événements manquants (présents à chaud, absents ou moins nombreux à froid).
    let mut manquants: Vec<(String, isize)> = Vec::new();
    for (k, n_chaud) in &hot {
        let n_froid = cold.get(k).copied().unwrap_or(0);
        let diff = *n_chaud as isize - n_froid as isize;
        if diff > 0 {
            manquants.push((k.clone(), diff));
        }
    }
    if !manquants.is_empty() {
        eprintln!("ÉVÉNEMENTS MANQUANTS APRÈS RÉOUVERTURE:");
        for (k, diff) in manquants.iter().take(30) {
            eprintln!("  [{diff:+}] {k}");
        }
    }

    // (2026-11-29, revue 88cefb8b) Le contrat est un MULTIENSEMBLE EXACT, pas un
    // simple compte : une perte compensée par un doublon doit échouer ici.
    assert_eq!(hot_count, cold_count, "aucun événement perdu (compte)");
    assert_eq!(
        cold, hot,
        "multiensemble chaud == réouverture (détecte perte + doublon)"
    );
    // Observation (non fatale) : le comptage des reversals dépend aussi de
    // l'ordre déterministe des événements de même milliseconde
    // (fix/cdc-ordre-timestamps). La parité stricte hot==cold de ce comptage
    // n'est donc pas un verdict de CE correctif de persistance.
    if hot_conflicts != cold_conflicts {
        eprintln!(
            "  note: reversals hot={hot_conflicts} cold={cold_conflicts} (ordre              des ex æquo, cf. fix/cdc-ordre-timestamps)"
        );
    }
}
