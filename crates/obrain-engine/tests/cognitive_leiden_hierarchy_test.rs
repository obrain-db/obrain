//! Integration tests for the Leiden hierarchy procedures
//! (`CALL obrain.cognitive.leiden_hierarchy` / `_summary`).
//!
//! The batch-Leiden hierarchy (T10) keeps every aggregation level; these
//! procedures surface it in GQL, typed, following the `obrain.cognitive.*`
//! convention. Fixtures are chosen so the levels are PREDICTABLE: two disjoint
//! edges (A—B, C—D) always yield depth 2, both levels the partition
//! `[0, 0, 1, 1]` (one community per connected component).

#![cfg(all(feature = "cognitive-community", feature = "algos"))]

use std::collections::HashMap;

/// Returns the id of the node whose `name` property matches, as an i64.
fn id_of(db: &obrain_engine::ObrainDB, name: &str) -> i64 {
    let r = db
        .session()
        .execute(&format!("MATCH (n:Node {{name: '{name}'}}) RETURN id(n)"))
        .expect("id lookup");
    r.rows
        .first()
        .and_then(|row| row.first())
        .and_then(|v| v.as_int64())
        .unwrap_or_else(|| panic!("no node named {name}"))
}

/// Builds the two-disjoint-edges fixture (A—B, C—D) in a fresh in-memory DB.
fn two_disjoint_edges() -> obrain_engine::ObrainDB {
    let db = obrain_engine::ObrainDB::new_in_memory();
    let s = db.session();
    s.execute(
        "CREATE (:Node {name:'a'}), (:Node {name:'b'}), (:Node {name:'c'}), (:Node {name:'d'})",
    )
    .expect("create nodes");
    s.execute("MATCH (a:Node {name:'a'}), (b:Node {name:'b'}) CREATE (a)-[:E]->(b)")
        .expect("edge a-b");
    s.execute("MATCH (c:Node {name:'c'}), (d:Node {name:'d'}) CREATE (c)-[:E]->(d)")
        .expect("edge c-d");
    db
}

/// Runs the hierarchy procedure and returns `(level, node_id) -> community_id`.
fn hierarchy_map(db: &obrain_engine::ObrainDB, config: &str) -> HashMap<(i64, i64), i64> {
    let r = db
        .session()
        .execute(&format!(
            "CALL obrain.cognitive.leiden_hierarchy({config}) \
             YIELD level, node_id, community_id \
             RETURN level, node_id, community_id"
        ))
        .expect("leiden_hierarchy");
    let mut map = HashMap::new();
    for row in &r.rows {
        let level = row[0].as_int64().expect("level int");
        let node = row[1].as_int64().expect("node_id int");
        let comm = row[2].as_int64().expect("community_id int");
        map.insert((level, node), comm);
    }
    map
}

// ---------------------------------------------------------------------------
// CALL obrain.cognitive.leiden_hierarchy — partition par niveau
// ---------------------------------------------------------------------------

#[test]
fn hierarchy_two_disjoint_edges_is_predictable() {
    let db = two_disjoint_edges();
    let a = id_of(&db, "a");
    let b = id_of(&db, "b");
    let c = id_of(&db, "c");
    let d = id_of(&db, "d");

    let map = hierarchy_map(&db, "{max_levels: 16}");

    // depth 2 × 4 nodes = 8 rows.
    assert_eq!(map.len(), 8, "expected 4 nodes × 2 levels, got {map:?}");

    // Both levels: A and B in one community, C and D in the other.
    for level in 0..2i64 {
        assert_eq!(
            map.get(&(level, a)),
            map.get(&(level, b)),
            "level {level}: A/B together"
        );
        assert_eq!(
            map.get(&(level, c)),
            map.get(&(level, d)),
            "level {level}: C/D together"
        );
        assert_ne!(
            map.get(&(level, a)),
            map.get(&(level, c)),
            "level {level}: A≠C"
        );
    }

    // Community ids are normalized per level to 0..num_communities.
    let level0_communities: std::collections::HashSet<i64> =
        (0..2).filter_map(|l| map.get(&(l, a)).copied()).collect();
    assert!(
        level0_communities.iter().all(|&c| c >= 0),
        "communities normalized ≥ 0"
    );
}

#[test]
fn hierarchy_accepts_resolution_config() {
    // `resolution` fourni → exerce le parsing de cette clé dans
    // `leiden_config_from` (même chemin que `max_levels`), gardes `is_finite`
    // et `>= 0.0` comprises.
    let db = two_disjoint_edges();
    let map = hierarchy_map(&db, "{resolution: 1.5}");
    // Deux arêtes disjointes restent deux communautés : 4 nœuds × 2 niveaux.
    assert_eq!(map.len(), 8, "expected 8 rows, got {map:?}");
}

// ---------------------------------------------------------------------------
// CALL obrain.cognitive.leiden_hierarchy_summary — récapitulatif par niveau
// ---------------------------------------------------------------------------

#[test]
fn summary_two_disjoint_edges_reports_levels_and_sizes() {
    let db = two_disjoint_edges();
    let r = db
        .session()
        .execute(
            "CALL obrain.cognitive.leiden_hierarchy_summary({max_levels: 16}) \
             YIELD level, num_communities, min_size, median_size, max_size, modularity \
             RETURN level, num_communities, min_size, median_size, max_size, modularity",
        )
        .expect("leiden_hierarchy_summary");

    // depth 2 → 2 rows, one per level.
    assert_eq!(r.rows.len(), 2, "expected 2 levels, got {:?}", r.rows);

    let by_level: HashMap<i64, (i64, i64, i64, i64, f64)> = r
        .rows
        .iter()
        .map(|row| {
            (
                row[0].as_int64().unwrap(),
                (
                    row[1].as_int64().unwrap(),
                    row[2].as_int64().unwrap(),
                    row[3].as_int64().unwrap(),
                    row[4].as_int64().unwrap(),
                    row[5].as_float64().unwrap(),
                ),
            )
        })
        .collect();

    for level in 0..2i64 {
        let (num_communities, min_size, median_size, max_size, modularity) = by_level[&level];
        assert_eq!(num_communities, 2, "level {level}: 2 components");
        assert_eq!(min_size, 2, "level {level}: smallest community has 2 nodes");
        assert_eq!(median_size, 2, "level {level}: median size 2");
        assert_eq!(max_size, 2, "level {level}: largest community has 2 nodes");
        assert!(modularity.is_finite(), "level {level}: finite modularity");
    }
}

// ---------------------------------------------------------------------------
// Cas limites — graphe vide, max_levels=0, nœud unique
// ---------------------------------------------------------------------------

#[test]
fn empty_graph_yields_no_rows_without_panic() {
    let db = obrain_engine::ObrainDB::new_in_memory();
    let r = db
        .session()
        .execute(
            "CALL obrain.cognitive.leiden_hierarchy() \
             YIELD level, node_id, community_id RETURN level, node_id, community_id",
        )
        .expect("leiden_hierarchy on empty graph");
    assert_eq!(r.rows.len(), 0, "empty graph → no levels");

    let r = db
        .session()
        .execute(
            "CALL obrain.cognitive.leiden_hierarchy_summary() \
             YIELD level RETURN level",
        )
        .expect("summary on empty graph");
    assert_eq!(r.rows.len(), 0, "empty graph → no summary rows");
}

#[test]
fn max_levels_zero_yields_no_rows_without_panic() {
    let db = two_disjoint_edges();
    let map = hierarchy_map(&db, "{max_levels: 0}");
    assert_eq!(map.len(), 0, "max_levels: 0 → no levels computed");
}

#[test]
fn single_node_yields_one_level_one_community() {
    let db = obrain_engine::ObrainDB::new_in_memory();
    db.session()
        .execute("CREATE (:Node {name:'solo'})")
        .expect("create node");
    let solo = id_of(&db, "solo");

    let map = hierarchy_map(&db, "{max_levels: 16}");
    assert_eq!(map.len(), 1, "single node → exactly one (level, node) row");
    assert_eq!(
        map.get(&(0, solo)),
        Some(&0),
        "the single node is community 0 at level 0"
    );

    let r = db
        .session()
        .execute(
            "CALL obrain.cognitive.leiden_hierarchy_summary({max_levels: 16}) \
             YIELD level, num_communities, min_size, median_size, max_size \
             RETURN level, num_communities, min_size, median_size, max_size",
        )
        .expect("summary single node");
    assert_eq!(r.rows.len(), 1);
    assert_eq!(r.rows[0][0].as_int64(), Some(0));
    assert_eq!(r.rows[0][1].as_int64(), Some(1), "one community");
    assert_eq!(r.rows[0][2].as_int64(), Some(1), "min size 1");
    assert_eq!(r.rows[0][3].as_int64(), Some(1), "median size 1");
    assert_eq!(r.rows[0][4].as_int64(), Some(1), "max size 1");
}

// ---------------------------------------------------------------------------
// Filtrage par type d'arête
// ---------------------------------------------------------------------------

#[test]
fn edge_types_filter_restricts_the_graph() {
    // A—B (E) and C—D (F): filtering on 'E' keeps only A—B, so C and D become
    // isolated singletons — 3 communities at level 0 (A/B together, C, D).
    let db = obrain_engine::ObrainDB::new_in_memory();
    let s = db.session();
    s.execute(
        "CREATE (:Node {name:'a'}), (:Node {name:'b'}), (:Node {name:'c'}), (:Node {name:'d'})",
    )
    .expect("create nodes");
    s.execute("MATCH (a:Node {name:'a'}), (b:Node {name:'b'}) CREATE (a)-[:E]->(b)")
        .expect("edge a-b E");
    s.execute("MATCH (c:Node {name:'c'}), (d:Node {name:'d'}) CREATE (c)-[:F]->(d)")
        .expect("edge c-d F");

    let a = id_of(&db, "a");
    let b = id_of(&db, "b");
    let c = id_of(&db, "c");
    let d = id_of(&db, "d");

    let map = hierarchy_map(&db, "{edge_types: ['E'], max_levels: 16}");
    // Level 0: A and B together (community X); C and D isolated.
    assert_eq!(
        map.get(&(0, a)),
        map.get(&(0, b)),
        "A/B merged under edge_types ['E']"
    );
    assert_ne!(
        map.get(&(0, b)),
        map.get(&(0, c)),
        "C is a distinct singleton"
    );
    assert_ne!(
        map.get(&(0, c)),
        map.get(&(0, d)),
        "D is a distinct singleton (edge F filtered out)"
    );
    let _ = (c, d);
}
