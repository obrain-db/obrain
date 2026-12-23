//! Dans une transaction explicite, une instruction qui échoue ne laisse rien (obrain#560).
//!
//! Ses premières écritures restaient, et `COMMIT` les gardait : deux nœuds sur trois d'un
//! `UNWIND`, ou un nœud vide refusé par une contrainte.
#![cfg(all(feature = "cypher", feature = "gql"))]

use std::collections::HashMap;

use obrain_common::types::Value;
use obrain_engine::{ObrainDB, Session};

/// Une base avec deux contraintes, un nœud `:T` et la relation `(:N {v: 1})-[:R {k: 7}]->(:N {v: 2})`.
fn peupler(db: &ObrainDB) {
    for ecriture in [
        "CREATE CONSTRAINT code_unique FOR (t:T) REQUIRE t.code IS UNIQUE",
        "CREATE CONSTRAINT nom_present FOR (t:T) REQUIRE t.nom IS NOT NULL",
        "CREATE (:T {nom: 'a', code: 1}), (:N {v: 1})-[:R {k: 7}]->(:N {v: 2})",
    ] {
        db.session().execute_cypher(ecriture).unwrap();
    }
}

/// Le graphe entier : chaque nœud, puis chaque relation avec ses deux bouts.
fn graphe(session: &Session) -> Vec<String> {
    let mut entites = Vec::new();
    for lecture in [
        "MATCH (n) RETURN labels(n), properties(n)",
        "MATCH (a)-[r]->(b) RETURN type(r), properties(r), a.v, b.v",
    ] {
        let lignes = session.execute_cypher(lecture).unwrap().rows;
        entites.extend(lignes.iter().map(|ligne| format!("{ligne:?}")));
    }
    entites.sort();
    entites
}

/// Des instructions qui écrivent, puis échouent.
const ECHECS: &[&str] = &[
    // Une contrainte : à la création, puis après une première création.
    "CREATE (:T {code: 5})",
    "CREATE (:T {nom: 'b', code: 1})",
    "CREATE (:T {nom: 'b', code: 5}), (:T {nom: 'c', code: 1})",
    "MERGE (t:T {nom: 'b'}) ON CREATE SET t.code = 1",
    "UNWIND [5, 6, 1] AS c MERGE (t:T {nom: 'b', code: c})",
    // Une valeur qui ne se calcule pas, à la troisième ligne ou dans la clause suivante.
    "UNWIND [1, 2, 0] AS x CREATE (:N {v: 10 / x})",
    "MATCH (n:N) SET n.v = 10 / (n.v - 2)",
    "MATCH (n:N) SET n:Vu SET n.w = 1 / (2 - n.v)",
    "MATCH (n:N) REMOVE n:N SET n.w = 1 / 0",
    "MATCH (n:N) SET n = {w: 1} SET n.w = 1 / 0",
    "MATCH (a)-[r:R]->(b) SET r.k = 8, r.l = 1 / 0",
    "MATCH (a)-[r:R]->(b) CREATE (b)-[:S]->(a) DELETE r SET a.w = 1 / 0",
    "MATCH (n:N) DETACH DELETE n WITH count(*) AS c CREATE (:N {v: c / 0})",
];

/// Ouvre une transaction, y écrit, y échoue, puis continue : seul l'échec s'efface.
fn verifier(db: &ObrainDB, echec: impl Fn(&Session) -> bool, nom: &str) {
    let mut session = db.session();
    session.begin_transaction().unwrap();
    session.execute_cypher("CREATE (:Avant)").unwrap();
    let avant = graphe(&session);
    for passage in 1..=2 {
        assert!(echec(&session), "{nom} doit échouer, passage {passage}");
        assert_eq!(graphe(&session), avant, "{nom}, passage {passage}");
    }
    // Rien de l'échec ne gêne la suite : ni un identifiant, ni une valeur unique.
    let suite = "MATCH (n:N) SET n.fin = true WITH count(*) AS c CREATE (:T {nom: 'z', code: 5})";
    session.execute_cypher(suite).unwrap();
    let attendu = graphe(&session);
    session.commit().unwrap();
    assert_eq!(graphe(&db.session()), attendu, "{nom}, après COMMIT");
}

#[test]
fn une_instruction_qui_echoue_ne_laisse_rien() {
    for echec in ECHECS {
        let db = ObrainDB::new_in_memory();
        peupler(&db);
        verifier(&db, |session| session.execute_cypher(echec).is_err(), echec);
    }
}

/// Les autres entrées passent par le même point : GQL, une requête à paramètres, `PROFILE`.
#[test]
fn toutes_les_entrees_defont_leur_echec() {
    let db = ObrainDB::new_in_memory();
    peupler(&db);
    let gql = "UNWIND [1, 2, 0] AS x INSERT (:N {v: 10 / x})";
    verifier(&db, |session| session.execute(gql).is_err(), "gql");
    let db = ObrainDB::new_in_memory();
    peupler(&db);
    let profil = format!("PROFILE {}", gql.replace("INSERT", "CREATE"));
    verifier(
        &db,
        |session| session.execute_cypher(&profil).is_err(),
        "profil",
    );
    for langage in ["gql", "cypher"] {
        let db = ObrainDB::new_in_memory();
        peupler(&db);
        let requete = "UNWIND [1, 2, $zero] AS x CREATE (:N {v: 10 / x})";
        let echec = |session: &Session| {
            let parametres = HashMap::from([("zero".to_string(), Value::Int64(0))]);
            (session.execute_language(requete, langage, Some(parametres))).is_err()
        };
        verifier(&db, echec, langage);
    }
}

/// Un point de reprise de l'appelant garde son effet après un échec.
#[test]
fn un_savepoint_survit_a_un_echec() {
    let db = ObrainDB::new_in_memory();
    peupler(&db);
    let mut session = db.session();
    session.begin_transaction().unwrap();
    session.execute_cypher("CREATE (:Avant)").unwrap();
    let au_savepoint = graphe(&session);
    session.savepoint("s").unwrap();
    session.execute_cypher("MATCH (n:N) SET n.v = 0").unwrap();
    let echec = "UNWIND [1, 0] AS x CREATE (:N {v: 1 / x})";
    session.execute_cypher(echec).unwrap_err();
    session.rollback_to_savepoint("s").unwrap();
    assert_eq!(graphe(&session), au_savepoint);
    session.execute_cypher(echec).unwrap_err();
    session.commit().unwrap();
    assert_eq!(graphe(&db.session()), au_savepoint);
}

/// L'échec ne défait que cette transaction : ni ce qu'une autre a validé entre-temps, ni ce
/// qu'elle a écrit avant un conflit.
#[test]
fn un_echec_ne_touche_pas_aux_autres_transactions() {
    let db = ObrainDB::new_in_memory();
    peupler(&db);
    let mut session = db.session();
    session.begin_transaction().unwrap();
    session.execute_cypher("CREATE (:Mien {v: 1})").unwrap();

    let mut voisine = db.session();
    voisine.execute_cypher("CREATE (:Voisin {v: 1})").unwrap();
    voisine.begin_transaction().unwrap();
    voisine
        .execute_cypher("MATCH (n:N {v: 2}) SET n.pris = true")
        .unwrap();

    let echec = "CREATE (:Mien {v: 2}) WITH 1 AS un MATCH (n:N) SET n.pris = 'moi'";
    let erreur = session.execute_cypher(echec).unwrap_err().to_string();
    assert!(
        erreur.contains("OBRAIN-T001"),
        "un conflit d'écriture : {erreur}"
    );
    voisine.commit().unwrap();
    session.commit().unwrap();

    let lecture = "MATCH (n) WHERE NOT n:T RETURN labels(n)[0], n.v, n.pris";
    let mut lignes: Vec<String> = (db.session().execute_cypher(lecture).unwrap().rows.iter())
        .map(|ligne| {
            ligne
                .iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect();
    lignes.sort();
    assert_eq!(
        lignes,
        ["Mien 1 NULL", "N 1 NULL", "N 2 true", "Voisin 1 NULL"]
    );
}

/// Après une réouverture, la base dit la même chose.
#[test]
fn rien_ne_revient_a_la_reouverture() {
    let dossier = tempfile::tempdir().unwrap();
    let chemin = dossier.path().join("base");
    let db = ObrainDB::open(&chemin).unwrap();
    peupler(&db);
    let mut session = db.session();
    session.begin_transaction().unwrap();
    session.execute_cypher("CREATE (:Avant)").unwrap();
    for echec in ECHECS {
        session.execute_cypher(echec).expect_err(echec);
    }
    let attendu = graphe(&session);
    session.commit().unwrap();
    drop(session);
    db.close().unwrap();
    drop(db);
    let db = ObrainDB::open(&chemin).unwrap();
    assert_eq!(graphe(&db.session()), attendu);
}
