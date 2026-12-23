//! Un motif sans direction compte une boucle une fois (obrain#537).
//!
//! `(a)-[r]-(b)` suit chaque relation, quel que soit son sens. Une relation d'un nœud vers
//! lui-même sortait deux fois : comme sortante, puis comme entrante. Gremlin, lui, la veut
//! deux fois : `both()` suit les deux sens l'un après l'autre (TINKERPOP-1821).
#![cfg(all(feature = "cypher", feature = "gql"))]

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

fn texte(valeur: &Value) -> String {
    match valeur {
        Value::String(s) => s.to_string(),
        autre => autre.to_string(),
    }
}

/// Les lignes d'une requête, triées ; une erreur fait échouer le test.
fn lignes(db: &ObrainDB, langage: &str, requete: &str) -> Vec<String> {
    let resultat = db.session().execute_language(requete, langage, None);
    let resultat = resultat.unwrap_or_else(|e| panic!("{langage} : {requete} : {e}"));
    let mut lignes: Vec<String> = (resultat.rows.iter())
        .map(|ligne| ligne.iter().map(texte).collect::<Vec<_>>().join(" "))
        .collect();
    lignes.sort();
    lignes
}

/// `(1)-[:R]->(1)`, `(1)-[:R]->(2)`, et deux boucles de types différents sur `(3)`.
fn base() -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    db.session()
        .execute_cypher(
            "CREATE (a:N {k: 1})-[:R]->(a), (a)-[:R]->(:N {k: 2}), \
             (c:N {k: 3})-[:R]->(c), (c)-[:S]->(c)",
        )
        .unwrap();
    db
}

#[test]
fn une_boucle_compte_une_fois() {
    let db = base();
    for (requete, attendu) in [
        ("MATCH (a:N {k: 1})-[r:R]-(b) RETURN count(r)", "2"),
        ("MATCH (a:N {k: 1})-[r:R]-(a) RETURN count(r)", "1"),
        ("MATCH (a:N {k: 1})--() RETURN count(*)", "2"),
        ("MATCH (a:N {k: 3})-[r]-(b) RETURN count(r)", "2"),
        ("MATCH (a:N {k: 3})-[r:S]-(b) RETURN count(r)", "1"),
        // Chaque relation entre deux nœuds se lit depuis ses deux bouts.
        ("MATCH ()-[r]-() RETURN count(r)", "5"),
        // Sans variable sur les relations : l'expansion factorisée.
        ("MATCH (a:N {k: 1})-[:R]-(b)-[:R]-(c) RETURN count(*)", "1"),
        ("MATCH (a:N {k: 3})-[:R]-(b)-[:S]-(c) RETURN count(*)", "1"),
        ("MATCH (a:N {k: 1})-[:R*1..2]-(b) RETURN count(*)", "3"),
        ("MATCH (a:N {k: 3})-[*1..2]-(b) RETURN count(*)", "4"),
        ("MATCH (a:N {k: 1}) RETURN COUNT { (a)-[:R]-() }", "2"),
        ("MATCH (a:N {k: 1}) RETURN size([(a)-[:R]-(b) | b.k])", "2"),
        (
            "MATCH (a:N {k: 1}) OPTIONAL MATCH (a)-[r:R]-(b) RETURN count(r)",
            "2",
        ),
        (
            "MATCH (a:N) WHERE EXISTS { (a)-[:R]-(a) } RETURN count(a)",
            "2",
        ),
        // Une sous-requête que l'évaluateur joue lui-même, ligne par ligne (#565).
        (
            "MATCH (a:N {k: 3}) RETURN CASE WHEN EXISTS { (a)-[:S]-(a) } \
             THEN COUNT { (a)--() } ELSE 0 END",
            "2",
        ),
        (
            "MATCH (a:N) WHERE a.k = 0 OR COUNT { (a)--(a) } = 1 RETURN a.k",
            "1",
        ),
        // Avec une direction, rien ne change.
        ("MATCH (a:N {k: 1})-[r:R]->(b) RETURN count(r)", "2"),
        ("MATCH (a:N {k: 1})<-[r:R]-(b) RETURN count(r)", "1"),
    ] {
        for langage in ["cypher", "gql"] {
            assert_eq!(
                lignes(&db, langage, requete),
                [attendu],
                "{langage} : {requete}"
            );
        }
    }
    for langage in ["cypher", "gql"] {
        assert_eq!(
            lignes(
                &db,
                langage,
                "MATCH p = (a:N {k: 1})-[:R]-(b) RETURN b.k, length(p)"
            ),
            ["1 1", "2 1"],
            "{langage}"
        );
    }
}

#[cfg(feature = "sql-pgq")]
#[test]
fn sql_pgq_aussi() {
    let requete = "SELECT * FROM GRAPH_TABLE (MATCH (a:N)-[e:R]-(b:N) \
                   COLUMNS (a.k AS de, b.k AS vers))";
    assert_eq!(
        lignes(&base(), "sql-pgq", requete),
        ["1 1", "1 2", "2 1", "3 3"]
    );
}

/// `g.V().both()` rend deux fois l'autre bout d'une boucle, seul comme dans une chaîne.
#[cfg(feature = "gremlin")]
#[test]
fn gremlin_suit_une_boucle_dans_ses_deux_sens() {
    let db = base();
    for (requete, attendu) in [
        ("g.V().has('k', 1).both('R').count()", "3"),
        ("g.V().has('k', 1).bothE('R').count()", "3"),
        ("g.V().has('k', 1).out('R').count()", "2"),
        // Trois arrivées : (1) deux fois, qui en a trois, et (2), qui en a une.
        ("g.V().has('k', 1).both('R').both('R').count()", "7"),
    ] {
        assert_eq!(lignes(&db, "gremlin", requete), [attendu], "{requete}");
    }
}
