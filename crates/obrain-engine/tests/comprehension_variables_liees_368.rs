//! #368 — une compréhension de motif liée dehors par DEUX variables ne doit
//! jamais rendre de ligne FAUSSE.
//!
//! Au départ, la seconde variable liée dehors était traitée comme un nouveau
//! nœud libre : `MATCH (a:Note), (b:Note) WHERE size([(a)-[:LINKS]->(t:Tag)<-[:LINKS]-(b) | t.name]) > 0`
//! rendait `(n5, n1)`, `(n5, n2)`… alors que `n1` n'a aucun lien. La forme a
//! ensuite été refusée. Depuis #525, le motif part de toutes les variables que
//! la ligne lui donne : la requête rend les seuls couples reliés.
//!
//! ```bash
//! cargo test -p obrain-engine --features cypher --test comprehension_variables_liees_368
//! ```
#![cfg(feature = "cypher")]

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

/// `n4` et `n5` partagent le `Tag` `x` ; `n3` a le sien.
fn base() -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    db.session()
        .execute_cypher(
            "CREATE (:Note {id: 'n1'}), (:Note {id: 'n2'}), \
                    (:Note {id: 'n3'})-[:LINKS]->(:Tag {name: 'y'}), \
                    (:Note {id: 'n4'})-[:LINKS]->(x:Tag {name: 'x'}), \
                    (:Note {id: 'n5'})-[:LINKS]->(x)",
        )
        .unwrap();
    db
}

/// Les lignes de `requete`, triées, chaque valeur en texte.
fn lignes(requete: &str) -> Vec<String> {
    let resultat = base()
        .execute_cypher(requete)
        .unwrap_or_else(|e| panic!("{requete}\n{e}"));
    let texte = |valeur: &Value| match valeur {
        Value::String(s) => s.to_string(),
        autre => autre.to_string(),
    };
    let mut lignes: Vec<String> = (resultat.rows.iter())
        .map(|ligne| ligne.iter().map(texte).collect::<Vec<_>>().join(" "))
        .collect();
    lignes.sort();
    lignes
}

/// La requête de l'issue : a ET b sont liés dehors.
#[test]
fn deux_variables_liees_dehors_ne_rendent_que_les_couples_relies() {
    assert_eq!(
        lignes(
            "MATCH (a:Note), (b:Note) \
             WHERE size([(a)-[:LINKS]->(t:Tag)<-[:LINKS]-(b) | t.name]) > 0 \
             RETURN a.id, b.id"
        ),
        ["n4 n5", "n5 n4"]
    );
}

/// Quelle que soit la place des nœuds liés dans le motif : au milieu et au
/// bout, ou au départ et au milieu.
#[test]
fn la_place_des_noeuds_lies_ne_change_rien() {
    assert_eq!(
        lignes(
            "MATCH (a:Note), (t:Tag) \
             WHERE size([(b:Note)-[:LINKS]->(t)<-[:LINKS]-(a) | b.id]) > 0 RETURN a.id, t.name"
        ),
        ["n4 x", "n5 x"]
    );
    assert_eq!(
        lignes(
            "MATCH (a:Note), (t:Tag) \
             RETURN a.id, t.name, [(a)-[:LINKS]->(t)<-[:LINKS]-(b:Note) | b.id] AS l"
        ),
        [
            "n1 x []",
            "n1 y []",
            "n2 x []",
            "n2 y []",
            "n3 x []",
            "n3 y []",
            "n4 x [n5]",
            "n4 y []",
            "n5 x [n4]",
            "n5 y []"
        ]
    );
}

/// Témoin : `b` NON lié dehors est un nœud libre du motif (#355 ne doit pas la
/// casser). `n3`, seule sur son `Tag`, n'est pas sa propre voisine : un motif ne
/// passe pas deux fois par la même relation.
#[test]
fn b_non_lie_dehors_reste_correct() {
    assert_eq!(
        lignes(
            "MATCH (a:Note) \
             WHERE size([(a)-[:LINKS]->(t:Tag)<-[:LINKS]-(b:Note) | t.name]) > 0 \
             RETURN a.id"
        ),
        ["n4", "n5"]
    );
}

/// Témoin : une seule variable liée dehors (cas #355 ancrage non premier).
#[test]
fn une_variable_liee_dehors_reste_correcte() {
    assert_eq!(
        lignes(
            "MATCH (b:Note) \
             WHERE size([(a:Note)-[:LINKS]->(t:Tag)<-[:LINKS]-(b) | t.name]) > 0 \
             RETURN b.id"
        ),
        ["n4", "n5"]
    );
}
