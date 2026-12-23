//! `RETURN a, count(*)` rend un nœud, avec ou sans alias (obrain#543).
//!
//! Un nœud voyage dans la requête sous son identifiant ; c'est l'opérateur `Return` qui en
//! fait un nœud. Sans aucun alias, l'agrégat finissait le plan : la colonne `a` portait
//! l'identifiant interne.
//!
//! Chaque requête est jouée en Cypher et en GQL, et comparée à la même avec des alias.
#![cfg(all(feature = "cypher", feature = "gql"))]

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

fn jouer(db: &ObrainDB, langage: &str, requete: &str) -> (Vec<String>, Vec<Vec<Value>>) {
    let rendu = db.session().execute_language(requete, langage, None);
    let rendu = rendu.unwrap_or_else(|e| panic!("{langage} : {requete} : {e}"));
    (rendu.columns, rendu.rows)
}

fn est_une_entite(valeur: &Value) -> bool {
    matches!(valeur, Value::Map(champs) if champs.keys().any(|cle| cle.as_str() == "_id"))
}

#[test]
fn sans_alias_les_memes_valeurs_qu_avec() {
    let db = ObrainDB::new_in_memory();
    db.session()
        .execute_cypher(
            "CREATE (:P {k: 1, g: 'x'})-[:R {w: 5}]->(:P {k: 2, g: 'y'})\
             -[:R {w: 3}]->(:P {k: 3, g: 'x'})",
        )
        .unwrap();
    // (motif, colonnes sans alias, les mêmes avec, suite, colonnes qui sont des entités)
    let saut = "MATCH (a:P)-[r:R]->(b:P)";
    for (motif, nues, nommees, suite, entites) in [
        ("MATCH (a:P)", "a, count(*)", "a AS a, count(*) AS c", "", 1),
        (saut, "r, count(b)", "r AS r, count(b) AS c", "", 1),
        (
            saut,
            "a, r, count(b)",
            "a AS a, r AS r, count(b) AS c",
            "",
            2,
        ),
        (
            saut,
            "a.k, b, count(*)",
            "a.k AS k, b AS b, count(*) AS c",
            "",
            1,
        ),
        (saut, "max(b)", "max(b) AS m", "", 1),
        (saut, "a.k, min(r)", "a.k AS k, min(r) AS m", "", 1),
        (saut, "a.k, collect(b)", "a.k AS k, collect(b) AS bs", "", 0),
        (saut, "collect(r)", "collect(r) AS rs", "", 0),
        // Des valeurs seules.
        (
            "MATCH (a:P)",
            "a.g, count(*)",
            "a.g AS g, count(*) AS c",
            "",
            0,
        ),
        ("MATCH (a:P)", "count(a)", "count(a) AS c", "", 0),
        (
            "UNWIND [1, 1, 2] AS x",
            "x, count(*)",
            "x AS x, count(*) AS c",
            "",
            0,
        ),
        // Une clé de tri ne sort pas.
        (
            "MATCH (a:P)",
            "a, count(*)",
            "a AS a, count(*) AS c",
            "ORDER BY a.k DESC LIMIT 2",
            1,
        ),
    ] {
        for langage in ["cypher", "gql"] {
            let requete = format!("{motif} RETURN {nues} {suite}");
            let (colonnes, lignes) = jouer(&db, langage, &requete);
            let (_, attendues) = jouer(&db, langage, &format!("{motif} RETURN {nommees} {suite}"));
            assert_eq!(lignes, attendues, "{langage} : {requete}");
            assert_eq!(colonnes.len(), lignes[0].len(), "{langage} : {requete}");
            let trouvees = lignes[0].iter().filter(|v| est_une_entite(v)).count();
            assert_eq!(trouvees, entites, "{langage} : {requete} : {:?}", lignes[0]);
        }
    }
    // Les éléments d'une liste sont des entités aussi.
    let (_, lignes) = jouer(&db, "cypher", &format!("{saut} RETURN collect(b)"));
    let Value::List(elements) = &lignes[0][0] else {
        panic!("{lignes:?}");
    };
    assert!(elements.len() == 2 && elements.iter().all(est_une_entite));
    // Les noms des colonnes sont ceux d'avant.
    let (colonnes, _) = jouer(&db, "cypher", "MATCH (a:P) RETURN a, a.g, count(*)");
    assert_eq!(colonnes, ["a", "a.g", "count(...)"]);
}
