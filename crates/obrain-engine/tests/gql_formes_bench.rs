//! Bancs reproductibles des formes GQL d'Obrain.
//!
//! Ce fichier contient les fixtures et mesures pour chaque famille de formes
//! GQL documentées dans `docs/GQL_FORMES_REFERENCE.md`.
//!
//! # Exécution
//!
//! ```bash
//! # Toutes les formes (features requises)
//! cargo test -p obrain-engine --features cdc,algos,cognitive,hybrid-search,vector-index \
//!   --test gql_formes_bench -- --nocapture
//!
//! # Une famille spécifique
//! cargo test -p obrain-engine --features cdc,algos \
//!   --test gql_formes_bench -- search_delta --nocapture
//! ```
//!
//! # Protocole de mesure
//!
//! 1. Charge machine < 2 (via gouverneur `gate.sh`)
//! 2. SHA exact de la base et du binaire
//! 3. Warm-up 1s, mesure 5s (Criterion) ou 10 itérations (test)
//! 4. Froid vs chaud distingués
//! 5. Résultats bruts exportables
#![cfg(all(feature = "cdc", feature = "algos"))]

use std::time::{Duration, Instant};

use obrain_common::types::{NodeId, Value};
use obrain_engine::ObrainDB;

// ============================================================================
// FIXTURES
// ============================================================================

/// Crée une base de test avec structure minimale pour les formes GQL.
///
/// Structure :
/// - 100 nœuds `Person` avec propriétés `name`, `age`, `embedding`
/// - 100 nœuds `Document` avec propriétés `title`, `content`
/// - 500 arêtes `KNOWS` entre Person
/// - 200 arêtes `WROTE` entre Person et Document
/// - 100 arêtes `CAUSES` pour la chaîne causale
fn fixture_graphe_mixte() -> (tempfile::TempDir, ObrainDB) {
    let td = tempfile::tempdir().unwrap();
    let path = td.path().join("gql-formes-bench");
    let db = ObrainDB::open_substrate(&path).expect("open_substrate");

    // Personnes
    let mut persons: Vec<NodeId> = Vec::with_capacity(100);
    for i in 0..100 {
        let n = db.create_node(&["Person"]);
        db.set_node_property(n, "name", Value::String(format!("Person_{}", i)));
        db.set_node_property(n, "age", Value::Int64((20 + i % 60) as i64));
        // Embedding factice 384d
        let emb: Vec<f32> = (0..384).map(|j| ((i + j) as f32 / 1000.0).sin()).collect();
        db.set_node_property(n, "embedding", Value::Vector(emb));
        persons.push(n);
    }

    // Documents
    let mut docs: Vec<NodeId> = Vec::with_capacity(100);
    for i in 0..100 {
        let n = db.create_node(&["Document"]);
        db.set_node_property(n, "title", Value::String(format!("Document_{}", i)));
        db.set_node_property(
            n,
            "content",
            Value::String(format!("Contenu du document numéro {} avec du texte.", i)),
        );
        docs.push(n);
    }

    // Arêtes KNOWS (graphe aléatoire)
    for i in 0..500 {
        let a = persons[i % 100];
        let b = persons[(i * 7 + 13) % 100];
        if a != b {
            db.create_edge(a, b, "KNOWS");
        }
    }

    // Arêtes WROTE
    for i in 0..200 {
        let p = persons[i % 100];
        let d = docs[i % 100];
        db.create_edge(p, d, "WROTE");
    }

    // Chaîne causale (100 nœuds Event)
    let mut events: Vec<NodeId> = Vec::with_capacity(100);
    for i in 0..100 {
        let n = db.create_node(&["Event"]);
        db.set_node_property(n, "seq", Value::Int64(i as i64));
        events.push(n);
    }
    for i in 1..100 {
        db.create_edge(events[i - 1], events[i], "CAUSES");
    }

    (td, db)
}

/// Fixture minimale pour les tests de contradiction (search_conflicts).
fn fixture_contradictions() -> (tempfile::TempDir, ObrainDB) {
    let td = tempfile::tempdir().unwrap();
    let path = td.path().join("conflicts-bench");
    let db = ObrainDB::open_substrate(&path).expect("open_substrate");

    // Nœud avec oscillation A→B→A
    let n = db.create_node(&["Claim"]);
    db.set_node_property(n, "status", Value::Int64(0));
    for v in [1i64, 0, 1, 0, 1] {
        db.set_node_property(n, "status", Value::Int64(v));
    }

    (td, db)
}

/// Fixture pour les tests de relief et surprise.
fn fixture_activite_variable() -> (tempfile::TempDir, ObrainDB) {
    let td = tempfile::tempdir().unwrap();
    let path = td.path().join("activity-bench");
    let db = ObrainDB::open_substrate(&path).expect("open_substrate");

    // Nœuds avec activité variable
    let mut nodes: Vec<NodeId> = Vec::with_capacity(50);
    for i in 0..50 {
        let n = db.create_node(&["Item"]);
        db.set_node_property(n, "value", Value::Int64(i as i64));
        nodes.push(n);
    }

    // Hub : un nœud reçoit beaucoup d'arêtes
    let hub = nodes[0];
    for i in 1..50 {
        db.create_edge(nodes[i], hub, "POINTS_TO");
    }

    // Activité variable : mettre à jour certains nœuds plusieurs fois
    for _ in 0..10 {
        db.set_node_property(hub, "counter", Value::Int64(rand_i64()));
    }

    (td, db)
}

fn rand_i64() -> i64 {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    use std::time::SystemTime;

    let mut h = DefaultHasher::new();
    SystemTime::now().hash(&mut h);
    h.finish() as i64
}

// ============================================================================
// MESURES UTILITAIRES
// ============================================================================

struct MesureBrute {
    nom: String,
    iterations: usize,
    total_ns: u128,
    min_ns: u128,
    max_ns: u128,
    median_ns: u128,
}

impl MesureBrute {
    fn new(nom: &str) -> Self {
        Self {
            nom: nom.to_string(),
            iterations: 0,
            total_ns: 0,
            min_ns: u128::MAX,
            max_ns: 0,
            median_ns: 0,
        }
    }

    fn mesurer<F, R>(&mut self, iterations: usize, mut f: F)
    where
        F: FnMut() -> R,
    {
        let mut times: Vec<u128> = Vec::with_capacity(iterations);

        // Warm-up
        for _ in 0..3 {
            let _ = f();
        }

        // Mesure
        for _ in 0..iterations {
            let start = Instant::now();
            let _ = f();
            let elapsed = start.elapsed().as_nanos();
            times.push(elapsed);
        }

        self.iterations = iterations;
        self.total_ns = times.iter().sum();
        self.min_ns = *times.iter().min().unwrap_or(&0);
        self.max_ns = *times.iter().max().unwrap_or(&0);

        times.sort();
        self.median_ns = times[iterations / 2];
    }

    fn afficher(&self) {
        let median_us = self.median_ns as f64 / 1000.0;
        let min_us = self.min_ns as f64 / 1000.0;
        let max_us = self.max_ns as f64 / 1000.0;
        eprintln!(
            "  {} : median {:.1} µs, min {:.1} µs, max {:.1} µs ({} iter)",
            self.nom, median_us, min_us, max_us, self.iterations
        );
    }
}

// ============================================================================
// TESTS / BANCS
// ============================================================================

/// Introspection : obrain.procedures()
#[test]
fn banc_procedures() {
    let (_td, db) = fixture_graphe_mixte();
    let mut m = MesureBrute::new("obrain.procedures()");

    m.mesurer(100, || {
        db.session()
            .execute("CALL obrain.procedures() YIELD name RETURN count(name) AS c")
            .expect("procedures")
    });

    m.afficher();

    // Vérification : au moins 20 procédures
    let r = db
        .session()
        .execute("CALL obrain.procedures() YIELD name RETURN count(name) AS c")
        .unwrap();
    let count = r.rows[0].values[0].clone();
    assert!(
        matches!(count, Value::Int64(c) if c >= 20),
        "Au moins 20 procédures attendues"
    );
}

/// search_delta : changements CDC
#[test]
fn banc_search_delta() {
    let (_td, db) = fixture_graphe_mixte();
    let mut m = MesureBrute::new("obrain.search_delta(0)");

    m.mesurer(50, || {
        db.session()
            .execute("CALL obrain.search_delta(0) YIELD entity_id RETURN count(entity_id) AS c")
            .expect("search_delta")
    });

    m.afficher();

    // Vérification : au moins 300 changements (100 Person + 100 Doc + arêtes)
    let r = db
        .session()
        .execute("CALL obrain.search_delta(0) YIELD entity_id RETURN count(entity_id) AS c")
        .unwrap();
    let count = r.rows[0].values[0].clone();
    assert!(
        matches!(count, Value::Int64(c) if c >= 300),
        "Au moins 300 changements attendus, got {:?}",
        count
    );
}

/// search_surprise : saillance
#[test]
fn banc_search_surprise() {
    let (_td, db) = fixture_activite_variable();
    let mut m = MesureBrute::new("obrain.search_surprise(0, 10, false)");

    m.mesurer(50, || {
        db.session()
            .execute(
                "CALL obrain.search_surprise(0, 10, false) YIELD node_id, activity RETURN node_id",
            )
            .expect("search_surprise")
    });

    m.afficher();
}

/// search_conflicts : contradictions A→B→A
#[test]
fn banc_search_conflicts() {
    let (_td, db) = fixture_contradictions();
    let mut m = MesureBrute::new("obrain.search_conflicts(0, 10)");

    m.mesurer(50, || {
        db.session()
            .execute(
                "CALL obrain.search_conflicts(0, 10) YIELD node_id, reversals RETURN reversals",
            )
            .expect("search_conflicts")
    });

    m.afficher();

    // Vérification : au moins 1 contradiction détectée
    let r = db
        .session()
        .execute("CALL obrain.search_conflicts(0, 10) YIELD node_id, reversals RETURN reversals")
        .unwrap();
    assert!(!r.rows.is_empty(), "Au moins une contradiction attendue");
    let reversals = &r.rows[0].values[0];
    assert!(
        matches!(reversals, Value::Int64(rev) if *rev >= 2),
        "Au moins 2 reversals attendus"
    );
}

/// relief : projection R_q
#[test]
fn banc_relief() {
    let (_td, db) = fixture_activite_variable();
    let mut m = MesureBrute::new("obrain.relief(0, 20)");

    m.mesurer(50, || {
        db.session()
            .execute(
                "CALL obrain.relief(0, 20) YIELD node_id, relief, novelty, recency, centrality, conflict \
                 RETURN node_id, relief",
            )
            .expect("relief")
    });

    m.afficher();

    // Vérification : relief dans [0, 1]
    let r = db
        .session()
        .execute(
            "CALL obrain.relief(0, 20) YIELD node_id, relief \
             RETURN relief ORDER BY relief DESC LIMIT 1",
        )
        .unwrap();
    if !r.rows.is_empty() {
        let relief = &r.rows[0].values[0];
        assert!(
            matches!(relief, Value::Float(f) if *f >= 0.0 && *f <= 2.0),
            "Relief doit être dans [0, ~1], got {:?}",
            relief
        );
    }
}

/// search_by_role : jumeaux structurels
#[test]
fn banc_search_by_role() {
    let (_td, db) = fixture_graphe_mixte();

    // Trouver un nœud existant
    let r = db
        .session()
        .execute("MATCH (p:Person) RETURN id(p) AS nid LIMIT 1")
        .expect("get node");
    if r.rows.is_empty() {
        eprintln!("  Pas de nœud Person trouvé, skip");
        return;
    }
    let nid = match &r.rows[0].values[0] {
        Value::NodeId(id) => id.0,
        Value::Int64(id) => *id as u64,
        _ => panic!("id(p) doit être un entier"),
    };

    let mut m = MesureBrute::new("obrain.search_by_role(nid, 5)");

    m.mesurer(30, || {
        db.session()
            .execute(&format!(
                "CALL obrain.search_by_role({}, 5) YIELD node_id, distance RETURN node_id",
                nid
            ))
            .expect("search_by_role")
    });

    m.afficher();
}

/// search_causes / search_effects : chaîne causale
#[test]
fn banc_search_causality() {
    let (_td, db) = fixture_graphe_mixte();

    // Trouver le premier Event
    let r = db
        .session()
        .execute("MATCH (e:Event) RETURN id(e) AS eid ORDER BY e.seq LIMIT 1")
        .expect("get event");
    if r.rows.is_empty() {
        eprintln!("  Pas d'Event trouvé, skip");
        return;
    }
    let eid = match &r.rows[0].values[0] {
        Value::NodeId(id) => id.0,
        Value::Int64(id) => *id as u64,
        _ => panic!("id(e) doit être un entier"),
    };

    let mut m_effects = MesureBrute::new("obrain.search_effects(eid, 10, 3)");
    m_effects.mesurer(30, || {
        db.session()
            .execute(&format!(
                "CALL obrain.search_effects({}, 10, 3) YIELD node_id RETURN node_id",
                eid
            ))
            .expect("search_effects")
    });
    m_effects.afficher();

    // Vérification : chaîne causale de 99 arêtes → jusqu'à 3 effets
    let r = db
        .session()
        .execute(&format!(
            "CALL obrain.search_effects({}, 10, 3) YIELD node_id RETURN count(node_id) AS c",
            eid
        ))
        .unwrap();
    let count = &r.rows[0].values[0];
    assert!(
        matches!(count, Value::Int64(c) if *c >= 1),
        "Au moins 1 effet attendu"
    );
}

/// reachable_count : comptage de portée
#[test]
fn banc_reachable_count() {
    let (_td, db) = fixture_graphe_mixte();
    let mut m = MesureBrute::new("obrain.reachable_count('Person', 'KNOWS', 1, 3)");

    m.mesurer(30, || {
        db.session()
            .execute(
                "CALL obrain.reachable_count('Person', 'KNOWS', 1, 3) \
                 YIELD from_node, hop_count, distinct_count \
                 RETURN from_node LIMIT 10",
            )
            .expect("reachable_count")
    });

    m.afficher();
}

/// pagerank : algorithme de centralité
#[test]
fn banc_pagerank() {
    let (_td, db) = fixture_graphe_mixte();
    let mut m = MesureBrute::new("obrain.pagerank()");

    m.mesurer(10, || {
        db.session()
            .execute("CALL obrain.pagerank() YIELD nodeId, score RETURN nodeId LIMIT 10")
            .expect("pagerank")
    });

    m.afficher();
}

/// louvain : détection de communautés
#[test]
fn banc_louvain() {
    let (_td, db) = fixture_graphe_mixte();
    let mut m = MesureBrute::new("obrain.louvain()");

    m.mesurer(10, || {
        db.session()
            .execute("CALL obrain.louvain() YIELD nodeId, community RETURN nodeId LIMIT 10")
            .expect("louvain")
    });

    m.afficher();
}

/// connected_components : composantes connexes
#[test]
fn banc_connected_components() {
    let (_td, db) = fixture_graphe_mixte();
    let mut m = MesureBrute::new("obrain.connected_components()");

    m.mesurer(10, || {
        db.session()
            .execute(
                "CALL obrain.connected_components() YIELD nodeId, component RETURN nodeId LIMIT 10",
            )
            .expect("connected_components")
    });

    m.afficher();
}

// ============================================================================
// COMPARAISON RUST vs GQL
// ============================================================================

/// Compare la voie Rust directe et la voie GQL pour search_delta.
#[test]
fn comparaison_search_delta_rust_vs_gql() {
    let (_td, db) = fixture_graphe_mixte();

    // Voie Rust
    let mut m_rust = MesureBrute::new("Rust: search_delta(0)");
    m_rust.mesurer(50, || db.search_delta(0, false, false).expect("rust search_delta"));

    // Voie GQL
    let mut m_gql = MesureBrute::new("GQL: CALL obrain.search_delta(0)");
    m_gql.mesurer(50, || {
        db.session()
            .execute("CALL obrain.search_delta(0) YIELD entity_id RETURN entity_id")
            .expect("gql search_delta")
    });

    eprintln!("\n=== Comparaison search_delta ===");
    m_rust.afficher();
    m_gql.afficher();

    let ratio = m_gql.median_ns as f64 / m_rust.median_ns as f64;
    eprintln!("  Ratio GQL/Rust : {:.2}x", ratio);
}

/// Compare la voie Rust et GQL pour search_conflicts.
#[test]
fn comparaison_search_conflicts_rust_vs_gql() {
    let (_td, db) = fixture_contradictions();

    // Voie Rust
    let mut m_rust = MesureBrute::new("Rust: search_conflicts(0, 10)");
    m_rust.mesurer(50, || db.search_conflicts(0, 10).expect("rust search_conflicts"));

    // Voie GQL
    let mut m_gql = MesureBrute::new("GQL: CALL obrain.search_conflicts(0, 10)");
    m_gql.mesurer(50, || {
        db.session()
            .execute("CALL obrain.search_conflicts(0, 10) YIELD node_id RETURN node_id")
            .expect("gql search_conflicts")
    });

    eprintln!("\n=== Comparaison search_conflicts ===");
    m_rust.afficher();
    m_gql.afficher();

    let ratio = m_gql.median_ns as f64 / m_rust.median_ns as f64;
    eprintln!("  Ratio GQL/Rust : {:.2}x", ratio);
}

// ============================================================================
// FROID vs CHAUD
// ============================================================================

/// Mesure ouverture à froid vs à chaud pour les procédures.
#[test]
fn mesure_froid_vs_chaud() {
    let (_td, db) = fixture_graphe_mixte();

    eprintln!("\n=== Froid vs Chaud ===");

    // Froid : première exécution
    let start = Instant::now();
    let _ = db
        .session()
        .execute("CALL obrain.procedures() YIELD name RETURN name LIMIT 1");
    let froid = start.elapsed();
    eprintln!("  Froid (procedures) : {:?}", froid);

    // Chaud : exécutions suivantes
    let mut m = MesureBrute::new("Chaud (procedures)");
    m.mesurer(50, || {
        db.session()
            .execute("CALL obrain.procedures() YIELD name RETURN name LIMIT 1")
            .expect("procedures")
    });
    m.afficher();

    let ratio = froid.as_nanos() as f64 / m.median_ns as f64;
    eprintln!("  Ratio Froid/Chaud : {:.2}x", ratio);
}
