//! Cypher #588. La liste d'une compréhension de motif est calculée
//! sur la ligne courante avant que UNWIND en déroule les éléments.
#![cfg(feature = "cypher")]

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

fn base() -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    db.session()
        .execute_cypher(
            "CREATE (a:A {id: 1})-[:R]->(:B)-[:R]->(c:C {id: 10}), \
                (a)-[:R]->(:B)-[:R]->(c), (a)-[:R]->(:B)-[:R]->(:C {id: 20}), \
                (:A {id: 2})-[:R]->(:B)-[:R]->(:C {id: 30}), (:A {id: 3})",
        )
        .unwrap();
    db
}

fn lignes(db: &ObrainDB, requete: &str) -> Vec<Vec<Value>> {
    db.session()
        .execute_language(requete, "cypher", None)
        .unwrap_or_else(|e| panic!("{requete} : {e}"))
        .rows
}

#[test]
fn unwind_peut_ouvrir_la_requete() {
    let db = base();
    let r = lignes(
        &db,
        "UNWIND [(a)-[:R]->(b)-[:R]->(c) | c.id] AS x RETURN x ORDER BY x",
    );
    assert_eq!(r, [10, 10, 20, 30].map(|x| [Value::Int64(x)]));
}

#[test]
fn une_liste_par_ligne_avec_ses_doublons_et_ses_colonnes() {
    let db = base();
    let r = lignes(
        &db,
        "MATCH (a:A) WITH a, a.id + 100 AS avant \
         UNWIND [(a)-[:R]->(b)-[:R]->(c) | c.id] AS x \
         RETURN a.id, avant, x ORDER BY a.id, x",
    );
    assert_eq!(
        r,
        [[1, 101, 10], [1, 101, 10], [1, 101, 20], [2, 102, 30]].map(|l| l.map(Value::Int64))
    );
}

#[test]
fn une_liste_vide_ne_produit_pas_de_ligne() {
    let db = base();
    for q in [
        "MATCH (a:A {id: 3}) UNWIND [(a)-[:R]->(b) | 1] AS x RETURN x",
        "UNWIND [(a)-[:Absent]->(b) | 1] AS x RETURN x",
    ] {
        assert_eq!(lignes(&db, q).len(), 0, "{q}");
    }
}

#[test]
fn la_condition_et_la_projection_lisent_la_ligne_externe() {
    let db = base();
    let r = lignes(
        &db,
        "MATCH (a:A) WITH a, a.id * 10 AS borne \
         UNWIND [(a)-[:R]->()-[:R]->(c) WHERE c.id > borne | c.id + borne] AS x \
         RETURN a.id, x ORDER BY a.id",
    );
    assert_eq!(r, [[1, 30], [2, 50]].map(|l| l.map(Value::Int64)));
}

#[test]
fn une_comprehension_dans_une_expression_reste_correlee() {
    let db = base();
    let r = lignes(
        &db,
        "MATCH (c:C) UNWIND reverse([(a:A)-[:R]->()-[:R]->(c) | a.id]) AS x \
         RETURN c.id, x ORDER BY c.id",
    );
    assert_eq!(
        r,
        [[10, 1], [10, 1], [20, 1], [30, 2]].map(|l| l.map(Value::Int64))
    );
}

#[test]
fn etoile_ne_rend_pas_la_liste_intermediaire() {
    let db = base();
    let r = db
        .session()
        .execute_cypher("MATCH (a:A) UNWIND [(a)-[:R]->()-[:R]->(c) | c.id] AS x RETURN *")
        .unwrap();
    assert_eq!(r.columns, ["a", "x"]);
    assert_eq!(r.rows.len(), 4);
}

#[test]
fn les_deux_bouts_du_motif_peuvent_etre_lies() {
    let db = base();
    let r = lignes(
        &db,
        "MATCH (a:A), (c:C) UNWIND [(a)-[:R]->()-[:R]->(c) | 1] AS x \
         RETURN a.id, c.id, x ORDER BY a.id, c.id",
    );
    assert_eq!(
        r,
        [[1, 10, 1], [1, 10, 1], [1, 20, 1], [2, 30, 1]].map(|l| l.map(Value::Int64))
    );
}

#[test]
fn une_liste_independante_se_deroule_sur_chaque_ligne() {
    let db = base();
    let r = lignes(
        &db,
        "UNWIND [1, 2] AS k UNWIND [(a:A {id: 2})-[:R]->()-[:R]->(c) | c.id] AS x \
         RETURN k, x ORDER BY k",
    );
    assert_eq!(r, [[1, 30], [2, 30]].map(|l| l.map(Value::Int64)));
}

#[test]
fn le_noeud_deroule_garde_ses_proprietes() {
    let db = base();
    let r = lignes(
        &db,
        "MATCH (a:A {id: 2}) UNWIND [(a)-[:R]->()-[:R]->(c) | c] AS x \
         RETURN a.id, x.id",
    );
    assert_eq!(r, [[Value::Int64(2), Value::Int64(30)]]);
}
