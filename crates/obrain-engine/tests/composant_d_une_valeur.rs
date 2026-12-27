//! `<expression>.<propriété>` ne lit que ce que l'expression désigne.
//!
//! Dans une colonne, un nœud n'est que son identifiant, un entier. L'évaluateur prenait donc
//! tout entier pour un nœud : `a.ref.x`, pour `ref` valant 2, rendait la propriété `x` du
//! nœud 2. Reste d'obrain#568, qui l'a corrigé pour une variable.
#![cfg(feature = "cypher")]

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

/// `a.ref` vaut l'identifiant de `b`, dont `x` ne doit sortir que par `b`.
fn base() -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    let s = db.session();
    s.execute("CREATE (:A {nom: 'a'})-[:R {w: 7}]->(:B {x: 'secret', nom: 'b'})")
        .unwrap();
    let id = s.execute("MATCH (b:B) RETURN id(b)").unwrap().rows[0][0].clone();
    let Value::Int64(id) = id else {
        panic!("un identifiant est un entier")
    };
    s.execute(&format!("MATCH (a:A) SET a.ref = {id}, a.l = [{id}, {id}]"))
        .unwrap();
    db
}

fn une(db: &ObrainDB, requete: &str) -> Value {
    let r = (db.session().execute_cypher(requete)).unwrap_or_else(|e| panic!("{requete} : {e}"));
    assert_eq!(r.rows.len(), 1, "{requete}");
    r.rows[0][0].clone()
}

#[test]
fn un_entier_ne_donne_pas_la_propriete_du_noeud_de_meme_identifiant() {
    refuser_la_propriete_d_un_entier(&base());
}

/// `WHERE z.x = a.ref.x` cherche par l'index : la faute s'y dit aussi. Il rendait zéro ligne.
#[test]
fn un_index_ne_cache_pas_la_faute() {
    let db = base();
    db.create_property_index("x");
    refuser_la_propriete_d_un_entier(&db);
}

fn refuser_la_propriete_d_un_entier(db: &ObrainDB) {
    let id = une(db, "MATCH (b:B) RETURN id(b)");
    let Value::Int64(id) = id else { unreachable!() };
    for requete in [
        "MATCH (a:A) RETURN a.ref.x".to_string(),
        "MATCH (a:A) RETURN (a.ref + 0).x".to_string(),
        "MATCH (a:A) RETURN a.l[0].x".to_string(),
        "MATCH (a:A) RETURN head(a.l).x".to_string(),
        "MATCH (a:A) RETURN size(a.l).x".to_string(),
        "MATCH (a:A) RETURN a {.nom, y: a.ref.x}".to_string(),
        "MATCH (a:A) RETURN a.nom ORDER BY a.ref.x".to_string(),
        "MATCH (a:A) RETURN a.ref.x AS k, count(*) AS n".to_string(),
        "MATCH (a:A) RETURN max(a.ref.x)".to_string(),
        "MATCH (a:A) RETURN [v IN [1] | a.ref.x]".to_string(),
        "MATCH (a:A) RETURN [(a)-->(z) | a.ref.x]".to_string(),
        "MATCH (a:A) RETURN COUNT { MATCH (z) WHERE z.x = a.ref.x }".to_string(),
        "MATCH (a:A) WHERE a.ref.x = 'secret' RETURN a.nom".to_string(),
        "MATCH (a:A) WITH collect(a) AS l RETURN l[0].ref.x".to_string(),
        "MATCH (a:A) SET a.vu = a.ref.x RETURN a.vu".to_string(),
        "MATCH (a:A) CREATE (d:D {z: a.ref.x}) RETURN d.z".to_string(),
        format!("RETURN ({id} + 0).x"),
        format!("RETURN toInteger('{id}').x"),
        format!("WITH {{k: {id}}} AS m RETURN m.k.x"),
        format!("WITH [{id}] AS l RETURN l[0].x"),
        format!("UNWIND [{{k: {id}}}] AS m RETURN m.k.x"),
    ] {
        match db.session().execute_cypher(&requete) {
            Err(e) => assert!(e.to_string().contains("INT64"), "{requete} : {e}"),
            Ok(r) => panic!("{requete} : {:?} au lieu d'une erreur", r.rows),
        }
    }
    // Rien n'a été écrit au passage.
    assert_eq!(une(db, "MATCH (d:D) RETURN count(d)"), Value::Int64(0));
    assert_eq!(une(db, "MATCH (a:A) RETURN a.vu"), Value::Null);
}

#[test]
fn une_entite_sortie_d_une_expression_se_lit_toujours() {
    let db = base();
    for (requete, attendu) in [
        ("MATCH (b:B) WITH collect(b) AS l RETURN l[0].x", "secret"),
        (
            "MATCH (b:B) WITH collect(b) AS l RETURN head(l).x",
            "secret",
        ),
        ("MATCH (b:B) WITH {n: b} AS m RETURN m.n.x", "secret"),
        ("MATCH p = (:A)-->(:B) RETURN nodes(p)[1].x", "secret"),
        ("MATCH (:A)-[r]->() RETURN endNode(r).x", "secret"),
        ("MATCH (:A)-[r]->() RETURN startNode(r).nom", "a"),
        ("MATCH (b:B) RETURN coalesce(b, b).x", "secret"),
    ] {
        assert_eq!(une(&db, requete), Value::from(attendu), "{requete}");
    }
    for requete in [
        "MATCH p = (:A)-->(:B) RETURN relationships(p)[0].w",
        "MATCH (:A)-[r]->() WITH collect(r) AS l RETURN l[0].w",
        "MATCH (:A)-[r]->() WITH {r: r} AS m RETURN m.r.w",
    ] {
        assert_eq!(une(&db, requete), Value::Int64(7), "{requete}");
    }
}

#[test]
fn une_carte_une_date_et_une_absence_se_lisent_comme_avant() {
    let db = base();
    for (requete, attendu) in [
        ("RETURN {k: {j: 5}}.k.j", Value::Int64(5)),
        ("WITH {k: {j: 5}} AS m RETURN m.k.j", Value::Int64(5)),
        ("RETURN date('2026-12-24').year", Value::Int64(2026)),
        ("RETURN duration('P3D').days", Value::Int64(3)),
        ("MATCH (a:A) RETURN a.absente.x", Value::Null),
    ] {
        assert_eq!(une(&db, requete), attendu, "{requete}");
    }
}

/// Un nœud et une relation portent ici le même identifiant : l'analyseur GQL ne disait pas
/// lequel lire, et la requête échouait.
#[test]
fn en_gql_le_bout_d_une_relation_se_lit() {
    let db = ObrainDB::new_in_memory();
    let s = db.session();
    s.execute("CREATE (:A {id: 7})-[:R]->(:A {id: 8})").unwrap();
    for (requete, attendu) in [
        ("MATCH ()-[r]->() RETURN startNode(r).id", 7),
        ("MATCH ()-[r]->() RETURN endNode(r).id", 8),
    ] {
        let r = s
            .execute(requete)
            .unwrap_or_else(|e| panic!("{requete} : {e}"));
        assert_eq!(r.rows, vec![vec![Value::Int64(attendu)]], "{requete}");
    }
    let e = s.execute("MATCH (a:A {id: 7}) RETURN a.id.x").unwrap_err();
    assert!(e.to_string().contains("INT64"), "{e}");
}

/// Le nom d'une colonne ne dit rien de la réécriture.
#[test]
fn la_colonne_garde_son_nom() {
    let db = base();
    let requete = "MATCH (b:B) WITH collect(b) AS l RETURN l[0].x";
    let r = db.session().execute_cypher(requete).unwrap();
    assert!(!r.columns[0].contains("node"), "{:?}", r.columns);
}
