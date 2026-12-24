//! `-[*1..1]->` rend ce que rend `-->`.
//!
//! Le motif se jouait bien comme un saut, mais la condition qui empêche une clause de prendre
//! deux fois la même relation le lisait comme une liste : elle n'était jamais vraie, et
//! `(a)-[:R*1..1]->(b)-[:T]->(c)` ne rendait aucune ligne. Une requête dont la profondeur est
//! écrite d'après un réglage dit cela dès qu'on lui demande 1.
#![cfg(all(feature = "cypher", feature = "gql"))]

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

/// `1 -R-> 2 -T-> 3`, et `4 -R-> 2`.
fn base() -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    db.session()
        .execute_cypher(
            "CREATE (a:A {id: 1})-[:R {w: 5}]->(b:B {id: 2})-[:T {w: 2}]->(:C {id: 3}), \
             (:D {id: 4})-[:R {w: 7}]->(b)",
        )
        .unwrap();
    db
}

fn jouer(db: &ObrainDB, langage: &str, requete: &str) -> Vec<Vec<Value>> {
    let rendu = db.session().execute_language(requete, langage, None);
    rendu
        .unwrap_or_else(|e| panic!("{langage}\n{requete}\n{e}"))
        .rows
}

/// Deux relations au plus, ou une seule : rien ne va plus loin ici, les réponses sont les mêmes.
#[test]
fn une_longueur_de_un_rend_ce_que_rend_une_longueur_plus_grande() {
    let db = base();
    for (requete, attendu) in [
        ("MATCH (a:A)-[:R*]->(b)-[:T]->(c) RETURN count(*)", 1),
        ("MATCH p = (a:A)-[:R*]->(b)-[:T]->(c) RETURN length(p)", 2),
        // La même relation ne sert pas deux fois : seul un autre départ rejoint `b`.
        ("MATCH (a:A)-[:R*]->(b)<-[:R]-(d) RETURN d.id", 4),
        ("MATCH (b:B)<-[:R*]-(a)-[:R]->(c) RETURN count(*)", 0),
        // Dans une sous-requête, et dans un motif relu de la ligne.
        (
            "MATCH (a:A) WHERE EXISTS { MATCH (a)-[:R*]->()-[:T]->() } RETURN count(*)",
            1,
        ),
        (
            "MATCH (c:C) OPTIONAL MATCH (a:A)-[:R*]->()-[:T]->(c) RETURN a.id",
            1,
        ),
    ] {
        for langage in ["cypher", "gql"] {
            for longueur in ["*1", "*1..1", "*1..2"] {
                let requete = requete.replace('*', longueur);
                // `count(*)` n'est pas une longueur.
                let requete = requete.replace(&format!("({longueur})"), "(*)");
                let rendu = jouer(&db, langage, &requete);
                assert_eq!(rendu, [[Value::Int64(attendu)]], "{langage}\n{requete}");
            }
        }
    }
}

/// En Cypher, une longueur écrite donne la liste des relations du chemin, même s'il n'en a jamais
/// qu'une.
#[test]
fn sa_variable_est_une_liste_et_celle_d_un_saut_une_relation() {
    let db = base();
    for longueur in ["*1", "*1..1", "*1..2"] {
        for (requete, attendu) in [
            ("MATCH (a:A)-[r:R*]->(b)-[:T]->(c) RETURN size(r)", 1),
            ("MATCH (a:A)-[r:R*]->(b) RETURN size(r)", 1),
            ("MATCH (a:A)-[r:R*]->(b) UNWIND r AS x RETURN x.w", 5),
            ("MATCH p = (a:A)-[r:R*]->(b) RETURN size(r) + length(p)", 2),
        ] {
            let requete = requete.replace('*', longueur);
            let rendu = jouer(&db, "cypher", &requete);
            assert_eq!(rendu, [[Value::Int64(attendu)]], "{requete}");
        }
    }
    for (motif, liste) in [
        ("-[r:R]->", false),
        ("-[r:R*1]->", true),
        ("-[r:R*1..1]->", true),
        ("-[r:R*1..2]->", true),
        // Des propriétés, ou un `WHERE`, filtrent une relation : elle le reste.
        ("-[r:R*1..1 {w: 5}]->", false),
        ("-[r:R*1..1 WHERE r.w = 5]->", false),
    ] {
        for suite in ["", "-[:T]->(c)"] {
            let requete = format!("MATCH (a:A){motif}(b){suite} RETURN r");
            let rendu = jouer(&db, "cypher", &requete);
            let [ligne] = rendu.as_slice() else {
                panic!("{requete}\n{rendu:?}");
            };
            let obtenu = matches!(ligne[0], Value::List(_));
            assert_eq!(obtenu, liste, "{requete}\n{ligne:?}");
        }
    }
    let plan = |motif: &str| {
        let requete = format!("EXPLAIN MATCH (a:A){motif}(b) RETURN b.id");
        format!("{:?}", jouer(&db, "cypher", &requete))
    };
    assert!(plan("-[r:R*1..1]->").contains("[:R*1]"));
    // Sans variable, c'est un saut.
    assert!(plan("-[:R*1..1]->").contains("[:R]"));
}

/// En GQL, elle reste la relation : ses propriétés s'y lisent et s'y agrègent.
#[test]
fn en_gql_sa_variable_reste_la_relation() {
    let db = base();
    for (requete, attendu) in [
        ("MATCH (a:A)-[e:R*1..1]->(b)-[:T]->(c) RETURN e.w", 5),
        ("MATCH (a)-[e:R*1..1]->(b)-[:T]->(c) RETURN sum(e.w)", 12),
    ] {
        let rendu = jouer(&db, "gql", requete);
        assert_eq!(rendu, [[Value::Int64(attendu)]], "{requete}");
    }
}
