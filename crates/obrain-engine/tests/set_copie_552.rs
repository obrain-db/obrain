//! `SET b = a` copie les propriétés de `a`, et `SET` accepte une carte calculée (obrain#552).
//!
//! Un nœud voyage dans la requête sous son identifiant. `SET b = a` recevait donc un entier, pas
//! une carte, et n'écrivait rien, sans erreur. Une carte dont une valeur se calcule était
//! refusée.
#![cfg(all(feature = "cypher", feature = "gql"))]

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use obrain_common::types::{PropertyKey, Value};
use obrain_engine::ObrainDB;

fn jouer(db: &ObrainDB, langage: &str, requete: &str) -> Result<Vec<Vec<Value>>, String> {
    let carte = BTreeMap::from([
        (PropertyKey::new("p"), Value::Int64(8)),
        (PropertyKey::new("n"), Value::Null),
    ]);
    let parametres = HashMap::from([("carte".to_string(), Value::Map(Arc::new(carte)))]);
    let rendu = db
        .session()
        .execute_language(requete, langage, Some(parametres));
    rendu.map(|r| r.rows).map_err(|e| e.to_string())
}

/// Les propriétés de l'entité que rend `lecture`, écrites `clé=valeur` et triées par clé.
fn proprietes(db: &ObrainDB, langage: &str, lecture: &str) -> String {
    let lignes = jouer(db, langage, lecture).unwrap();
    let Value::Map(champs) = &lignes[0][0] else {
        panic!("{lecture} : {lignes:?}");
    };
    (champs.iter())
        .filter(|(cle, _)| !cle.as_str().starts_with('_'))
        .map(|(cle, valeur)| format!("{}={valeur}", cle.as_str()))
        .collect::<Vec<_>>()
        .join(" ")
}

const BASE: &str = "CREATE (:A {k: 1, nom: 'x'})-[:R {w: 5}]->(:B {garde: true, k: 0})";

/// Joue `ecriture` sur une base neuve, dans les deux langages, et compare l'entité de `lecture`.
fn verifier(cas: &[(&str, &str, &str)]) {
    for (ecriture, lecture, attendues) in cas {
        for langage in ["cypher", "gql"] {
            let db = ObrainDB::new_in_memory();
            jouer(&db, langage, BASE).unwrap();
            jouer(&db, langage, ecriture)
                .unwrap_or_else(|e| panic!("{langage} : {ecriture} : {e}"));
            let lues = proprietes(&db, langage, lecture);
            assert_eq!(&lues, attendues, "{langage} : {ecriture}");
        }
    }
}

#[test]
fn set_copie_les_proprietes_d_une_entite() {
    let b = "MATCH (b:B) RETURN b";
    let r = "MATCH ()-[r:R]->() RETURN r";
    verifier(&[
        ("MATCH (a:A), (b:B) SET b = a", b, "k=1 nom=x"),
        ("MATCH (a:A), (b:B) SET b += a", b, "garde=true k=1 nom=x"),
        ("MATCH (a:A)-[r:R]->(b:B) SET b = r", b, "w=5"),
        (
            "MATCH (a:A)-[r:R]->(b:B) SET b += r",
            b,
            "garde=true k=0 w=5",
        ),
        ("MATCH (a:A)-[r:R]->(b:B) SET r = a", r, "k=1 nom=x"),
        (
            "MATCH (a:A)-[r:R]->(b:B) SET r += b",
            r,
            "garde=true k=0 w=5",
        ),
        // Lue avant d'être effacée.
        ("MATCH (b:B) SET b = b", b, "garde=true k=0"),
        // Renommée, déroulée d'une liste.
        (
            "MATCH (a:A), (b:B) WITH a AS x, b SET b = x",
            b,
            "k=1 nom=x",
        ),
        (
            "MATCH (a:A), (b:B) WITH collect(a) AS xs, b UNWIND xs AS x SET b = x",
            b,
            "k=1 nom=x",
        ),
        // La source ne change pas.
        (
            "MATCH (a:A), (b:B) SET b = a",
            "MATCH (a:A) RETURN a",
            "k=1 nom=x",
        ),
        // Rien à copier.
        (
            "MATCH (b:B) OPTIONAL MATCH (b)-[:R]->(z) SET b += z",
            b,
            "garde=true k=0",
        ),
    ]);
}

#[test]
fn set_accepte_une_carte_calculee() {
    let b = "MATCH (b:B) RETURN b";
    verifier(&[
        (
            "MATCH (b:B) SET b += {k: b.k + 1, n: 1 + 1}",
            b,
            "garde=true k=1 n=2",
        ),
        (
            "MATCH (b:B) SET b = {n: b.k + 5, c: toUpper('x')}",
            b,
            "c=X n=5",
        ),
        (
            "MATCH (a:A), (b:B) SET b += {k: a.k * 10, de: a.nom}",
            b,
            "de=x garde=true k=10",
        ),
        (
            "MATCH ()-[r:R]->(b:B) SET b += {t: type(r)}",
            b,
            "garde=true k=0 t=R",
        ),
        ("MATCH (b:B) SET b += $carte", b, "garde=true k=0 p=8"),
        (
            "MATCH (a:A), (b:B) SET b += properties(a)",
            b,
            "garde=true k=1 nom=x",
        ),
        // Une valeur NULL retire la clé, qu'elle soit écrite ou calculée.
        ("MATCH (b:B) SET b += {garde: null, x: 1}", b, "k=0 x=1"),
        (
            "MATCH (b:B) SET b += {garde: b.absente, x: 1}",
            b,
            "k=0 x=1",
        ),
        // Les valeurs se lisent toutes avant la première écriture.
        (
            "MATCH (b:B) SET b += {k: 7, avant: b.k}",
            b,
            "avant=0 garde=true k=7",
        ),
        // Une carte dans une propriété.
        (
            "MATCH (b:B) SET b.m = {a: b.k + 1}",
            b,
            "garde=true k=0 m={a: 1}",
        ),
        (
            "CREATE (:C {m: {a: 1 + 1}})",
            "MATCH (c:C) RETURN c",
            "m={a: 2}",
        ),
        (
            "UNWIND [3] AS x CREATE (:C {m: {a: x, l: [x, x + 1]}})",
            "MATCH (c:C) RETURN c",
            "m={a: 3, l: [3, 4]}",
        ),
        (
            "MERGE (c:C {id: 1}) ON CREATE SET c.m = {a: 1 + 1}",
            "MATCH (c:C) RETURN c",
            "id=1 m={a: 2}",
        ),
    ]);
    // Une projection de carte n'existe qu'en Cypher.
    let db = ObrainDB::new_in_memory();
    jouer(&db, "cypher", BASE).unwrap();
    jouer(
        &db,
        "cypher",
        "MATCH (a:A), (b:B) SET b += a {.nom, .absente, z: a.k + 1}",
    )
    .unwrap();
    assert_eq!(proprietes(&db, "cypher", b), "garde=true k=0 nom=x z=2");
}

/// Une clause écrit ses éléments dans l'ordre : le second lit et complète la copie.
#[test]
fn la_suite_de_la_clause_lit_la_copie() {
    let db = ObrainDB::new_in_memory();
    jouer(&db, "cypher", BASE).unwrap();
    let ecriture = "MATCH (a:A), (b:B) SET b = a, b.k = b.k + 1, b += {n: b.k}";
    jouer(&db, "cypher", ecriture).unwrap();
    let lues = proprietes(&db, "cypher", "MATCH (b:B) RETURN b");
    assert_eq!(lues, "k=2 n=2 nom=x");
}

/// Ce qui n'est ni une carte ni une entité ne se copie pas : une erreur, et rien n'est écrit.
#[test]
fn set_refuse_ce_qui_n_est_pas_une_carte() {
    let db = ObrainDB::new_in_memory();
    jouer(&db, "cypher", BASE).unwrap();
    for langage in ["cypher", "gql"] {
        for ecriture in [
            "MATCH (b:B) SET b = 5",
            "MATCH (b:B) SET b += [1, 2]",
            "MATCH (a:A), (b:B) SET b += a.k",
            "MATCH (a:A), (b:B) WITH collect(a) AS xs, b SET b = xs[0]",
        ] {
            let rendu = jouer(&db, langage, ecriture);
            assert!(rendu.is_err(), "{langage} : {ecriture} : {rendu:?}");
        }
        let lues = proprietes(&db, langage, "MATCH (b:B) RETURN b");
        assert_eq!(lues, "garde=true k=0", "{langage}");
    }
}
