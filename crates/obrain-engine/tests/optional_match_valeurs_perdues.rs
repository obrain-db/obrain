//! Une valeur portée à travers un `OPTIONAL MATCH` ressortait NULL.
//!
//! Trois familles, une même zone — la copie des lignes par la jointure externe :
//!
//! - un **agrégat** (`WITH a, count(*) AS c`) ou la **longueur d'un chemin
//!   nommé** : leur colonne est typée (`Int64`), la sortie de la jointure est
//!   déclarée `Any`, et la copie typée poussait l'entier dans un vecteur
//!   générique par `push_int64`, qui l'ignorait. La colonne restait vide ;
//! - une **expression sur une propriété de relation** (`r.c * 2`) : l'identifiant
//!   d'arête était recopié comme un entier générique, et lu ensuite comme un
//!   identifiant de NŒUD — la cause d'obrain-db/obrain#184, corrigée alors pour
//!   la seule semi-jointure d'`EXISTS`.
//!
//! Chaque cas échoue sur `main` avant correctif (NULL à la place de la valeur).
//!
//! ```bash
//! cargo test -p obrain-engine --features cypher --test optional_match_valeurs_perdues
//! ```
#![cfg(feature = "cypher")]

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

const LANGAGES: [&str; 2] = ["cypher", "gql"];

fn lignes(db: &ObrainDB, langage: &str, requete: &str) -> Vec<Vec<Value>> {
    let mut r = db
        .session()
        .execute_language(requete, langage, None)
        .unwrap_or_else(|e| panic!("[{langage}] {requete}\n{e}"))
        .rows;
    r.sort_by_key(|l| format!("{l:?}"));
    r
}

fn i(v: i64) -> Value {
    Value::Int64(v)
}

fn s(texte: &str) -> Value {
    Value::String(texte.into())
}

/// a1 -R-> b2 -S-> c9 ; a3 sans arête.
fn base_chemins() -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    db.session()
        .execute_cypher(
            "CREATE (a:A {id: 1})-[:R]->(b:B {id: 2}), (:A {id: 3}), (b)-[:S]->(:C {id: 9})",
        )
        .unwrap();
    db
}

/// a -R{c:0.85}-> b (b a une sortie S), a -R{c:0.5}-> c (c a une sortie S),
/// a -R{c:0.2}-> d (d n'a pas de sortie S) — la base du test de #184.
fn base_relations() -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    db.session()
        .execute_cypher(
            "CREATE (a:X {k: 'a'})-[:R {c: 0.85}]->(b:X {k: 'b'}), \
             (a)-[:R {c: 0.5}]->(c:X {k: 'c'}), (a)-[:R {c: 0.2}]->(d:X {k: 'd'}), \
             (b)-[:S {w: 7}]->(:Y {n: 1}), (c)-[:S {w: 8}]->(:Y {n: 2})",
        )
        .unwrap();
    db
}

#[test]
fn un_agregat_porte_a_travers_optional_match_garde_sa_valeur() {
    let db = base_chemins();
    for langage in LANGAGES {
        assert_eq!(
            lignes(
                &db,
                langage,
                "MATCH (a:A) WITH a, count(*) AS c \
                 OPTIONAL MATCH (a)-[:R]->(b) RETURN a.id, c, b.id"
            ),
            vec![vec![i(1), i(1), i(2)], vec![i(3), i(1), Value::Null]],
            "[{langage}] count(*)"
        );
        assert_eq!(
            lignes(
                &db,
                langage,
                "MATCH (a:A) WITH count(a) AS total \
                 OPTIONAL MATCH (b:B)-[:S]->(c) RETURN total, c.id"
            ),
            vec![vec![i(2), i(9)]],
            "[{langage}] count(a) sans clé de groupe"
        );
    }
}

#[test]
fn la_longueur_d_un_chemin_survit_a_optional_match() {
    let db = base_chemins();
    for langage in LANGAGES {
        // Chemin lié AVANT l'OPTIONAL.
        assert_eq!(
            lignes(
                &db,
                langage,
                "MATCH p = (a:A)-[:R]->(b) OPTIONAL MATCH (b)-[:S]->(c) RETURN length(p), c.id"
            ),
            vec![vec![i(1), i(9)]],
            "[{langage}] chemin externe"
        );
        // Chemin lié PAR l'OPTIONAL, saut simple puis longueur variable.
        assert_eq!(
            lignes(
                &db,
                langage,
                "MATCH (a:A) OPTIONAL MATCH p = (a)-[:R]->(b) RETURN a.id, b.id, length(p)"
            ),
            vec![vec![i(1), i(2), i(1)], vec![i(3), Value::Null, Value::Null]],
            "[{langage}] chemin optionnel"
        );
        assert_eq!(
            lignes(
                &db,
                langage,
                "MATCH (a:A) OPTIONAL MATCH p = (a)-[:R|S*1..2]->(c:C) RETURN a.id, c.id, length(p)"
            ),
            vec![vec![i(1), i(9), i(2)], vec![i(3), Value::Null, Value::Null]],
            "[{langage}] chemin optionnel de longueur variable"
        );
    }
}

#[test]
fn expression_sur_propriete_de_relation_apres_optional_match() {
    let db = base_relations();
    for langage in LANGAGES {
        // Relation liée AVANT l'OPTIONAL.
        assert_eq!(
            lignes(
                &db,
                langage,
                "MATCH (a:X {k: 'a'})-[r:R]->(x:X) OPTIONAL MATCH (x)-[:S]->(y:Y) \
                 RETURN x.k, r.c * 2, y.n"
            ),
            vec![
                vec![s("b"), Value::Float64(1.7), i(1)],
                vec![s("c"), Value::Float64(1.0), i(2)],
                vec![s("d"), Value::Float64(0.4), Value::Null],
            ],
            "[{langage}] relation externe"
        );
        // Relation liée PAR l'OPTIONAL.
        assert_eq!(
            lignes(
                &db,
                langage,
                "MATCH (x:X) OPTIONAL MATCH (x)-[t:S]->(y:Y) RETURN x.k, t.w + 1"
            ),
            vec![
                vec![s("a"), Value::Null],
                vec![s("b"), i(8)],
                vec![s("c"), i(9)],
                vec![s("d"), Value::Null],
            ],
            "[{langage}] relation optionnelle"
        );
        // Un filtre sur l'expression ne perd plus ses lignes.
        assert_eq!(
            lignes(
                &db,
                langage,
                "MATCH (a:X {k: 'a'})-[r:R]->(x:X) OPTIONAL MATCH (x)-[:S]->(y:Y) \
                 WITH x, r, y WHERE r.c * 2 > 0.9 RETURN x.k"
            ),
            vec![vec![s("b")], vec![s("c")]],
            "[{langage}] filtre sur l'expression"
        );
        // La propriété brute, elle, était déjà juste : elle le reste.
        assert_eq!(
            lignes(
                &db,
                langage,
                "MATCH (a:X {k: 'a'})-[r:R]->(x:X) OPTIONAL MATCH (x)-[t:S]->(y:Y) \
                 RETURN x.k, r.c, t.w"
            ),
            vec![
                vec![s("b"), Value::Float64(0.85), i(7)],
                vec![s("c"), Value::Float64(0.5), i(8)],
                vec![s("d"), Value::Float64(0.2), Value::Null],
            ],
            "[{langage}] propriétés brutes"
        );
    }
}
