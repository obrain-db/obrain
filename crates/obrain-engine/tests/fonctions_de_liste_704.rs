//! `apoc.coll.toSet` et `apoc.coll.sort`, que les clients de Neo4j emploient
//! (obrain-db/obrain#704).
#![cfg(feature = "cypher")]

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

fn valeur(db: &ObrainDB, expression: &str) -> Value {
    let requete = format!("RETURN {expression}");
    db.session().execute_cypher(&requete).unwrap().rows[0][0].clone()
}

#[test]
fn elles_valent_leur_equivalent_ecrit() {
    let db = ObrainDB::new_in_memory();
    for (appel, attendu) in [
        ("apoc.coll.toSet([3, 1, 3, null, 1, null])", "[3, 1, null]"),
        ("apoc.coll.toSet(['b', 'a', 'b'])", "['b', 'a']"),
        ("apoc.coll.toSet([[1], [1], [2]])", "[[1], [2]]"),
        ("apoc.coll.toSet([])", "[]"),
        ("apoc.coll.toSet(null)", "null"),
        ("APOC.COLL.SORT([3, null, 1, 2.5])", "[1, 2.5, 3, null]"),
        ("apoc.coll.sort(['b', 'a', 'ab'])", "['a', 'ab', 'b']"),
        ("apoc.coll.sort([])", "[]"),
        ("apoc.coll.sort(null)", "null"),
    ] {
        assert_eq!(valeur(&db, appel), valeur(&db, attendu), "{appel}");
    }
}

/// `apoc.coll.sort` range comme `ORDER BY`, `apoc.coll.toSet` confond comme `DISTINCT`.
#[test]
fn elles_suivent_order_by_et_distinct() {
    let db = ObrainDB::new_in_memory();
    let liste = "[true, 'b', 1, 2.0, null, 'a', 1.0, [2], [1], false, 1]";
    let une = |requete: String| db.session().execute_cypher(&requete).unwrap().rows[0][0].clone();
    let triee = une(format!(
        "UNWIND {liste} AS x WITH x ORDER BY x WITH collect([x]) AS l RETURN [y IN l | y[0]]"
    ));
    assert_eq!(valeur(&db, &format!("apoc.coll.sort({liste})")), triee);
    let distincts = une(format!(
        "UNWIND {liste} AS x WITH DISTINCT x WITH collect([x]) AS l RETURN size(l)"
    ));
    assert_eq!(
        valeur(&db, &format!("size(apoc.coll.toSet({liste}))")),
        distincts
    );
}

/// Une liste de nœuds reste une liste de nœuds.
#[test]
fn elles_gardent_les_noeuds() {
    let db = ObrainDB::new_in_memory();
    let session = db.session();
    session
        .execute_cypher("CREATE (:A {nom: 'un'})-[:R]->(:A {nom: 'deux'})")
        .unwrap();
    let requete = "MATCH p = (:A)-[:R]->(:A) \
                   RETURN [n IN apoc.coll.toSet(nodes(p) + nodes(p)) | n.nom], \
                          [n IN apoc.coll.sort(nodes(p)) | n.nom]";
    let ligne = session.execute_cypher(requete).unwrap().rows[0].clone();
    let noms = valeur(&db, "['un', 'deux']");
    assert_eq!(ligne, [noms.clone(), noms]);
}
