//! `labels`, `type`, `id`… d'une entité qu'une expression calcule (#631).
//!
//! Ces fonctions ne lisaient une entité que dans une colonne : `labels(startNode(r))` valait
//! NULL, et `WHERE startNode(r):A` ne gardait aucune ligne, sans erreur.
#![cfg(feature = "cypher")]

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

/// Le nœud 1 et la relation 1 portent le même identifiant.
fn base() -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    (db.session())
        .execute_cypher("CREATE (:A {id: 7})-[:R {w: 2}]->(:B {id: 8}), (:C {id: 9})")
        .unwrap();
    db
}

fn texte(v: &Value) -> String {
    match v {
        Value::Null => "NULL".into(),
        Value::String(s) => s.to_string(),
        Value::List(l) => format!("[{}]", l.iter().map(texte).collect::<Vec<_>>().join(",")),
        Value::Map(m) => {
            let champs = m
                .iter()
                .map(|(k, v)| format!("{}:{}", k.as_str(), texte(v)));
            format!("{{{}}}", champs.collect::<Vec<_>>().join(","))
        }
        autre => autre.to_string(),
    }
}

fn dans(db: &ObrainDB, langage: &str, requete: &str) -> Vec<String> {
    let r = (db.session().execute_language(requete, langage, None))
        .unwrap_or_else(|e| panic!("{langage} : {requete} : {e}"));
    (r.rows.iter())
        .map(|l| l.iter().map(texte).collect::<Vec<_>>().join(" "))
        .collect()
}

#[test]
fn chaque_fonction_lit_l_entite_que_son_argument_calcule() {
    let db = base();
    for (requete, attendu) in [
        (
            "MATCH ()-[r]->() RETURN labels(startNode(r)), labels(endNode(r))",
            "[A] [B]",
        ),
        (
            "MATCH ()-[r]->() RETURN id(startNode(r)), id(endNode(r))",
            "1 2",
        ),
        (
            "MATCH ()-[r]->() RETURN keys(startNode(r)), properties(endNode(r))",
            "[id] {id:8}",
        ),
        ("MATCH (a)-[r]->() RETURN id(startNode(r)) = id(a)", "true"),
        (
            "MATCH (a)-[r]->() WITH collect(a) AS l RETURN labels(head(l)), id(l[0])",
            "[A] 1",
        ),
        (
            "MATCH ()-[r]->() WITH collect(r) AS l RETURN type(head(l)), properties(l[0])",
            "R {w:2}",
        ),
        (
            "MATCH p = (:A)-[]->(:B) RETURN labels(nodes(p)[1]), type(relationships(p)[0])",
            "[B] R",
        ),
        (
            "MATCH (a:A)-[r]->() WITH {n: a, r: r} AS m RETURN labels(m.n), type(m.r), id(m.n)",
            "[A] R 1",
        ),
        // Dans un calcul, deux fois la même, et à côté d'un agrégat.
        (
            "MATCH ()-[r]->() RETURN size(labels(startNode(r))) + id(startNode(r))",
            "2",
        ),
        (
            "MATCH ()-[r]->() RETURN labels(startNode(r)), count(*)",
            "[A] 1",
        ),
        ("MATCH ()-[r]->() RETURN collect(id(endNode(r)))", "[2]"),
        (
            "MATCH ()-[r]->() RETURN id(startNode(r)) AS i ORDER BY id(startNode(r))",
            "1",
        ),
        // Ailleurs qu'au bout de la requête.
        (
            "MATCH ()-[r]->() WITH labels(startNode(r)) AS l RETURN l",
            "[A]",
        ),
        (
            "MATCH ()-[r]->() UNWIND labels(endNode(r)) AS l RETURN l",
            "B",
        ),
        (
            "MATCH ()-[r]->() SET r.de = id(startNode(r)) RETURN r.de",
            "1",
        ),
        // Une absence reste une absence.
        (
            "OPTIONAL MATCH (:Z)-[r]->() RETURN labels(startNode(r))",
            "NULL",
        ),
        (
            "MATCH (c:C) WITH collect(c) AS l RETURN labels(l[5])",
            "NULL",
        ),
    ] {
        for langage in ["cypher", "gql"] {
            assert_eq!(
                dans(&db, langage, requete),
                [attendu],
                "{langage} : {requete}"
            );
        }
    }
}

#[test]
fn une_etiquette_se_teste_sur_une_entite_calculee() {
    let db = base();
    for (requete, attendu) in [
        ("MATCH ()-[r]->() WHERE startNode(r):A RETURN count(*)", "1"),
        ("MATCH ()-[r]->() WHERE startNode(r):B RETURN count(*)", "0"),
        (
            "MATCH ()-[r]->() WHERE NOT endNode(r):A RETURN count(*)",
            "1",
        ),
        (
            "MATCH ()-[r]->() RETURN startNode(r):A, endNode(r):A",
            "true false",
        ),
    ] {
        assert_eq!(dans(&db, "cypher", requete), [attendu], "{requete}");
    }
}

/// Le contrat de #180 tient : `startNode(r)` rend un identifiant, et se compare à un entier.
#[test]
fn le_bout_d_une_relation_reste_un_identifiant() {
    let db = base();
    for (requete, attendu) in [
        ("MATCH ()-[r]->() RETURN startNode(r)", "1"),
        (
            "MATCH ()-[r]->() WHERE startNode(r) = 1 RETURN count(*)",
            "1",
        ),
    ] {
        assert_eq!(dans(&db, "cypher", requete), [attendu], "{requete}");
    }
}

/// Une valeur n'a pas d'étiquettes, et la colonne ajoutée ne se voit pas.
#[test]
fn rien_d_autre_ne_change() {
    let db = base();
    assert_eq!(
        dans(&db, "cypher", "MATCH (a:A) RETURN labels(a.id)"),
        ["NULL"]
    );
    assert_eq!(
        dans(&db, "cypher", "RETURN keys({x: 1}), properties({x: 1})"),
        ["[x] {x:1}"]
    );
    let noms = |requete: &str| db.session().execute_cypher(requete).unwrap().columns;
    let requete = "MATCH (a:A)-[r]->(b) WITH * WHERE startNode(r):A RETURN *";
    assert_eq!(noms(requete), ["a", "r", "b"]);
    assert_eq!(
        noms("MATCH ()-[r]->() RETURN labels(startNode(r)) AS l"),
        ["l"]
    );
}
