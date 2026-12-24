//! Une relation de longueur variable SEULE dans sa clause n'est pas nommée.
//!
//! L'unicité des relations d'une clause MATCH (#182, PR #190) nomme les
//! relations anonymes pour poser des filtres `r_i <> r_j`. Quand la clause
//! n'a aucune paire à confronter (une seule relation, ou des relations
//! variables dont les types s'excluent), ce nom ne pose aucun filtre : il fait
//! seulement matérialiser la liste d'arêtes du chemin. Mesuré sur
//! `aretes_inter_bases_bench`, `-[:DOCUMENTS*1..2]->` : p50 intra 1,16 ms
//! avant #190, 1,97 ms après, 1,23 ms avec ce correctif.
//!
//! Le test lit le plan logique : un chronomètre ne ferait pas un
//! garde-fou fiable. Le témoin positif vérifie que le nommage est toujours
//! posé quand une paire existe.
//!
//! ```bash
//! cargo test -p obrain-engine --features cypher --test vle_relation_anonyme
//! ```

#![cfg(feature = "cypher")]

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

fn base() -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    db.session()
        .execute_cypher(
            "CREATE (a:N {name: 'a'})-[:T]->(b:N {name: 'b'})-[:T]->(c:N {name: 'c'}), \
             (c)-[:T]->(a)",
        )
        .expect("graphe");
    db
}

/// Le plan LOGIQUE (sa forme `Debug`) : `EXPLAIN` n'affiche pas la
/// variable d'arête d'un `Expand`, le plan la porte (`edge_variable`).
fn plan_cypher(requete: &str) -> String {
    format!(
        "{:?}",
        obrain_engine::query::translators::cypher::translate(requete).expect("cypher")
    )
}

fn plan_gql(requete: &str) -> String {
    format!(
        "{:?}",
        obrain_engine::query::translators::gql::translate(requete).expect("gql")
    )
}

/// Une relation anonyme a reçu un nom interne : `_anon_N` (Cypher),
/// `_arete_N` (GQL), posé comme `edge_variable` de l'`Expand`.
fn relation_anonyme_nommee(plan: &str) -> bool {
    plan.contains("edge_variable: Some(\"_anon_") || plan.contains("edge_variable: Some(\"_arete_")
}

#[test]
fn cypher_une_relation_variable_seule_n_est_pas_nommee() {
    let plan = plan_cypher("MATCH (a:N)-[:T*1..2]->(b) RETURN count(b)");
    assert!(
        !relation_anonyme_nommee(&plan),
        "aucune paire à confronter : pas de nom interne\n{plan}"
    );
}

#[test]
fn gql_une_relation_variable_seule_n_est_pas_nommee() {
    let plan = plan_gql("MATCH (a:N)-[:T*1..2]->(b) RETURN count(b)");
    assert!(
        !relation_anonyme_nommee(&plan),
        "aucune paire à confronter : pas de nom interne\n{plan}"
    );
}

/// Une arête n'a qu'un type : deux relations variables ne se croisent que si leurs types se
/// recoupent.
#[test]
fn deux_relations_variables_se_nomment_si_leurs_types_se_recoupent() {
    for (motif, nommees) in [
        ("(a:N)-[:T*1..2]->(b)-[:U*1..2]->(c)", false),
        ("(a:N)-[:T*1..2]->(b)-[:T*1..2]->(c)", true),
        ("(a:N)-[:T*1..2]->(b)-[:T|U*1..2]->(c)", true),
        ("(a:N)-[:T*1..2]->(b)-[*1..2]->(c)", true),
    ] {
        let requete = format!("MATCH {motif} RETURN count(c)");
        for plan in [plan_cypher(&requete), plan_gql(&requete)] {
            assert_eq!(relation_anonyme_nommee(&plan), nommees, "{motif}\n{plan}");
        }
    }
}

/// Sur le triangle a→b→c→a, les deux parties prennent trois arêtes à elles deux : 1 et 1, 1 et 2,
/// 2 et 1. Avec 2 et 2, l'une servirait deux fois.
#[test]
fn deux_relations_variables_ne_partagent_pas_une_arete() {
    let db = base();
    let s = db.session();
    let compter = |langage: &str, requete: &str| {
        let rendu = s.execute_language(requete, langage, None);
        rendu
            .unwrap_or_else(|e| panic!("{langage} {requete}\n{e}"))
            .rows[0][0]
            .clone()
    };
    for langage in ["cypher", "gql"] {
        for motif in [
            "(a:N)-[:T*1..2]->(b)-[:T*1..2]->(c)",
            "(a:N)-[:T*1..2]->(b), (b)-[:T*1..2]->(c)",
            "(a:N)-[r:T*1..2]->(b)-[s:T*1..2]->(c)",
        ] {
            let requete = format!("MATCH {motif} RETURN count(c)");
            assert_eq!(
                compter(langage, &requete),
                Value::Int64(9),
                "{langage} {motif}"
            );
        }
    }
    // Deux clauses, elles, peuvent reprendre une arête.
    let deux_clauses = "MATCH (a:N)-[:T*1..2]->(b) MATCH (b)-[:T*1..2]->(c) RETURN count(c)";
    assert_eq!(compter("cypher", deux_clauses), Value::Int64(12));
    let repetables =
        "MATCH REPEATABLE ELEMENTS (a:N)-[:T*1..2]->(b)-[:T*1..2]->(c) RETURN count(c)";
    assert_eq!(compter("gql", repetables), Value::Int64(12));
}

#[test]
fn temoin_une_paire_garde_son_nommage_et_son_filtre() {
    let plan = plan_cypher("MATCH (a:N)-[:T]->(b)-[:T*1..2]->(c) RETURN count(c)");
    assert!(
        relation_anonyme_nommee(&plan),
        "une relation simple et une variable : le nommage doit rester\n{plan}"
    );
}

#[test]
fn temoin_gql_une_paire_garde_son_nommage() {
    let plan = plan_gql("MATCH (a:N)-[:T]->(b)-[:T*1..2]->(c) RETURN count(c)");
    assert!(
        relation_anonyme_nommee(&plan),
        "une relation simple et une variable : le nommage doit rester\n{plan}"
    );
}

/// Le résultat ne change pas : chemins de 1 à 2 sauts sans arête répétée
/// sur le triangle a→b→c→a, 3 départs × 2 longueurs = 6.
#[test]
fn le_comptage_reste_celui_de_trail() {
    let db = base();
    for (langage, r) in [
        (
            "cypher",
            db.session()
                .execute_cypher("MATCH (a:N)-[:T*1..2]->(b) RETURN count(b)")
                .expect("cypher"),
        ),
        (
            "gql",
            db.session()
                .execute("MATCH (a:N)-[:T*1..2]->(b) RETURN count(b)")
                .expect("gql"),
        ),
    ] {
        assert_eq!(r.rows, vec![vec![Value::Int64(6)]], "{langage}");
    }
}
