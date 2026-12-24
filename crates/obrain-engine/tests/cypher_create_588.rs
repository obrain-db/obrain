//! Cypher refuse un type de relation absent et une propriété qui lit sa propre
//! entité pendant sa création (obrain#588).
#![cfg(feature = "cypher")]

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

/// Même les nœuds d'un motif placé avant celui qui échoue doivent rester absents.
fn refuser(requete: &str, motif: &str) {
    let db = ObrainDB::new_in_memory();
    let erreur = db.session().execute_cypher(requete).expect_err(requete);
    assert!(erreur.to_string().contains(motif), "{requete} : {erreur}");
    assert_eq!((db.node_count(), db.edge_count()), (0, 0), "{requete}");
}

#[test]
fn create_exige_un_type_meme_si_la_relation_est_anonyme() {
    for requete in [
        "CREATE (a)-[r]->(b)",
        "CREATE (:A)-->(:B)",
        "CREATE (:A)<-[]-(:B)",
        "CREATE (:Avant), (:A)-[r {w: 1}]->(:B)",
    ] {
        refuser(requete, "relationship type");
    }
}

#[test]
fn une_propriete_ne_lit_pas_l_entite_en_cours_de_creation() {
    for requete in [
        "CREATE (a:T {x: 1, y: a.x})",
        "CREATE (:Avant), (a:T {v: coalesce(a.x, 0) + 1})",
        "CREATE (:A)-[:R]->(a:T {v: [i IN [1] | i + a.x]})",
        "CREATE (:A)-[a:R {v: a.x}]->(:B)",
        "CREATE (a:T {v: [a IN a.x | a + 1]})",
    ] {
        refuser(requete, "cannot read 'a'");
    }
}

#[test]
fn les_variables_locales_et_les_motifs_precedents_restent_lisibles() {
    let db = ObrainDB::new_in_memory();
    let session = db.session();
    session
        .execute_cypher(
            "CREATE (a:T {v: 2, l: [a IN [1, 2] | a + 1]}), (b:T {v: a.v + 1}), \
             (a)-[:R {w: b.v}]->(b)",
        )
        .unwrap();
    // Un MATCH sans type reste valide, même si CREATE en exige un.
    let resultat = session
        .execute_cypher("MATCH (a:T)-[r]->(b:T) RETURN a.l[1], b.v, r.w, type(r)")
        .unwrap();
    let trois = Value::Int64(3);
    assert_eq!(
        resultat.rows,
        [[trois.clone(), trois.clone(), trois, Value::from("R")]]
    );
}
