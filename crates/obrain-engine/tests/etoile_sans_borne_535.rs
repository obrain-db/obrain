//! Un motif sans borne haute (`*`) va au bout (obrain#535).
//!
//! Il s'arrêtait à dix relations de plus que sa borne basse, sans le dire : « ce nœud est-il
//! atteignable ? » répondait non dès la douzième relation.
#![cfg(all(feature = "cypher", feature = "gql"))]

use obrain_common::types::Value;
use obrain_core::execution::operators::chemins_enumeres;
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

/// `(1)-[:R]->(2)-[:R]->…->(20)` ; le quinzième porte aussi `:M`.
fn chaine() -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    let session = db.session();
    for requete in [
        "UNWIND range(1, 20) AS i CREATE (:N {k: i})",
        "MATCH (a:N), (b:N) WHERE b.k = a.k + 1 CREATE (a)-[:R]->(b)",
        "MATCH (a:N {k: 15}) SET a:M",
    ] {
        session.execute_cypher(requete).unwrap();
    }
    db
}

#[test]
fn une_chaine_se_parcourt_jusqu_au_bout() {
    let db = chaine();
    for (requete, attendu) in [
        ("MATCH (a:N {k: 1})-[:R*]->(b:N) RETURN count(b)", "19"),
        ("MATCH (a:N {k: 1})-[:R*2..]->(b:N) RETURN count(b)", "18"),
        ("MATCH (a:N {k: 1})-[:R*0..]->(b:N) RETURN count(b)", "20"),
        ("MATCH (a:N {k: 1})-[:R*15..]->(b:N) RETURN count(b)", "5"),
        ("MATCH (a:N {k: 20})<-[:R*]-(b:N) RETURN count(b)", "19"),
        ("MATCH (a:N {k: 10})-[:R*]-(b:N) RETURN count(b)", "19"),
        (
            "MATCH p = (a:N {k: 1})-[:R*]->(b:N) RETURN max(length(p))",
            "19",
        ),
        (
            "MATCH (a:N {k: 1})-[rs:R*]->(b:N {k: 20}) RETURN size(rs)",
            "19",
        ),
        // Atteignable ?
        (
            "MATCH (a:N {k: 1})-[:R*]->(b:N {k: 20}) RETURN count(b)",
            "1",
        ),
        (
            "MATCH (a:N {k: 1}), (b:N {k: 20}) MATCH (a)-[:R*]->(b) RETURN count(*)",
            "1",
        ),
        (
            "MATCH (a:N {k: 1}) WHERE EXISTS { (a)-[:R*]->(:M) } RETURN count(a)",
            "1",
        ),
        (
            "MATCH (a:N) WHERE NOT EXISTS { (a)-[:R*]->(:M) } RETURN count(a)",
            "6",
        ),
        (
            "MATCH (a:N {k: 1}) RETURN size([(a)-[:R*]->(b) | b.k])",
            "19",
        ),
        (
            "MATCH (a:N {k: 1}) OPTIONAL MATCH (a)-[:R*]->(b:M) RETURN b.k",
            "15",
        ),
        // Une borne écrite reste une borne.
        ("MATCH (a:N {k: 1})-[:R*1..12]->(b:N) RETURN count(b)", "12"),
        ("MATCH (a:N {k: 1})-[:R*..3]->(b:N) RETURN count(b)", "3"),
    ] {
        for langage in ["cypher", "gql"] {
            assert_eq!(
                lignes(&db, langage, requete),
                [attendu],
                "{langage} : {requete}"
            );
        }
    }
    for requete in [
        "MATCH WALK (a:N {k: 1})-[:R*]->(b:N) RETURN count(b)",
        "MATCH ACYCLIC (a:N {k: 1})-[:R*]->(b:N) RETURN count(b)",
        "MATCH SIMPLE (a:N {k: 1})-[:R*]->(b:N) RETURN count(b)",
    ] {
        assert_eq!(lignes(&db, "gql", requete), ["19"], "{requete}");
    }
}

/// Un cycle ne le fait pas tourner sans fin : un chemin ne reprend pas une relation.
#[test]
fn un_cycle_se_parcourt_une_fois() {
    let db = ObrainDB::new_in_memory();
    // 1 -> 2 -> 1, et 1 -> 3.
    db.session()
        .execute_cypher("CREATE (a:N {k: 1})-[:R]->(b:N {k: 2})-[:R]->(a), (a)-[:R]->(:N {k: 3})")
        .unwrap();
    let de_1 = |mode: &str| format!("MATCH {mode} (a:N {{k: 1}})-[:R*]->(b:N) RETURN b.k");
    // 1-2, 1-2-1, 1-2-1-3, 1-3.
    let trail = ["1", "2", "3", "3"];
    for langage in ["cypher", "gql"] {
        assert_eq!(lignes(&db, langage, &de_1("")), trail, "{langage}");
    }
    assert_eq!(lignes(&db, "gql", &de_1("TRAIL")), trail);
    // Un chemin SIMPLE revenu à son départ est fini : pas de 1-2-1-3.
    assert_eq!(lignes(&db, "gql", &de_1("SIMPLE")), ["1", "2", "3"]);
    assert_eq!(lignes(&db, "gql", &de_1("ACYCLIC")), ["2", "3"]);
}

/// Douze nœuds tous reliés ont plus de chemins qu'on n'en peut énumérer. Un `LIMIT` arrête la
/// recherche : elle énumérait tout avant de rendre une ligne.
#[test]
fn un_limit_arrete_la_recherche() {
    let db = ObrainDB::new_in_memory();
    let session = db.session();
    session
        .execute_cypher("UNWIND range(1, 12) AS i CREATE (:N {k: i})")
        .unwrap();
    session
        .execute_cypher("MATCH (a:N), (b:N) WHERE a.k <> b.k CREATE (a)-[:R]->(b)")
        .unwrap();
    for langage in ["cypher", "gql"] {
        let avant = chemins_enumeres();
        let rendues = lignes(
            &db,
            langage,
            "MATCH (a:N {k: 1})-[:R*]->(b:N) RETURN b.k LIMIT 10",
        );
        assert_eq!(rendues.len(), 10, "{langage}");
        let enumeres = chemins_enumeres() - avant;
        assert!(enumeres < 10_000, "{langage} : {enumeres} chemins énumérés");
    }
}

/// `*` ne suivait qu'une relation, et `*2..` exactement deux.
#[cfg(feature = "sql-pgq")]
#[test]
fn sql_pgq_va_aussi_au_bout() {
    let db = chaine();
    for (motif, attendu) in [
        ("-[e:R]->", "1"),
        ("-[e:R*]->", "19"),
        ("-[e:R*2..]->", "18"),
        ("-[e:R*..5]->", "5"),
        ("-[e:R*3]->", "1"),
    ] {
        let requete = format!(
            "SELECT * FROM GRAPH_TABLE (MATCH (a:N){motif}(b:N) \
             COLUMNS (a.k AS de, b.k AS vers)) WHERE de = 1"
        );
        let rendues = lignes(&db, "sql-pgq", &requete);
        assert_eq!(rendues.len().to_string(), attendu, "{requete}");
    }
}
