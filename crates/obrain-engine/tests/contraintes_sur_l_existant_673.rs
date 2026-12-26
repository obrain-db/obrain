//! `NOT NULL`, l'existence des propriétés d'un `NODE KEY` et le type déclaré tiennent aussi
//! quand on modifie une entité qui existe déjà (obrain#673).
//!
//! Le verdict porte sur l'état à la fin de l'instruction, et sur ce qu'elle a touché.

#![cfg(feature = "cypher")]

use std::collections::HashMap;

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

fn base() -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    let s = db.session();
    for ddl in [
        "CREATE NODE TYPE P (nom STRING NOT NULL, age INT64, infos MAP)",
        "CREATE EDGE TYPE R (w INT64 NOT NULL)",
    ] {
        s.execute(ddl).expect("type");
    }
    for contrainte in [
        "CREATE CONSTRAINT q_nn FOR (n:Q) REQUIRE n.nom IS NOT NULL",
        "CREATE CONSTRAINT k_nk FOR (n:K) REQUIRE n.k IS NODE KEY",
    ] {
        s.execute_cypher(contrainte).expect("contrainte");
    }
    s.execute_cypher(
        "CREATE (:P {nom: 'a', age: 1})-[:R {w: 1}]->(:Q {nom: 'a'}), (:K {k: 1}), (:X {x: 1})",
    )
    .expect("données");
    db
}

/// Tout ce que la base contient, pour constater qu'un refus n'a rien laissé.
fn photo(db: &ObrainDB) -> Vec<String> {
    let s = db.session();
    let mut lignes = Vec::new();
    for requete in [
        "MATCH (n) RETURN labels(n), properties(n)",
        "MATCH ()-[r]->() RETURN type(r), properties(r)",
    ] {
        let rendu = s.execute_cypher(requete).expect("photo");
        lignes.extend(rendu.rows.iter().map(|l| format!("{l:?}")));
    }
    lignes.sort();
    lignes
}

fn refuse(requete: &str, attendu: &str) {
    let db = base();
    let avant = photo(&db);
    let texte = match db.session().execute_cypher(requete) {
        Ok(r) => panic!("`{requete}` accepté : {:?}", r.rows),
        Err(e) => e.to_string(),
    };
    assert!(
        texte.contains("Constraint violation") && texte.contains(attendu),
        "`{requete}` : {texte}"
    );
    assert_eq!(photo(&db), avant, "`{requete}` a laissé quelque chose");
}

fn accepte(requete: &str) {
    let db = base();
    if let Err(e) = db.session().execute_cypher(requete) {
        panic!("`{requete}` refusé : {e}");
    }
    let mauvaises = db.verifier_contraintes();
    assert!(
        format!("{mauvaises:?}") == format!("{:?}", base().verifier_contraintes()),
        "`{requete}` laisse une violation : {mauvaises:?}"
    );
}

#[test]
fn une_propriete_obligatoire_ne_se_retire_pas() {
    for requete in [
        "MATCH (n:P) SET n.nom = null",
        "MATCH (n:P) REMOVE n.nom",
        "MATCH (n:P) SET n = {age: 2}",
        "MATCH (n:P) SET n += {nom: null}",
        "MATCH (n:P) FOREACH (x IN [1] | SET n.nom = null)",
        "MERGE (n:P {nom: 'a'}) ON MATCH SET n.nom = null",
        "MATCH (n:Q) SET n.nom = null",
        "MATCH (n:Q) REMOVE n.nom",
    ] {
        refuse(requete, "'nom'");
    }
    refuse("MATCH (n:K) SET n.k = null", "'k'");
    refuse("MATCH (n:K) REMOVE n.k", "'k'");
}

#[test]
fn le_type_declare_tient_a_la_mise_a_jour() {
    for requete in [
        "MATCH (n:P) SET n.age = 'texte'",
        "MATCH (n:P) SET n += {age: 'texte'}",
        "MATCH (n:P) SET n = {nom: 'a', age: 'texte'}",
        "MERGE (n:P {nom: 'a'}) ON MATCH SET n.age = 'texte'",
        "MATCH (n:P) SET n.nom = 3",
        "MATCH (n:P) SET n.infos = 3",
    ] {
        refuse(requete, "expects");
    }
}

#[test]
fn recevoir_une_etiquette_engage_ses_contraintes() {
    refuse("MATCH (n:X) SET n:P", "'nom'");
    refuse("MATCH (n:X) SET n:Q", "'nom'");
    refuse("MATCH (n:X) SET n:K", "'k'");
    refuse("MATCH (n:X) SET n:P, n.nom = 3", "expects");
}

#[test]
fn les_relations_aussi() {
    refuse("MATCH ()-[r:R]->() SET r.w = null", "'w'");
    refuse("MATCH ()-[r:R]->() REMOVE r.w", "'w'");
    refuse("MATCH ()-[r:R]->() SET r = {}", "'w'");
    refuse("MATCH ()-[r:R]->() SET r.w = 'texte'", "expects");
    refuse(
        "MATCH (a:P), (b:Q) MERGE (a)-[r:R {w: 1}]->(b) ON MATCH SET r.w = 'texte'",
        "expects",
    );
}

/// C'est l'état final qui compte, dans tous les ordres.
#[test]
fn un_etat_intermediaire_en_defaut_ne_refuse_rien() {
    for requete in [
        "MATCH (n:X) SET n:P, n.nom = 'b'",
        "MATCH (n:X) SET n.nom = 'b', n:P",
        "MATCH (n:X) SET n:P SET n.nom = 'b'",
        "MATCH (n:P) REMOVE n.nom SET n.nom = 'b'",
        "MATCH (n:P) REMOVE n.nom, n:P",
        "MATCH (n:P) REMOVE n:P, n.nom",
        "MATCH (n:P) SET n.nom = null DETACH DELETE n",
        "MATCH (n:P) SET n = {nom: 'b'}",
        "MATCH (n:P) SET n.age = null",
        "MATCH (n:P) SET n.infos = {a: 1}",
        "CREATE (:P {nom: 'b', infos: {a: 1}})",
        "MATCH ()-[r:R]->() SET r = {w: 4}",
    ] {
        accepte(requete);
    }
}

/// L'import et l'API directe n'appliquent aucune contrainte : une entité déjà en défaut se
/// modifie encore, tant qu'on ne touche pas ce qui est en défaut.
#[test]
fn une_entite_deja_en_defaut_se_modifie_ailleurs() {
    let db = base();
    db.create_node_with_props(&["P"], [("age", Value::Int64(7))]);
    let s = db.session();
    s.execute_cypher("MATCH (n:P) WHERE n.age = 7 SET n.age = 8")
        .expect("une autre propriété");
    s.execute_cypher("MATCH (n:P) WHERE n.age = 8 SET n:P, n:X")
        .expect("l'étiquette était déjà là");
    s.execute_cypher("MATCH (n:P) WHERE n.age = 8 REMOVE n.nom")
        .expect_err("celle qui manque");
    s.execute_cypher("MATCH (n:P) WHERE n.age = 8 SET n.nom = 'c'")
        .expect("la réparer");
}

/// Un refus défait toute l'instruction, pas la transaction qui la porte.
#[test]
fn dans_une_transaction_seule_l_instruction_refusee_est_defaite() {
    let db = base();
    let mut s = db.session();
    s.begin_transaction().expect("BEGIN");
    s.execute_cypher("MATCH (n:P) SET n.age = 10").expect("SET");
    s.execute_cypher("MATCH (n:P) SET n.age = 11, n.nom = null")
        .expect_err("refus");
    s.execute_cypher("MATCH (n:X) SET n.x = 2").expect("SET");
    s.commit().expect("COMMIT");
    let rendu = s
        .execute_cypher("MATCH (n:P), (x:X) RETURN n.nom, n.age, x.x")
        .expect("lecture");
    assert_eq!(
        rendu.rows,
        [vec![
            Value::String("a".into()),
            Value::Int64(10),
            Value::Int64(2)
        ]]
    );
}

/// Les requêtes à paramètres passent par un autre chemin.
#[test]
fn avec_des_parametres() {
    let db = base();
    let avant = photo(&db);
    let s = db.session();
    let valeur = |v: Value| HashMap::from([("v".to_string(), v)]);
    for v in [Value::Null, Value::Int64(3)] {
        s.execute_with_params("MATCH (n:P) SET n.nom = $v", valeur(v))
            .expect_err("valeur refusée");
    }
    assert_eq!(photo(&db), avant);
    s.execute_with_params(
        "MATCH (n:P) SET n.nom = $v",
        valeur(Value::String("b".into())),
    )
    .expect("une valeur juste");
}

/// Le corps d'une procédure est jugé comme une instruction.
#[test]
fn dans_une_procedure() {
    let db = base();
    let avant = photo(&db);
    let s = db.session();
    s.execute(
        "CREATE PROCEDURE vider(x INT64) RETURNS (n INT64) AS { \
         MATCH (n:P) SET n.nom = null RETURN n.age AS n }",
    )
    .expect("procédure");
    s.execute("CALL vider(1) YIELD n RETURN n")
        .expect_err("le corps enfreint NOT NULL");
    assert_eq!(photo(&db), avant);
}

/// Une instruction plus longue que la liste retenue : tout y est jugé.
#[test]
fn une_longue_instruction() {
    let db = base();
    let s = db.session();
    s.execute_cypher("UNWIND range(1, 60000) AS i CREATE (:Y {i: i})")
        .expect("données");
    s.execute_cypher("MATCH (n:Y) SET n:P, n.nom = 'y'")
        .expect("chacun finit en règle");
    s.execute_cypher("MATCH (n:Y) REMOVE n:P, n.nom")
        .expect("retour");
    s.execute_cypher("MATCH (n:Y) SET n:P, n.nom = CASE WHEN n.i = 40000 THEN null ELSE 'y' END")
        .expect_err("un seul en défaut");
    let restants = s
        .execute_cypher("MATCH (n:Y) WHERE n:P RETURN count(n)")
        .expect("lecture");
    assert_eq!(restants.rows, [vec![Value::Int64(0)]]);
}
