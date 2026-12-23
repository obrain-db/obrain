//! `DISTINCT` et le regroupement comparent une valeur par son contenu (obrain#542).
//!
//! Ils comparaient les listes, les cartes, les chemins et les vecteurs par leur texte de
//! débogage, qui en abrège trois : deux chemins de même longueur, deux vecteurs de même
//! première composante passaient pour égaux, et une ligne se perdait.
//!
//! Chaque requête est jouée en Cypher et en GQL.
#![cfg(all(feature = "cypher", feature = "gql"))]

use std::collections::HashMap;

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

fn texte(valeur: &Value) -> String {
    match valeur {
        Value::String(s) => s.to_string(),
        autre => autre.to_string(),
    }
}

/// Joue `requete` dans les deux langages, qui doivent s'accorder, et rend ses lignes triées.
fn lignes(db: &ObrainDB, requete: &str, params: &[(&str, Value)]) -> Vec<String> {
    let params: HashMap<String, Value> = (params.iter())
        .map(|(nom, valeur)| ((*nom).to_string(), valeur.clone()))
        .collect();
    let [cypher, gql] = ["cypher", "gql"].map(|langage| {
        let rendu = (db.session()).execute_language(requete, langage, Some(params.clone()));
        let rendu = rendu.unwrap_or_else(|e| panic!("{langage} : {requete} : {e}"));
        let mut lignes: Vec<String> = (rendu.rows.iter())
            .map(|ligne| ligne.iter().map(texte).collect::<Vec<_>>().join(" "))
            .collect();
        lignes.sort();
        lignes
    });
    assert_eq!(cypher, gql, "{requete}");
    cypher
}

/// Une valeur que `DISTINCT` doit voir trois fois, dont deux pareilles.
fn deux_valeurs_sur_trois(db: &ObrainDB, source: &str, valeur: &str, params: &[(&str, Value)]) {
    let distinctes = lignes(
        db,
        &format!("{source} RETURN DISTINCT {valeur} AS v"),
        params,
    );
    assert_eq!(distinctes.len(), 2, "{source} : {valeur} : {distinctes:?}");

    let groupes = lignes(
        db,
        &format!("{source} WITH {valeur} AS v, count(*) AS c RETURN c"),
        params,
    );
    assert_eq!(groupes, ["1", "2"], "{source} : {valeur}");

    for agregat in ["count(DISTINCT v)", "size(collect(DISTINCT v))"] {
        let requete = format!("{source} WITH {valeur} AS v RETURN {agregat} AS c");
        assert_eq!(lignes(db, &requete, params), ["2"], "{requete}");
    }
}

#[test]
fn deux_vecteurs_de_meme_debut_sont_deux_valeurs() {
    let db = ObrainDB::new_in_memory();
    let source = "UNWIND [vector([1.0, 2.0]), vector([1.0, 3.0]), vector([1.0, 2.0])] AS x";
    deux_valeurs_sur_trois(&db, source, "x", &[]);
    // Dans une liste, dans une carte.
    deux_valeurs_sur_trois(&db, source, "[x]", &[]);
    deux_valeurs_sur_trois(&db, source, "{e: x}", &[]);
}

#[test]
fn deux_suites_d_octets_de_meme_debut_sont_deux_valeurs() {
    let db = ObrainDB::new_in_memory();
    let octets = |fin: u8| Value::Bytes(vec![1, fin].into());
    let params = [(
        "octets",
        Value::List(vec![octets(2), octets(3), octets(2)].into()),
    )];
    deux_valeurs_sur_trois(&db, "UNWIND $octets AS x", "x", &params);
}

#[test]
fn deux_chemins_de_meme_longueur_sont_deux_valeurs() {
    let db = ObrainDB::new_in_memory();
    db.session()
        .execute_cypher("CREATE (:P {k: 1})-[:R]->(:P {k: 2})-[:R]->(:P {k: 3})")
        .unwrap();
    let motif = "MATCH p = (a:P)-[:R]->(b:P)";
    assert_eq!(
        lignes(&db, &format!("{motif} RETURN DISTINCT p"), &[]).len(),
        2
    );
    assert_eq!(
        lignes(&db, &format!("{motif} RETURN DISTINCT [p] AS ps"), &[]).len(),
        2
    );
    let groupes = format!("{motif} WITH p, count(*) AS c RETURN c");
    assert_eq!(lignes(&db, &groupes, &[]), ["1", "1"]);
    for agregat in ["count(DISTINCT p)", "size(collect(DISTINCT p))"] {
        let requete = format!("{motif} RETURN {agregat} AS c");
        assert_eq!(lignes(&db, &requete, &[]), ["2"], "{requete}");
    }
    // Le même chemin, trouvé deux fois, reste une valeur.
    let deux_fois = format!("UNWIND [1, 2] AS fois {motif} RETURN DISTINCT p");
    assert_eq!(lignes(&db, &deux_fois, &[]).len(), 2);
}

#[test]
fn un_texte_n_est_pas_la_liste_qu_il_decrit() {
    let db = ObrainDB::new_in_memory();
    let requete = "UNWIND ['List([Int64(1)])', [1]] AS x RETURN DISTINCT x";
    assert_eq!(lignes(&db, requete, &[]).len(), 2);
}

/// Ce qui était juste le reste : dates, durées, listes, cartes, instants de même heure UTC.
#[test]
fn les_autres_valeurs_se_regroupent_comme_avant() {
    let db = ObrainDB::new_in_memory();
    for (a, b, encore_a) in [
        (
            "date('2020-01-01')",
            "date('2020-01-02')",
            "date('2020-01-01')",
        ),
        ("duration('P1D')", "duration('P2D')", "duration('P1D')"),
        ("[1, 2]", "[2, 1]", "[1, 2]"),
        ("{a: 1, b: 2}", "{a: 1, b: 3}", "{b: 2, a: 1}"),
        (
            "datetime('2020-01-01T00:00:00Z')",
            "datetime('2020-01-01T01:00:00Z')",
            "datetime('2020-01-01T02:00:00+02:00')",
        ),
        // Un entier et un flottant restent deux clés.
        ("1", "1.0", "1"),
    ] {
        let source = format!("UNWIND [{a}, {b}, {encore_a}] AS x");
        for requete in [
            format!("{source} RETURN DISTINCT x"),
            format!("{source} RETURN x, count(*) AS c"),
        ] {
            assert_eq!(lignes(&db, &requete, &[]).len(), 2, "{requete}");
        }
    }
}
