//! `obrain.cognitive.search` — les REFUS qui ne dépendent pas du contenu d'un
//! index : session sans registre d'index vectoriels, et `query_embedding`
//! mal formé. Chaque cas passe par un vrai `CALL` GQL, pas par un appel direct
//! de fonction interne.
//!
//! Profil : `--features algos,cognitive,vector-index`.

#![cfg(all(feature = "algos", feature = "cognitive", feature = "vector-index"))]

use std::sync::Arc;

use obrain_cognitive::{CognitiveConfig, CognitiveEngine, CognitiveEngineBuilder};
use obrain_core::graph::GraphStoreMut;
use obrain_engine::ObrainDB;
use obrain_engine::query::{QueryLanguage, QueryProcessor};
use obrain_engine::transaction::TransactionManager;

fn moteur() -> Arc<dyn CognitiveEngine> {
    let bus = obrain_reactive::MutationBus::new();
    let scheduler = obrain_reactive::Scheduler::new(&bus, obrain_reactive::BatchConfig::default());
    let mut config = CognitiveConfig::new();
    config.energy.enabled = true;
    Arc::new(CognitiveEngineBuilder::from_config(&config).build(&scheduler))
}

/// Un processeur qui a le moteur cognitif mais AUCUN registre d'index
/// vectoriels : c'est l'état « session non adossée à une base à index ».
#[tokio::test]
async fn sans_registre_d_index_la_procedure_refuse_en_le_nommant() {
    let store: Arc<dyn GraphStoreMut> =
        Arc::new(obrain_substrate::SubstrateStore::open_tempfile().unwrap());
    let processeur = QueryProcessor::for_graph_store_with_transaction(
        store,
        Arc::new(TransactionManager::new()),
    )
    .unwrap()
    .with_cognitive_engine(moteur());

    let erreur = processeur
        .process(
            "CALL obrain.cognitive.search({query_embedding: [0.1, 0.2], index_name: 'n'}) \
             YIELD node_id RETURN node_id",
            QueryLanguage::Gql,
            None,
        )
        .expect_err("sans registre d'index, aucun candidat ne peut être produit");
    let message = erreur.to_string();
    assert!(
        message.contains("no vector index source"),
        "le refus nomme l'absence de source : {message}"
    );
    assert!(
        message.contains("vector-index"),
        "le refus nomme les deux causes possibles : {message}"
    );
}

fn refus_embedding(embedding: &str) -> String {
    let db = ObrainDB::new_in_memory();
    db.execute(&format!(
        "CALL obrain.cognitive.search({{query_embedding: {embedding}, index_name: 'n'}}) \
         YIELD node_id RETURN node_id"
    ))
    .expect_err("un embedding qui n'est pas une liste de nombres est refusé")
    .to_string()
}

#[test]
fn un_element_non_numerique_dans_la_liste_est_refuse() {
    let message = refus_embedding("[0.1, 'a']");
    assert!(
        message.contains("query_embedding"),
        "le refus nomme la clé fautive : {message}"
    );
}

#[test]
fn une_negation_d_un_non_nombre_est_refusee() {
    let message = refus_embedding("[-'a']");
    assert!(
        message.contains("query_embedding"),
        "le refus nomme la clé fautive : {message}"
    );
}

/// Un appelant Rust passe un embedding déjà évalué (`Literal(Value::List)`),
/// forme que le traducteur GQL ne produit pas (il rend `LogicalExpression::List`)
/// mais que l'API publique `try_execute_cognitive_procedure` accepte. Un élément
/// non numérique doit être refusé en nommant `query_embedding`, pas ignoré.
#[tokio::test]
async fn un_embedding_deja_evalue_avec_un_element_non_numerique_est_refuse() {
    use obrain_common::types::Value;
    use obrain_core::graph::GraphStore;
    use obrain_engine::cognitive_procedures::try_execute_cognitive_procedure;
    use obrain_engine::query::plan::LogicalExpression;

    let store: Arc<dyn GraphStore> =
        Arc::new(obrain_substrate::SubstrateStore::open_tempfile().unwrap());
    let args = vec![LogicalExpression::Map(vec![(
        "query_embedding".to_string(),
        LogicalExpression::Literal(Value::List(
            vec![Value::Float64(0.1), Value::String("a".into())].into(),
        )),
    )])];

    // `AlgorithmResult` n'implémente pas `Debug` : `expect_err` ne compile pas.
    let Err(erreur) =
        try_execute_cognitive_procedure("obrain.cognitive.search", &args, &moteur(), store)
    else {
        panic!("un élément non numérique doit être refusé");
    };
    assert!(
        erreur.to_string().contains("query_embedding"),
        "le refus nomme la clé fautive : {erreur}"
    );
}
