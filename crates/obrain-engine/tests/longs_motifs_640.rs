//! Les longs motifs SPARQL et les longues chaînes Gremlin se préparent sans relire tout ce qui
//! précède à chaque étage (obrain#640). Les tailles d'ici prenaient 12 s et plus : ce fichier
//! vérifie ce que la requête rend, et sa durée se voit dans celle de la suite.
#![cfg(all(
    feature = "cypher",
    feature = "sparql",
    feature = "gremlin",
    feature = "rdf"
))]

use obrain_common::types::Value;
use obrain_engine::{Config, GraphModel, ObrainDB};

/// Une étoile de mille triplets, dont le sujet et le dernier objet sont partagés avec un `FILTER`
/// et un `OPTIONAL`.
#[test]
fn mille_triplets_sparql() {
    const N: usize = 1_000;
    let db = ObrainDB::with_config(Config::in_memory().with_graph_model(GraphModel::Rdf)).unwrap();
    let triplets = (0..N)
        .map(|i| format!("<http://e/a> <http://e/p{i}> \"{i}\" . "))
        .collect::<Vec<_>>()
        .concat();
    let s = db.session();
    s.execute_sparql(&format!(
        "INSERT DATA {{ {triplets} <http://e/b> <http://e/p0> \"0\" . }}"
    ))
    .unwrap();
    let motif = (0..N)
        .map(|i| format!("?x <http://e/p{i}> ?v{i} . "))
        .collect::<Vec<_>>()
        .concat();
    let r = s
        .execute_sparql(&format!(
            "SELECT ?x ?v0 ?v{d} ?rien WHERE {{ {motif} OPTIONAL {{ ?x <http://e/rien> ?rien }} \
             FILTER(?v{d} = \"{d}\") }}",
            d = N - 1
        ))
        .unwrap();
    assert_eq!(r.rows.len(), 1);
    assert_eq!(r.rows[0][3], Value::Null);
}

/// Trois mille `has()`, posés sur un scan, puis au-dessus d'un saut qu'ils ne peuvent pas
/// traverser : la pile garde chacun d'eux. Au-dessus du saut, la préparation croissait comme le
/// cube de leur nombre : six minutes, contre une seconde.
#[test]
fn trois_mille_has_gremlin() {
    let debut_du_test = std::time::Instant::now();
    const N: usize = 3_000;
    let db = ObrainDB::new_in_memory();
    let s = db.session();
    s.execute_cypher("CREATE (:A {k: 1})-[:R]->(:B {k: 1}), (:A {k: 2})-[:R]->(:B {k: 2})")
        .unwrap();
    let has = ".has('k', 1)".repeat(N);
    for debut in ["g.V().hasLabel('B')", "g.V().hasLabel('A').out('R')"] {
        let r = s
            .execute_gremlin(&format!("{debut}{has}.values('k')"))
            .unwrap();
        assert_eq!(r.rows, [[Value::Int64(1)]], "{debut}");
        let r = s
            .execute_gremlin(&format!("{debut}{has}.has('k', 2).values('k')"))
            .unwrap();
        assert!(r.rows.is_empty(), "{debut}");
    }
    let duree = debut_du_test.elapsed();
    assert!(duree.as_secs() < 60, "{duree:?}");
}
