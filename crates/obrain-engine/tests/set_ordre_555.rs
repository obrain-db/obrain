//! En GQL, `SET` joue ses éléments dans l'ordre du texte (obrain#555).
//!
//! L'analyseur les triait en trois listes : propriétés, cartes, étiquettes. `SET t = {a: 1},
//! t.b = 2` écrivait donc `b`, puis l'effaçait. Il gardait aussi les accents graves d'un nom.
#![cfg(all(feature = "cypher", feature = "gql"))]

use std::collections::{BTreeMap, HashMap};

use obrain_common::types::{PropertyKey, Value};
use obrain_engine::ObrainDB;

/// Les propriétés et les étiquettes de `(t:T)`, triées.
fn etat(db: &ObrainDB) -> String {
    let lecture = "MATCH (t:T) RETURN properties(t), labels(t)";
    let lignes = db.session().execute_cypher(lecture).unwrap().rows;
    let [Value::Map(carte), Value::List(etiquettes)] = lignes[0].as_slice() else {
        panic!("{lignes:?}");
    };
    let proprietes = carte.iter().map(|(cle, v)| format!("{}={v}", cle.as_str()));
    let etiquettes = etiquettes
        .iter()
        .map(|e| format!(":{}", e.as_str().unwrap()));
    let mut tout: Vec<String> = proprietes.chain(etiquettes).collect();
    tout.sort();
    tout.join(" ")
}

/// Joue des écritures sur `(:T {a: 1})`, dans les deux langages.
fn verifier(cas: &[(&str, &str)]) {
    for (ecriture, attendu) in cas {
        for langage in ["cypher", "gql"] {
            let db = ObrainDB::new_in_memory();
            let session = db.session();
            session.execute_cypher("CREATE (:T {a: 1})").unwrap();
            (session.execute_language(ecriture, langage, None))
                .unwrap_or_else(|e| panic!("{langage} : {ecriture} : {e}"));
            assert_eq!(&etat(&db), attendu, "{langage} : {ecriture}");
        }
    }
}

const ECRITURES: &[(&str, &str)] = &[
    ("SET t = {b: 2}, t.c = 3", ":T b=2 c=3"),
    ("SET t.c = 3, t = {b: 2}", ":T b=2"),
    ("SET t += {a: 5}, t.a = t.a + 1", ":T a=6"),
    ("SET t.a = t.a + 1, t += {a: 5}", ":T a=5"),
    (
        "SET t += {b: t.a}, t.a = 9, t += {c: t.a}",
        ":T a=9 b=1 c=9",
    ),
    ("SET t:Vu, t.n = size(labels(t))", ":T :Vu a=1 n=2"),
    ("SET t.n = size(labels(t)), t:Vu", ":T :Vu a=1 n=1"),
    ("SET t:Vu:Lu, t = {}", ":Lu :T :Vu"),
];

#[test]
fn set_ecrit_dans_l_ordre_du_texte() {
    let cas: Vec<(String, &str)> = (ECRITURES.iter())
        .map(|(set, attendu)| (format!("MATCH (t:T) {set}"), *attendu))
        .collect();
    let cas: Vec<(&str, &str)> = cas.iter().map(|(e, a)| (e.as_str(), *a)).collect();
    verifier(&cas);
}

#[test]
fn foreach_ecrit_aussi_les_cartes_et_les_etiquettes() {
    let cas: Vec<(String, &str)> = (ECRITURES.iter())
        .map(|(set, attendu)| (format!("MATCH (t:T) FOREACH (i IN [1] | {set})"), *attendu))
        .collect();
    let cas: Vec<(&str, &str)> = cas.iter().map(|(e, a)| (e.as_str(), *a)).collect();
    verifier(&cas);
}

/// Un nom entre accents graves s'écrit sans eux : `t.`b c`` relit ce que `SET` a écrit.
#[test]
fn un_nom_entre_accents_graves_s_ecrit_sans_eux() {
    verifier(&[
        ("MATCH (t:T) SET t.`b c` = 2, t:`V u`", ":T :V u a=1 b c=2"),
        ("MATCH (`le t`:T) SET `le t`.b = `le t`.a", ":T a=1 b=1"),
        (
            "MATCH (t:T) SET t.`b c` = 2 SET t.d = t.`b c`",
            ":T a=1 b c=2 d=2",
        ),
        (
            "MATCH (t:T) SET t.`b c` = 2, t:`V u` REMOVE t.`b c`, t:`V u`",
            ":T a=1",
        ),
        ("MATCH (`le t`:T) REMOVE `le t`.`a`", ":T"),
    ]);
}

/// Une clé écrite avec ses accents par une version d'avant se retire par un paramètre.
#[test]
fn une_ancienne_cle_a_accents_se_retire() {
    let db = ObrainDB::new_in_memory();
    let session = db.session();
    let carte = |valeur: Value| {
        let entrees = BTreeMap::from([(PropertyKey::new("`b c`"), valeur)]);
        HashMap::from([("m".to_string(), Value::Map(entrees.into()))])
    };
    session
        .execute_with_params("INSERT (:T {a: 1})", carte(Value::Null))
        .unwrap();
    let ecriture = "MATCH (t:T) SET t += $m";
    session
        .execute_with_params(ecriture, carte(Value::Int64(2)))
        .unwrap();
    assert_eq!(etat(&db), ":T `b c`=2 a=1");
    session
        .execute_with_params(ecriture, carte(Value::Null))
        .unwrap();
    assert_eq!(etat(&db), ":T a=1");
}

/// Un élément mal écrit est refusé, avec un message qui dit ce qui manque.
#[test]
fn un_element_mal_ecrit_est_refuse() {
    let db = ObrainDB::new_in_memory();
    db.session().execute_cypher("CREATE (:T {a: 1})").unwrap();
    for (ecriture, message) in [
        ("SET 5 = 1", "Expected variable name in SET"),
        ("SET t", "Expected '.', ':', '=', or '+='"),
        ("SET t.5 = 1", "Expected"),
        ("SET t:5", "Expected label name after colon in SET"),
        ("SET t.a", "Expected"),
        ("SET t + 1", "Expected"),
        ("SET t.a = 1,", "Expected variable name in SET"),
        ("REMOVE t:5", "Expected label name after colon in REMOVE"),
    ] {
        let requete = format!("MATCH (t:T) {ecriture}");
        let erreur = db
            .session()
            .execute(&requete)
            .expect_err(&requete)
            .to_string();
        assert!(erreur.contains(message), "{requete} : {erreur}");
    }
    assert_eq!(etat(&db), ":T a=1");
}
