//! Une requête à paramètres respecte les contraintes de la base (obrain#559).
//!
//! `execute_with_params` et ses variantes bâtissaient leur propre planificateur, sans le
//! catalogue : `UNIQUE`, `NODE KEY` et `NOT NULL` laissaient tout passer, sans erreur.
#![cfg(all(feature = "cypher", feature = "gql"))]

use std::collections::HashMap;

use obrain_common::types::Value;
use obrain_engine::{ObrainDB, Session};

const DEPART: &[&str] = &[
    "CREATE CONSTRAINT code_unique FOR (t:T) REQUIRE t.code IS UNIQUE",
    "CREATE CONSTRAINT nom_present FOR (t:T) REQUIRE t.nom IS NOT NULL",
    "CREATE CONSTRAINT cle FOR (k:K) REQUIRE (k.a, k.b) IS NODE KEY",
    "CREATE (:T {nom: 'a', code: 1}), (:T {nom: 'b', code: 2}), (:K {a: 1, b: 1}), (:X {code: 1})",
];

fn base() -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    for ecriture in DEPART {
        db.session().execute_cypher(ecriture).unwrap();
    }
    db
}

fn parametres() -> HashMap<String, Value> {
    HashMap::from([
        ("un".to_string(), Value::Int64(1)),
        ("neuf".to_string(), Value::Int64(9)),
    ])
}

/// Le graphe entier : les étiquettes et les propriétés de chaque nœud, triés.
fn graphe(session: &Session) -> Vec<String> {
    let lecture = "MATCH (n) RETURN labels(n), properties(n)";
    let lignes = session.execute_cypher(lecture).unwrap().rows;
    let mut noeuds: Vec<String> = lignes.iter().map(|l| format!("{l:?}")).collect();
    noeuds.sort();
    noeuds
}

/// Chaque écriture, et si une contrainte la refuse. `$un` et `$neuf` valent 1 et 9.
const ECRITURES: &[(&str, bool)] = &[
    ("CREATE (:T {nom: 'c', code: $neuf})", false),
    ("CREATE (:T {nom: 'c', code: $un})", true),
    ("CREATE (:T {code: $neuf})", true),
    ("CREATE (:K {a: $un, b: $neuf})", false),
    ("CREATE (:K {a: $un, b: $un})", true),
    ("CREATE (:K {a: $neuf})", true),
    ("MERGE (t:T {nom: 'c'}) ON CREATE SET t.code = $neuf", false),
    ("MERGE (t:T {nom: 'c'}) ON CREATE SET t.code = $un", true),
    ("MERGE (t:T {code: $neuf})", true),
    ("MERGE (t:T {nom: 'b'}) ON MATCH SET t.code = $un", true),
    ("MATCH (t:T {nom: 'b'}) SET t.code = $neuf", false),
    ("MATCH (t:T {nom: 'b'}) SET t.code = $un", true),
    ("MATCH (t:T {nom: 'b'}) SET t += {code: $un}", true),
    ("MATCH (x:X {code: $un}) SET x:T", true),
    ("MATCH (x:X {code: $un}) SET x:Y", false),
    (
        "UNWIND [$neuf, 8, $un] AS c CREATE (:T {nom: 'c', code: c})",
        true,
    ),
];

#[test]
fn des_parametres_ne_levent_pas_les_contraintes() {
    for langage in ["cypher", "gql"] {
        for (ecriture, refusee) in ECRITURES {
            // La même écriture, ses valeurs dans le texte.
            let en_clair = ecriture.replace("$un", "1").replace("$neuf", "9");
            let temoin = base();
            let rendu = temoin.session().execute_language(&en_clair, langage, None);
            assert_eq!(
                rendu.is_err(),
                *refusee,
                "{langage} : {en_clair} : {rendu:?}"
            );
            let attendu = graphe(&temoin.session());

            // Des paramètres qu'elle lit, ou qu'elle ignore.
            for texte in [*ecriture, en_clair.as_str()] {
                let db = base();
                let rendu = (db.session()).execute_language(texte, langage, Some(parametres()));
                assert_eq!(rendu.is_err(), *refusee, "{langage} : {texte} : {rendu:?}");
                assert_eq!(graphe(&db.session()), attendu, "{langage} : {texte}");
            }
        }
    }
}

/// Dans une transaction ouverte par l'appelant aussi, et les autres écritures passent. Un nœud
/// refusé y reste, vide : c'est un autre défaut (obrain#560), que cette lecture laisse de côté.
#[test]
fn une_transaction_explicite_respecte_les_contraintes() {
    let db = base();
    let mut session = db.session();
    session.begin_transaction().unwrap();
    for (ecriture, refusee) in [
        ("CREATE (:T {nom: 'c', code: $neuf})", false),
        ("CREATE (:T {nom: 'd', code: $neuf})", true),
        ("CREATE (:T {code: 7})", true),
        ("MATCH (t:T {code: $neuf}) SET t.vu = true", false),
    ] {
        let rendu = session.execute_with_params(ecriture, parametres());
        assert_eq!(rendu.is_err(), refusee, "{ecriture} : {rendu:?}");
    }
    session.commit().unwrap();
    let lecture = "MATCH (t:T) WHERE t.code IS NOT NULL RETURN t.code ORDER BY t.code";
    let codes = db.session().execute(lecture).unwrap().rows;
    assert_eq!(
        codes,
        [[Value::Int64(1)], [Value::Int64(2)], [Value::Int64(9)]]
    );
}

/// Une procédure stockée écrit sous les mêmes contraintes. Appelée avec des paramètres, elle
/// est trouvée, et une écriture refusée au milieu de son corps n'en laisse rien.
#[test]
fn une_procedure_stockee_respecte_les_contraintes() {
    let db = base();
    let session = db.session();
    for procedure in [
        "CREATE PROCEDURE creer(c INT) RETURNS (n INT) AS \
         { CREATE (t:T {nom: 'p', code: $c}) RETURN t.code AS n }",
        "CREATE PROCEDURE creer_trois(c INT) RETURNS (n INT) AS \
         { UNWIND [7, 8, $c] AS x CREATE (t:T {nom: 'p', code: x}) RETURN t.code AS n }",
    ] {
        session.execute(procedure).unwrap();
    }
    let depart = graphe(&session);
    for langage in ["gql", "cypher"] {
        for (appel, code) in [("CALL creer(1)", None), ("CALL creer_trois(1)", None)]
            .into_iter()
            .chain([
                ("CALL creer($un)", Some(1)),
                ("CALL creer_trois($un)", Some(1)),
            ])
        {
            let rendu = session.execute_language(appel, langage, code.map(|_| parametres()));
            assert!(rendu.is_err(), "{langage} : {appel} : {rendu:?}");
            assert_eq!(graphe(&session), depart, "{langage} : {appel}");
        }
    }
    let rendu = session.execute_with_params("CALL creer($neuf)", parametres());
    assert_eq!(rendu.unwrap().rows, [[Value::Int64(9)]]);
    let rendu = session.execute("MATCH (t:T {code: 9}) RETURN count(t)");
    assert_eq!(rendu.unwrap().rows, [[Value::Int64(1)]]);
}

/// Gremlin et GraphQL écrivent en plusieurs temps : un refus n'en laisse rien.
#[cfg(all(feature = "gremlin", feature = "graphql"))]
#[test]
fn gremlin_et_graphql_respectent_les_contraintes() {
    let db = base();
    let session = db.session();
    let depart = graphe(&session);
    for (langage, ecriture) in [
        (
            "gremlin",
            "g.addV('T').property('nom', 'c').property('code', 1)",
        ),
        ("gremlin", "g.V().has('nom', 'b').property('code', 1)"),
        (
            "graphql",
            "mutation { createT(nom: \"c\", code: 1) { code } }",
        ),
    ] {
        for parametres in [None, Some(parametres())] {
            let rendu = session.execute_language(ecriture, langage, parametres.clone());
            assert!(
                rendu.is_err(),
                "{langage} : {ecriture}, {parametres:?} : {rendu:?}"
            );
            assert_eq!(
                graphe(&session),
                depart,
                "{langage} : {ecriture}, {parametres:?}"
            );
        }
    }
}

/// GraphQL sur RDF passe par le même câblage : il lit la même chose avec des paramètres.
#[cfg(all(feature = "graphql", feature = "rdf", feature = "sparql"))]
#[test]
fn graphql_sur_rdf_lit_la_meme_chose_avec_des_parametres() {
    let db = ObrainDB::new_in_memory();
    let session = db.session();
    let ecriture = "INSERT DATA { <http://example.org/a> a <http://example.org/Person> ; \
                    <http://example.org/name> \"Alix\" }";
    session.execute_sparql(ecriture).unwrap();
    let lire =
        |parametres| session.execute_language("{ person { name } }", "graphql-rdf", parametres);
    let temoin = lire(None).unwrap();
    assert_eq!(temoin.rows.len(), 1, "{:?}", temoin.rows);
    let rendu = lire(Some(parametres())).unwrap();
    assert_eq!((rendu.columns, rendu.rows), (temoin.columns, temoin.rows));
}
