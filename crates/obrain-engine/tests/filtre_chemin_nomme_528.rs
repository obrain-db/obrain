//! Un filtre reste au-dessus de la clause qui lie ses variables (obrain#528).
//!
//! `length(p)` se lit dans la colonne `_path_length_p`. Le déplacement des filtres ne la
//! rattachait pas au chemin `p` : le filtre descendait sous l'`Expand` qui la pose, la
//! comparaison valait NULL, et la requête ne rendait rien.
#![cfg(all(feature = "cypher", feature = "gql"))]

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

/// Trois `:A`, dont deux reliés ; le premier chemin se prolonge d'une relation `:S`.
fn base() -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    db.session()
        .execute_cypher(
            "CREATE (:A {id: 1})-[:R]->(:B {x: 1})-[:S]->(:D {x: 7}), \
                    (:A {id: 2})-[:R]->(:B {x: 2}), (:A {id: 3}), (:C {x: 1})",
        )
        .unwrap();
    db
}

/// Chaque requête rend les lignes attendues (triées) dans les deux langages.
fn verifie(cas: &[(&str, &[&str])]) {
    let db = base();
    for (requete, attendu) in cas {
        for langage in ["cypher", "gql"] {
            let resultat = db.session().execute_language(requete, langage, None);
            let resultat = resultat.unwrap_or_else(|e| panic!("{langage} : {requete} : {e}"));
            let mut lignes: Vec<String> = (resultat.rows.iter())
                .map(|ligne| {
                    let valeurs: Vec<String> = ligne.iter().map(Value::to_string).collect();
                    valeurs.join(" ")
                })
                .collect();
            lignes.sort();
            assert_eq!(&lignes, attendu, "{langage} : {requete}");
        }
    }
}

#[test]
fn un_filtre_sur_la_longueur_garde_les_chemins_retenus() {
    verifie(&[
        (
            "MATCH p = (a:A)-[:R]->(b) WHERE length(p) = 1 RETURN a.id",
            &["1", "2"],
        ),
        (
            "MATCH p = (a:A)-[:R]->(b) WHERE length(p) = 2 RETURN a.id",
            &[],
        ),
        (
            "MATCH p = (a:A)-[:R]->(b) WHERE length(p) = a.id RETURN a.id",
            &["1"],
        ),
        (
            "MATCH p = (a:A)-[:R]->(b) WHERE length(p) = 1 AND a.id = 2 RETURN a.id",
            &["2"],
        ),
        (
            "MATCH p = (a:A)-[:R]->(b) WHERE NOT length(p) = 2 RETURN a.id",
            &["1", "2"],
        ),
        (
            "MATCH p = (a:A)-[:R]->(b) WHERE length(p) IN [1, 4] RETURN a.id",
            &["1", "2"],
        ),
        (
            "MATCH p = (a:A)-[*1..2]->(b) WHERE length(p) > 1 RETURN a.id",
            &["1"],
        ),
        (
            "MATCH p = (a:A)-[*1..2]->(b) WHERE length(p) >= 1 RETURN a.id",
            &["1", "1", "2"],
        ),
        (
            "MATCH p = (a:A)-[:R]->(b)-[:S]->(d) WHERE length(p) = 2 RETURN a.id",
            &["1"],
        ),
        (
            "MATCH p = (a:A)-[:R]->(b) WHERE length(p) = 1 RETURN count(*)",
            &["2"],
        ),
    ]);
}

#[test]
fn le_chemin_garde_sa_longueur_a_travers_un_with() {
    verifie(&[
        (
            "MATCH p = (a:A)-[:R]->(b) WITH p, a WHERE length(p) = a.id RETURN a.id",
            &["1"],
        ),
        (
            "MATCH p = (a:A)-[:R]->(b) WITH p AS q, a WHERE length(q) = a.id RETURN a.id",
            &["1"],
        ),
        (
            "MATCH p = (a:A)-[*1..2]->(b) WITH a, length(p) AS l WHERE l = 2 RETURN a.id, l",
            &["1 2"],
        ),
    ]);
}

#[test]
fn chaque_motif_garde_le_filtre_de_son_chemin() {
    verifie(&[
        (
            "MATCH p = (a:A)-[:R]->(b), (c:C) WHERE length(p) = c.x RETURN a.id",
            &["1", "2"],
        ),
        (
            "MATCH (c:C), p = (a:A)-[:R]->(b) WHERE length(p) = c.x RETURN a.id",
            &["1", "2"],
        ),
        (
            "MATCH (c:C) MATCH p = (a:A)-[:R]->(b) WHERE length(p) = a.id RETURN a.id",
            &["1"],
        ),
        (
            "MATCH p = (a:A)-[:R]->(b), q = (z:B)-[:S]->(d) \
             WHERE length(p) = length(q) RETURN a.id, z.x",
            &["1 1", "2 1"],
        ),
    ]);
}

/// Un `MATCH` sur une clé, relié à la ligne par `b`, devient une jointure. Le filtre lit ses
/// deux côtés : il descendait dans le second, où la valeur du premier n'existe pas.
#[test]
fn un_filtre_qui_lit_les_deux_cotes_d_une_jointure_reste_au_dessus() {
    const CLE: &str = "MATCH (b)-[:S]->(d:D {x: 7}) WHERE d.x =";
    let requete = |debut: &str, valeur: &str, retour: &str| {
        format!("MATCH (a:A)-[:R]->(b) {debut} {CLE} {valeur} RETURN a.id, {retour}")
    };
    let cas = [
        (requete("UNWIND [7, 8] AS u", "u", "u"), ["1 7"]),
        (
            requete("UNWIND [7, 8] AS u WITH a, b, u", "u", "u"),
            ["1 7"],
        ),
        (
            requete("OPTIONAL MATCH (b)-[:S]->(e)", "e.x", "e.x"),
            ["1 7"],
        ),
        (
            requete("CALL { WITH a RETURN a.id AS i }", "i + 6", "i"),
            ["1 1"],
        ),
        (
            format!(
                "MATCH p = shortestPath((a:A)-[*]->(e:D)) MATCH (b:B)-[:S]->(e) {CLE} \
                 length(p) + 5 RETURN a.id, length(p)"
            ),
            ["1 2"],
        ),
    ];
    let cas: Vec<(&str, &[&str])> = (cas.iter())
        .map(|(requete, attendu)| (requete.as_str(), attendu.as_slice()))
        .collect();
    verifie(&cas);
}
