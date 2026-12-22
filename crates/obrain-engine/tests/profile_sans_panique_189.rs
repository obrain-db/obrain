//! `PROFILE` ne panique plus, et n'est plus ignoré sur le chemin à paramètres
//! (obrain-db/obrain#189, constat annexe du 20/11).
//!
//! L'arbre de profil était rebâti en parcourant le plan LOGIQUE, une entrée par
//! opérateur. Le planificateur ne pose pas un opérateur physique par opérateur
//! logique : dès qu'il en absorbait un, il manquait une entrée et un `expect`
//! faisait paniquer la requête — APRÈS son exécution. Mesuré sur `fc29796c` :
//! huit des formes ci-dessous paniquaient, dont `MATCH (n:File) RETURN count(n)`.
//!
//! Deuxième défaut, sur `execute_cypher_with_params` : `PROFILE` n'était pas
//! traité du tout. La requête s'exécutait et rendait ses lignes.
//!
//! ```bash
//! cargo test -p obrain-engine --features cypher --test profile_sans_panique_189
//! ```

#![cfg(feature = "cypher")]

use std::collections::HashMap;

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

fn base() -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    db.create_property_index("project_id");
    let s = db.session();
    s.execute_cypher(
        "UNWIND range(1, 60) AS i \
         CREATE (:File {path: 'f' + toString(i), project_id: CASE WHEN i = 1 THEN 'p' ELSE 'q' END})",
    )
    .unwrap();
    s.execute_cypher("MATCH (a:File {path: 'f1'}), (b:File {path: 'f2'}) CREATE (a)-[:R]->(b)")
        .unwrap();
    db
}

/// Le texte du profil d'un résultat : une seule colonne `profile`, une ligne.
fn texte_du_profil(colonnes: &[String], lignes: &[Vec<Value>], requete: &str) -> String {
    assert_eq!(colonnes, ["profile".to_string()], "{requete} : colonnes");
    assert_eq!(lignes.len(), 1, "{requete} : une ligne de profil");
    let Value::String(texte) = &lignes[0][0] else {
        panic!(
            "{requete} : le profil doit être un texte, reçu {:?}",
            lignes[0][0]
        );
    };
    assert!(texte.contains("Total time:"), "{requete} :\n{texte}");
    texte.to_string()
}

/// `rows=N` de la première ligne du profil : ce que rend l'opérateur racine.
fn lignes_de_la_racine(profil: &str) -> usize {
    let premiere = profil.lines().next().unwrap_or_default();
    let apres = premiere
        .split("rows=")
        .nth(1)
        .unwrap_or_else(|| panic!("pas de `rows=` en tête du profil :\n{profil}"));
    apres
        .split_whitespace()
        .next()
        .and_then(|n| n.parse().ok())
        .unwrap_or_else(|| panic!("`rows=` illisible en tête du profil :\n{profil}"))
}

/// Lectures : `PROFILE q` rend un profil dont la racine compte exactement les
/// lignes que rend `q`. Les huit formes marquées paniquaient avant le correctif.
#[test]
fn un_profil_de_lecture_rend_les_lignes_de_la_requete() {
    let db = base();
    let s = db.session();
    let lectures = [
        "MATCH (n:File) RETURN count(n)",                   // paniquait
        "MATCH (n:File) WHERE n.path = 'f3' RETURN n.path", // paniquait
        "MATCH (a:File {project_id: 'p'}), (b:File {project_id: 'p'}) RETURN count(*)", // paniquait
        "MATCH (a:File) WITH a ORDER BY a.path LIMIT 3 RETURN collect(a.path)", // paniquait
        "UNWIND [1, 2, 3] AS x RETURN x",                   // paniquait
        "MATCH (a:File)-[:R]->(b:File) RETURN a.path, b.path",
        "MATCH p = (a:File)-[:R*1..2]->(b) RETURN length(p)",
        "MATCH p = (a:File)-[:R*1..2]->(b) WITH p RETURN length(p)",
        "MATCH (a:File) OPTIONAL MATCH (a)-[:R]->(b) RETURN count(b)",
        "MATCH (a:File) WHERE EXISTS { (a)-[:R]->() } RETURN count(a)",
        "CALL { MATCH (a:File) RETURN count(a) AS n } RETURN n",
        "MATCH (a:File) RETURN a.path UNION MATCH (b:File) RETURN b.path AS `a.path`",
        "MATCH (a:File) RETURN a.path ORDER BY a.path SKIP 5 LIMIT 7",
        "MATCH (a:File) RETURN DISTINCT a.project_id",
        "MATCH (a:File)-[:R]->(b)-[:R]->(c) RETURN count(*)",
    ];
    for requete in lectures {
        let attendues = s
            .execute_cypher(requete)
            .unwrap_or_else(|e| panic!("{requete} (sans PROFILE) : {e}"))
            .rows
            .len();
        let profilee = format!("PROFILE {requete}");
        let rendu = s
            .execute_cypher(&profilee)
            .unwrap_or_else(|e| panic!("{profilee} : {e}"));
        let profil = texte_du_profil(&rendu.columns, &rendu.rows, &profilee);
        assert_eq!(
            lignes_de_la_racine(&profil),
            attendues,
            "{profilee} : la racine du profil ne compte pas les lignes de la requête\n{profil}"
        );
    }
}

/// Écritures : `PROFILE` exécute la requête UNE fois, rend un profil, et
/// l'écriture est faite. `PROFILE MERGE` paniquait après avoir écrit.
#[test]
fn un_profil_d_ecriture_ecrit_une_fois_et_rend_un_profil() {
    let db = base();
    let s = db.session();
    let compter = |label: &str| {
        s.execute_cypher(&format!("MATCH (n:{label}) RETURN count(n)"))
            .unwrap()
            .rows[0][0]
            .clone()
    };
    let profiler = |requete: &str| {
        let rendu = s
            .execute_cypher(requete)
            .unwrap_or_else(|e| panic!("{requete} : {e}"));
        texte_du_profil(&rendu.columns, &rendu.rows, requete)
    };

    profiler("PROFILE MERGE (n:Unique {k: 1})"); // paniquait
    profiler("PROFILE MERGE (n:Unique {k: 1}) RETURN n.k"); // paniquait
    assert_eq!(
        compter("Unique"),
        Value::Int64(1),
        "MERGE profilé deux fois"
    );

    profiler("PROFILE CREATE (:Tmp {k: 1})");
    assert_eq!(compter("Tmp"), Value::Int64(1), "CREATE profilé une fois");

    let profil = profiler("PROFILE MATCH (n:Tmp) SET n.k = 2 RETURN n.k");
    assert_eq!(lignes_de_la_racine(&profil), 1);
    assert_eq!(
        s.execute_cypher("MATCH (n:Tmp) RETURN n.k").unwrap().rows,
        vec![vec![Value::Int64(2)]]
    );

    profiler("PROFILE MATCH (n:Tmp) DELETE n");
    assert_eq!(compter("Tmp"), Value::Int64(0), "DELETE profilé");
}

/// Le chemin à paramètres rend un profil, comme le chemin sans paramètres.
/// Avant le correctif il rendait les lignes de la requête : `PROFILE` était lu
/// puis ignoré.
#[test]
fn le_chemin_a_parametres_rend_un_profil() {
    let db = base();
    let requete = "PROFILE MATCH (n:File {project_id: $p}) RETURN count(n)";
    let params = HashMap::from([("p".to_string(), Value::from("q"))]);
    let rendu = db.execute_cypher_with_params(requete, params).unwrap();
    let profil = texte_du_profil(&rendu.columns, &rendu.rows, requete);
    assert_eq!(lignes_de_la_racine(&profil), 1, "{profil}");

    // Et sans le mot, la requête rend bien ses lignes.
    let params = HashMap::from([("p".to_string(), Value::from("q"))]);
    let lignes = db
        .execute_cypher_with_params("MATCH (n:File {project_id: $p}) RETURN count(n)", params)
        .unwrap()
        .rows;
    assert_eq!(lignes, vec![vec![Value::Int64(59)]]);
}

/// GQL pose le même drapeau que Cypher.
#[test]
fn gql_rend_un_profil() {
    let db = base();
    let requete = "PROFILE MATCH (n:File) RETURN count(n)";
    let rendu = db.session().execute(requete).unwrap();
    let profil = texte_du_profil(&rendu.columns, &rendu.rows, requete);
    assert_eq!(lignes_de_la_racine(&profil), 1, "{profil}");
}
