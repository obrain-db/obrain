//! #522 — barrières dans les sous-plans rejoués, jointures externes et lectures précoces.
//!
//! Trois nœuds `:X {k}` suffisent. Chaque requête part d'une base neuve ; on relit le contenu
//! final. Aucune requête à croissance non bornée.
//!
//! ```bash
//! cargo test -p obrain-engine --features cypher,gql --test barrieres_sous_plan_522
//! ```
#![cfg(feature = "cypher")]

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

fn base() -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    db.session()
        .execute_cypher("UNWIND [1, 2, 3] AS i CREATE (:X {k: i, t: 0})")
        .unwrap();
    db
}

fn lire(db: &ObrainDB, q: &str) -> i64 {
    match db.session().execute_cypher(q).unwrap().rows[0][0].clone() {
        Value::Int64(i) => i,
        autre => panic!("{q} : {autre:?}"),
    }
}

fn ecrire(db: &ObrainDB, q: &str) {
    db.session()
        .execute_cypher(q)
        .unwrap_or_else(|e| panic!("{q}\n{e}"));
}

#[test]
fn s4_in_apres_ecriture_voit_l_ecriture() {
    let db = base();
    let q = "MATCH (n:X) SET n.t = 1 WITH n MATCH (m:X) WHERE m.t IN [1] RETURN count(*)";
    assert_eq!(lire(&db, q), 9);
}

#[test]
fn s4_existence_apres_ecriture_voit_l_ecriture() {
    let db = base();
    let q = "MATCH (n:X) SET n.nouveau = 1 WITH n MATCH (m:X) WHERE m.nouveau IS NOT NULL \
             RETURN count(*)";
    assert_eq!(lire(&db, q), 9);
}

#[test]
fn s4_comptage_apres_creation_voit_la_creation() {
    let db = base();
    let q = "CREATE (:X {k: 9, t: 0}) WITH 1 AS u MATCH (m:X) RETURN count(m)";
    assert_eq!(lire(&db, q), 4);
}

#[test]
fn s4_extremite_apres_ecriture_voit_l_ecriture() {
    let db = base();
    let q = "MATCH (n:X) SET n.k = n.k + 100 WITH n MATCH (m:X) RETURN max(m.k)";
    assert_eq!(lire(&db, q), 103);
}

#[test]
fn s1_ecriture_puis_lecture_dans_un_call_rejoue_par_ligne() {
    // Deux lignes externes : la 2e doit, elle aussi, écrire AVANT de lire (R1, reset).
    let db = base();
    ecrire(
        &db,
        "MATCH (a:X) WHERE a.k <= 2 \
         CALL { WITH a SET a.t = 1 WITH a MATCH (m:X) WHERE m.t = 1 AND m.k = a.k \
                CREATE (:Vu {k: m.k}) }",
    );
    assert_eq!(lire(&db, "MATCH (v:Vu) RETURN count(*)"), 2);
}

#[test]
fn r4_foreach_puis_lecture_voit_l_ecriture_du_foreach() {
    let db = base();
    let q = "MATCH (n:X) FOREACH (_ IN [1] | SET n.t = 1) WITH n MATCH (m:X) WHERE m.t = 1 \
             RETURN count(*)";
    assert_eq!(lire(&db, q), 9);
}

#[test]
fn r2_limit_zero_apres_une_ecriture_suivie_d_une_lecture_ecrit_quand_meme() {
    let db = base();
    ecrire(
        &db,
        "MATCH (n:X) SET n.t = 1 WITH n MATCH (m:X) WHERE m.t = 1 SET m.u = 2 RETURN n LIMIT 0",
    );
    assert_eq!(lire(&db, "MATCH (n:X) WHERE n.t = 1 RETURN count(*)"), 3);
    assert_eq!(lire(&db, "MATCH (n:X) WHERE n.u = 2 RETURN count(*)"), 3);
}

#[test]
fn s2_optional_match_apres_ecriture_voit_l_ecriture() {
    let db = base();
    let q = "MATCH (n:X) SET n.t = 1 WITH n OPTIONAL MATCH (m:X) WHERE m.t = 1 RETURN count(m)";
    assert_eq!(lire(&db, q), 9);
}

#[test]
fn s2_where_not_apres_ecriture_voit_l_ecriture() {
    let db = base();
    ecrire(&db, "MATCH (n:X) CREATE (n)-[:T]->(:Neuf)");
    let q = "MATCH (n:X) WHERE NOT (n)-[:T]->() RETURN count(*)";
    assert_eq!(lire(&db, q), 0);
    // Création puis lecture négative dans la même requête : les 3 liens sont vus.
    let db = base();
    let q = "MATCH (n:X) CREATE (n)-[:T]->(:Neuf) WITH n MATCH (m:X) WHERE NOT (m)-[:T]->() \
             RETURN count(*)";
    assert_eq!(lire(&db, q), 0);
}

#[test]
fn s3_call_sans_correlation_apres_ecriture_voit_l_ecriture() {
    let db = base();
    let q = "MATCH (n:X) SET n.t = 1 WITH n CALL { MATCH (m:X) WHERE m.t = 1 RETURN count(*) AS c } \
             RETURN sum(c)";
    assert_eq!(lire(&db, q), 9);
}
