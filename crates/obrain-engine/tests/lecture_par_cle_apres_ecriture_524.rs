//! #524 — une lecture par clé après une écriture reste exacte, que l'index serve ou non. Pas
//! de temps ici : l'usage de l'index est prouvé par les tests de la garde (`barriere.rs`).
//!
//! Index réel sur `k` (API directe). Chaque requête part d'une base neuve ; on relit le
//! contenu final. Aucune requête à croissance non bornée.
//!
//! ```bash
//! cargo test -p obrain-engine --features cypher --test lecture_par_cle_apres_ecriture_524
//! ```
#![cfg(feature = "cypher")]

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

const N: i64 = 2000;

fn base() -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    db.session()
        .execute_cypher(&format!(
            "UNWIND range(1, {N}) AS i CREATE (:X {{k: i, v: 0}})"
        ))
        .unwrap();
    db.create_property_index("k");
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

// ── Les quatre formes du commentaire de revue : bon résultat ──────────────────────────

#[test]
fn forme_1_create_puis_match_par_cle() {
    let db = base();
    ecrire(
        &db,
        "CREATE (a:Z {k: 5}) WITH a MATCH (b:X {k: 5}) CREATE (a)-[:R]->(b)",
    );
    assert_eq!(
        lire(&db, "MATCH (:Z {k: 5})-[r:R]->(:X {k: 5}) RETURN count(r)"),
        1
    );
    assert_eq!(lire(&db, "MATCH (z:Z) RETURN count(z)"), 1);
}

#[test]
fn forme_2_merge_puis_match_par_cle() {
    let db = base();
    for _ in 0..2 {
        ecrire(
            &db,
            "MERGE (a:Z {k: 5}) WITH a MATCH (b:X {k: 5}) MERGE (a)-[:R]->(b)",
        );
    }
    assert_eq!(
        lire(&db, "MATCH (:Z)-[r:R]->(:X {k: 5}) RETURN count(r)"),
        1
    );
    assert_eq!(lire(&db, "MATCH (z:Z) RETURN count(z)"), 1);
}

#[test]
fn forme_3_set_d_une_autre_propriete_puis_match_par_cle() {
    let db = base();
    ecrire(
        &db,
        "MATCH (a:X {k: 5}) SET a.v = 1 WITH a MATCH (b:X {k: 7}) MERGE (a)-[:R]->(b)",
    );
    assert_eq!(
        lire(
            &db,
            "MATCH (:X {k: 5, v: 1})-[r:R]->(:X {k: 7}) RETURN count(r)"
        ),
        1
    );
    assert_eq!(lire(&db, "MATCH (x:X) WHERE x.v = 1 RETURN count(x)"), 1);
}

#[test]
fn forme_4_create_arete_et_noeud_puis_match_par_cle() {
    let db = base();
    ecrire(
        &db,
        "MATCH (a:X {k: 5}) CREATE (a)-[:R]->(z:Z {k: 5}) \
         WITH z MATCH (c:X {k: 7}) CREATE (z)-[:S]->(c)",
    );
    assert_eq!(
        lire(&db, "MATCH (:Z)-[r:S]->(:X {k: 7}) RETURN count(r)"),
        1
    );
    assert_eq!(
        lire(&db, "MATCH (:X {k: 5})-[r:R]->(:Z) RETURN count(r)"),
        1
    );
}

// ── Quand l'écriture croise la lecture : le chemin ordinaire, résultat exact ──────────

#[test]
fn set_de_la_propriete_indexee_est_vu_par_la_lecture_suivante() {
    let db = base();
    // `a` (k = 5) devient k = 7 ; la lecture suivante doit voir DEUX nœuds k = 7.
    ecrire(
        &db,
        "MATCH (a:X {k: 5}) SET a.k = 7 WITH a MATCH (b:X {k: 7}) CREATE (a)-[:R]->(b)",
    );
    assert_eq!(lire(&db, "MATCH (:X)-[r:R]->(:X) RETURN count(r)"), 2);
    assert_eq!(lire(&db, "MATCH (x:X {k: 7}) RETURN count(x)"), 2);
}

#[test]
fn creation_d_un_noeud_de_la_meme_etiquette_est_vue() {
    let db = base();
    ecrire(
        &db,
        "CREATE (a:X {k: 5}) WITH a MATCH (b:X {k: 5}) CREATE (a)-[:R]->(b)",
    );
    // b parcourt les deux nœuds k = 5 (l'ancien et celui qui vient d'être créé).
    assert_eq!(lire(&db, "MATCH (:X)-[r:R]->(:X) RETURN count(r)"), 2);
}

#[test]
fn ajout_d_etiquette_est_vu() {
    let db = base();
    ecrire(
        &db,
        "MATCH (a:X {k: 5}) SET a:Y WITH a MATCH (b:Y {k: 5}) CREATE (a)-[:R]->(b)",
    );
    assert_eq!(lire(&db, "MATCH (:Y)-[r:R]->(:Y) RETURN count(r)"), 1);
}

#[test]
fn suppression_est_vue() {
    let db = base();
    ecrire(
        &db,
        "MATCH (a:X {k: 5}) DELETE a WITH 1 AS u MATCH (b:X {k: 5}) CREATE (:Z)",
    );
    assert_eq!(lire(&db, "MATCH (z:Z) RETURN count(z)"), 0);
}

#[test]
fn un_sous_plan_rejoue_garde_le_chemin_ordinaire() {
    let db = base();
    ecrire(
        &db,
        "MATCH (a:X) WHERE a.k <= 3 CALL { WITH a MATCH (b:X {k: 9}) CREATE (a)-[:R]->(b) } RETURN count(*)",
    );
    assert_eq!(
        lire(&db, "MATCH (:X)-[r:R]->(:X {k: 9}) RETURN count(r)"),
        3
    );
}

#[test]
fn explain_n_ecrit_rien() {
    let db = base();
    ecrire(
        &db,
        "EXPLAIN CREATE (a:Z {k: 5}) WITH a MATCH (b:X {k: 5}) CREATE (a)-[:R]->(b)",
    );
    assert_eq!(lire(&db, "MATCH (z:Z) RETURN count(z)"), 0);
}

#[test]
fn une_erreur_tardive_n_ecrit_rien() {
    let db = base();
    let r = db.session().execute_cypher(
        "CREATE (a:Z {k: 5}) WITH a MATCH (b:X {k: 5}) CREATE (a)-[:R]->(b) RETURN 1 / 0",
    );
    let _ = r; // l'erreur ou non est celle de la base ; seule compte l'absence de demi-écriture
    let z = lire(&db, "MATCH (z:Z) RETURN count(z)");
    let r = lire(&db, "MATCH ()-[r:R]->() RETURN count(r)");
    assert_eq!(z == 0, r == 0, "demi-écriture : {z} nœuds Z, {r} arêtes R");
}

#[test]
fn merge_on_match_set_sur_un_noeud_x_z_reste_protege() {
    let db = base();
    ecrire(&db, "CREATE (:X:Z {k: 5})");
    ecrire(
        &db,
        "MERGE (z:Z {k: 5}) ON MATCH SET z.k = 7 WITH z MATCH (b:X {k: 7}) CREATE (z)-[:R]->(b)",
    );
    // k = 7 : le X d'origine ET le nœud X:Z qui vient de passer à 7.
    assert_eq!(lire(&db, "MATCH (:Z)-[r:R]->(:X) RETURN count(r)"), 2);
}

#[test]
fn set_par_map_de_la_cle_est_vu() {
    let db = base();
    ecrire(
        &db,
        "MATCH (a:X {k: 5}) SET a += {k: 7} WITH a MATCH (b:X {k: 7}) CREATE (a)-[:R]->(b)",
    );
    assert_eq!(lire(&db, "MATCH (:X)-[r:R]->(:X) RETURN count(r)"), 2);
}

#[test]
fn lecture_correlee_sur_la_cle_ecrite_est_vue() {
    let db = base();
    ecrire(
        &db,
        "MATCH (a:X {k: 5}) SET a.k = 8 WITH a MATCH (b:X) WHERE b.k = a.k CREATE (a)-[:R]->(b)",
    );
    // k = 8 : le X d'origine à 8 et `a` lui-même.
    assert_eq!(lire(&db, "MATCH (:X)-[r:R]->(:X) RETURN count(r)"), 2);
}

#[test]
fn creation_d_un_noeud_x_avec_la_meme_cle_via_merge_est_vue() {
    let db = base();
    ecrire(
        &db,
        "MERGE (a:X {k: 5000}) WITH a MATCH (b:X {k: 5000}) CREATE (a)-[:R]->(b)",
    );
    assert_eq!(
        lire(
            &db,
            "MATCH (:X {k: 5000})-[r:R]->(:X {k: 5000}) RETURN count(r)"
        ),
        1
    );
}
