//! RDF-specific session methods.
//!
//! This module consolidates all RDF functionality from the session layer.
//! The entire module is gated behind `#[cfg(feature = "rdf")]` in the parent.

use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
#[cfg(all(feature = "metrics", not(target_arch = "wasm32")))]
use web_time::Instant;

use obrain_common::types::{TransactionId, Value};
use obrain_common::utils::error::Result;
use obrain_core::graph::GraphStoreMut;
use obrain_core::graph::rdf::RdfStore;

use crate::database::QueryResult;

// `Nature` ne sert qu'à `execute_graphql_rdf_with_params` (feature `graphql`).
#[cfg(feature = "graphql")]
use super::Nature;
use super::{Session, SessionConfig};

impl Session {
    /// Creates a new session with RDF store and adaptive configuration.
    ///
    /// Post-T17 cutover: takes the backend as `Arc<dyn GraphStoreMut>`
    /// (SubstrateStore in practice) — the legacy `LpgStore`-typed field
    /// was removed with the cutover.
    pub(crate) fn with_rdf_store_and_adaptive(
        graph_store: Arc<dyn GraphStoreMut>,
        rdf_store: Arc<RdfStore>,
        cfg: SessionConfig,
    ) -> Self {
        Self {
            graph_store,
            catalog: cfg.catalog,
            suspectes: Arc::default(),
            rdf_store,
            #[cfg(all(feature = "rdf", feature = "wal"))]
            rdf_wal: None,
            transaction_manager: cfg.transaction_manager,
            query_cache: cfg.query_cache,
            contraintes_vues: std::sync::atomic::AtomicU64::new(0),
            current_transaction: parking_lot::Mutex::new(None),
            lecteur: Arc::default(),
            read_only_tx: parking_lot::Mutex::new(cfg.read_only),
            db_read_only: cfg.read_only,
            auto_commit: true,
            adaptive_config: cfg.adaptive_config,
            factorized_execution: cfg.factorized_execution,
            graph_model: cfg.graph_model,
            query_timeout: cfg.query_timeout,
            commit_counter: cfg.commit_counter,
            gc_interval: cfg.gc_interval,
            transaction_start_node_count: AtomicUsize::new(0),
            transaction_start_edge_count: AtomicUsize::new(0),
            #[cfg(feature = "cognitive")]
            cognitive_engine: None,
            #[cfg(all(feature = "cognitive", not(target_arch = "wasm32")))]
            ouverture_observee: cfg.ouverture_observee,
            substrate_store: None,
            #[cfg(feature = "hybrid-search")]
            recherche_hybride: None,
            index_spatiaux: None,
            #[cfg(feature = "vector-index")]
            index_vectoriels_nommes: None,
            #[cfg(feature = "wal")]
            wal: None,
            #[cfg(feature = "wal")]
            wal_graph_context: None,
            #[cfg(feature = "cdc")]
            cdc_log: Arc::new(crate::cdc::CdcLog::new()),
            current_graph: parking_lot::Mutex::new(None),
            current_schema: parking_lot::Mutex::new(None),
            time_zone: parking_lot::Mutex::new(None),
            session_params: parking_lot::Mutex::new(std::collections::HashMap::new()),
            viewing_epoch_override: parking_lot::Mutex::new(None),
            savepoints: parking_lot::Mutex::new(Vec::new()),
            transaction_nesting_depth: parking_lot::Mutex::new(0),
            touched_graphs: parking_lot::Mutex::new(Vec::new()),
            // (2026-08-29, fix/gql-divers) Meme lecon que la note du
            // 2026-08-14 ci-dessous : les trois champs V2/V3 (registre
            // multi-store, contexte de droits, drapeau auto-commit)
            // avaient ete ajoutes a Session sans completer CE troisieme
            // site de construction, invisible hors --features rdf/full.
            // Memes valeurs que le constructeur de session/mod.rs:311-313.
            base_registry: parking_lot::Mutex::new(None),
            access_context: parking_lot::Mutex::new(None),
            transaction_auto: std::sync::atomic::AtomicBool::new(false),
            // (2026-08-14) TROISIEME SITE DE CONSTRUCTION, derriere la
            // fonctionnalite `rdf`. Les deux autres etaient dans
            // session/mod.rs et je les avais vus ; celui-ci ne compile
            // qu'avec `--features rdf`, que ni `cargo check --workspace`
            // ni la suite de tests n'activent. Meme classe d'erreur que le
            // `use Value` sous cfg trouve plus tot cette nuit : un champ
            // ajoute a une structure ne se voit complet QUE si l'on
            // compile toutes les combinaisons de fonctionnalites.
            tx_baselines: parking_lot::Mutex::new(std::collections::HashMap::new()),
            #[cfg(feature = "reactive")]
            post_commit_hook: None,
            #[cfg(feature = "metrics")]
            metrics: None,
            #[cfg(all(feature = "metrics", not(target_arch = "wasm32")))]
            tx_start_time: parking_lot::Mutex::new(None),
        }
    }

    /// Executes a GraphQL query against the RDF store.
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails to parse or execute.
    #[cfg(feature = "graphql")]
    pub fn execute_graphql_rdf(&self, query: &str) -> Result<QueryResult> {
        // Une requête longue se joue sur une pile à sa mesure (obrain#586).
        crate::query::pile::a_la_mesure(query, crate::query::pile::Ecriture::Clauses, || {
            self.execute_graphql_rdf_sur_place(query)
        })
    }

    #[cfg(feature = "graphql")]
    fn execute_graphql_rdf_sur_place(&self, query: &str) -> Result<QueryResult> {
        use crate::query::{
            Executor, optimizer::Optimizer, planner::rdf::RdfPlanner, translators::graphql_rdf,
        };

        #[cfg(all(feature = "metrics", not(target_arch = "wasm32")))]
        let start_time = Instant::now();

        let logical_plan = graphql_rdf::translate(query, "http://example.org/")?;
        let active = self.active_store();
        let optimizer = Optimizer::from_graph_store(&*active);
        let optimized_plan = optimizer.optimize(logical_plan)?;

        // Une lecture s'arrête à son échéance, ou quand l'appelant l'annule. Une écriture va au bout.
        let _frontiere = obrain_common::utils::cancel::frontiere(
            Some(optimized_plan.root.has_mutations()),
            self.query_deadline(),
        );
        let planner = RdfPlanner::new(Arc::clone(&self.rdf_store))
            .with_transaction_id(*self.current_transaction.lock());
        #[cfg(all(feature = "rdf", feature = "wal"))]
        let planner = planner.with_wal(self.rdf_wal.clone());
        let mut physical_plan = planner.plan(&optimized_plan)?;

        let executor = Executor::with_columns(physical_plan.columns.clone())
            .with_deadline(self.query_deadline());
        let result = executor.execute(physical_plan.operator.as_mut());

        #[cfg(feature = "metrics")]
        {
            #[cfg(not(target_arch = "wasm32"))]
            let elapsed_ms = Some(start_time.elapsed().as_secs_f64() * 1000.0);
            #[cfg(target_arch = "wasm32")]
            let elapsed_ms = None;
            self.record_query_metrics("graphql", elapsed_ms, &result);
        }

        result
    }

    /// Executes a GraphQL query against the RDF store with parameters.
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails to parse or execute.
    #[cfg(feature = "graphql")]
    pub fn execute_graphql_rdf_with_params(
        &self,
        query: &str,
        params: std::collections::HashMap<String, Value>,
    ) -> Result<QueryResult> {
        // Une requête longue se joue sur une pile à sa mesure (obrain#586).
        crate::query::pile::a_la_mesure(query, crate::query::pile::Ecriture::Clauses, || {
            self.execute_graphql_rdf_with_params_sur_place(query, params)
        })
    }

    #[cfg(feature = "graphql")]
    fn execute_graphql_rdf_with_params_sur_place(
        &self,
        query: &str,
        params: std::collections::HashMap<String, Value>,
    ) -> Result<QueryResult> {
        use crate::query::processor::QueryLanguage;

        #[cfg(all(feature = "metrics", not(target_arch = "wasm32")))]
        let start_time = Instant::now();

        let has_mutations = self.query_looks_like_mutation(query, &super::MOTS_GRAPHQL);
        let active = self.active_store();

        let result = self.with_auto_commit(Nature::Texte(has_mutations), || {
            let processor = (self.processeur(&active)?).with_rdf_store(Arc::clone(&self.rdf_store));
            #[cfg(feature = "wal")]
            let processor = processor.with_rdf_wal(self.rdf_wal.clone());
            processor.process(query, QueryLanguage::GraphQLRdf, Some(&params))
        });

        #[cfg(feature = "metrics")]
        {
            #[cfg(not(target_arch = "wasm32"))]
            let elapsed_ms = Some(start_time.elapsed().as_secs_f64() * 1000.0);
            #[cfg(target_arch = "wasm32")]
            let elapsed_ms = None;
            self.record_query_metrics("graphql", elapsed_ms, &result);
        }

        result
    }

    /// Executes a SPARQL query.
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails to parse or execute.
    #[cfg(feature = "sparql")]
    pub fn execute_sparql(&self, query: &str) -> Result<QueryResult> {
        // Une requête longue se joue sur une pile à sa mesure (obrain#586).
        crate::query::pile::a_la_mesure(query, crate::query::pile::Ecriture::Triplets, || {
            self.execute_sparql_sur_place(query)
        })
    }

    #[cfg(feature = "sparql")]
    fn execute_sparql_sur_place(&self, query: &str) -> Result<QueryResult> {
        use crate::query::{
            Executor, optimizer::Optimizer, planner::rdf::RdfPlanner, translators::sparql,
        };

        #[cfg(all(feature = "metrics", not(target_arch = "wasm32")))]
        let start_time = Instant::now();

        let logical_plan = sparql::translate(query)?;
        // Aucune règle d'un plan RDF ne lit de statistiques. Les calculer relisait toute la base
        // à chaque requête.
        let optimized_plan = Optimizer::new().optimize(logical_plan)?;

        // EXPLAIN: return the logical plan tree without executing
        if optimized_plan.explain {
            use crate::query::processor::explain_result;
            return Ok(explain_result(&optimized_plan));
        }

        // Une lecture s'arrête à son échéance, ou quand l'appelant l'annule. Une écriture va au bout.
        let _frontiere = obrain_common::utils::cancel::frontiere(
            Some(optimized_plan.root.has_mutations()),
            self.query_deadline(),
        );
        let planner = RdfPlanner::new(Arc::clone(&self.rdf_store))
            .with_transaction_id(*self.current_transaction.lock());
        #[cfg(all(feature = "rdf", feature = "wal"))]
        let planner = planner.with_wal(self.rdf_wal.clone());
        let mut physical_plan = planner.plan(&optimized_plan)?;

        let executor = Executor::with_columns(physical_plan.columns.clone())
            .with_deadline(self.query_deadline());
        let result = executor.execute(physical_plan.operator.as_mut());

        #[cfg(feature = "metrics")]
        {
            #[cfg(not(target_arch = "wasm32"))]
            let elapsed_ms = Some(start_time.elapsed().as_secs_f64() * 1000.0);
            #[cfg(target_arch = "wasm32")]
            let elapsed_ms = None;
            self.record_query_metrics("sparql", elapsed_ms, &result);
        }

        result
    }

    /// Executes a SPARQL query with parameters.
    ///
    /// SPARQL has none : `$v` is the variable `?v`. A parameter with the name of a variable of the
    /// query is refused, and any other one is ignored.
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails to parse or execute, or if a parameter has the name of
    /// one of its variables.
    #[cfg(feature = "sparql")]
    pub fn execute_sparql_with_params(
        &self,
        query: &str,
        params: std::collections::HashMap<String, Value>,
    ) -> Result<QueryResult> {
        // Une requête longue se joue sur une pile à sa mesure (obrain#586).
        crate::query::pile::a_la_mesure(query, crate::query::pile::Ecriture::Triplets, || {
            self.execute_sparql_with_params_sur_place(query, params)
        })
    }

    #[cfg(feature = "sparql")]
    fn execute_sparql_with_params_sur_place(
        &self,
        query: &str,
        params: std::collections::HashMap<String, Value>,
    ) -> Result<QueryResult> {
        use crate::query::{
            Executor, optimizer::Optimizer, planner::rdf::RdfPlanner, translators::sparql,
        };

        #[cfg(all(feature = "metrics", not(target_arch = "wasm32")))]
        let start_time = Instant::now();

        let logical_plan = sparql::translate(query)?;
        sparql::refuser_les_parametres(query, &params)?;

        // Aucune règle d'un plan RDF ne lit de statistiques. Les calculer relisait toute la base
        // à chaque requête.
        let optimized_plan = Optimizer::new().optimize(logical_plan)?;

        // EXPLAIN: return the logical plan tree without executing
        if optimized_plan.explain {
            use crate::query::processor::explain_result;
            return Ok(explain_result(&optimized_plan));
        }

        // Une lecture s'arrête à son échéance, ou quand l'appelant l'annule. Une écriture va au bout.
        let _frontiere = obrain_common::utils::cancel::frontiere(
            Some(optimized_plan.root.has_mutations()),
            self.query_deadline(),
        );
        let planner = RdfPlanner::new(Arc::clone(&self.rdf_store))
            .with_transaction_id(*self.current_transaction.lock());
        #[cfg(all(feature = "rdf", feature = "wal"))]
        let planner = planner.with_wal(self.rdf_wal.clone());
        let mut physical_plan = planner.plan(&optimized_plan)?;

        let executor = Executor::with_columns(physical_plan.columns.clone())
            .with_deadline(self.query_deadline());
        let result = executor.execute(physical_plan.operator.as_mut());

        #[cfg(feature = "metrics")]
        {
            #[cfg(not(target_arch = "wasm32"))]
            let elapsed_ms = Some(start_time.elapsed().as_secs_f64() * 1000.0);
            #[cfg(target_arch = "wasm32")]
            let elapsed_ms = None;
            self.record_query_metrics("sparql", elapsed_ms, &result);
        }

        result
    }

    /// Shares the RDF store of the owning database. A session built by
    /// `with_external_store` starts with a private store; without this, its
    /// SPARQL writes and reads would not see the database's triples (nor the
    /// triples replayed from the journal on open).
    #[cfg(feature = "rdf")]
    pub(crate) fn set_rdf_store(&mut self, rdf_store: Arc<RdfStore>) {
        self.rdf_store = rdf_store;
    }

    /// Wires the RDF journal of the owning database (persistent substrate
    /// databases only). Called by `ObrainDB` right after session creation.
    #[cfg(all(feature = "rdf", feature = "wal"))]
    pub(crate) fn set_rdf_wal(
        &mut self,
        rdf_wal: Option<Arc<obrain_adapters::storage::wal::LpgWal>>,
    ) {
        self.rdf_wal = rdf_wal;
    }

    /// Commits RDF transaction state.
    ///
    /// Called from the main commit path to finalize RDF changes.
    ///
    /// Explicit-transaction writes are not journaled while they execute (the
    /// planner buffers them), so their journal records are written here, before
    /// the in-memory apply, and the journal is synced. Without this, a committed
    /// triple vanished on reopen. Every graph is committed, default and named:
    /// named-graph writes are buffered in their own store.
    pub(super) fn commit_rdf_transaction(&self, transaction_id: TransactionId) -> Result<()> {
        #[cfg(all(feature = "rdf", feature = "wal"))]
        if let Some(wal) = &self.rdf_wal {
            use obrain_adapters::storage::wal::WalRecord;
            let mut ecrites = 0_usize;
            let mut total = 0_usize;
            let mut echec: Option<String> = None;
            'journal: for (graph, store) in self.rdf_stores_with_pending() {
                for (is_insert, triple) in store.pending_ops(transaction_id) {
                    total += 1;
                    let (subject, predicate, object) = (
                        triple.subject().to_string(),
                        triple.predicate().to_string(),
                        triple.object().to_string(),
                    );
                    let record = if is_insert {
                        WalRecord::InsertRdfTriple {
                            subject,
                            predicate,
                            object,
                            graph: graph.clone(),
                        }
                    } else {
                        WalRecord::DeleteRdfTriple {
                            subject,
                            predicate,
                            object,
                            graph: graph.clone(),
                        }
                    };
                    if let Err(err) = wal.log(&record) {
                        echec = Some(err.to_string());
                        break 'journal;
                    }
                    ecrites += 1;
                }
            }
            if echec.is_none()
                && let Err(err) = wal.sync()
            {
                echec = Some(format!("synchronisation : {err}"));
            }
            if let Some(err) = echec {
                // Rien n'est appliqué en mémoire : la transaction RDF est jetée, et le
                // commit rend l'erreur au lieu d'un `Ok` faux. Des trames ont pu être
                // écrites avant l'échec : l'état durable est INDÉTERMINÉ.
                self.rollback_rdf_transaction(transaction_id);
                return Err(obrain_common::utils::error::Error::Internal(format!(
                    "journal RDF en échec au commit après {ecrites} trame(s) écrite(s) sur \
                     {total} : rien n'est appliqué en mémoire, mais l'état durable de cette \
                     transaction est indéterminé (un préfixe peut être rejoué à la \
                     réouverture) : {err}"
                )));
            }
        }

        self.rdf_store.commit_transaction(transaction_id);
        for name in self.rdf_store.graph_names() {
            if let Some(graph) = self.rdf_store.graph(&name) {
                graph.commit_transaction(transaction_id);
            }
        }
        Ok(())
    }

    /// Rolls back RDF transaction state.
    ///
    /// Called from the main commit-conflict and rollback paths to discard RDF changes.
    pub(super) fn rollback_rdf_transaction(&self, transaction_id: TransactionId) {
        self.rdf_store.rollback_transaction(transaction_id);
        for name in self.rdf_store.graph_names() {
            if let Some(graph) = self.rdf_store.graph(&name) {
                graph.rollback_transaction(transaction_id);
            }
        }
    }

    /// The default store and every named graph, each tagged with its graph name
    /// (`None` for the default graph), for journaling a transaction's writes.
    #[cfg(all(feature = "rdf", feature = "wal"))]
    fn rdf_stores_with_pending(&self) -> Vec<(Option<String>, Arc<RdfStore>)> {
        let mut stores = vec![(None, Arc::clone(&self.rdf_store))];
        for name in self.rdf_store.graph_names() {
            if let Some(graph) = self.rdf_store.graph(&name) {
                stores.push((Some(name), graph));
            }
        }
        stores
    }
}
