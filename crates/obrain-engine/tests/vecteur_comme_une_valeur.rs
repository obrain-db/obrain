//! Un vecteur se remplace, se retire et s'annule comme une autre propriété
//! (obrain-db/obrain#696).
#![cfg(feature = "cypher")]

use std::collections::HashMap;

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

fn vecteur(valeurs: &[f32]) -> Value {
    Value::Vector(valeurs.to_vec().into())
}

/// Un nœud et une relation, porteurs du même vecteur `v` ; le voisin n'en a pas.
const DEPART: &str = "CREATE (a:A {n: 1}), (b:B {n: 2}), (a)-[r:R]->(b) SET a.v = $v, r.v = $v";

fn jouer(session: &obrain_engine::Session, requete: &str, v: &Value) {
    let params = HashMap::from([("v".to_string(), v.clone())]);
    session
        .execute_language(requete, "cypher", Some(params))
        .unwrap();
}

/// `a.v`, `b.v` et `r.v`.
fn lire(db: &ObrainDB) -> Vec<Value> {
    let resultat = db
        .session()
        .execute_cypher("MATCH (a:A)-[r:R]->(b:B) RETURN a.v, b.v, r.v")
        .unwrap();
    resultat.rows[0].clone()
}

/// Joue `requetes` puis vérifie `attendu`, dans la session et après réouverture.
fn verifier(requetes: &[(&str, Value)], attendu: [Value; 3]) {
    let dossier = tempfile::tempdir().unwrap();
    let chemin = dossier.path().join("base");
    let db = ObrainDB::open(&chemin).unwrap();
    let session = db.session();
    jouer(&session, DEPART, &vecteur(&[1.0, 2.0, 3.0]));
    for (requete, v) in requetes {
        jouer(&session, requete, v);
    }
    drop(session);
    assert_eq!(lire(&db), attendu, "dans la session, {requetes:?}");
    db.close().unwrap();
    drop(db);
    let db = ObrainDB::open(&chemin).unwrap();
    assert_eq!(lire(&db), attendu, "après réouverture, {requetes:?}");
}

const TOUT: &str = "MATCH (a:A)-[r:R]->(b:B) SET a.v = $v, r.v = $v, b.v = $v";

#[test]
fn un_vecteur_retire_ne_se_lit_plus() {
    let sans = [Value::Null, Value::Null, Value::Null];
    let retrait = "MATCH (a:A)-[r:R]->(b:B) REMOVE a.v, r.v";
    verifier(&[(retrait, Value::Null)], sans.clone());
    verifier(&[(TOUT, Value::Null)], sans);
}

#[test]
fn un_vecteur_se_remplace_par_une_autre_valeur() {
    let longue = Value::from("x".repeat(2_000));
    for valeur in [Value::Int64(7), Value::from("texte"), longue] {
        let attendu = [valeur.clone(), valeur.clone(), valeur.clone()];
        verifier(&[(TOUT, valeur)], attendu);
    }
}

#[test]
fn un_vecteur_remplace_une_autre_valeur_puis_se_retire() {
    let retrait = "MATCH (a:A)-[r:R]->(b:B) REMOVE a.v, r.v, b.v";
    let suite = [
        (TOUT, Value::from("texte")),
        (TOUT, vecteur(&[4.0, 5.0, 6.0])),
    ];
    let v = vecteur(&[4.0, 5.0, 6.0]);
    verifier(&suite, [v.clone(), v.clone(), v]);
    let mut suite = suite.to_vec();
    suite.push((retrait, Value::Null));
    verifier(&suite, [Value::Null, Value::Null, Value::Null]);
}

#[test]
fn un_vecteur_d_une_autre_dimension_n_est_pas_perdu() {
    let v = vecteur(&[4.0, 5.0]);
    verifier(&[(TOUT, v.clone())], [v.clone(), v.clone(), v.clone()]);
    let court = vecteur(&[7.0, 8.0, 9.0]);
    verifier(
        &[(TOUT, v), (TOUT, court.clone())],
        [court.clone(), court.clone(), court],
    );
}

#[test]
fn un_vecteur_nul_est_une_valeur() {
    let v = vecteur(&[0.0, 0.0, 0.0]);
    verifier(&[(TOUT, v.clone())], [v.clone(), v.clone(), v]);
}

#[test]
fn une_transaction_annulee_rend_les_vecteurs_d_avant() {
    let avant = vecteur(&[1.0, 2.0, 3.0]);
    let attendu = [avant.clone(), Value::Null, avant];
    for (requete, v) in [
        (TOUT, vecteur(&[4.0, 5.0, 6.0])),
        (TOUT, vecteur(&[4.0, 5.0])),
        (TOUT, Value::from("texte")),
        (TOUT, Value::Null),
        ("MATCH (a:A)-[r:R]->(b:B) DETACH DELETE a, b", Value::Null),
    ] {
        let dossier = tempfile::tempdir().unwrap();
        let chemin = dossier.path().join("base");
        let db = ObrainDB::open(&chemin).unwrap();
        let mut session = db.session();
        jouer(&session, DEPART, &vecteur(&[1.0, 2.0, 3.0]));
        session.begin_transaction().unwrap();
        jouer(&session, requete, &v);
        session.rollback().unwrap();
        drop(session);
        assert_eq!(lire(&db), attendu, "annulation de {requete} avec {v:?}");
        db.close().unwrap();
        drop(db);
        let db = ObrainDB::open(&chemin).unwrap();
        assert_eq!(lire(&db), attendu, "rouverte : {requete} avec {v:?}");
    }
}

/// Une valeur recouverte par un vecteur ne se trouve plus, un vecteur se trouve par égalité,
/// avec et sans index.
#[test]
fn une_recherche_par_valeur_suit_les_remplacements() {
    for index in [false, true] {
        let db = ObrainDB::new_in_memory();
        let session = db.session();
        if index {
            db.create_property_index("v");
        }
        let v = vecteur(&[1.0, 2.0, 3.0]);
        let combien = |predicat: &str, valeur: &Value| {
            let params = HashMap::from([("v".to_string(), valeur.clone())]);
            let requete = format!("MATCH (x) WHERE {predicat} RETURN count(*)");
            let resultat = session.execute_language(&requete, "cypher", Some(params));
            resultat.unwrap().rows[0][0].clone()
        };
        jouer(&session, DEPART, &v);
        assert_eq!(combien("x.v = $v", &v), Value::Int64(1), "index : {index}");
        let texte = Value::from("texte");
        jouer(&session, TOUT, &texte);
        assert_eq!(combien("x.v = $v", &v), Value::Int64(0), "index : {index}");
        assert_eq!(combien("x.v = $v", &texte), Value::Int64(2));
        jouer(&session, TOUT, &v);
        assert_eq!(combien("x.v = $v", &v), Value::Int64(2), "index : {index}");
        for predicat in ["x.v = $v", "x.v STARTS WITH $v", "x.v >= $v"] {
            let zero = Value::Int64(0);
            assert_eq!(
                combien(predicat, &texte),
                zero,
                "{predicat}, index : {index}"
            );
        }
    }
}
