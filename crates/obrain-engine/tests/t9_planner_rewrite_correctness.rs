//! Banc : les 50 fichiers les plus reliés de la base PO, en moins de 30 ms. La justesse du
//! raccourci est tenue sur une fixture par `top_degre_exact`.
//!
//! ```bash
//! cargo test -p obrain-engine --release --features cypher \
//!   --test t9_planner_rewrite_correctness -- --nocapture
//! ```

#![cfg(feature = "cypher")]

use obrain_bases_banc::{Base, base_lecture};
use obrain_engine::ObrainDB;
use web_time::Instant;

/// Practical dual-direction shape : NO peer label constraints.
const DUAL_QUERY: &str = "MATCH (f:File) \
    OPTIONAL MATCH (f)-[:IMPORTS]->(imported) \
    OPTIONAL MATCH (dependent)-[:IMPORTS]->(f) \
    WITH f, count(DISTINCT imported) AS imports, count(DISTINCT dependent) AS dependents \
    RETURN f.path, imports, dependents, imports + dependents AS connections \
    ORDER BY connections DESC \
    LIMIT 50";

fn open_po_or_skip() -> Option<ObrainDB> {
    let po_path = base_lecture(Base::Po)?;
    Some(po_path.ouvrir())
}

#[test]
fn bench_gate_most_connected_under_30ms() {
    let Some(db) = open_po_or_skip() else { return };
    let session = db.session();

    // 5 warmup iterations.
    for _ in 0..5 {
        let _ = session.execute_cypher(DUAL_QUERY).expect("warmup run");
    }

    // 10 measured iterations. Compute p50 (median) for the assertion.
    let mut samples_ms: Vec<f64> = Vec::with_capacity(10);
    for _ in 0..10 {
        let t0 = Instant::now();
        let res = session.execute_cypher(DUAL_QUERY).expect("bench run");
        samples_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        assert_eq!(res.rows.len(), 50);
    }
    samples_ms.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let p50 = samples_ms[samples_ms.len() / 2];
    let min = samples_ms.first().copied().unwrap_or(f64::INFINITY);
    let max = samples_ms.last().copied().unwrap_or(0.0);
    eprintln!(
        "T9 bench gate : most_connected_files TOP 50 — p50={:.2}ms min={:.2}ms max={:.2}ms",
        p50, min, max
    );
    assert!(
        p50 <= 30.0,
        "T7 gate violated : most_connected_files p50 = {p50:.2} ms > 30 ms (Neo4j 31 ms). \
         Check that the T9 rewrite is actually routing this query."
    );
}
