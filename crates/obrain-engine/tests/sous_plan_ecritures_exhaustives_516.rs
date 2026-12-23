//! Une écriture à l'intérieur d'un sous-plan corrélé (`CALL { … }`) va au bout,
//! ligne externe par ligne externe, même si un `LIMIT` INTERNE s'arrête tôt
//! (obrain-db/obrain#516, limite signalée sous #516 et reprise ici).
//!
//! Le sous-plan est rejoué pour chaque ligne externe (paramètres posés, reset,
//! tirage jusqu'au bout). Un `LIMIT 0` interne ne tire pas son enfant ; un
//! `LIMIT 1` ne tire que le premier lot : les écritures du sous-plan étaient
//! sautées ou tronquées, sans erreur.
//!
//! Cypher seul : la traduction GQL des sous-requêtes relève de #518.
//!
//! ```bash
//! cargo test -p obrain-engine --features cypher,algos --test sous_plan_ecritures_exhaustives_516
//! ```
#![cfg(feature = "cypher")]

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

/// Deux lignes externes : `(:A {k: 1})` et `(:A {k: 2})`, et une relation sur la
/// seconde, pour provoquer une erreur de suppression.
fn base() -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    db.session()
        .execute_cypher("CREATE (:A {k: 1}), (a2:A {k: 2})-[:R]->(:B {k: 9})")
        .unwrap();
    db
}

fn compter(db: &ObrainDB, q: &str) -> i64 {
    match db.session().execute_cypher(q).unwrap().rows[0][0].clone() {
        Value::Int64(i) => i,
        autre => panic!("{q} : {autre:?}"),
    }
}

fn jouer(db: &ObrainDB, requete: &str) -> Vec<Vec<Value>> {
    db.session()
        .execute_cypher(requete)
        .unwrap_or_else(|e| panic!("{requete}\n{e}"))
        .rows
}

/// Combien de nœuds `:A` portent `t = valeur`.
fn marques(db: &ObrainDB, valeur: i64) -> i64 {
    compter(
        db,
        &format!("MATCH (a:A) WHERE a.t = {valeur} RETURN count(*)"),
    )
}

#[test]
fn set_interne_sous_limit_0_s_applique_a_chaque_ligne_externe() {
    let db = base();
    let lignes = jouer(
        &db,
        "MATCH (a:A) CALL { WITH a SET a.t = 1 RETURN a.k AS k LIMIT 0 } RETURN count(k)",
    );
    assert_eq!(
        lignes,
        vec![vec![Value::Int64(0)]],
        "le LIMIT 0 interne ne rend aucune ligne"
    );
    assert_eq!(marques(&db, 1), 2, "les DEUX lignes externes sont écrites");
}

#[test]
fn set_interne_sous_limit_1_s_applique_a_chaque_ligne_externe() {
    let db = base();
    jouer(
        &db,
        "MATCH (a:A) CALL { WITH a SET a.t = 1 RETURN a.k AS k LIMIT 1 } RETURN count(k)",
    );
    assert_eq!(marques(&db, 1), 2);
}

#[test]
fn set_interne_n_est_pas_execute_deux_fois() {
    // Non idempotent : un doublon d'exécution (ou un oubli) se voit.
    let db = base();
    jouer(
        &db,
        "MATCH (a:A) CALL { WITH a SET a.t = coalesce(a.t, 0) + 1 RETURN a.k AS k LIMIT 0 } \
         RETURN count(k)",
    );
    assert_eq!(marques(&db, 1), 2, "t = 1 exactement, sur les deux lignes");
}

#[test]
fn creation_interne_sous_limit_1_cree_tout_a_chaque_ligne_externe() {
    for n in [2500_i64, 5000] {
        let db = base();
        let lignes = jouer(
            &db,
            &format!(
                "MATCH (a:A) CALL {{ UNWIND range(1, {n}) AS i CREATE (:Y {{i: i}}) \
                 RETURN i AS j LIMIT 1 }} RETURN count(j)"
            ),
        );
        assert_eq!(
            lignes,
            vec![vec![Value::Int64(2)]],
            "une ligne par ligne externe"
        );
        // Deux lignes externes : le sous-plan est rejoué, remis à zéro, deux fois.
        assert_eq!(
            compter(&db, "MATCH (y:Y) RETURN count(*)"),
            2 * n,
            "n = {n}"
        );
        assert_eq!(
            compter(&db, "MATCH (y:Y) RETURN sum(y.i)"),
            2 * n * (n + 1) / 2,
            "n = {n} : chaque Y porte sa valeur"
        );
    }
}

#[test]
fn creation_interne_sous_limit_0_cree_tout_a_chaque_ligne_externe() {
    let db = base();
    jouer(
        &db,
        "MATCH (a:A) CALL { UNWIND range(1, 5000) AS i CREATE (:Y {i: i}) RETURN i AS j LIMIT 0 } \
         RETURN count(j)",
    );
    assert_eq!(compter(&db, "MATCH (y:Y) RETURN count(*)"), 10_000);
}

#[test]
fn le_corps_voit_la_ligne_externe_qui_le_declenche() {
    // Chaque ligne externe écrit ses trois nœuds, avec SA valeur : aucun
    // mélange de paramètres d'une ligne à l'autre.
    let db = base();
    jouer(
        &db,
        "MATCH (a:A) CALL { WITH a UNWIND range(1, 3) AS i CREATE (:Y {o: a.k, i: i}) \
         RETURN i AS j LIMIT 1 } RETURN count(j)",
    );
    for k in [1, 2] {
        assert_eq!(
            compter(&db, &format!("MATCH (y:Y {{o: {k}}}) RETURN count(*)")),
            3,
            "k = {k}"
        );
        assert_eq!(
            compter(&db, &format!("MATCH (y:Y {{o: {k}}}) RETURN sum(y.i)")),
            6,
            "k = {k}"
        );
    }
}

#[test]
fn un_appel_non_declenche_n_ecrit_rien() {
    let db = base();
    jouer(
        &db,
        "MATCH (a:Inexistant) CALL { WITH a SET a.t = 1 RETURN a.k AS k LIMIT 0 } RETURN count(k)",
    );
    assert_eq!(marques(&db, 1), 0);
    jouer(
        &db,
        "MATCH (a:A) WHERE a.k = 99 CALL { WITH a CREATE (:Y) RETURN 1 AS j LIMIT 0 } \
         RETURN count(j)",
    );
    assert_eq!(compter(&db, "MATCH (y:Y) RETURN count(*)"), 0);
}

#[test]
fn une_erreur_d_ecriture_interne_remonte() {
    // `DELETE` sans `DETACH` d'un nœud qui porte une relation : erreur, que
    // le `LIMIT` interne tire ou non. Elle ne doit pas être avalée.
    for limite in ["LIMIT 0", "LIMIT 1"] {
        let db = base();
        let r = db.session().execute_cypher(&format!(
            "MATCH (a:A) CALL {{ WITH a DELETE a RETURN 1 AS j {limite} }} RETURN count(j)"
        ));
        assert!(r.is_err(), "{limite} : l'erreur doit remonter");
    }
}

#[test]
fn sous_plan_puis_jointure_a_droite_vide_ecrit_quand_meme() {
    let db = base();
    jouer(
        &db,
        "MATCH (a:A) CALL { WITH a SET a.t = 1 RETURN a.k AS k LIMIT 0 } \
         WITH a MATCH (m:Inexistant) RETURN count(*)",
    );
    assert_eq!(marques(&db, 1), 2);
}

#[test]
fn limit_externe_apres_le_sous_plan_ne_coupe_pas_ses_ecritures() {
    let db = base();
    jouer(
        &db,
        "MATCH (a:A) CALL { WITH a SET a.t = 1 RETURN a.k AS k } RETURN k LIMIT 0",
    );
    assert_eq!(marques(&db, 1), 2);
}

#[test]
fn un_sous_plan_en_lecture_seule_n_ecrit_rien_et_rend_ses_lignes() {
    let db = base();
    let lignes = jouer(
        &db,
        "MATCH (a:A) CALL { WITH a MATCH (b:B) RETURN b.k AS k LIMIT 1 } RETURN a.k, k ORDER BY a.k",
    );
    assert_eq!(lignes.len(), 2);
    assert_eq!(marques(&db, 1), 0);
}
