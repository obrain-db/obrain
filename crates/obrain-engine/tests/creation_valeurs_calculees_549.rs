//! Une propriété calculée s'écrit aussi quand rien ne précède la création (obrain#549).
//!
//! Sans clause avant lui, un `CREATE`, un `INSERT` ou un `MERGE` n'a pas de ligne d'entrée. Son
//! premier nœud ne gardait alors que ses constantes : `CREATE (:T {v: 1 + 1})` perdait `v`.
#![cfg(all(feature = "cypher", feature = "gql"))]

use std::collections::HashMap;

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

/// Les lignes d'une requête, triées, les valeurs séparées d'une virgule.
fn jouer(db: &ObrainDB, langage: &str, requete: &str) -> Result<Vec<String>, String> {
    let parametres = HashMap::from([("p".to_string(), Value::Int64(20))]);
    let rendu = (db.session()).execute_language(requete, langage, Some(parametres));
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

/// Joue `ecritures` sur une base neuve, puis compare ce que rend `lecture`.
fn verifier(langage: &str, ecritures: &[&str], lecture: &str, attendues: &[&str]) {
    let db = ObrainDB::new_in_memory();
    for ecriture in ecritures {
        jouer(&db, langage, ecriture).unwrap_or_else(|e| panic!("{langage} : {ecriture} : {e}"));
    }
    let lues = jouer(&db, langage, lecture).unwrap();
    assert_eq!(lues, attendues, "{langage} : {ecritures:?}");
}

#[test]
fn la_premiere_creation_ecrit_ses_valeurs_calculees() {
    for (ecriture, lecture, attendues) in [
        ("CREATE (:T {v: 1 + 1})", "t.v", ["2"].as_slice()),
        (
            "CREATE (:T {v: toUpper('x'), w: 2, x: -3, y: abs(-4)})",
            "t.v, t.w, t.x, t.y",
            &["X,2,-3,4"],
        ),
        (
            "CREATE (:T {v: range(1, 3), w: [1, 1 + 1], x: [i IN [1, 2] | i * 10]})",
            "t.v, t.w, t.x",
            &["[1, 2, 3],[1, 2],[10, 20]"],
        ),
        (
            "CREATE (:T {v: CASE WHEN 1 < 2 THEN 'oui' ELSE 'non' END, w: true AND false})",
            "t.v, t.w",
            &["oui,false"],
        ),
        ("CREATE (:T {v: $p + 1})", "t.v", &["21"]),
        (
            "CREATE (:T {v: coalesce(null, 'x'), w: null})",
            "t.v, t.w",
            &["x,NULL"],
        ),
        // Le nœud suivant lit celui d'avant.
        (
            "CREATE (a:T {v: 1 + 1}), (b:T {v: a.v + 1})",
            "t.v",
            &["2", "3"],
        ),
        (
            "CREATE (t:T {v: 1 + 1}) SET t.w = t.v + 1",
            "t.v, t.w",
            &["2,3"],
        ),
    ] {
        for langage in ["cypher", "gql"] {
            verifier(
                langage,
                &[ecriture],
                &format!("MATCH (t:T) RETURN {lecture}"),
                attendues,
            );
        }
    }
}

#[test]
fn un_motif_ecrit_les_valeurs_de_ses_noeuds_et_de_sa_relation() {
    for (langage, verbe) in [("cypher", "CREATE"), ("gql", "CREATE"), ("gql", "INSERT")] {
        verifier(
            langage,
            &[&format!(
                "{verbe} (:T {{v: 1 + 1}})-[:R {{w: 2 * 3}}]->(:U {{x: upper('y')}})"
            )],
            "MATCH (t:T)-[r]->(u) RETURN t.v, r.w, u.x",
            &["2,6,Y"],
        );
    }
}

#[test]
fn merge_cherche_et_cree_sur_les_valeurs_calculees() {
    for langage in ["cypher", "gql"] {
        // Le second retrouve le nœud du premier.
        let ecriture = "MERGE (t:T {id: 1 + 1}) \
                        ON CREATE SET t.n = 10 + 1, t.c = toUpper('x') ON MATCH SET t.m = 2 * 3";
        let lecture = "MATCH (t:T) RETURN t.id, t.n, t.c, t.m";
        verifier(langage, &[ecriture], lecture, &["2,11,X,NULL"]);
        verifier(langage, &[ecriture, ecriture], lecture, &["2,11,X,6"]);
        // Il retrouve aussi celui qu'une constante a créé.
        verifier(
            langage,
            &["CREATE (:T {id: 2})", "MERGE (t:T {id: 1 + 1})"],
            "MATCH (t:T) RETURN t.id",
            &["2"],
        );
    }
}

/// Une valeur qui ne se calcule pas est une erreur, et rien n'est créé.
#[test]
fn une_valeur_qui_echoue_n_ecrit_rien() {
    let db = ObrainDB::new_in_memory();
    for langage in ["cypher", "gql"] {
        for ecriture in [
            "CREATE (:T {v: 1 / 0})",
            "CREATE (:T {id: 1}), (:T {v: 1 / 0})",
            "MERGE (t:T {v: 1 / 0})",
            "MERGE (t:T {id: 1}) ON CREATE SET t.v = 1 / 0",
            // Le planificateur ne sait pas écrire cette carte : elle devenait NULL.
            "MERGE (t:T {id: 1}) ON CREATE SET t.v = {a: 1 + 1}",
        ] {
            let rendu = jouer(&db, langage, ecriture);
            assert!(rendu.is_err(), "{langage} : {ecriture} : {rendu:?}");
        }
        let restants = jouer(&db, langage, "MATCH (t:T) RETURN count(t)").unwrap();
        assert_eq!(restants, ["0"], "{langage}");
    }
}
