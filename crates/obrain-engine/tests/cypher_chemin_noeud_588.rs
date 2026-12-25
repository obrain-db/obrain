//! En Cypher, le motif p = (a) nomme un chemin à zéro saut (#588).
#![cfg(feature = "cypher")]

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

fn base() -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    db.session()
        .execute_cypher("CREATE (a:A {v: 1})-[:R]->(:B), (a)-[:R]->(:B), (:A {v: 2})")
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
fn un_chemin_par_noeud_quels_que_soient_ses_voisins() {
    let db = base();
    let retour = "RETURN a.v, p, length(p), nodes(p), relationships(p) ORDER BY a.v";
    let temoin = lignes(&db, &format!("MATCH p = (a:A)-[*0..0]->() {retour}"));
    assert_eq!(temoin.len(), 2);
    let r = lignes(&db, &format!("MATCH p = (a:A) {retour}"));
    assert_eq!(r, temoin);
    for ligne in r {
        let Value::Path { nodes, edges } = &ligne[1] else {
            panic!("{ligne:?}")
        };
        assert_eq!(nodes.len(), 1);
        assert!(edges.is_empty());
        assert_eq!(ligne[2], Value::Int64(0));
        assert_eq!(ligne[3].as_list().unwrap().len(), 1);
        assert_eq!(ligne[4].as_list().unwrap(), []);
    }
}

#[test]
fn nommer_un_noeud_anonyme_avec_proprietes() {
    let db = base();
    let r = lignes(
        &db,
        "MATCH p = (:A {v: 2}) RETURN length(p), [x IN nodes(p) | x.v]",
    );
    assert_eq!(r, [[Value::Int64(0), Value::from(vec![2_i64])]]);
}

#[test]
fn le_chemin_repart_du_noeud_lie_et_se_renomme() {
    let db = base();
    let r = lignes(
        &db,
        "MATCH (a:A) MATCH p = (a {v: 1}) WITH a, p AS q \
         WHERE length(q) = 0 RETURN a.v, [n IN nodes(q) | n.v], size(relationships(q))",
    );
    assert_eq!(
        r,
        [[Value::Int64(1), Value::from(vec![1_i64]), Value::Int64(0)]]
    );
}

#[test]
fn un_motif_optionnel_absent_ne_cree_pas_un_chemin() {
    let db = base();
    let r = lignes(
        &db,
        "OPTIONAL MATCH p = (a:Absent) RETURN p, length(p), nodes(p), relationships(p)",
    );
    assert_eq!(r, [[Value::Null, Value::Null, Value::Null, Value::Null]]);
}

#[test]
fn etoile_garde_les_variables_publiques() {
    let db = base();
    let r = db
        .session()
        .execute_cypher("MATCH p = (a:A) RETURN *")
        .unwrap();
    assert_eq!(r.columns.len(), 2, "{:?}", r.columns);
    assert!(r.columns.iter().any(|s| s == "p"));
    assert!(r.columns.iter().any(|s| s == "a"));
}

#[test]
fn deux_chemins_peuvent_partager_un_noeud() {
    let db = base();
    let r = lignes(
        &db,
        "MATCH p = (a:A), q = (a) RETURN a.v, p, q ORDER BY a.v",
    );
    assert_eq!(r.len(), 2);
    for ligne in r {
        assert!(matches!(ligne[1], Value::Path { .. }));
        assert_eq!(ligne[1], ligne[2]);
    }
}

#[test]
fn le_nom_du_chemin_ne_masque_pas_une_autre_variable() {
    let db = base();
    for q in [
        "MATCH p = (p:A) RETURN p",
        "MATCH (p:B) MATCH p = (a:A) RETURN p",
        "MATCH p = (a:A), p = (b:B) RETURN p",
    ] {
        let Err(erreur) = db.session().execute_cypher(q) else {
            panic!("{q}")
        };
        assert!(
            erreur.to_string().contains("already bound"),
            "{q} : {erreur}"
        );
    }
}

#[test]
fn optionnel_sur_un_noeud_lie_distingue_zero_et_null() {
    let db = base();
    let r = lignes(
        &db,
        "MATCH (a:A) OPTIONAL MATCH p = (a {v: 1}) RETURN a.v, length(p) ORDER BY a.v",
    );
    assert_eq!(
        r,
        [
            [Value::Int64(1), Value::Int64(0)],
            [Value::Int64(2), Value::Null]
        ]
    );
}
