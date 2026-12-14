//! T8 (obrain#189) — requalification des critères sur la tête de main :
//! `length/nodes/relationships(p)` sur TOUS les segments, `type(r)` sur un
//! élément de liste d'arêtes, `tail(relationships(p))`, segment `*1..2`.
//!
//! ```bash
//! cargo test -p obrain-engine --features cypher --test chemin_nomme_multi_segments
//! ```
#![cfg(feature = "cypher")]

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

/// a -T-> b -T-> c -T-> d
fn base() -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    db.session()
        .execute_cypher(
            "CREATE (a:N {id: 'a'})-[:T]->(b:N {id: 'b'})-[:T]->(c:N {id: 'c'})-[:T]->(d:N {id: 'd'})",
        )
        .expect("CREATE");
    db
}

fn rows(db: &ObrainDB, q: &str) -> Vec<Vec<Value>> {
    db.session()
        .execute_cypher(q)
        .unwrap_or_else(|e| panic!("{q}\n{e}"))
        .rows
}

fn texte(v: &Value) -> String {
    match v {
        Value::String(s) => s.to_string(),
        Value::Int64(i) => i.to_string(),
        Value::List(l) => format!("[{}]", l.iter().map(texte).collect::<Vec<_>>().join(",")),
        autre => format!("{autre:?}"),
    }
}

#[test]
fn deux_sauts_simples_longueur_noeuds_types() {
    let r = rows(
        &base(),
        "MATCH p = (a:N {id:'a'})-[:T]->(b)-[:T]->(c) \
         RETURN length(p), [n IN nodes(p) | n.id], [r IN relationships(p) | type(r)]",
    );
    assert_eq!(r.len(), 1, "{r:?}");
    assert_eq!(texte(&r[0][0]), "2");
    assert_eq!(texte(&r[0][1]), "[a,b,c]");
    assert_eq!(texte(&r[0][2]), "[T,T]");
}

#[test]
fn segment_variable_1_2_longueurs_2_et_3() {
    let r = rows(
        &base(),
        "MATCH p = (a:N {id:'a'})-[:T]->(b)-[:T*1..2]->(c) \
         RETURN length(p), [n IN nodes(p) | n.id], [r IN relationships(p) | type(r)]",
    );
    let mut r = r;
    r.sort_by_key(|l| texte(&l[0]));
    assert_eq!(r.len(), 2, "{r:?}");
    assert_eq!(texte(&r[0][0]), "2");
    assert_eq!(texte(&r[0][1]), "[a,b,c]");
    assert_eq!(texte(&r[0][2]), "[T,T]");
    assert_eq!(texte(&r[1][0]), "3");
    assert_eq!(texte(&r[1][1]), "[a,b,c,d]");
    assert_eq!(texte(&r[1][2]), "[T,T,T]");
}

#[test]
fn variable_1_1_deux_segments() {
    let r = rows(
        &base(),
        "MATCH p = (a:N {id:'a'})-[:T*1..1]->(b)-[:T*1..1]->(c) \
         RETURN length(p), [n IN nodes(p) | n.id]",
    );
    assert_eq!(r.len(), 1, "{r:?}");
    assert_eq!(texte(&r[0][0]), "2");
    assert_eq!(texte(&r[0][1]), "[a,b,c]");
}

#[test]
fn trois_segments_tail_et_type_via_liste_nommee() {
    let r = rows(
        &base(),
        "MATCH p = (a:N {id:'a'})-[:T]->(b)-[:T]->(c)-[:T]->(d) \
         WITH p, relationships(p) AS rs \
         RETURN length(p), size(tail(relationships(p))), [x IN rs | type(x)], \
                [x IN rs WHERE type(x) = 'T' | type(x)]",
    );
    assert_eq!(r.len(), 1, "{r:?}");
    assert_eq!(texte(&r[0][0]), "3");
    assert_eq!(texte(&r[0][1]), "2");
    assert_eq!(texte(&r[0][2]), "[T,T,T]");
    assert_eq!(texte(&r[0][3]), "[T,T,T]");
}

/// Un alias de chemin qui traverse un `WITH` garde sa longueur, ses nœuds et ses arêtes.
#[test]
fn le_chemin_traverse_un_with() {
    let q = |m: &str| rows(&base(), m);

    // 1 segment : la colonne cachée `_path_length_p` suit `p`.
    let r = q("MATCH p = (a:N {id:'a'})-[:T]->(b) WITH p RETURN length(p)");
    assert_eq!(r.len(), 1, "{r:?}");
    assert_eq!(texte(&r[0][0]), "1");

    // 2 segments, avec une colonne calculée à côté.
    let r = q("MATCH p = (a:N {id:'a'})-[:T]->(b)-[:T]->(c) \
               WITH p, relationships(p) AS rs \
               RETURN length(p), [n IN nodes(p) | n.id], [x IN rs | type(x)]");
    assert_eq!(r.len(), 1, "{r:?}");
    assert_eq!(texte(&r[0][0]), "2");
    assert_eq!(texte(&r[0][1]), "[a,b,c]");
    assert_eq!(texte(&r[0][2]), "[T,T]");

    // Segment variable après le WITH : longueurs 2 et 3.
    let mut r = q("MATCH p = (a:N {id:'a'})-[:T]->(b)-[:T*1..2]->(c) WITH p RETURN length(p)");
    r.sort_by_key(|l| texte(&l[0]));
    assert_eq!(r.len(), 2, "{r:?}");
    assert_eq!(texte(&r[0][0]), "2");
    assert_eq!(texte(&r[1][0]), "3");
}

/// `WITH p AS q` : le chemin renommé garde longueur, nœuds et arêtes.
#[test]
fn le_chemin_renomme_par_with_garde_ses_colonnes() {
    let q = |m: &str| rows(&base(), m);
    let r = q("MATCH p = (a:N {id:'a'})-[:T]->(b)-[:T]->(c) \
               WITH p AS q RETURN length(q), [n IN nodes(q) | n.id]");
    assert_eq!(r.len(), 1, "{r:?}");
    assert_eq!(texte(&r[0][0]), "2");
    assert_eq!(texte(&r[0][1]), "[a,b,c]");
}

/// Un chemin recopié deux `WITH` de suite garde ses colonnes (y compris renommé entre-temps).
#[test]
fn le_chemin_traverse_deux_with_de_suite() {
    let q = |m: &str| rows(&base(), m);
    let r = q("MATCH p = (a:N {id:'a'})-[:T]->(b)-[:T]->(c) \
               WITH p WITH p AS q WITH q RETURN length(q), [n IN nodes(q) | n.id]");
    assert_eq!(r.len(), 1, "{r:?}");
    assert_eq!(texte(&r[0][0]), "2");
    assert_eq!(texte(&r[0][1]), "[a,b,c]");
}

/// Contrôle : une variable qui n'est pas un chemin n'acquiert aucune colonne cachée.
#[test]
fn with_d_un_noeud_inchange() {
    let r = rows(&base(), "MATCH (a:N {id:'a'})-[:T]->(b) WITH b RETURN b.id");
    assert_eq!(r.len(), 1, "{r:?}");
    assert_eq!(texte(&r[0][0]), "b");
}
