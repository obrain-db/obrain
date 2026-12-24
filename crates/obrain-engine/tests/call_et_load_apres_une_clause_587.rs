//! En Cypher, `CALL procédure()` et `LOAD CSV` placés après une clause gardent les variables
//! d'avant (obrain#587).
//!
//! Le traducteur abandonnait son entrée : `MATCH (a:A) CALL db.labels() YIELD label
//! RETURN a.id, label` et `UNWIND [1, 2] AS i LOAD CSV … AS row RETURN i, row.a` étaient
//! refusées par « Undefined variable ». L'adresse `file:///…`, la seule forme que Neo4j
//! accepte, était prise pour un nom de fichier.
#![cfg(feature = "cypher")]

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

/// Deux nœuds `A`, d'`id` 1 et 2.
fn base() -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    db.session()
        .execute_cypher("CREATE (:A {id: 1}), (:A {id: 2})")
        .unwrap();
    db
}

fn lignes(db: &ObrainDB, requete: &str) -> Vec<Vec<Value>> {
    let rendu = db
        .session()
        .execute_cypher(requete)
        .unwrap_or_else(|e| panic!("{requete}\n{e}"));
    let mut lignes = rendu.rows;
    lignes.sort_by_key(|l| format!("{l:?}"));
    lignes
}

fn e(entier: i64) -> Value {
    Value::Int64(entier)
}

fn t(texte: &str) -> Value {
    Value::String(texte.into())
}

/// Un fichier CSV de deux lignes, `a,b` en tête. Le dossier vit autant que la valeur rendue.
fn csv() -> (tempfile::TempDir, String) {
    let dossier = tempfile::tempdir().unwrap();
    let chemin = dossier.path().join("f.csv");
    std::fs::write(&chemin, "a,b\n1,x\n2,y\n").unwrap();
    let chemin = chemin.to_str().unwrap().to_string();
    (dossier, chemin)
}

#[cfg(feature = "algos")]
#[test]
fn un_call_apres_une_clause_garde_les_variables_d_avant() {
    let db = base();
    // Seul, il passait déjà.
    assert_eq!(
        lignes(&db, "CALL db.labels() YIELD label RETURN label"),
        vec![vec![t("A")]]
    );
    // Après un MATCH : une ligne par nœud et par étiquette.
    assert_eq!(
        lignes(
            &db,
            "MATCH (a:A) CALL db.labels() YIELD label RETURN a.id, label"
        ),
        vec![vec![e(1), t("A")], vec![e(2), t("A")]]
    );
    // Après un UNWIND.
    assert_eq!(
        lignes(
            &db,
            "UNWIND [1, 2, 3] AS i CALL db.labels() YIELD label RETURN i, label"
        ),
        vec![vec![e(1), t("A")], vec![e(2), t("A")], vec![e(3), t("A")]]
    );
    // Les variables d'avant se lisent encore dans un filtre et un agrégat.
    assert_eq!(
        lignes(
            &db,
            "MATCH (a:A) CALL db.labels() YIELD label WITH a, label WHERE a.id = 2 \
             RETURN a.id, label"
        ),
        vec![vec![e(2), t("A")]]
    );
    assert_eq!(
        lignes(
            &db,
            "MATCH (a:A) CALL db.labels() YIELD label RETURN count(*), sum(a.id)"
        ),
        vec![vec![e(2), e(3)]]
    );
}

#[cfg(feature = "algos")]
#[test]
fn le_produit_compte_chaque_ligne_de_la_procedure() {
    let db = base();
    db.session().execute_cypher("CREATE (:B {id: 3})").unwrap();
    // Deux étiquettes, trois nœuds : six lignes.
    assert_eq!(
        lignes(
            &db,
            "MATCH (n) CALL db.labels() YIELD label RETURN count(*)"
        ),
        vec![vec![e(6)]]
    );
    assert_eq!(
        lignes(
            &db,
            "MATCH (a:A) CALL db.labels() YIELD label RETURN a.id, label"
        ),
        vec![
            vec![e(1), t("A")],
            vec![e(1), t("B")],
            vec![e(2), t("A")],
            vec![e(2), t("B")]
        ]
    );
    // Sans ligne d'avant, la procédure n'est pas jouée.
    assert_eq!(
        lignes(
            &db,
            "MATCH (z:Absent) CALL db.labels() YIELD label RETURN count(*)"
        ),
        vec![vec![e(0)]]
    );
}

#[test]
fn un_load_csv_apres_une_clause_garde_les_variables_d_avant() {
    let db = base();
    let (_dossier, chemin) = csv();
    // Seul, il passait déjà.
    assert_eq!(
        lignes(
            &db,
            &format!("LOAD CSV WITH HEADERS FROM '{chemin}' AS row RETURN row.a, row.b")
        ),
        vec![vec![t("1"), t("x")], vec![t("2"), t("y")]]
    );
    // Après un UNWIND : chaque valeur croisée avec chaque ligne du fichier.
    assert_eq!(
        lignes(
            &db,
            &format!(
                "UNWIND [10, 20] AS i LOAD CSV WITH HEADERS FROM '{chemin}' AS row \
                 RETURN i, row.a"
            )
        ),
        vec![
            vec![e(10), t("1")],
            vec![e(10), t("2")],
            vec![e(20), t("1")],
            vec![e(20), t("2")]
        ]
    );
    // Après un MATCH, et les deux se lisent dans la suite.
    assert_eq!(
        lignes(
            &db,
            &format!(
                "MATCH (a:A) LOAD CSV WITH HEADERS FROM '{chemin}' AS row \
                 WITH a, row WHERE toInteger(row.a) = a.id RETURN a.id, row.b"
            )
        ),
        vec![vec![e(1), t("x")], vec![e(2), t("y")]]
    );
    // Sans en-têtes, une ligne est une liste.
    assert_eq!(
        lignes(
            &db,
            &format!("UNWIND [7] AS i LOAD CSV FROM '{chemin}' AS row RETURN i, row[0]")
        ),
        vec![vec![e(7), t("1")], vec![e(7), t("2")], vec![e(7), t("a")]]
    );
}

/// Ce que la clause écrit après un fichier lit encore les variables d'avant.
#[test]
fn un_load_csv_apres_une_clause_alimente_une_ecriture() {
    let db = base();
    let (_dossier, chemin) = csv();
    db.session()
        .execute_cypher(&format!(
            "MATCH (a:A {{id: 1}}) LOAD CSV WITH HEADERS FROM '{chemin}' AS row \
             CREATE (a)-[:LU]->(:Ligne {{a: row.a}})"
        ))
        .unwrap();
    assert_eq!(
        lignes(&db, "MATCH (a:A)-[:LU]->(l:Ligne) RETURN a.id, l.a"),
        vec![vec![e(1), t("1")], vec![e(1), t("2")]]
    );
}

#[test]
fn une_adresse_file_designe_un_chemin() {
    let db = base();
    let (_dossier, chemin) = csv();
    let attendu = vec![vec![t("1")], vec![t("2")]];
    for adresse in [
        chemin.clone(),
        format!("file://{chemin}"),
        format!("file:{chemin}"),
        format!("file://localhost{chemin}"),
    ] {
        assert_eq!(
            lignes(
                &db,
                &format!("LOAD CSV WITH HEADERS FROM '{adresse}' AS row RETURN row.a")
            ),
            attendu,
            "{adresse}"
        );
    }
    // Un fichier absent reste une erreur, qui nomme le chemin et non l'adresse.
    let erreur = db
        .session()
        .execute_cypher("LOAD CSV FROM 'file:///absent/f.csv' AS row RETURN row")
        .unwrap_err()
        .to_string();
    assert!(erreur.contains("/absent/f.csv"), "{erreur}");
    assert!(!erreur.contains("file:"), "{erreur}");
}
