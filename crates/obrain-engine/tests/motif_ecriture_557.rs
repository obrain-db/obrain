//! Un motif d'écriture n'ignore plus rien en silence (obrain#557).
//!
//! `MATCH (a) CREATE (a:B)-[:R]->(c:C)` créait un nœud `:B` relié à rien, `-[:R|S]->` n'écrivait
//! que `R`, et `INSERT (n IS Person)` perdait l'étiquette. Le motif s'écrit, ou il est refusé.
#![cfg(all(feature = "cypher", feature = "gql"))]

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

const DEUX: &[&str] = &["cypher", "gql"];
const GQL: &[&str] = &["gql"];

/// Les lignes d'une requête, triées, les valeurs séparées d'une virgule.
fn jouer(db: &ObrainDB, langage: &str, requete: &str) -> Result<Vec<String>, String> {
    let rendu = db.session().execute_language(requete, langage, None);
    let mut lignes: Vec<String> = (rendu.map_err(|e| e.to_string())?.rows.iter())
        .map(|ligne| {
            let valeurs = ligne.iter().map(|valeur| match valeur {
                Value::String(texte) => texte.to_string(),
                autre => autre.to_string(),
            });
            valeurs.collect::<Vec<_>>().join(",")
        })
        .collect();
    lignes.sort();
    Ok(lignes)
}

/// `(:A {id: 1})-[:LIEN]->(:A {id: 2})`.
fn depart() -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    jouer(&db, "gql", "INSERT (:A {id: 1})-[:LIEN]->(:A {id: 2})").unwrap();
    db
}

/// Le graphe entier : les relations, puis les nœuds.
fn graphe(db: &ObrainDB) -> Vec<String> {
    let mut lignes = Vec::new();
    for lecture in [
        "MATCH (x)-[r]->(y) RETURN x.id, type(r), y.id",
        "MATCH (n) RETURN labels(n), n.id, n.z",
    ] {
        lignes.extend(jouer(db, "gql", lecture).unwrap());
    }
    lignes
}

#[test]
fn un_motif_qui_ne_s_ecrit_pas_est_refuse() {
    let deja_lie = "which is already bound";
    for (ecriture, message, langages) in [
        // Une variable déjà liée, décrite à nouveau.
        ("MATCH (a {id: 1}) CREATE (a:B)-[:R]->(:C)", deja_lie, DEUX),
        (
            "MATCH (a {id: 1}) CREATE (a {z: 9})-[:R]->(:C)",
            deja_lie,
            DEUX,
        ),
        ("MATCH (a {id: 1}) CREATE (:C)-[:R]->(a:A)", deja_lie, DEUX),
        ("MATCH (a {id: 1}) CREATE (a:B)", deja_lie, DEUX),
        ("MATCH (a {id: 1}) CREATE (a)", deja_lie, DEUX),
        ("MATCH (a {id: 1}) CREATE (:C), (a:B)", deja_lie, DEUX),
        ("CREATE (a:A {id: 7})-[:R]->(a:A {id: 8})", deja_lie, DEUX),
        ("CREATE (a:A {id: 7}), (a:A {id: 8})", deja_lie, DEUX),
        ("CREATE (a:A {id: 7}) CREATE (a:A {id: 8})", deja_lie, DEUX),
        ("MATCH (a {id: 1}) MERGE (a:B)", deja_lie, DEUX),
        ("MATCH (a {id: 1}) MERGE (a:B)-[:R]->(:C)", deja_lie, DEUX),
        (
            "MATCH (a {id: 1}) MERGE (:C)-[:R]->(a {z: 9})",
            deja_lie,
            DEUX,
        ),
        ("MERGE (a:A {id: 1}) MERGE (a:A {id: 1})", deja_lie, DEUX),
        ("UNWIND [1] AS a CREATE (a:B)", deja_lie, DEUX),
        // Une relation déjà liée, ou qui en dit trop.
        (
            "MATCH (a)-[r]->(b) CREATE (a)-[r:R]->(b)",
            "'r' is already bound",
            DEUX,
        ),
        (
            "MATCH (a)-[r]->(b) MERGE (a)-[r:R]->(b)",
            "'r' is already bound",
            DEUX,
        ),
        (
            "MATCH (a {id: 1}) CREATE (a)-[r:R]->(b:B)-[r:S]->(:C)",
            "'r' is already bound",
            DEUX,
        ),
        (
            "MATCH (a {id: 1}) CREATE (a)-[:R|S]->(:C)",
            "one relationship type, not 2",
            DEUX,
        ),
        (
            "MATCH (a {id: 1}) MERGE (a)-[:R|S]->(:C)",
            "one relationship type, not 2",
            DEUX,
        ),
        (
            "MATCH (a {id: 1}) CREATE (a)-[:R*2]->(:C)",
            "cannot repeat",
            DEUX,
        ),
        (
            "MATCH (a {id: 1}) MERGE (a)-[:R*2]->(:C)",
            "cannot repeat",
            DEUX,
        ),
        (
            "MATCH (a {id: 1}) CREATE (a)-[r:R WHERE r.k > 5]->(:C)",
            "does not filter",
            DEUX,
        ),
        (
            "MATCH (a {id: 1}) MERGE (a)-[r:R WHERE r.k > 5]->(:C)",
            "does not filter",
            DEUX,
        ),
        (
            "MATCH (a {id: 1}) INSERT (a)-[:R]->?(:C)",
            "cannot repeat",
            GQL,
        ),
        (
            "INSERT (a:A {id: 7} WHERE a.id > 9)",
            "does not filter",
            GQL,
        ),
        ("MERGE (a:A {id: 7} WHERE a.id > 9)", "does not filter", GQL),
        // Une étiquette qu'on ne sait pas choisir.
        ("INSERT (n IS A | B {id: 7})", "needs plain labels", GQL),
        ("INSERT (n IS !A {id: 7})", "needs plain labels", GQL),
        ("INSERT (n IS % {id: 7})", "needs plain labels", GQL),
        ("MERGE (n IS A | B {id: 7})", "needs plain labels", GQL),
        (
            "INSERT (:A)-[:R]->(n IS A & !B {id: 7})",
            "needs plain labels",
            GQL,
        ),
        // Une forme de lecture.
        ("INSERT ((:A)-[:R]->(:B)){2}", "quantified or union", GQL),
        // Une arête vers une autre base part d'ici, porte un type, et finit son motif.
        (
            "MATCH (a {id: 1}) CREATE (a)-[:R]-(ref(\"autre\", \"k\"))",
            "est ORIENTEE",
            GQL,
        ),
        (
            "MATCH (a {id: 1}) CREATE (a)-->(ref(\"autre\", \"k\"))",
            "exige un type",
            GQL,
        ),
        (
            "MATCH (a {id: 1}) CREATE (a)-[:R]->(ref(\"autre\", \"k\"))-[:S]->(:C)",
            "termine un motif",
            GQL,
        ),
        // Nommé, ni lié ni décrit : une faute de frappe, plus qu'un nœud vide à créer.
        (
            "MATCH (a {id: 1}) CREATE (a)-[:R]->(faute)",
            "Undefined variable 'faute'",
            DEUX,
        ),
        (
            "CREATE (faute)-[:R]->(:C)",
            "Undefined variable 'faute'",
            DEUX,
        ),
    ] {
        for langage in langages {
            let db = depart();
            let avant = graphe(&db);
            let erreur = jouer(&db, langage, ecriture).expect_err(ecriture);
            assert!(
                erreur.contains(message),
                "{langage} : {ecriture} : {erreur}"
            );
            assert_eq!(graphe(&db), avant, "{langage} : {ecriture}");
        }
    }
}

#[test]
fn un_noeud_sans_etiquette_s_ecrit_dans_un_chemin() {
    let lien = "1,LIEN,2";
    let (un, deux) = ("[A],1,NULL", "[A],2,NULL");
    let cas: &[(&str, &[&str], &[&str])] = &[
        // Déjà liés : aucun nœud de plus.
        (
            "MATCH (a {id: 1}), (b {id: 2}) CREATE (b)-[:R]->(a)",
            &[lien, "2,R,1", un, deux],
            DEUX,
        ),
        (
            "CREATE (a:A {id: 7}), (b:B {id: 8}), (a)-[:R]->(b)-[:S]->(a)",
            &[lien, "7,R,8", "8,S,7", un, deux, "[A],7,NULL", "[B],8,NULL"],
            DEUX,
        ),
        // Décrits par une propriété, ou anonymes.
        (
            "CREATE (a {id: 7})-[:R]->({id: 8})",
            &[lien, "7,R,8", un, deux, "[],7,NULL", "[],8,NULL"],
            DEUX,
        ),
        (
            "MATCH (a {id: 1}) CREATE (a)-[:R]->()",
            &[lien, "1,R,NULL", un, deux, "[],NULL,NULL"],
            DEUX,
        ),
        // `IS` dit la même chose que `:`.
        (
            "INSERT (n IS B {id: 7})-[:R]->(m IS B & C {id: 8})",
            &[lien, "7,R,8", un, deux, "[B, C],8,NULL", "[B],7,NULL"],
            GQL,
        ),
        (
            "MATCH (a {id: 1}) MERGE (n IS B {id: 7}) MERGE (a)-[:R]->(m IS C {id: 8})",
            &[lien, "1,R,8", un, deux, "[B],7,NULL", "[C],8,NULL"],
            GQL,
        ),
    ];
    for (ecriture, attendu, langages) in cas {
        for langage in *langages {
            let db = depart();
            jouer(&db, langage, ecriture)
                .unwrap_or_else(|e| panic!("{langage} : {ecriture} : {e}"));
            let mut attendu: Vec<&str> = attendu.to_vec();
            let mut lu = graphe(&db);
            attendu.sort_unstable();
            lu.sort();
            assert_eq!(lu, attendu, "{langage} : {ecriture}");
        }
    }
}

/// Un nom d'une portée fermée redevient libre.
#[test]
fn une_variable_que_la_requete_a_quittee_se_reemploie() {
    for langage in DEUX {
        for ecriture in [
            "MATCH (a:A) WITH count(a) AS n CREATE (a:B {id: n})",
            "UNWIND [2] AS n MATCH (x:A) WITH n, collect(x) AS xs CREATE (x:B {id: n})",
        ] {
            let db = depart();
            jouer(&db, langage, ecriture)
                .unwrap_or_else(|e| panic!("{langage} : {ecriture} : {e}"));
            let lus = jouer(&db, langage, "MATCH (b:B) RETURN b.id").unwrap();
            assert_eq!(lus, ["2"], "{langage} : {ecriture}");
        }
    }
}
