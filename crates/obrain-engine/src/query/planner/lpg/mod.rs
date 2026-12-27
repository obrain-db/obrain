//! LPG (Labeled Property Graph) planner.
//!
//! Converts logical plans with LPG operators (NodeScan, Expand, etc.) to
//! physical operators that execute against an LPG store.

mod aggregate;
mod ancrage;
mod barriere;
mod expand;
mod expression;
mod filter;
mod genres;
mod join;
mod motifs;
mod mutation;
mod optionnel_correle;
mod prefix_range;
mod project;
mod reachable_pushdown;
mod scan;
mod spatial_filter;
mod tri;
mod typed_degree_rewrite;
mod valeurs;

#[cfg(feature = "algos")]
use crate::query::plan::CallProcedureOp;
use crate::query::plan::{
    AddLabelOp, AggregateFunction as LogicalAggregateFunction, AggregateOp, AntiJoinOp, ApplyOp,
    BinaryOp, CreateEdgeOp, CreateNodeOp, DeleteEdgeOp, DeleteNodeOp, DistinctOp,
    EntityKind as LogicalEntityKind, ExceptOp, ExpandDirection, ExpandOp, FilterOp,
    HorizontalAggregateOp, IntersectOp, JoinOp, JoinType, LeftJoinOp, LimitOp, LogicalExpression,
    LogicalOperator, LogicalPlan, MapCollectOp, MergeOp, MergeRelationshipOp, MultiWayJoinOp,
    NodeScanOp, OtherwiseOp, PathMode, RemoveLabelOp, ReturnOp, SetPropertyOp, ShortestPathOp,
    SkipOp, SortOp, SortOrder, UnaryOp, UnionOp, UnwindOp,
};
use obrain_common::types::{EpochId, NodeId, TransactionId};
use obrain_common::types::{LogicalType, Value};
use obrain_common::utils::error::{Error, Result};
use obrain_core::execution::AdaptiveContext;
use obrain_core::execution::operators::{
    AddLabelOperator, AggregateExpr as PhysicalAggregateExpr, ApplyOperator, ConstraintValidator,
    CreateEdgeOperator, CreateNodeOperator, DeleteEdgeOperator, DeleteNodeOperator, EmptyOperator,
    EntityKind, ExecutionPathMode, ExpandOperator, ExpandStep, ExpressionPredicate,
    FactorizedAggregate, FactorizedAggregateOperator, FilterExpression, FilterOperator,
    HashAggregateOperator, HashJoinOperator, HorizontalAggregateOperator, IndexSeekJoinOperator,
    JoinType as PhysicalJoinType, LazyFactorizedChainOperator, LeapfrogJoinOperator,
    LoadDataOperator, MapCollectOperator, MergeConfig, MergeOperator, MergeRelationshipConfig,
    MergeRelationshipOperator, NestedLoopJoinOperator, NodeListOperator, NullOrder, Operator,
    ParameterScanOperator, ProjectExpr, ProjectOperator, PropertySource, RemoveLabelOperator,
    ScalarResultOperator, ScanOperator, SetPropertyOperator, ShortestPathOperator,
    SimpleAggregateOperator, SortDirection, SortKey as PhysicalSortKey, SortOperator,
    UnwindOperator, VariableLengthExpandOperator,
};
use obrain_core::graph::{Direction, GraphStore, GraphStoreMut};
use std::collections::HashMap;
use std::sync::Arc;

use crate::query::planner::common;
use crate::query::planner::common::expression_to_string;
use crate::query::planner::{
    PhysicalPlan, convert_aggregate_function, convert_binary_op, convert_unary_op,
    value_to_logical_type,
};
use crate::transaction::TransactionManager;

/// Range bounds for property-based range queries.
struct RangeBounds<'a> {
    min: Option<&'a Value>,
    max: Option<&'a Value>,
    min_inclusive: bool,
    max_inclusive: bool,
}

/// Converts a logical plan to a physical operator tree for LPG stores.
pub struct Planner {
    /// The graph store (supports both read and write operations).
    pub(super) store: Arc<dyn GraphStoreMut>,
    /// Transaction manager for MVCC operations.
    pub(super) transaction_manager: Option<Arc<TransactionManager>>,
    /// Current transaction ID (if in a transaction).
    pub(super) transaction_id: Option<TransactionId>,
    /// Epoch to use for visibility checks.
    pub(super) viewing_epoch: EpochId,
    /// Counter for generating unique anonymous edge column names.
    pub(super) anon_edge_counter: std::cell::Cell<u32>,
    /// (#482, cas M4) Nombre de lignes EXACT du dernier `Filter` dont
    /// `try_plan_filter_with_property_index` a matérialisé la liste sans
    /// prédicat résiduel, avec l'ADRESSE de ce `FilterOp`. Lu par
    /// `borne_inferieure` : une adresse différente ne vaut rien.
    pub(super) cardinalite_exacte: std::cell::Cell<Option<(usize, u128)>>,
    /// Whether to use factorized execution for multi-hop queries.
    pub(super) factorized_execution: bool,
    /// Variables that hold scalar values (from UNWIND/FOR), not node/edge IDs.
    /// Used by plan_return to assign `LogicalType::Any` instead of `Node`.
    pub(super) scalar_columns: std::cell::RefCell<std::collections::HashSet<String>>,
    /// Variables that hold edge IDs (from MATCH edge patterns).
    /// Used by plan_return to emit `EdgeResolve` instead of `NodeResolve`.
    pub(super) edge_columns: std::cell::RefCell<std::collections::HashSet<String>>,
    /// (obrain#196, D1) Colonnes qui portent une LISTE d'identifiants de nœuds
    /// (`collect(n)` sur une variable de nœud). Elles restent scalaires dans
    /// la requête — `UNWIND` puis `MATCH` lisent les identifiants — et seul
    /// le RETURN final résout chaque élément (`NodeListResolve`).
    pub(super) node_list_columns: std::cell::RefCell<std::collections::HashSet<String>>,
    /// Jumeau arête de `node_list_columns` (`collect(r)`, `EdgeListResolve`).
    pub(super) edge_list_columns: std::cell::RefCell<std::collections::HashSet<String>>,
    /// Optional constraint validator for schema enforcement during mutations.
    pub(super) validator: Option<Arc<dyn ConstraintValidator>>,
    /// Catalog for user-defined procedure lookup.
    pub(super) catalog: Option<Arc<crate::catalog::Catalog>>,
    /// Shared parameter state for the currently planning correlated Apply.
    /// Set by `plan_apply` before planning the inner operator, consumed by
    /// `plan_operator` when encountering `ParameterScan`.
    pub(super) correlated_param_state:
        std::cell::RefCell<Option<Arc<obrain_core::execution::operators::ParameterState>>>,
    /// Combien de fois se joue ce que l'on planifie : une, ou une par ligne de ce qui entoure
    /// un sous-plan corrélé ([`Self::rejoue`]).
    pub(super) rejeux: std::cell::Cell<u128>,
    /// Ce que ce plan a déjà dit au magasin relire faute d'un index, par propriété et par
    /// étiquette, et sa réponse : une clause planifiée deux fois ne se compte qu'une.
    pub(super) index_demandes: std::cell::RefCell<HashMap<(String, Option<String>), (u64, bool)>>,
    /// Variables from variable-length expand patterns (group-list variables).
    /// Used by the aggregate planner to detect horizontal aggregation (GE09).
    pub(super) group_list_variables: std::cell::RefCell<std::collections::HashSet<String>>,
    /// Ce que désignent, dans la requête englobante, les noms que le sous-plan
    /// corrélé en cours importe (les colonnes de son `ParameterScan`). Posé par
    /// `plan_apply`, lu par [`Self::genres_visibles`].
    genres_importes: std::cell::RefCell<genres::Noms>,
    /// Ce que le plan dit de ses noms, relevé à la racine (`valeurs.rs`).
    noms_du_plan: std::cell::RefCell<valeurs::NomsDuPlan>,
    /// (NATIF-J6) Restriction du prochain NodeScan NU d'une variable a une
    /// liste EXACTE de NodeId — les k rendus par l'index ordonne par valeur pour
    /// `ORDER BY <prop> LIMIT k`. Pose par `try_plan_order_by_index` juste avant
    /// `plan_sort`, consomme par `plan_node_scan` (qui emet alors un
    /// `NodeListOperator` au lieu du balayage complet), remis a `None` apres.
    pub(super) restriction_scan:
        std::cell::RefCell<Option<(String, Vec<obrain_common::types::NodeId>)>>,
    /// (LIMIT-croissant) Plafond du prochain NodeScan NU d'une variable, posé
    /// par `plan_limit` quand la forme est `Limit -> [Return|Project] ->
    /// Expand -> NodeScan`. `plan_node_scan` le consomme (`with_max_rows`) ;
    /// le scan fait CROÎTRE ce plafond tant que le consommateur n'a pas ses
    /// lignes, donc jamais de sous-livraison. Remis à `None` après.
    pub(super) limit_scan_cap: std::cell::RefCell<Option<(String, usize)>>,
    /// (obrain#189) Marqueur des colonnes internes de segment de la requête en
    /// cours, transmis par le point d'appel (voir `avec_marqueur_segment`).
    pub(super) marqueur_segment: std::cell::RefCell<Option<String>>,
    /// Voir `LogicalPlan::loops_both_ways`.
    boucles_dans_les_deux_sens: std::cell::Cell<bool>,
    /// Combien de nœuds porte chaque étiquette demandée par ce plan, et combien en tout.
    noeuds_par_label: std::cell::RefCell<HashMap<Option<String>, u128>>,
    /// D'où partent les motifs, d'après `OBRAIN_DEPART`.
    depart: std::cell::OnceCell<ancrage::Reglage>,
    /// Ce que désignent les égalités déjà rencontrées dans ce plan.
    designations: std::cell::RefCell<Vec<ancrage::Designation>>,
    /// Les sauts, par leur adresse, qu'un filtre en cours de planification ferme sur ce nœud.
    fermetures: std::cell::RefCell<Vec<(usize, String)>>,
    /// Les noms frais déjà donnés à un nœud repris de la ligne.
    noms_frais: std::cell::RefCell<std::collections::HashSet<String>>,
    /// Le plan est à montrer, pas à jouer.
    pour_explain: std::cell::Cell<bool>,
    /// When true, each physical operator is wrapped in `ProfiledOperator`.
    profiling: std::cell::Cell<bool>,
    /// Profile entries collected during planning (post-order).
    profile_entries: std::cell::RefCell<Vec<crate::query::profile::ProfileEntry>>,
    /// Profondeur de l'appel de `plan_operator` en cours (0 à la racine).
    /// Chaque entrée de profil la porte : c'est elle qui permet de rebâtir
    /// l'arbre de ce qui a été réellement planifié (#189).
    profondeur_profil: std::cell::Cell<usize>,
    /// Un opérateur au-dessus de celui qu'on planifie peut cesser de tirer
    /// avant la fin (`LIMIT`, jointure, `FINISH` = `LIMIT 0`) : une écriture
    /// planifiée ici doit aller au bout d'elle-même (#516).
    arret_possible_au_dessus: std::cell::Cell<bool>,
    /// Nombre de lignes que la suite lira au plus (`LIMIT k` au-dessus, à
    /// lignes constantes jusqu'ici) : borne ce qu'une écriture garde.
    plafond_lignes: std::cell::Cell<Option<usize>>,
    /// L'opérateur qu'on planifie est sous un `RETURN` ou sous une écriture : un `RETURN`
    /// rencontré là n'est pas le dernier mot de la requête (#582), voir
    /// [`Self::plan_retour_interieur`].
    sous_une_clause: std::cell::Cell<bool>,
    /// Barrière entre clauses (#522) : voir `barriere.rs`.
    barriere: barriere::Etat,
    /// Écritures enveloppées dans un `EagerOperator`, dans l'ordre de
    /// planification : la racine du plan les épuise si personne ne l'a fait.
    ecritures_en_attente:
        std::cell::RefCell<Vec<obrain_core::execution::operators::EcritureEnAttente>>,
    /// Optional write tracker for recording writes during mutations.
    write_tracker: Option<obrain_core::execution::operators::SharedWriteTracker>,
    /// Session context for introspection functions (info, schema, current_schema, etc.).
    pub(super) session_context: obrain_core::execution::operators::SessionContext,
    /// When true, expand operators use epoch-only visibility (no MVCC version
    /// chain walks).  Set when the plan contains no mutations, so PENDING
    /// writes are impossible to observe.
    pub(super) read_only: bool,
    /// Optional cognitive engine for cognitive UDFs and procedures.
    #[cfg(feature = "cognitive")]
    pub(super) cognitive_engine: Option<Arc<dyn obrain_cognitive::CognitiveEngine>>,
    /// Optional typed substrate handle for substrate-native procedures
    /// (`CALL obrain.window_2d`, RFC zorder-superposition C5). Mirrors the
    /// `cognitive_engine` wiring pattern: ObrainDB → Session →
    /// QueryProcessor → Planner. `None` on non-substrate backends → the
    /// window procedure answers "requires a substrate-backed database".
    pub(super) substrate_store: Option<Arc<obrain_substrate::SubstrateStore>>,
    /// Optional CDC log handle (feature `cdc`) for change-data procedures
    /// (`CALL obrain.search_delta`). Mirrors `substrate_store` wiring:
    /// ObrainDB → Session → QueryProcessor → Planner. `None` quand le CDC
    /// n'est pas compilé/attaché → la procédure répond "CDC unavailable".
    #[cfg(feature = "cdc")]
    pub(super) cdc_log: Option<Arc<crate::cdc::CdcLog>>,
    /// Poignée de recherche hybride (`CALL obrain.hybrid_search`, feature
    /// `hybrid-search`). Les index texte/vecteur vivent dans `ObrainDB`, pas
    /// dans le store : même câblage que `substrate_store` (ObrainDB → Session
    /// → QueryProcessor → Planner). `None` → la procédure répond « aucune
    /// base attachée ».
    #[cfg(feature = "hybrid-search")]
    pub(super) recherche_hybride:
        Option<Arc<dyn crate::database::hybrid_procedure::RechercheHybride>>,
    /// Poignée des index vectoriels nommés (`CALL db.index.vector.queryNodes`,
    /// #209). Même câblage que `recherche_hybride` ; `None` → la procédure
    /// répond « aucune base attachée ».
    #[cfg(feature = "vector-index")]
    pub(super) index_vectoriels_nommes:
        Option<Arc<dyn crate::database::vector_query_nodes::IndexVectorielsNommes>>,
    /// Poignée des index spatiaux : `Some` quand la base en porte, et c'est
    /// elle qui décide de router un prédicat de distance vers un scan d'index.
    pub(super) index_spatiaux: Option<Arc<dyn crate::database::spatial_procedure::IndexSpatiaux>>,
}

impl Planner {
    /// Creates a new planner with the given store.
    ///
    /// This creates a planner without transaction context, using the current
    /// epoch from the store for visibility.
    #[must_use]
    pub fn new(store: Arc<dyn GraphStoreMut>) -> Self {
        let epoch = store.current_epoch();
        Self {
            store,
            transaction_manager: None,
            transaction_id: None,
            viewing_epoch: epoch,
            anon_edge_counter: std::cell::Cell::new(0),
            cardinalite_exacte: std::cell::Cell::new(None),
            factorized_execution: true,
            scalar_columns: std::cell::RefCell::new(std::collections::HashSet::new()),
            edge_columns: std::cell::RefCell::new(std::collections::HashSet::new()),
            node_list_columns: std::cell::RefCell::new(std::collections::HashSet::new()),
            edge_list_columns: std::cell::RefCell::new(std::collections::HashSet::new()),
            validator: None,
            catalog: None,
            correlated_param_state: std::cell::RefCell::new(None),
            rejeux: std::cell::Cell::new(1),
            index_demandes: std::cell::RefCell::default(),
            group_list_variables: std::cell::RefCell::new(std::collections::HashSet::new()),
            genres_importes: std::cell::RefCell::new(genres::Noms::new()),
            noms_du_plan: std::cell::RefCell::default(),
            restriction_scan: std::cell::RefCell::new(None),
            marqueur_segment: std::cell::RefCell::new(None),
            limit_scan_cap: std::cell::RefCell::new(None),
            noeuds_par_label: std::cell::RefCell::default(),
            depart: std::cell::OnceCell::new(),
            designations: std::cell::RefCell::default(),
            fermetures: std::cell::RefCell::default(),
            noms_frais: std::cell::RefCell::default(),
            pour_explain: std::cell::Cell::new(false),
            boucles_dans_les_deux_sens: std::cell::Cell::new(false),
            profiling: std::cell::Cell::new(false),
            profile_entries: std::cell::RefCell::new(Vec::new()),
            profondeur_profil: std::cell::Cell::new(0),
            arret_possible_au_dessus: std::cell::Cell::new(false),
            plafond_lignes: std::cell::Cell::new(None),
            sous_une_clause: std::cell::Cell::new(false),
            barriere: barriere::Etat::default(),
            ecritures_en_attente: std::cell::RefCell::new(Vec::new()),
            write_tracker: None,
            session_context: obrain_core::execution::operators::SessionContext::default(),
            read_only: false,
            #[cfg(feature = "cognitive")]
            cognitive_engine: None,
            substrate_store: None,
            #[cfg(feature = "cdc")]
            cdc_log: None,
            #[cfg(feature = "hybrid-search")]
            recherche_hybride: None,
            index_spatiaux: None,
            #[cfg(feature = "vector-index")]
            index_vectoriels_nommes: None,
        }
    }

    /// Creates a new planner with transaction context for MVCC-aware planning.
    #[must_use]
    pub fn with_context(
        store: Arc<dyn GraphStoreMut>,
        transaction_manager: Arc<TransactionManager>,
        transaction_id: Option<TransactionId>,
        viewing_epoch: EpochId,
    ) -> Self {
        use crate::transaction::TransactionWriteTracker;

        // Scope du graphe écrit : deux graphes (stores substrate distincts)
        // allouent chacun leurs NodeId de 1 → sans scope, le write_set global
        // du manager crée des FAUX conflits inter-graphes (RFC multi-writer
        // B1, 2026-09-06). Le tracker enregistre (scope, entité).
        let scope = store.graph_scope();

        // Create write tracker when there's an active transaction
        let write_tracker: Option<obrain_core::execution::operators::SharedWriteTracker> =
            transaction_id.map(
                |tx| -> obrain_core::execution::operators::SharedWriteTracker {
                    Arc::new(
                        TransactionWriteTracker::new(Arc::clone(&transaction_manager), scope)
                            .sur(Arc::clone(&store), tx),
                    )
                },
            );

        Self {
            store,
            transaction_manager: Some(transaction_manager),
            transaction_id,
            viewing_epoch,
            anon_edge_counter: std::cell::Cell::new(0),
            cardinalite_exacte: std::cell::Cell::new(None),
            factorized_execution: true,
            scalar_columns: std::cell::RefCell::new(std::collections::HashSet::new()),
            edge_columns: std::cell::RefCell::new(std::collections::HashSet::new()),
            node_list_columns: std::cell::RefCell::new(std::collections::HashSet::new()),
            edge_list_columns: std::cell::RefCell::new(std::collections::HashSet::new()),
            validator: None,
            catalog: None,
            correlated_param_state: std::cell::RefCell::new(None),
            rejeux: std::cell::Cell::new(1),
            index_demandes: std::cell::RefCell::default(),
            group_list_variables: std::cell::RefCell::new(std::collections::HashSet::new()),
            genres_importes: std::cell::RefCell::new(genres::Noms::new()),
            noms_du_plan: std::cell::RefCell::default(),
            restriction_scan: std::cell::RefCell::new(None),
            marqueur_segment: std::cell::RefCell::new(None),
            limit_scan_cap: std::cell::RefCell::new(None),
            noeuds_par_label: std::cell::RefCell::default(),
            depart: std::cell::OnceCell::new(),
            designations: std::cell::RefCell::default(),
            fermetures: std::cell::RefCell::default(),
            noms_frais: std::cell::RefCell::default(),
            pour_explain: std::cell::Cell::new(false),
            boucles_dans_les_deux_sens: std::cell::Cell::new(false),
            profiling: std::cell::Cell::new(false),
            profile_entries: std::cell::RefCell::new(Vec::new()),
            profondeur_profil: std::cell::Cell::new(0),
            arret_possible_au_dessus: std::cell::Cell::new(false),
            plafond_lignes: std::cell::Cell::new(None),
            sous_une_clause: std::cell::Cell::new(false),
            barriere: barriere::Etat::default(),
            ecritures_en_attente: std::cell::RefCell::new(Vec::new()),
            write_tracker,
            session_context: obrain_core::execution::operators::SessionContext::default(),
            read_only: false,
            #[cfg(feature = "cognitive")]
            cognitive_engine: None,
            substrate_store: None,
            #[cfg(feature = "cdc")]
            cdc_log: None,
            #[cfg(feature = "hybrid-search")]
            recherche_hybride: None,
            index_spatiaux: None,
            #[cfg(feature = "vector-index")]
            index_vectoriels_nommes: None,
        }
    }

    /// Marks this planner as planning a read-only query (no mutations),
    /// enabling fast-path visibility checks in expand operators.
    #[must_use]
    pub fn with_read_only(mut self, read_only: bool) -> Self {
        self.read_only = read_only;
        self
    }

    /// Sets the cognitive engine for cognitive UDFs and procedures.
    #[cfg(feature = "cognitive")]
    #[must_use]
    pub fn with_cognitive_engine(
        mut self,
        engine: Arc<dyn obrain_cognitive::CognitiveEngine>,
    ) -> Self {
        self.cognitive_engine = Some(engine);
        self
    }

    /// Attaches the typed substrate handle so substrate-native procedures
    /// (`CALL obrain.window_2d`) can resolve at plan time. Mirrors
    /// [`Self::with_cognitive_engine`]; a planner built without it simply
    /// reports "requires a substrate-backed database" for those procedures.
    #[must_use]
    pub fn with_substrate_store(mut self, store: Arc<obrain_substrate::SubstrateStore>) -> Self {
        self.substrate_store = Some(store);
        self
    }

    /// Attaches the CDC log so change-data procedures (`CALL
    /// obrain.search_delta`) resolve at plan time. Mirrors
    /// [`Self::with_substrate_store`].
    #[cfg(feature = "cdc")]
    #[must_use]
    pub fn with_cdc_log(mut self, cdc: Arc<crate::cdc::CdcLog>) -> Self {
        self.cdc_log = Some(cdc);
        self
    }

    /// Attache la poignée de recherche hybride pour que
    /// `CALL obrain.hybrid_search` se résolve à la planification. Même
    /// câblage que [`Self::with_substrate_store`].
    #[cfg(feature = "hybrid-search")]
    #[must_use]
    pub fn with_recherche_hybride(
        mut self,
        poignee: Arc<dyn crate::database::hybrid_procedure::RechercheHybride>,
    ) -> Self {
        self.recherche_hybride = Some(poignee);
        self
    }

    /// Pose la poignée des index spatiaux : c'est elle qui fait router un
    /// prédicat de distance vers un scan d'index au lieu d'un balayage.
    #[must_use]
    pub fn with_index_spatiaux(
        mut self,
        poignee: Arc<dyn crate::database::spatial_procedure::IndexSpatiaux>,
    ) -> Self {
        self.index_spatiaux = Some(poignee);
        self
    }

    /// Attache la poignée des index vectoriels nommés pour que `CALL
    /// db.index.vector.queryNodes` se résolve à la planification (#209).
    #[cfg(feature = "vector-index")]
    #[must_use]
    pub fn with_index_vectoriels_nommes(
        mut self,
        poignee: Arc<dyn crate::database::vector_query_nodes::IndexVectorielsNommes>,
    ) -> Self {
        self.index_vectoriels_nommes = Some(poignee);
        self
    }

    /// Returns the viewing epoch for this planner.
    #[must_use]
    pub fn viewing_epoch(&self) -> EpochId {
        self.viewing_epoch
    }

    /// Returns the transaction ID for this planner, if any.
    #[must_use]
    pub fn transaction_id(&self) -> Option<TransactionId> {
        self.transaction_id
    }

    /// Returns a reference to the transaction manager, if available.
    #[must_use]
    pub fn transaction_manager(&self) -> Option<&Arc<TransactionManager>> {
        self.transaction_manager.as_ref()
    }

    /// Enables or disables factorized execution for multi-hop queries.
    #[must_use]
    pub fn with_factorized_execution(mut self, enabled: bool) -> Self {
        self.factorized_execution = enabled;
        self
    }

    /// Sets the constraint validator for schema enforcement during mutations.
    #[must_use]
    pub fn with_validator(mut self, validator: Arc<dyn ConstraintValidator>) -> Self {
        self.validator = Some(validator);
        self
    }

    /// Attache le catalogue de la base : ses procédures, et ses contraintes, que les écritures
    /// de ce planificateur respecteront. Les deux vont ensemble : un planificateur qui n'avait
    /// que le premier écrivait sans aucun contrôle (obrain#559). Ce qu'il met en défaut va dans
    /// `suspectes`, que l'appelant juge quand l'instruction finit.
    #[must_use]
    pub(crate) fn avec_catalogue(
        self,
        catalog: Arc<crate::catalog::Catalog>,
        suspectes: Arc<crate::catalog::Suspectes>,
    ) -> Self {
        let controleur = crate::catalog::CatalogConstraintValidator::new(Arc::clone(&catalog))
            .with_store(Arc::clone(&self.store))
            .avec_suspectes(suspectes);
        self.with_catalog(catalog)
            .with_validator(Arc::new(controleur))
    }

    /// Sets the catalog for user-defined procedure lookup.
    #[must_use]
    pub fn with_catalog(mut self, catalog: Arc<crate::catalog::Catalog>) -> Self {
        self.catalog = Some(catalog);
        self
    }

    /// Sets the session context for introspection functions.
    #[must_use]
    pub fn with_session_context(
        mut self,
        context: obrain_core::execution::operators::SessionContext,
    ) -> Self {
        self.session_context = context;
        self
    }

    /// Vrai si `outer` PROLONGE `inner` : il part du nœud où `inner` arrive.
    ///
    /// C'est la condition d'une chaîne factorisée. Le chemin factorisé
    /// (`plan_expand_chain`) lit la source de chaque saut à partir du 2ᵉ dans
    /// la CIBLE du saut précédent, sans regarder `from_variable` : deux
    /// `Expand` consécutifs qui partent de nœuds différents (`MATCH (a)-->(b)
    /// MATCH (x)-->(a)` : le second part de `a`, pas de `b`) n'en forment pas
    /// une, et les traiter comme telle faisait partir le second de `b` —
    /// résultat faux, sans erreur, alors que le plan affiché était juste.
    fn continues_chain(outer: &ExpandOp, inner: &ExpandOp) -> bool {
        outer.from_variable == inner.to_variable
    }

    /// Counts consecutive single-hop expand operations that form a CHAIN
    /// (each one starts where the previous one arrives).
    ///
    /// Returns the count and the deepest operator of the chain's input (its base).
    fn count_expand_chain(op: &LogicalOperator) -> (usize, &LogicalOperator) {
        match op {
            LogicalOperator::Expand(expand) => {
                // (obrain#189) Une expansion nommee (chemin de motif) n'entre
                // jamais dans une chaine factorisee : elle porte son propre
                // chemin, que la chaine ignore.
                let is_single_hop = expand.une_seule_relation() && expand.path_alias.is_none();

                if is_single_hop {
                    if let LogicalOperator::Expand(inner) = expand.input.as_ref()
                        && !Self::continues_chain(expand, inner)
                    {
                        // `expand.input` est le socle de cette chaîne (un autre
                        // `Expand`, planifié seul).
                        return (1, &expand.input);
                    }
                    let (inner_count, base) = Self::count_expand_chain(&expand.input);
                    (inner_count + 1, base)
                } else {
                    (0, op)
                }
            }
            _ => (0, op),
        }
    }

    /// Collects expand operations from the outermost down to the base.
    ///
    /// Returns expands in order from innermost (base) to outermost.
    fn collect_expand_chain(op: &LogicalOperator) -> Vec<&ExpandOp> {
        let mut chain = Vec::new();
        let mut current = op;

        while let LogicalOperator::Expand(expand) = current {
            // (obrain#189) Une expansion nommee n'appartient pas a la chaine.
            let is_single_hop = expand.une_seule_relation() && expand.path_alias.is_none();
            if !is_single_hop {
                break;
            }
            chain.push(expand);
            current = &expand.input;
            if let LogicalOperator::Expand(inner) = current
                && !Self::continues_chain(expand, inner)
            {
                break;
            }
        }

        chain.reverse();
        chain
    }

    /// (obrain#189) Transmet le marqueur des colonnes internes de la requête
    /// planifiée. Le point d'appel le calcule à partir du texte de la requête
    /// (`plan::marqueur_segment_pour`), comme le traducteur : pas de champ
    /// dans `LogicalPlan`, donc aucune rupture de sa forme publique.
    pub(crate) fn avec_marqueur_segment(self, marqueur: String) -> Self {
        *self.marqueur_segment.borrow_mut() = Some(marqueur);
        self
    }

    /// (obrain#189) Vrai si `nom` est une colonne INTERNE de segment de la requete
    /// en cours : elle porte le marqueur, que le texte de la requete ne contient pas.
    pub(super) fn est_colonne_interne(&self, nom: &str) -> bool {
        self.marqueur_segment
            .borrow()
            .as_deref()
            .is_some_and(|m| nom.contains(m))
    }

    /// Les relations que suit une expansion depuis un nœud. Un motif sans direction suit
    /// chacune une fois ; un `both()` de Gremlin, une boucle dans ses deux sens.
    fn sens(&self, direction: ExpandDirection) -> Direction {
        match direction {
            ExpandDirection::Outgoing => Direction::Outgoing,
            ExpandDirection::Incoming => Direction::Incoming,
            ExpandDirection::Both if self.boucles_dans_les_deux_sens.get() => Direction::Both,
            ExpandDirection::Both => Direction::Undirected,
        }
    }

    /// Planifie la racine d'un plan, avec ce que son langage demande.
    ///
    /// Si des écritures ont été enveloppées dans un `EagerOperator`, la racine
    /// les épuise à la fin du flux : `LIMIT 0` ne tire pas son enfant et une
    /// jointure à droite vide ne tire pas sa gauche, donc personne d'autre ne
    /// le ferait (#516).
    fn planifier_racine(&self, plan: &LogicalPlan) -> Result<(Box<dyn Operator>, Vec<String>)> {
        // Avant tout le reste : ce qui suit lit le plan pour décider.
        let reancre = self.partir_des_noeuds_fixes(&plan.root);
        let racine = reancre.as_ref().unwrap_or(&plan.root);
        self.boucles_dans_les_deux_sens.set(plan.loops_both_ways);
        self.ecritures_en_attente.borrow_mut().clear();
        self.arret_possible_au_dessus.set(false);
        self.plafond_lignes.set(None);
        self.sous_une_clause.set(false);
        self.barriere.initialiser(racine);
        let noms = valeurs::NomsDuPlan::lire(racine);
        motifs::verifier(racine, &noms.suspects)?;
        self.noms_du_plan.replace(noms);
        let resultat = self.plan_operator(racine);
        // `racine` peut être un plan réancré, qui meurt avec cet appel.
        self.barriere.oublier_le_plan();
        let en_attente: Vec<_> = self.ecritures_en_attente.borrow_mut().drain(..).collect();
        let (operator, columns) = resultat?;
        if en_attente.is_empty() {
            return Ok((operator, columns));
        }
        Ok((
            Box::new(
                obrain_core::execution::operators::FinirLesEcrituresOperator::new(
                    operator, en_attente,
                ),
            ),
            columns,
        ))
    }

    /// Le plan que [`plan`](Self::plan) jouera, pour `EXPLAIN` : ses motifs partent d'où ils
    /// partiront.
    #[must_use]
    pub(crate) fn tel_que_joue(&self, mut plan: LogicalPlan) -> LogicalPlan {
        self.pour_explain.set(true);
        if let Some(racine) = self.partir_des_noeuds_fixes(&plan.root) {
            plan.root = racine;
        }
        plan
    }

    /// Plans a logical plan into a physical operator.
    pub fn plan(&self, logical_plan: &LogicalPlan) -> Result<PhysicalPlan> {
        let _span = tracing::debug_span!("obrain::query::plan").entered();
        let (operator, columns) = self.planifier_racine(logical_plan)?;
        Ok(PhysicalPlan {
            operator,
            columns,
            adaptive_context: None,
        })
    }

    /// Plans a logical plan with profiling: each physical operator is wrapped
    /// in [`ProfiledOperator`](obrain_core::execution::ProfiledOperator) to
    /// collect row counts and timing. Returns the physical plan together with
    /// the collected [`ProfileEntry`](crate::query::profile::ProfileEntry)
    /// items in post-order (children before parents).
    pub fn plan_profiled(
        &self,
        logical_plan: &LogicalPlan,
    ) -> Result<(PhysicalPlan, Vec<crate::query::profile::ProfileEntry>)> {
        self.profiling.set(true);
        self.profile_entries.borrow_mut().clear();
        self.profondeur_profil.set(0);

        let result = self.planifier_racine(logical_plan);

        self.profiling.set(false);
        let (operator, columns) = result?;
        let entries = self.profile_entries.borrow_mut().drain(..).collect();

        Ok((
            PhysicalPlan {
                operator,
                columns,
                adaptive_context: None,
            },
            entries,
        ))
    }

    /// Plans a logical plan with adaptive execution support.
    pub fn plan_adaptive(&self, logical_plan: &LogicalPlan) -> Result<PhysicalPlan> {
        let (operator, columns) = self.planifier_racine(logical_plan)?;

        let mut adaptive_context = AdaptiveContext::new();
        self.collect_cardinality_estimates(&logical_plan.root, &mut adaptive_context, 0);

        Ok(PhysicalPlan {
            operator,
            columns,
            adaptive_context: Some(adaptive_context),
        })
    }

    /// Collects cardinality estimates from the logical plan into an adaptive context.
    fn collect_cardinality_estimates(
        &self,
        op: &LogicalOperator,
        ctx: &mut AdaptiveContext,
        depth: usize,
    ) {
        match op {
            LogicalOperator::NodeScan(scan) => {
                let estimate = if let Some(label) = &scan.label {
                    self.store.node_count_hint(Some(label)) as f64
                } else {
                    self.store.node_count_hint(None) as f64
                };
                let id = format!("scan_{}", scan.variable);
                ctx.set_estimate(&id, estimate);

                if let Some(input) = &scan.input {
                    self.collect_cardinality_estimates(input, ctx, depth + 1);
                }
            }
            LogicalOperator::Filter(filter) => {
                let input_estimate = self.estimate_cardinality(&filter.input);
                let estimate = input_estimate * 0.3;
                let id = format!("filter_{depth}");
                ctx.set_estimate(&id, estimate);

                self.collect_cardinality_estimates(&filter.input, ctx, depth + 1);
            }
            LogicalOperator::Expand(expand) => {
                let input_estimate = self.estimate_cardinality(&expand.input);
                let stats = self.store.statistics();
                let avg_degree = self.estimate_expand_degree(&stats, expand);
                let estimate = input_estimate * avg_degree;
                let id = format!("expand_{}", expand.to_variable);
                ctx.set_estimate(&id, estimate);

                self.collect_cardinality_estimates(&expand.input, ctx, depth + 1);
            }
            LogicalOperator::Join(join) => {
                let left_est = self.estimate_cardinality(&join.left);
                let right_est = self.estimate_cardinality(&join.right);
                let estimate = (left_est * right_est).sqrt();
                let id = format!("join_{depth}");
                ctx.set_estimate(&id, estimate);

                self.collect_cardinality_estimates(&join.left, ctx, depth + 1);
                self.collect_cardinality_estimates(&join.right, ctx, depth + 1);
            }
            LogicalOperator::Aggregate(agg) => {
                let input_estimate = self.estimate_cardinality(&agg.input);
                let estimate = if agg.group_by.is_empty() {
                    1.0
                } else {
                    (input_estimate * 0.1).max(1.0)
                };
                let id = format!("aggregate_{depth}");
                ctx.set_estimate(&id, estimate);

                self.collect_cardinality_estimates(&agg.input, ctx, depth + 1);
            }
            LogicalOperator::Distinct(distinct) => {
                let input_estimate = self.estimate_cardinality(&distinct.input);
                let estimate = (input_estimate * 0.5).max(1.0);
                let id = format!("distinct_{depth}");
                ctx.set_estimate(&id, estimate);

                self.collect_cardinality_estimates(&distinct.input, ctx, depth + 1);
            }
            LogicalOperator::Return(ret) => {
                self.collect_cardinality_estimates(&ret.input, ctx, depth + 1);
            }
            LogicalOperator::Limit(limit) => {
                let input_estimate = self.estimate_cardinality(&limit.input);
                let estimate = (input_estimate).min(limit.count.estimate());
                let id = format!("limit_{depth}");
                ctx.set_estimate(&id, estimate);

                self.collect_cardinality_estimates(&limit.input, ctx, depth + 1);
            }
            LogicalOperator::Skip(skip) => {
                let input_estimate = self.estimate_cardinality(&skip.input);
                let estimate = (input_estimate - skip.count.estimate()).max(0.0);
                let id = format!("skip_{depth}");
                ctx.set_estimate(&id, estimate);

                self.collect_cardinality_estimates(&skip.input, ctx, depth + 1);
            }
            LogicalOperator::Sort(sort) => {
                self.collect_cardinality_estimates(&sort.input, ctx, depth + 1);
            }
            LogicalOperator::Union(union) => {
                let estimate: f64 = union
                    .inputs
                    .iter()
                    .map(|input| self.estimate_cardinality(input))
                    .sum();
                let id = format!("union_{depth}");
                ctx.set_estimate(&id, estimate);

                for input in &union.inputs {
                    self.collect_cardinality_estimates(input, ctx, depth + 1);
                }
            }
            _ => {
                // For other operators, try to recurse into known input patterns
            }
        }
    }

    /// Estimates cardinality for a logical operator subtree.
    fn estimate_cardinality(&self, op: &LogicalOperator) -> f64 {
        match op {
            LogicalOperator::NodeScan(scan) => {
                if let Some(label) = &scan.label {
                    self.store.node_count_hint(Some(label)) as f64
                } else {
                    self.store.node_count_hint(None) as f64
                }
            }
            LogicalOperator::Filter(filter) => self.estimate_cardinality(&filter.input) * 0.3,
            LogicalOperator::Expand(expand) => {
                let stats = self.store.statistics();
                let avg_degree = self.estimate_expand_degree(&stats, expand);
                self.estimate_cardinality(&expand.input) * avg_degree
            }
            LogicalOperator::Join(join) => {
                let left = self.estimate_cardinality(&join.left);
                let right = self.estimate_cardinality(&join.right);
                (left * right).sqrt()
            }
            LogicalOperator::Aggregate(agg) => {
                if agg.group_by.is_empty() {
                    1.0
                } else {
                    (self.estimate_cardinality(&agg.input) * 0.1).max(1.0)
                }
            }
            LogicalOperator::Distinct(distinct) => {
                (self.estimate_cardinality(&distinct.input) * 0.5).max(1.0)
            }
            LogicalOperator::Return(ret) => self.estimate_cardinality(&ret.input),
            LogicalOperator::Limit(limit) => self
                .estimate_cardinality(&limit.input)
                .min(limit.count.estimate()),
            LogicalOperator::Skip(skip) => {
                (self.estimate_cardinality(&skip.input) - skip.count.estimate()).max(0.0)
            }
            LogicalOperator::Sort(sort) => self.estimate_cardinality(&sort.input),
            LogicalOperator::Union(union) => union
                .inputs
                .iter()
                .map(|input| self.estimate_cardinality(input))
                .sum(),
            LogicalOperator::Except(except) => {
                let left = self.estimate_cardinality(&except.left);
                let right = self.estimate_cardinality(&except.right);
                (left - right).max(0.0)
            }
            LogicalOperator::Intersect(intersect) => {
                let left = self.estimate_cardinality(&intersect.left);
                let right = self.estimate_cardinality(&intersect.right);
                left.min(right)
            }
            LogicalOperator::Otherwise(otherwise) => self
                .estimate_cardinality(&otherwise.left)
                .max(self.estimate_cardinality(&otherwise.right)),
            _ => 1000.0,
        }
    }

    /// Estimates the average edge degree for an expand operation using store statistics.
    fn estimate_expand_degree(
        &self,
        stats: &obrain_core::statistics::Statistics,
        expand: &ExpandOp,
    ) -> f64 {
        let outgoing = !matches!(expand.direction, ExpandDirection::Incoming);
        let interne = if expand.edge_types.len() == 1 {
            stats.estimate_avg_degree(&expand.edge_types[0], outgoing)
        } else if stats.total_nodes > 0 {
            (stats.total_edges as f64 / stats.total_nodes as f64).max(1.0)
        } else {
            10.0
        };
        // (V4, statistiques d'optimiseur — besoin nomme par l'entite) En
        // session multi-store, les aretes EXTERNES participent au degre :
        // sans elles, une expansion dominee par les frontieres serait
        // sous-estimee et le plan mal choisi. Zero cout mono-base (gate).
        if self.session_context.base_registry.is_some() && outgoing && stats.total_nodes > 0 {
            let externes: u64 = if expand.edge_types.is_empty() {
                self.store.external_edge_count_by_type(None)
            } else {
                expand
                    .edge_types
                    .iter()
                    .map(|t| self.store.external_edge_count_by_type(Some(t)))
                    .sum()
            };
            interne + externes as f64 / stats.total_nodes as f64
        } else {
            interne
        }
    }

    /// If profiling is enabled, wraps a planned result in `ProfiledOperator`
    /// and records a [`ProfileEntry`](crate::query::profile::ProfileEntry).
    fn maybe_profile(
        &self,
        result: Result<(Box<dyn Operator>, Vec<String>)>,
        op: &LogicalOperator,
        profondeur: usize,
    ) -> Result<(Box<dyn Operator>, Vec<String>)> {
        if self.profiling.get() {
            let (physical, columns) = result?;
            let (entry, stats) = crate::query::profile::ProfileEntry::new(
                physical.name(),
                op.display_label(),
                profondeur,
            );
            let profiled = obrain_core::execution::ProfiledOperator::new(physical, stats);
            self.profile_entries.borrow_mut().push(entry);
            Ok((Box::new(profiled), columns))
        } else {
            result
        }
    }

    /// Plans a single logical operator.
    fn plan_operator(&self, op: &LogicalOperator) -> Result<(Box<dyn Operator>, Vec<String>)> {
        // Barrière entre clauses (#522) : voir `barriere.rs`.
        if let Some(isolee) = self.isoler_si_marquee(op) {
            return isolee;
        }
        // Un nombre ne se lit pas comme le nœud de même identifiant (#568) : voir `valeurs.rs`.
        if let Some(corrige) = self.separer_les_valeurs(op) {
            return self.plan_operator(&corrige);
        }
        let _barriere = self.marquer_entree(op);
        // ── LE CONTRÔLE PASSE ICI, UNE SEULE FOIS ──────────────────────────
        // Toute planification descend par cette porte : c'est le seul endroit où
        // une explosion de liens peut être refusée AVANT d'être exécutée, et donc
        // la seule où l'erreur peut encore dire quoi écrire à la place.
        // (Mesuré le 2026-09-12 : un produit cartésien tuait le serveur.)
        self.garde_explosion(op)?;
        // Tout ce que cet appel planifie en dessous de lui est un niveau plus
        // bas ; le garde remet la profondeur à la sortie, erreur comprise.
        let profondeur = self.profondeur_profil.get();
        let _niveau = NiveauDeProfil::descendre(&self.profondeur_profil);
        // Ce que les opérateurs AU-DESSUS peuvent faire (#516) : décidé avant
        // de planifier les enfants, qui en héritent, restitué en sortie.
        let arret_au_dessus = self.arret_possible_au_dessus.get();
        let _arret = ArretPossible::pour_les_enfants(
            &self.arret_possible_au_dessus,
            peut_cesser_de_tirer(op, arret_au_dessus),
        );
        // Borne de ce qu'une écriture doit garder : connue sous un `LIMIT k`,
        // conservée tant que chaque opérateur rend une ligne par ligne reçue.
        let plafond_au_dessus = self.plafond_lignes.get();
        let _plafond = Restituer::poser(
            &self.plafond_lignes,
            plafond_pour_les_enfants(op, plafond_au_dessus),
        );
        // Ce `RETURN` est-il le dernier mot de la requête ? Décidé avant de planifier les
        // enfants, qui en héritent, restitué en sortie.
        let interieur = self.sous_une_clause.get();
        let _clause = Restituer::poser(&self.sous_une_clause, interieur || lit_ses_lignes(op));

        let result = match op {
            LogicalOperator::NodeScan(scan) => self.plan_node_scan(scan),
            LogicalOperator::Expand(expand) => {
                if self.chaine_factorisee(op) {
                    return self.maybe_profile(self.plan_expand_chain(op), op, profondeur);
                }
                self.plan_expand(expand)
            }
            LogicalOperator::Return(ret) if interieur => self.plan_retour_interieur(ret),
            LogicalOperator::Return(ret) => self.plan_return(ret),
            LogicalOperator::Filter(filter) => self.plan_filter(filter),
            LogicalOperator::Project(project) => self.plan_project(project),
            LogicalOperator::Limit(limit) => self.plan_limit(limit),
            LogicalOperator::Skip(skip) => self.plan_skip(skip),
            LogicalOperator::Sort(sort) => self.plan_sort(sort, None),
            LogicalOperator::Aggregate(agg) => self.plan_aggregate(agg),
            LogicalOperator::Join(join) => self.plan_join(join),
            LogicalOperator::Union(union) => self.plan_union(union),
            LogicalOperator::Except(except) => self.plan_except(except),
            LogicalOperator::Intersect(intersect) => self.plan_intersect(intersect),
            LogicalOperator::Otherwise(otherwise) => self.plan_otherwise(otherwise),
            LogicalOperator::Apply(apply) => self.plan_apply(apply),
            LogicalOperator::Distinct(distinct) => self.plan_distinct(distinct),
            LogicalOperator::CreateNode(create) => self.plan_create_node(create),
            LogicalOperator::CreateEdge(create) => self.plan_create_edge(create),
            LogicalOperator::CreateExternalEdge(create) => self.plan_create_external_edge(create),
            LogicalOperator::DeleteNode(delete) => self.plan_delete_node(delete),
            LogicalOperator::DeleteEdge(delete) => self.plan_delete_edge(delete),
            LogicalOperator::LeftJoin(left_join) => self.plan_left_join(left_join),
            LogicalOperator::AntiJoin(anti_join) => self.plan_anti_join(anti_join),
            LogicalOperator::Unwind(unwind) => self.plan_unwind(unwind),
            LogicalOperator::Merge(merge) => self.plan_merge(merge),
            LogicalOperator::MergeRelationship(merge_rel) => {
                self.plan_merge_relationship(merge_rel)
            }
            LogicalOperator::AddLabel(add_label) => self.plan_add_label(add_label),
            LogicalOperator::RemoveLabel(remove_label) => self.plan_remove_label(remove_label),
            LogicalOperator::SetProperty(set_prop) => self.plan_set_property(set_prop),
            LogicalOperator::ShortestPath(sp) => self.plan_shortest_path(sp),
            LogicalOperator::MapCollect(mc) => self.plan_map_collect(mc),
            #[cfg(feature = "algos")]
            LogicalOperator::CallProcedure(call) => self.plan_call_procedure(call),
            #[cfg(not(feature = "algos"))]
            LogicalOperator::CallProcedure(_) => Err(Error::Internal(
                "CALL procedures require the 'algos' feature".to_string(),
            )),
            LogicalOperator::ParameterScan(_param_scan) => {
                let state = self
                    .correlated_param_state
                    .borrow()
                    .clone()
                    .ok_or_else(|| {
                        Error::Internal(
                            "ParameterScan without correlated Apply context".to_string(),
                        )
                    })?;
                // Use the actual column names from the ParameterState (which may
                // have been expanded from "*" to real variable names in plan_apply)
                let columns = state.columns.clone();
                let operator: Box<dyn Operator> = Box::new(ParameterScanOperator::new(state));
                Ok((operator, columns))
            }
            LogicalOperator::MultiWayJoin(mwj) => self.plan_multi_way_join(mwj),
            LogicalOperator::HorizontalAggregate(ha) => self.plan_horizontal_aggregate(ha),
            LogicalOperator::LoadData(load) => {
                let operator: Box<dyn Operator> = Box::new(LoadDataOperator::new(
                    load.path.clone(),
                    load.format,
                    load.with_headers,
                    load.field_terminator,
                    load.variable.clone(),
                ));
                Ok((operator, vec![load.variable.clone()]))
            }
            LogicalOperator::Empty => Err(Error::Internal("Empty plan".to_string())),
            _ => Err(Error::Internal(format!(
                "Unsupported operator: {:?}",
                std::mem::discriminant(op)
            ))),
        };
        let result = if arret_au_dessus && ecrit_par_lui_meme(op) {
            result.map(|(physique, colonnes)| {
                let (eager, prise) = obrain_core::execution::operators::EagerOperator::new(
                    physique,
                    plafond_au_dessus,
                );
                // Rangée dans le registre de la portée en cours : la racine du
                // plan, ou la branche conditionnelle qui la contient.
                self.ecritures_en_attente.borrow_mut().push(prise);
                (Box::new(eager) as Box<dyn Operator>, colonnes)
            })
        } else {
            result
        };
        self.maybe_profile(result, op, profondeur)
    }

    /// Planifie le sous-plan d'un `Apply` : rejoué pour CHAQUE ligne externe
    /// (paramètres posés, reset, tirage jusqu'au bout).
    ///
    /// Ses écritures ont leur registre propre. Il se vide à la fin du flux du
    /// sous-plan, donc à chaque ligne externe réellement traitée, avec les
    /// paramètres de CETTE ligne, et jamais pour une ligne qui n'a pas déclenché
    /// le sous-plan. Ce que le sous-plan « peut cesser de tirer » ne dépend que
    /// de ses propres `LIMIT` : l'`Apply` le tire jusqu'au bout. Un corps de
    /// `FOREACH` sans `LIMIT` interne n'est donc ni enveloppé ni matérialisé.
    pub(super) fn planifier_sous_plan_correle(
        &self,
        sous_plan: &LogicalOperator,
    ) -> Result<(Box<dyn Operator>, Vec<String>)> {
        let _rejeu = self.barriere.entrer_rejeu();
        let du_dehors = self.ecritures_en_attente.replace(Vec::new());
        let _arret = ArretPossible::pour_les_enfants(&self.arret_possible_au_dessus, false);
        let _plafond = Restituer::poser(&self.plafond_lignes, None);
        let resultat = self.plan_operator(sous_plan);
        let du_sous_plan = self.ecritures_en_attente.replace(du_dehors);
        let (operator, columns) = resultat?;
        if du_sous_plan.is_empty() {
            return Ok((operator, columns));
        }
        Ok((
            Box::new(
                obrain_core::execution::operators::FinirLesEcrituresOperator::new(
                    operator,
                    du_sous_plan,
                ),
            ),
            columns,
        ))
    }

    /// Planifie une branche que le plan ne tire que SI l'autre côté le demande
    /// (droite d'une jointure ou d'un `OTHERWISE`, entrées d'une union) : ses
    /// écritures vont au bout d'elles-mêmes quand la branche est tirée, mais la
    /// racine ne les force jamais — une branche non retenue ne doit rien écrire.
    ///
    /// Les écritures de la branche ont leur propre registre, épuisé quand le flux
    /// DE LA BRANCHE se termine (donc seulement si elle a été tirée) : un
    /// `LIMIT 0` dans la branche retenue ne les perd pas.
    pub(super) fn planifier_branche_conditionnelle(
        &self,
        branche: &LogicalOperator,
    ) -> Result<(Box<dyn Operator>, Vec<String>)> {
        let du_dehors = self.ecritures_en_attente.replace(Vec::new());
        let resultat = self.plan_operator(branche);
        let de_la_branche = self.ecritures_en_attente.replace(du_dehors);
        let (operator, columns) = resultat?;
        if de_la_branche.is_empty() {
            return Ok((operator, columns));
        }
        Ok((
            Box::new(
                obrain_core::execution::operators::FinirLesEcrituresOperator::new(
                    operator,
                    de_la_branche,
                ),
            ),
            columns,
        ))
    }

    /// Plans a horizontal aggregate operator (per-row aggregation over a list column).
    fn plan_horizontal_aggregate(
        &self,
        ha: &HorizontalAggregateOp,
    ) -> Result<(Box<dyn Operator>, Vec<String>)> {
        let (child_op, child_columns) = self.plan_operator(&ha.input)?;

        let list_col_idx = child_columns
            .iter()
            .position(|c| c == &ha.list_column)
            .ok_or_else(|| {
                Error::Internal(format!(
                    "HorizontalAggregate list column '{}' not found in {:?}",
                    ha.list_column, child_columns
                ))
            })?;

        let entity_kind = match ha.entity_kind {
            LogicalEntityKind::Edge => EntityKind::Edge,
            LogicalEntityKind::Node => EntityKind::Node,
        };

        let function = convert_aggregate_function(ha.function);
        let input_column_count = child_columns.len();

        let operator: Box<dyn Operator> = Box::new(
            HorizontalAggregateOperator::new(
                child_op,
                list_col_idx,
                entity_kind,
                function,
                ha.property.clone(),
                Arc::clone(&self.store) as Arc<dyn GraphStore>,
                input_column_count,
            )
            .with_semantics(ha.semantics),
        );

        let mut columns = child_columns;
        columns.push(ha.alias.clone());
        // Mark the result as a scalar column
        self.scalar_columns.borrow_mut().insert(ha.alias.clone());

        Ok((operator, columns))
    }

    /// Plans a `MapCollect` operator that collapses grouped rows into a single Map value.
    fn plan_map_collect(&self, mc: &MapCollectOp) -> Result<(Box<dyn Operator>, Vec<String>)> {
        use obrain_core::execution::operators::AggregateSemantics;

        // La carte enferme ce que rend son entrée : plus rien n'y suivra un identifiant. Un
        // `RETURN` placé juste dessous est donc le dernier mot sur ses colonnes, même si un
        // autre opérateur est au-dessus de la carte : il rend des nœuds, pas des entiers (#591).
        let (child_op, child_columns) = {
            let au_dessus = self.sous_une_clause.get();
            let dernier_mot = matches!(mc.input.as_ref(), LogicalOperator::Return(_));
            let _clause = Restituer::poser(&self.sous_une_clause, au_dessus && !dernier_mot);
            self.plan_operator(&mc.input)?
        };
        let key_idx = child_columns
            .iter()
            .position(|c| c == &mc.key_var)
            .ok_or_else(|| {
                Error::Internal(format!(
                    "MapCollect key '{}' not in columns {:?}",
                    mc.key_var, child_columns
                ))
            })?;
        let value_idx = child_columns
            .iter()
            .position(|c| c == &mc.value_var)
            .ok_or_else(|| {
                Error::Internal(format!(
                    "MapCollect value '{}' not in columns {:?}",
                    mc.value_var, child_columns
                ))
            })?;
        // Les clés de group() et groupCount() sont déjà distinctes. Si deux
        // d'entre elles s'écrivent pareil (1 et "1"), la carte perdrait un groupe.
        let groups = match mc.input.as_ref() {
            LogicalOperator::Return(ret) => ret.input.as_ref(),
            other => other,
        };
        let mut operator = MapCollectOperator::new(child_op, key_idx, value_idx);
        if let LogicalOperator::Aggregate(agg) = groups
            && agg.semantics == AggregateSemantics::TinkerPop
        {
            operator = operator.with_unique_keys();
        }
        self.scalar_columns.borrow_mut().insert(mc.alias.clone());
        Ok((Box::new(operator), vec![mc.alias.clone()]))
    }
}

/// An operator that yields a static set of rows (for `obrain.procedures()` etc.).
#[cfg(feature = "algos")]
struct StaticResultOperator {
    rows: Vec<Vec<Value>>,
    column_indices: Vec<usize>,
    row_index: usize,
}

#[cfg(feature = "algos")]
impl Operator for StaticResultOperator {
    fn next(&mut self) -> obrain_core::execution::operators::OperatorResult {
        use obrain_core::execution::DataChunk;

        if self.row_index >= self.rows.len() {
            return Ok(None);
        }

        let remaining = self.rows.len() - self.row_index;
        let chunk_rows = remaining.min(1024);
        let col_count = self.column_indices.len();

        let col_types: Vec<LogicalType> = vec![LogicalType::Any; col_count];
        let mut chunk = DataChunk::with_capacity(&col_types, chunk_rows);

        for row_offset in 0..chunk_rows {
            let row = &self.rows[self.row_index + row_offset];
            for (col_idx, &src_idx) in self.column_indices.iter().enumerate() {
                let value = row.get(src_idx).cloned().unwrap_or(Value::Null);
                if let Some(col) = chunk.column_mut(col_idx) {
                    col.push_value(value);
                }
            }
        }
        chunk.set_count(chunk_rows);

        self.row_index += chunk_rows;
        Ok(Some(chunk))
    }

    fn reset(&mut self) {
        self.row_index = 0;
    }

    fn name(&self) -> &'static str {
        "StaticResult"
    }
}

/// Garde de profondeur pour le profil (#189) : `descendre` passe au niveau
/// inférieur, la sortie de portée remonte — y compris sur un `?` ou un
/// `return` anticipé de `plan_operator`.
/// `op` écrit-il, lui ou quelque chose en dessous de lui ?
fn contient_une_ecriture(op: &LogicalOperator) -> bool {
    est_une_ecriture(op) || op.children().into_iter().any(contient_une_ecriture)
}

/// Une clause qui écrit À SA PLACE : une écriture, ou un `Apply` dont le
/// sous-plan écrit (`FOREACH`, `CALL { … CREATE … }`). Le corps d'un `FOREACH`
/// est rejoué ligne par ligne : si l'`Apply` n'est jamais tiré (`LIMIT 0`,
/// `FINISH`, jointure à droite vide), aucune de ses écritures n'a lieu (#517).
fn ecrit_par_lui_meme(op: &LogicalOperator) -> bool {
    est_une_ecriture(op)
        || matches!(op, LogicalOperator::Apply(a) if contient_une_ecriture(&a.subplan))
}

/// Clause d'écriture : elle change le graphe à mesure qu'on la tire.
fn est_une_ecriture(op: &LogicalOperator) -> bool {
    matches!(
        op,
        LogicalOperator::CreateNode(_)
            | LogicalOperator::CreateEdge(_)
            | LogicalOperator::CreateExternalEdge(_)
            | LogicalOperator::DeleteNode(_)
            | LogicalOperator::DeleteEdge(_)
            | LogicalOperator::SetProperty(_)
            | LogicalOperator::AddLabel(_)
            | LogicalOperator::RemoveLabel(_)
            | LogicalOperator::Merge(_)
            | LogicalOperator::MergeRelationship(_)
    )
}

/// `op` lit-il les lignes de son entrée pour ce qu'elles désignent : un `RETURN`, qui les
/// rend, un agrégat, qui les résume (`RETURN count(y)` n'est qu'un agrégat), ou une écriture,
/// qui les change ? Un `RETURN` planifié sous lui n'est alors pas le résultat de la requête,
/// mais l'entrée d'une clause : il garde ses nœuds et ses relations.
///
/// Toute autre racine laisse le `RETURN` qu'elle porte rendre ses entités, comme avant : les
/// autres langages finissent leurs plans autrement.
fn lit_ses_lignes(op: &LogicalOperator) -> bool {
    matches!(
        op,
        LogicalOperator::Return(_)
            | LogicalOperator::Aggregate(_)
            | LogicalOperator::CreateNode(_)
            | LogicalOperator::CreateEdge(_)
            | LogicalOperator::DeleteNode(_)
            | LogicalOperator::DeleteEdge(_)
            | LogicalOperator::SetProperty(_)
            | LogicalOperator::AddLabel(_)
            | LogicalOperator::RemoveLabel(_)
            | LogicalOperator::Merge(_)
            | LogicalOperator::MergeRelationship(_)
    )
}

impl Planner {
    /// Le `RETURN` qu'on planifie ici est-il l'entrée d'une clause, et non le résultat de la
    /// requête ? Tout ce qu'il porte le devient, jusqu'à ce que le garde soit lâché. Pour qui
    /// planifie un `RETURN` sans passer par `plan_operator` : un tri planifie le sien.
    pub(super) fn entrer_dans_un_retour(&self) -> (bool, impl Drop + '_) {
        let interieur = self.sous_une_clause.get();
        (interieur, Restituer::poser(&self.sous_une_clause, true))
    }
}

/// Les enfants de `op` risquent-ils de ne pas être tirés jusqu'au bout ?
/// `herite` : c'est déjà vrai plus haut, et cela le reste pour tout ce qui est
/// en dessous — un tri ou un agrégat consomment tout leur flux, mais seulement
/// s'ils sont tirés : sous un `LIMIT 0`, ils ne le sont jamais.
fn peut_cesser_de_tirer(op: &LogicalOperator, herite: bool) -> bool {
    match op {
        LogicalOperator::Limit(_)
        | LogicalOperator::Join(_)
        | LogicalOperator::LeftJoin(_)
        | LogicalOperator::AntiJoin(_)
        | LogicalOperator::Apply(_)
        | LogicalOperator::MultiWayJoin(_)
        | LogicalOperator::Except(_)
        | LogicalOperator::Intersect(_)
        | LogicalOperator::Otherwise(_) => true,
        // Un balayage qui porte une entrée est une jointure physique en boucle
        // imbriquée (`plan_node_scan`) : sans ligne à droite, elle ne tire pas
        // sa gauche.
        LogicalOperator::NodeScan(scan) if scan.input.is_some() => true,
        _ => herite,
    }
}

/// Nombre de lignes que les enfants de `op` verront lire au plus. Un `LIMIT k`
/// le fixe ; il se transmet à travers ce qui rend exactement une ligne par
/// ligne reçue (projection, `RETURN` sans `DISTINCT`), et se perd ailleurs
/// (filtre, tri, agrégat, jointure…) — et à TOUTE écriture : ce qu'une
/// écriture livre à celle qui la suit n'est pas ce que lira le `LIMIT`.
fn plafond_pour_les_enfants(op: &LogicalOperator, herite: Option<usize>) -> Option<usize> {
    match op {
        LogicalOperator::Limit(l) => l.count.try_value().ok(),
        LogicalOperator::Return(r) if !r.distinct => herite,
        LogicalOperator::Project(_) => herite,
        _ => None,
    }
}

/// Pose une valeur dans une cellule et restitue l'ancienne en sortie de portée.
struct Restituer<'a, T: Copy> {
    cellule: &'a std::cell::Cell<T>,
    avant: T,
}

impl<'a, T: Copy> Restituer<'a, T> {
    fn poser(cellule: &'a std::cell::Cell<T>, valeur: T) -> Self {
        let avant = cellule.get();
        cellule.set(valeur);
        Self { cellule, avant }
    }
}

impl<T: Copy> Drop for Restituer<'_, T> {
    fn drop(&mut self) {
        self.cellule.set(self.avant);
    }
}

/// Restitue `arret_possible_au_dessus` en sortie de `plan_operator`, erreur comprise.
struct ArretPossible<'a> {
    cellule: &'a std::cell::Cell<bool>,
    avant: bool,
}

impl<'a> ArretPossible<'a> {
    fn pour_les_enfants(cellule: &'a std::cell::Cell<bool>, valeur: bool) -> Self {
        let avant = cellule.get();
        cellule.set(valeur);
        Self { cellule, avant }
    }
}

impl Drop for ArretPossible<'_> {
    fn drop(&mut self) {
        self.cellule.set(self.avant);
    }
}

struct NiveauDeProfil<'a> {
    profondeur: &'a std::cell::Cell<usize>,
    avant: usize,
}

impl<'a> NiveauDeProfil<'a> {
    fn descendre(profondeur: &'a std::cell::Cell<usize>) -> Self {
        let avant = profondeur.get();
        profondeur.set(avant + 1);
        Self { profondeur, avant }
    }
}

impl Drop for NiveauDeProfil<'_> {
    fn drop(&mut self) {
        self.profondeur.set(self.avant);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::plan::{
        AggregateExpr as LogicalAggregateExpr, CreateEdgeOp, CreateNodeOp, DeleteNodeOp,
        DistinctOp as LogicalDistinctOp, ExpandOp, FilterOp, JoinCondition, JoinOp,
        LimitOp as LogicalLimitOp, NodeScanOp, PathMode, ReturnItem, ReturnOp,
        SkipOp as LogicalSkipOp, SortKey, SortOp,
    };
    use obrain_common::types::Value;
    use obrain_core::execution::operators::AggregateFunction as PhysicalAggregateFunction;
    use obrain_core::execution::operators::AggregateSemantics;
    use obrain_core::graph::GraphStoreMut;
    use obrain_substrate::SubstrateStore;

    fn create_test_store() -> Arc<dyn GraphStoreMut> {
        let store = Arc::new(SubstrateStore::open_tempfile().unwrap());
        store.create_node(&["Person"]);
        store.create_node(&["Person"]);
        store.create_node(&["Company"]);
        store
    }

    /// Une liste que son entrée ne porte pas : une erreur, pas une colonne au hasard.
    #[test]
    fn derouler_une_variable_absente_est_une_erreur() {
        let planner = Planner::new(create_test_store());
        let plan = LogicalPlan::new(LogicalOperator::Unwind(UnwindOp {
            expression: LogicalExpression::Variable("absente".into()),
            variable: "x".into(),
            ordinality_var: None,
            offset_var: None,
            input: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                variable: "n".into(),
                label: None,
                input: None,
                pushdown_hint: None,
            })),
        }));
        let erreur = planner.plan(&plan).err().unwrap();
        assert!(erreur.to_string().contains("absente"), "{erreur}");
    }

    // ==================== Simple Scan Tests ====================

    #[test]
    fn test_plan_simple_scan() {
        let store = create_test_store();
        let planner = Planner::new(store);

        // MATCH (n:Person) RETURN n
        let logical = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![ReturnItem {
                expression: LogicalExpression::Variable("n".to_string()),
                alias: None,
            }],
            distinct: false,
            input: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                variable: "n".to_string(),
                label: Some("Person".to_string()),
                input: None,
                pushdown_hint: None,
            })),
        }));

        let physical = planner.plan(&logical).unwrap();
        assert_eq!(physical.columns(), &["n"]);
    }

    #[test]
    fn test_plan_scan_without_label() {
        let store = create_test_store();
        let planner = Planner::new(store);

        // MATCH (n) RETURN n
        let logical = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![ReturnItem {
                expression: LogicalExpression::Variable("n".to_string()),
                alias: None,
            }],
            distinct: false,
            input: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                variable: "n".to_string(),
                label: None,
                input: None,
                pushdown_hint: None,
            })),
        }));

        let physical = planner.plan(&logical).unwrap();
        assert_eq!(physical.columns(), &["n"]);
    }

    #[test]
    fn test_plan_return_with_alias() {
        let store = create_test_store();
        let planner = Planner::new(store);

        // MATCH (n:Person) RETURN n AS person
        let logical = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![ReturnItem {
                expression: LogicalExpression::Variable("n".to_string()),
                alias: Some("person".to_string()),
            }],
            distinct: false,
            input: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                variable: "n".to_string(),
                label: Some("Person".to_string()),
                input: None,
                pushdown_hint: None,
            })),
        }));

        let physical = planner.plan(&logical).unwrap();
        assert_eq!(physical.columns(), &["person"]);
    }

    #[test]
    fn test_plan_return_property() {
        let store = create_test_store();
        let planner = Planner::new(store);

        // MATCH (n:Person) RETURN n.name
        let logical = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![ReturnItem {
                expression: LogicalExpression::Property {
                    variable: "n".to_string(),
                    property: "name".to_string(),
                },
                alias: None,
            }],
            distinct: false,
            input: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                variable: "n".to_string(),
                label: Some("Person".to_string()),
                input: None,
                pushdown_hint: None,
            })),
        }));

        let physical = planner.plan(&logical).unwrap();
        assert_eq!(physical.columns(), &["n.name"]);
    }

    #[test]
    fn test_plan_return_literal() {
        let store = create_test_store();
        let planner = Planner::new(store);

        // MATCH (n) RETURN 42 AS answer
        let logical = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![ReturnItem {
                expression: LogicalExpression::Literal(Value::Int64(42)),
                alias: Some("answer".to_string()),
            }],
            distinct: false,
            input: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                variable: "n".to_string(),
                label: None,
                input: None,
                pushdown_hint: None,
            })),
        }));

        let physical = planner.plan(&logical).unwrap();
        assert_eq!(physical.columns(), &["answer"]);
    }

    // ==================== Filter Tests ====================

    #[test]
    fn test_plan_filter_equality() {
        let store = create_test_store();
        let planner = Planner::new(store);

        // MATCH (n:Person) WHERE n.age = 30 RETURN n
        let logical = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![ReturnItem {
                expression: LogicalExpression::Variable("n".to_string()),
                alias: None,
            }],
            distinct: false,
            input: Box::new(LogicalOperator::Filter(FilterOp {
                predicate: LogicalExpression::Binary {
                    left: Box::new(LogicalExpression::Property {
                        variable: "n".to_string(),
                        property: "age".to_string(),
                    }),
                    op: BinaryOp::Eq,
                    right: Box::new(LogicalExpression::Literal(Value::Int64(30))),
                },
                input: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                    variable: "n".to_string(),
                    label: Some("Person".to_string()),
                    input: None,
                    pushdown_hint: None,
                })),
                pushdown_hint: None,
            })),
        }));

        let physical = planner.plan(&logical).unwrap();
        assert_eq!(physical.columns(), &["n"]);
    }

    #[test]
    fn test_plan_filter_compound_and() {
        let store = create_test_store();
        let planner = Planner::new(store);

        // WHERE n.age > 20 AND n.age < 40
        let logical = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![ReturnItem {
                expression: LogicalExpression::Variable("n".to_string()),
                alias: None,
            }],
            distinct: false,
            input: Box::new(LogicalOperator::Filter(FilterOp {
                predicate: LogicalExpression::Binary {
                    left: Box::new(LogicalExpression::Binary {
                        left: Box::new(LogicalExpression::Property {
                            variable: "n".to_string(),
                            property: "age".to_string(),
                        }),
                        op: BinaryOp::Gt,
                        right: Box::new(LogicalExpression::Literal(Value::Int64(20))),
                    }),
                    op: BinaryOp::And,
                    right: Box::new(LogicalExpression::Binary {
                        left: Box::new(LogicalExpression::Property {
                            variable: "n".to_string(),
                            property: "age".to_string(),
                        }),
                        op: BinaryOp::Lt,
                        right: Box::new(LogicalExpression::Literal(Value::Int64(40))),
                    }),
                },
                input: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                    variable: "n".to_string(),
                    label: None,
                    input: None,
                    pushdown_hint: None,
                })),
                pushdown_hint: None,
            })),
        }));

        let physical = planner.plan(&logical).unwrap();
        assert_eq!(physical.columns(), &["n"]);
    }

    #[test]
    fn test_plan_filter_unary_not() {
        let store = create_test_store();
        let planner = Planner::new(store);

        // WHERE NOT n.active
        let logical = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![ReturnItem {
                expression: LogicalExpression::Variable("n".to_string()),
                alias: None,
            }],
            distinct: false,
            input: Box::new(LogicalOperator::Filter(FilterOp {
                predicate: LogicalExpression::Unary {
                    op: UnaryOp::Not,
                    operand: Box::new(LogicalExpression::Property {
                        variable: "n".to_string(),
                        property: "active".to_string(),
                    }),
                },
                input: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                    variable: "n".to_string(),
                    label: None,
                    input: None,
                    pushdown_hint: None,
                })),
                pushdown_hint: None,
            })),
        }));

        let physical = planner.plan(&logical).unwrap();
        assert_eq!(physical.columns(), &["n"]);
    }

    #[test]
    fn test_plan_filter_is_null() {
        let store = create_test_store();
        let planner = Planner::new(store);

        // WHERE n.email IS NULL
        let logical = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![ReturnItem {
                expression: LogicalExpression::Variable("n".to_string()),
                alias: None,
            }],
            distinct: false,
            input: Box::new(LogicalOperator::Filter(FilterOp {
                predicate: LogicalExpression::Unary {
                    op: UnaryOp::IsNull,
                    operand: Box::new(LogicalExpression::Property {
                        variable: "n".to_string(),
                        property: "email".to_string(),
                    }),
                },
                input: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                    variable: "n".to_string(),
                    label: None,
                    input: None,
                    pushdown_hint: None,
                })),
                pushdown_hint: None,
            })),
        }));

        let physical = planner.plan(&logical).unwrap();
        assert_eq!(physical.columns(), &["n"]);
    }

    #[test]
    fn test_plan_filter_function_call() {
        let store = create_test_store();
        let planner = Planner::new(store);

        // WHERE size(n.friends) > 0
        let logical = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![ReturnItem {
                expression: LogicalExpression::Variable("n".to_string()),
                alias: None,
            }],
            distinct: false,
            input: Box::new(LogicalOperator::Filter(FilterOp {
                predicate: LogicalExpression::Binary {
                    left: Box::new(LogicalExpression::FunctionCall {
                        name: "size".to_string(),
                        args: vec![LogicalExpression::Property {
                            variable: "n".to_string(),
                            property: "friends".to_string(),
                        }],
                        distinct: false,
                    }),
                    op: BinaryOp::Gt,
                    right: Box::new(LogicalExpression::Literal(Value::Int64(0))),
                },
                input: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                    variable: "n".to_string(),
                    label: None,
                    input: None,
                    pushdown_hint: None,
                })),
                pushdown_hint: None,
            })),
        }));

        let physical = planner.plan(&logical).unwrap();
        assert_eq!(physical.columns(), &["n"]);
    }

    // ==================== Expand Tests ====================

    #[test]
    fn test_plan_expand_outgoing() {
        let store = create_test_store();
        let planner = Planner::new(store);

        // MATCH (a:Person)-[:KNOWS]->(b) RETURN a, b
        let logical = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![
                ReturnItem {
                    expression: LogicalExpression::Variable("a".to_string()),
                    alias: None,
                },
                ReturnItem {
                    expression: LogicalExpression::Variable("b".to_string()),
                    alias: None,
                },
            ],
            distinct: false,
            input: Box::new(LogicalOperator::Expand(ExpandOp {
                from_variable: "a".to_string(),
                to_variable: "b".to_string(),
                edge_variable: None,
                direction: ExpandDirection::Outgoing,
                edge_types: vec!["KNOWS".to_string()],
                min_hops: 1,
                max_hops: Some(1),
                repeated: false,
                input: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                    variable: "a".to_string(),
                    label: Some("Person".to_string()),
                    input: None,
                    pushdown_hint: None,
                })),
                path_alias: None,
                path_mode: PathMode::Walk,
                backwards: false,
            })),
        }));

        let physical = planner.plan(&logical).unwrap();
        // The return should have columns [a, b]
        assert!(physical.columns().contains(&"a".to_string()));
        assert!(physical.columns().contains(&"b".to_string()));
    }

    #[test]
    fn test_plan_expand_with_edge_variable() {
        let store = create_test_store();
        let planner = Planner::new(store);

        // MATCH (a)-[r:KNOWS]->(b) RETURN a, r, b
        let logical = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![
                ReturnItem {
                    expression: LogicalExpression::Variable("a".to_string()),
                    alias: None,
                },
                ReturnItem {
                    expression: LogicalExpression::Variable("r".to_string()),
                    alias: None,
                },
                ReturnItem {
                    expression: LogicalExpression::Variable("b".to_string()),
                    alias: None,
                },
            ],
            distinct: false,
            input: Box::new(LogicalOperator::Expand(ExpandOp {
                from_variable: "a".to_string(),
                to_variable: "b".to_string(),
                edge_variable: Some("r".to_string()),
                direction: ExpandDirection::Outgoing,
                edge_types: vec!["KNOWS".to_string()],
                min_hops: 1,
                max_hops: Some(1),
                repeated: false,
                input: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                    variable: "a".to_string(),
                    label: None,
                    input: None,
                    pushdown_hint: None,
                })),
                path_alias: None,
                path_mode: PathMode::Walk,
                backwards: false,
            })),
        }));

        let physical = planner.plan(&logical).unwrap();
        assert!(physical.columns().contains(&"a".to_string()));
        assert!(physical.columns().contains(&"r".to_string()));
        assert!(physical.columns().contains(&"b".to_string()));
    }

    // ==================== Limit/Skip/Sort Tests ====================

    #[test]
    fn test_plan_limit() {
        let store = create_test_store();
        let planner = Planner::new(store);

        // MATCH (n) RETURN n LIMIT 10
        let logical = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![ReturnItem {
                expression: LogicalExpression::Variable("n".to_string()),
                alias: None,
            }],
            distinct: false,
            input: Box::new(LogicalOperator::Limit(LogicalLimitOp {
                count: 10.into(),
                input: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                    variable: "n".to_string(),
                    label: None,
                    input: None,
                    pushdown_hint: None,
                })),
            })),
        }));

        let physical = planner.plan(&logical).unwrap();
        assert_eq!(physical.columns(), &["n"]);
    }

    #[test]
    fn test_plan_skip() {
        let store = create_test_store();
        let planner = Planner::new(store);

        // MATCH (n) RETURN n SKIP 5
        let logical = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![ReturnItem {
                expression: LogicalExpression::Variable("n".to_string()),
                alias: None,
            }],
            distinct: false,
            input: Box::new(LogicalOperator::Skip(LogicalSkipOp {
                count: 5.into(),
                input: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                    variable: "n".to_string(),
                    label: None,
                    input: None,
                    pushdown_hint: None,
                })),
            })),
        }));

        let physical = planner.plan(&logical).unwrap();
        assert_eq!(physical.columns(), &["n"]);
    }

    #[test]
    fn test_plan_sort() {
        let store = create_test_store();
        let planner = Planner::new(store);

        // MATCH (n) RETURN n ORDER BY n.name ASC
        let logical = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![ReturnItem {
                expression: LogicalExpression::Variable("n".to_string()),
                alias: None,
            }],
            distinct: false,
            input: Box::new(LogicalOperator::Sort(SortOp {
                keys: vec![SortKey {
                    expression: LogicalExpression::Variable("n".to_string()),
                    order: SortOrder::Ascending,
                    nulls: None,
                }],
                input: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                    variable: "n".to_string(),
                    label: None,
                    input: None,
                    pushdown_hint: None,
                })),
            })),
        }));

        let physical = planner.plan(&logical).unwrap();
        assert_eq!(physical.columns(), &["n"]);
    }

    #[test]
    fn test_plan_sort_descending() {
        let store = create_test_store();
        let planner = Planner::new(store);

        // ORDER BY n DESC
        let logical = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![ReturnItem {
                expression: LogicalExpression::Variable("n".to_string()),
                alias: None,
            }],
            distinct: false,
            input: Box::new(LogicalOperator::Sort(SortOp {
                keys: vec![SortKey {
                    expression: LogicalExpression::Variable("n".to_string()),
                    order: SortOrder::Descending,
                    nulls: None,
                }],
                input: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                    variable: "n".to_string(),
                    label: None,
                    input: None,
                    pushdown_hint: None,
                })),
            })),
        }));

        let physical = planner.plan(&logical).unwrap();
        assert_eq!(physical.columns(), &["n"]);
    }

    #[test]
    fn test_plan_distinct() {
        let store = create_test_store();
        let planner = Planner::new(store);

        // MATCH (n) RETURN DISTINCT n
        let logical = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![ReturnItem {
                expression: LogicalExpression::Variable("n".to_string()),
                alias: None,
            }],
            distinct: false,
            input: Box::new(LogicalOperator::Distinct(LogicalDistinctOp {
                input: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                    variable: "n".to_string(),
                    label: None,
                    input: None,
                    pushdown_hint: None,
                })),
                columns: None,
            })),
        }));

        let physical = planner.plan(&logical).unwrap();
        assert_eq!(physical.columns(), &["n"]);
    }

    #[test]
    fn test_plan_distinct_with_columns() {
        let store = create_test_store();
        let planner = Planner::new(store);

        // DISTINCT on specific columns (column-specific dedup)
        let logical = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![ReturnItem {
                expression: LogicalExpression::Variable("n".to_string()),
                alias: None,
            }],
            distinct: false,
            input: Box::new(LogicalOperator::Distinct(LogicalDistinctOp {
                input: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                    variable: "n".to_string(),
                    label: None,
                    input: None,
                    pushdown_hint: None,
                })),
                columns: Some(vec!["n".to_string()]),
            })),
        }));

        let physical = planner.plan(&logical).unwrap();
        assert_eq!(physical.columns(), &["n"]);
    }

    #[test]
    fn test_plan_distinct_with_nonexistent_columns() {
        let store = create_test_store();
        let planner = Planner::new(store);

        // When distinct columns don't match any output columns,
        // it falls back to full-row distinct.
        let logical = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![ReturnItem {
                expression: LogicalExpression::Variable("n".to_string()),
                alias: None,
            }],
            distinct: false,
            input: Box::new(LogicalOperator::Distinct(LogicalDistinctOp {
                input: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                    variable: "n".to_string(),
                    label: None,
                    input: None,
                    pushdown_hint: None,
                })),
                columns: Some(vec!["nonexistent".to_string()]),
            })),
        }));

        let physical = planner.plan(&logical).unwrap();
        assert_eq!(physical.columns(), &["n"]);
    }

    // ==================== Aggregate Tests ====================

    #[test]
    fn test_plan_aggregate_count() {
        let store = create_test_store();
        let planner = Planner::new(store);

        // MATCH (n) RETURN count(n)
        let logical = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![ReturnItem {
                expression: LogicalExpression::Variable("cnt".to_string()),
                alias: None,
            }],
            distinct: false,
            input: Box::new(LogicalOperator::Aggregate(AggregateOp {
                semantics: AggregateSemantics::OpenCypher,
                group_by: vec![],
                aggregates: vec![LogicalAggregateExpr {
                    function: LogicalAggregateFunction::Count,
                    expression: Some(LogicalExpression::Variable("n".to_string())),
                    expression2: None,
                    distinct: false,
                    alias: Some("cnt".to_string()),
                    percentile: None,
                    separator: None,
                }],
                input: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                    variable: "n".to_string(),
                    label: None,
                    input: None,
                    pushdown_hint: None,
                })),
                having: None,
            })),
        }));

        let physical = planner.plan(&logical).unwrap();
        assert!(physical.columns().contains(&"cnt".to_string()));
    }

    #[test]
    fn test_plan_aggregate_with_group_by() {
        let store = create_test_store();
        let planner = Planner::new(store);

        // MATCH (n:Person) RETURN n.city, count(n) GROUP BY n.city
        let logical = LogicalPlan::new(LogicalOperator::Aggregate(AggregateOp {
            semantics: AggregateSemantics::OpenCypher,
            group_by: vec![LogicalExpression::Property {
                variable: "n".to_string(),
                property: "city".to_string(),
            }],
            aggregates: vec![LogicalAggregateExpr {
                function: LogicalAggregateFunction::Count,
                expression: Some(LogicalExpression::Variable("n".to_string())),
                expression2: None,
                distinct: false,
                alias: Some("cnt".to_string()),
                percentile: None,
                separator: None,
            }],
            input: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                variable: "n".to_string(),
                label: Some("Person".to_string()),
                input: None,
                pushdown_hint: None,
            })),
            having: None,
        }));

        let physical = planner.plan(&logical).unwrap();
        assert_eq!(physical.columns().len(), 2);
    }

    #[test]
    fn test_plan_aggregate_sum() {
        let store = create_test_store();
        let planner = Planner::new(store);

        // SUM(n.value)
        let logical = LogicalPlan::new(LogicalOperator::Aggregate(AggregateOp {
            semantics: AggregateSemantics::OpenCypher,
            group_by: vec![],
            aggregates: vec![LogicalAggregateExpr {
                function: LogicalAggregateFunction::Sum,
                expression: Some(LogicalExpression::Property {
                    variable: "n".to_string(),
                    property: "value".to_string(),
                }),
                expression2: None,
                distinct: false,
                alias: Some("total".to_string()),
                percentile: None,
                separator: None,
            }],
            input: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                variable: "n".to_string(),
                label: None,
                input: None,
                pushdown_hint: None,
            })),
            having: None,
        }));

        let physical = planner.plan(&logical).unwrap();
        assert!(physical.columns().contains(&"total".to_string()));
    }

    #[test]
    fn test_plan_aggregate_avg() {
        let store = create_test_store();
        let planner = Planner::new(store);

        // AVG(n.score)
        let logical = LogicalPlan::new(LogicalOperator::Aggregate(AggregateOp {
            semantics: AggregateSemantics::OpenCypher,
            group_by: vec![],
            aggregates: vec![LogicalAggregateExpr {
                function: LogicalAggregateFunction::Avg,
                expression: Some(LogicalExpression::Property {
                    variable: "n".to_string(),
                    property: "score".to_string(),
                }),
                expression2: None,
                distinct: false,
                alias: Some("average".to_string()),
                percentile: None,
                separator: None,
            }],
            input: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                variable: "n".to_string(),
                label: None,
                input: None,
                pushdown_hint: None,
            })),
            having: None,
        }));

        let physical = planner.plan(&logical).unwrap();
        assert!(physical.columns().contains(&"average".to_string()));
    }

    #[test]
    fn test_plan_aggregate_min_max() {
        let store = create_test_store();
        let planner = Planner::new(store);

        // MIN(n.age), MAX(n.age)
        let logical = LogicalPlan::new(LogicalOperator::Aggregate(AggregateOp {
            semantics: AggregateSemantics::OpenCypher,
            group_by: vec![],
            aggregates: vec![
                LogicalAggregateExpr {
                    function: LogicalAggregateFunction::Min,
                    expression: Some(LogicalExpression::Property {
                        variable: "n".to_string(),
                        property: "age".to_string(),
                    }),
                    expression2: None,
                    distinct: false,
                    alias: Some("youngest".to_string()),
                    percentile: None,
                    separator: None,
                },
                LogicalAggregateExpr {
                    function: LogicalAggregateFunction::Max,
                    expression: Some(LogicalExpression::Property {
                        variable: "n".to_string(),
                        property: "age".to_string(),
                    }),
                    expression2: None,
                    distinct: false,
                    alias: Some("oldest".to_string()),
                    percentile: None,
                    separator: None,
                },
            ],
            input: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                variable: "n".to_string(),
                label: None,
                input: None,
                pushdown_hint: None,
            })),
            having: None,
        }));

        let physical = planner.plan(&logical).unwrap();
        assert!(physical.columns().contains(&"youngest".to_string()));
        assert!(physical.columns().contains(&"oldest".to_string()));
    }

    // ==================== Join Tests ====================

    #[test]
    fn test_plan_inner_join() {
        let store = create_test_store();
        let planner = Planner::new(store);

        // Inner join between two scans
        let logical = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![
                ReturnItem {
                    expression: LogicalExpression::Variable("a".to_string()),
                    alias: None,
                },
                ReturnItem {
                    expression: LogicalExpression::Variable("b".to_string()),
                    alias: None,
                },
            ],
            distinct: false,
            input: Box::new(LogicalOperator::Join(JoinOp {
                left: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                    variable: "a".to_string(),
                    label: Some("Person".to_string()),
                    input: None,
                    pushdown_hint: None,
                })),
                right: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                    variable: "b".to_string(),
                    label: Some("Company".to_string()),
                    input: None,
                    pushdown_hint: None,
                })),
                join_type: JoinType::Inner,
                conditions: vec![JoinCondition {
                    left: LogicalExpression::Variable("a".to_string()),
                    right: LogicalExpression::Variable("b".to_string()),
                }],
            })),
        }));

        let physical = planner.plan(&logical).unwrap();
        assert!(physical.columns().contains(&"a".to_string()));
        assert!(physical.columns().contains(&"b".to_string()));
    }

    #[test]
    fn test_plan_cross_join() {
        let store = create_test_store();
        let planner = Planner::new(store);

        // Cross join (no conditions)
        let logical = LogicalPlan::new(LogicalOperator::Join(JoinOp {
            left: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                variable: "a".to_string(),
                label: None,
                input: None,
                pushdown_hint: None,
            })),
            right: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                variable: "b".to_string(),
                label: None,
                input: None,
                pushdown_hint: None,
            })),
            join_type: JoinType::Cross,
            conditions: vec![],
        }));

        let physical = planner.plan(&logical).unwrap();
        assert_eq!(physical.columns().len(), 2);
    }

    #[test]
    fn test_plan_left_join() {
        let store = create_test_store();
        let planner = Planner::new(store);

        let logical = LogicalPlan::new(LogicalOperator::Join(JoinOp {
            left: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                variable: "a".to_string(),
                label: None,
                input: None,
                pushdown_hint: None,
            })),
            right: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                variable: "b".to_string(),
                label: None,
                input: None,
                pushdown_hint: None,
            })),
            join_type: JoinType::Left,
            conditions: vec![],
        }));

        let physical = planner.plan(&logical).unwrap();
        assert_eq!(physical.columns().len(), 2);
    }

    // ==================== Mutation Tests ====================

    #[test]
    fn test_plan_create_node() {
        let store = create_test_store();
        let planner = Planner::new(store);

        // CREATE (n:Person {name: 'Alix'})
        let logical = LogicalPlan::new(LogicalOperator::CreateNode(CreateNodeOp {
            variable: "n".to_string(),
            labels: vec!["Person".to_string()],
            properties: vec![(
                "name".to_string(),
                LogicalExpression::Literal(Value::String("Alix".into())),
            )],
            input: None,
        }));

        let physical = planner.plan(&logical).unwrap();
        assert!(physical.columns().contains(&"n".to_string()));
    }

    #[test]
    fn test_plan_create_edge() {
        let store = create_test_store();
        let planner = Planner::new(store);

        // MATCH (a), (b) CREATE (a)-[:KNOWS]->(b)
        let logical = LogicalPlan::new(LogicalOperator::CreateEdge(CreateEdgeOp {
            variable: Some("r".to_string()),
            from_variable: "a".to_string(),
            to_variable: "b".to_string(),
            edge_type: "KNOWS".to_string(),
            properties: vec![],
            input: Box::new(LogicalOperator::Join(JoinOp {
                left: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                    variable: "a".to_string(),
                    label: None,
                    input: None,
                    pushdown_hint: None,
                })),
                right: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                    variable: "b".to_string(),
                    label: None,
                    input: None,
                    pushdown_hint: None,
                })),
                join_type: JoinType::Cross,
                conditions: vec![],
            })),
        }));

        let physical = planner.plan(&logical).unwrap();
        assert!(physical.columns().contains(&"r".to_string()));
    }

    #[test]
    fn test_plan_delete_node() {
        let store = create_test_store();
        let planner = Planner::new(store);

        // MATCH (n) DELETE n
        let logical = LogicalPlan::new(LogicalOperator::DeleteNode(DeleteNodeOp {
            variable: "n".to_string(),
            detach: false,
            input: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                variable: "n".to_string(),
                label: None,
                input: None,
                pushdown_hint: None,
            })),
        }));

        let physical = planner.plan(&logical).unwrap();
        assert!(physical.columns().contains(&"n".to_string()));
    }

    // ==================== Error Cases ====================

    #[test]
    fn test_plan_empty_errors() {
        let store = create_test_store();
        let planner = Planner::new(store);

        let logical = LogicalPlan::new(LogicalOperator::Empty);
        let result = planner.plan(&logical);
        assert!(result.is_err());
    }

    #[test]
    fn test_plan_missing_variable_in_return() {
        let store = create_test_store();
        let planner = Planner::new(store);

        // Return variable that doesn't exist in input
        let logical = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![ReturnItem {
                expression: LogicalExpression::Variable("missing".to_string()),
                alias: None,
            }],
            distinct: false,
            input: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                variable: "n".to_string(),
                label: None,
                input: None,
                pushdown_hint: None,
            })),
        }));

        let result = planner.plan(&logical);
        assert!(result.is_err());
    }

    // ==================== Helper Function Tests ====================

    #[test]
    fn test_convert_binary_ops() {
        assert!(convert_binary_op(BinaryOp::Eq).is_ok());
        assert!(convert_binary_op(BinaryOp::Ne).is_ok());
        assert!(convert_binary_op(BinaryOp::Lt).is_ok());
        assert!(convert_binary_op(BinaryOp::Le).is_ok());
        assert!(convert_binary_op(BinaryOp::Gt).is_ok());
        assert!(convert_binary_op(BinaryOp::Ge).is_ok());
        assert!(convert_binary_op(BinaryOp::And).is_ok());
        assert!(convert_binary_op(BinaryOp::Or).is_ok());
        assert!(convert_binary_op(BinaryOp::Add).is_ok());
        assert!(convert_binary_op(BinaryOp::Sub).is_ok());
        assert!(convert_binary_op(BinaryOp::Mul).is_ok());
        assert!(convert_binary_op(BinaryOp::Div).is_ok());
    }

    #[test]
    fn test_convert_unary_ops() {
        assert!(convert_unary_op(UnaryOp::Not).is_ok());
        assert!(convert_unary_op(UnaryOp::IsNull).is_ok());
        assert!(convert_unary_op(UnaryOp::IsNotNull).is_ok());
        assert!(convert_unary_op(UnaryOp::Neg).is_ok());
    }

    #[test]
    fn test_convert_aggregate_functions() {
        assert!(matches!(
            convert_aggregate_function(LogicalAggregateFunction::Count),
            PhysicalAggregateFunction::Count
        ));
        assert!(matches!(
            convert_aggregate_function(LogicalAggregateFunction::Sum),
            PhysicalAggregateFunction::Sum
        ));
        assert!(matches!(
            convert_aggregate_function(LogicalAggregateFunction::Avg),
            PhysicalAggregateFunction::Avg
        ));
        assert!(matches!(
            convert_aggregate_function(LogicalAggregateFunction::Min),
            PhysicalAggregateFunction::Min
        ));
        assert!(matches!(
            convert_aggregate_function(LogicalAggregateFunction::Max),
            PhysicalAggregateFunction::Max
        ));
    }

    #[test]
    fn test_planner_accessors() {
        let store = create_test_store();
        let planner = Planner::new(Arc::clone(&store));

        assert!(planner.transaction_id().is_none());
        assert!(planner.transaction_manager().is_none());
        let _ = planner.viewing_epoch(); // Just ensure it's accessible
    }

    #[test]
    fn test_physical_plan_accessors() {
        let store = create_test_store();
        let planner = Planner::new(store);

        let logical = LogicalPlan::new(LogicalOperator::NodeScan(NodeScanOp {
            variable: "n".to_string(),
            label: None,
            input: None,
            pushdown_hint: None,
        }));

        let physical = planner.plan(&logical).unwrap();
        assert_eq!(physical.columns(), &["n"]);

        // Test into_operator
        let _ = physical.into_operator();
    }

    // ==================== Adaptive Planning Tests ====================

    #[test]
    fn test_plan_adaptive_with_scan() {
        let store = create_test_store();
        let planner = Planner::new(store);

        // MATCH (n:Person) RETURN n
        let logical = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![ReturnItem {
                expression: LogicalExpression::Variable("n".to_string()),
                alias: None,
            }],
            distinct: false,
            input: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                variable: "n".to_string(),
                label: Some("Person".to_string()),
                input: None,
                pushdown_hint: None,
            })),
        }));

        let physical = planner.plan_adaptive(&logical).unwrap();
        assert_eq!(physical.columns(), &["n"]);
        // Should have adaptive context with estimates
        assert!(physical.adaptive_context.is_some());
    }

    #[test]
    fn test_plan_adaptive_with_filter() {
        let store = create_test_store();
        let planner = Planner::new(store);

        // MATCH (n) WHERE n.age > 30 RETURN n
        let logical = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![ReturnItem {
                expression: LogicalExpression::Variable("n".to_string()),
                alias: None,
            }],
            distinct: false,
            input: Box::new(LogicalOperator::Filter(FilterOp {
                predicate: LogicalExpression::Binary {
                    left: Box::new(LogicalExpression::Property {
                        variable: "n".to_string(),
                        property: "age".to_string(),
                    }),
                    op: BinaryOp::Gt,
                    right: Box::new(LogicalExpression::Literal(Value::Int64(30))),
                },
                input: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                    variable: "n".to_string(),
                    label: None,
                    input: None,
                    pushdown_hint: None,
                })),
                pushdown_hint: None,
            })),
        }));

        let physical = planner.plan_adaptive(&logical).unwrap();
        assert!(physical.adaptive_context.is_some());
    }

    #[test]
    fn test_plan_adaptive_with_expand() {
        let store = create_test_store();
        let planner = Planner::new(Arc::clone(&store)).with_factorized_execution(false);

        // MATCH (a)-[:KNOWS]->(b) RETURN a, b
        let logical = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![
                ReturnItem {
                    expression: LogicalExpression::Variable("a".to_string()),
                    alias: None,
                },
                ReturnItem {
                    expression: LogicalExpression::Variable("b".to_string()),
                    alias: None,
                },
            ],
            distinct: false,
            input: Box::new(LogicalOperator::Expand(ExpandOp {
                from_variable: "a".to_string(),
                to_variable: "b".to_string(),
                edge_variable: None,
                direction: ExpandDirection::Outgoing,
                edge_types: vec!["KNOWS".to_string()],
                min_hops: 1,
                max_hops: Some(1),
                repeated: false,
                input: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                    variable: "a".to_string(),
                    label: None,
                    input: None,
                    pushdown_hint: None,
                })),
                path_alias: None,
                path_mode: PathMode::Walk,
                backwards: false,
            })),
        }));

        let physical = planner.plan_adaptive(&logical).unwrap();
        assert!(physical.adaptive_context.is_some());
    }

    #[test]
    fn test_plan_adaptive_with_join() {
        let store = create_test_store();
        let planner = Planner::new(store);

        let logical = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![
                ReturnItem {
                    expression: LogicalExpression::Variable("a".to_string()),
                    alias: None,
                },
                ReturnItem {
                    expression: LogicalExpression::Variable("b".to_string()),
                    alias: None,
                },
            ],
            distinct: false,
            input: Box::new(LogicalOperator::Join(JoinOp {
                left: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                    variable: "a".to_string(),
                    label: None,
                    input: None,
                    pushdown_hint: None,
                })),
                right: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                    variable: "b".to_string(),
                    label: None,
                    input: None,
                    pushdown_hint: None,
                })),
                join_type: JoinType::Cross,
                conditions: vec![],
            })),
        }));

        let physical = planner.plan_adaptive(&logical).unwrap();
        assert!(physical.adaptive_context.is_some());
    }

    #[test]
    fn test_plan_adaptive_with_aggregate() {
        let store = create_test_store();
        let planner = Planner::new(store);

        let logical = LogicalPlan::new(LogicalOperator::Aggregate(AggregateOp {
            semantics: AggregateSemantics::OpenCypher,
            group_by: vec![],
            aggregates: vec![LogicalAggregateExpr {
                function: LogicalAggregateFunction::Count,
                expression: Some(LogicalExpression::Variable("n".to_string())),
                expression2: None,
                distinct: false,
                alias: Some("cnt".to_string()),
                percentile: None,
                separator: None,
            }],
            input: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                variable: "n".to_string(),
                label: None,
                input: None,
                pushdown_hint: None,
            })),
            having: None,
        }));

        let physical = planner.plan_adaptive(&logical).unwrap();
        assert!(physical.adaptive_context.is_some());
    }

    #[test]
    fn test_plan_adaptive_with_distinct() {
        let store = create_test_store();
        let planner = Planner::new(store);

        let logical = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![ReturnItem {
                expression: LogicalExpression::Variable("n".to_string()),
                alias: None,
            }],
            distinct: false,
            input: Box::new(LogicalOperator::Distinct(LogicalDistinctOp {
                input: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                    variable: "n".to_string(),
                    label: None,
                    input: None,
                    pushdown_hint: None,
                })),
                columns: None,
            })),
        }));

        let physical = planner.plan_adaptive(&logical).unwrap();
        assert!(physical.adaptive_context.is_some());
    }

    #[test]
    fn test_plan_adaptive_with_limit() {
        let store = create_test_store();
        let planner = Planner::new(store);

        let logical = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![ReturnItem {
                expression: LogicalExpression::Variable("n".to_string()),
                alias: None,
            }],
            distinct: false,
            input: Box::new(LogicalOperator::Limit(LogicalLimitOp {
                count: 10.into(),
                input: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                    variable: "n".to_string(),
                    label: None,
                    input: None,
                    pushdown_hint: None,
                })),
            })),
        }));

        let physical = planner.plan_adaptive(&logical).unwrap();
        assert!(physical.adaptive_context.is_some());
    }

    #[test]
    fn test_plan_adaptive_with_skip() {
        let store = create_test_store();
        let planner = Planner::new(store);

        let logical = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![ReturnItem {
                expression: LogicalExpression::Variable("n".to_string()),
                alias: None,
            }],
            distinct: false,
            input: Box::new(LogicalOperator::Skip(LogicalSkipOp {
                count: 5.into(),
                input: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                    variable: "n".to_string(),
                    label: None,
                    input: None,
                    pushdown_hint: None,
                })),
            })),
        }));

        let physical = planner.plan_adaptive(&logical).unwrap();
        assert!(physical.adaptive_context.is_some());
    }

    #[test]
    fn test_plan_adaptive_with_sort() {
        let store = create_test_store();
        let planner = Planner::new(store);

        let logical = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![ReturnItem {
                expression: LogicalExpression::Variable("n".to_string()),
                alias: None,
            }],
            distinct: false,
            input: Box::new(LogicalOperator::Sort(SortOp {
                keys: vec![SortKey {
                    expression: LogicalExpression::Variable("n".to_string()),
                    order: SortOrder::Ascending,
                    nulls: None,
                }],
                input: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                    variable: "n".to_string(),
                    label: None,
                    input: None,
                    pushdown_hint: None,
                })),
            })),
        }));

        let physical = planner.plan_adaptive(&logical).unwrap();
        assert!(physical.adaptive_context.is_some());
    }

    #[test]
    fn test_plan_adaptive_with_union() {
        let store = create_test_store();
        let planner = Planner::new(store);

        let logical = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![ReturnItem {
                expression: LogicalExpression::Variable("n".to_string()),
                alias: None,
            }],
            distinct: false,
            input: Box::new(LogicalOperator::Union(UnionOp {
                inputs: vec![
                    LogicalOperator::NodeScan(NodeScanOp {
                        variable: "n".to_string(),
                        label: Some("Person".to_string()),
                        input: None,
                        pushdown_hint: None,
                    }),
                    LogicalOperator::NodeScan(NodeScanOp {
                        variable: "n".to_string(),
                        label: Some("Company".to_string()),
                        input: None,
                        pushdown_hint: None,
                    }),
                ],
            })),
        }));

        let physical = planner.plan_adaptive(&logical).unwrap();
        assert!(physical.adaptive_context.is_some());
    }

    // ==================== Variable Length Path Tests ====================

    #[test]
    fn test_plan_expand_variable_length() {
        let store = create_test_store();
        let planner = Planner::new(store);

        // MATCH (a)-[:KNOWS*1..3]->(b) RETURN a, b
        let logical = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![
                ReturnItem {
                    expression: LogicalExpression::Variable("a".to_string()),
                    alias: None,
                },
                ReturnItem {
                    expression: LogicalExpression::Variable("b".to_string()),
                    alias: None,
                },
            ],
            distinct: false,
            input: Box::new(LogicalOperator::Expand(ExpandOp {
                from_variable: "a".to_string(),
                to_variable: "b".to_string(),
                edge_variable: None,
                direction: ExpandDirection::Outgoing,
                edge_types: vec!["KNOWS".to_string()],
                min_hops: 1,
                max_hops: Some(3),
                repeated: false,
                input: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                    variable: "a".to_string(),
                    label: None,
                    input: None,
                    pushdown_hint: None,
                })),
                path_alias: None,
                path_mode: PathMode::Walk,
                backwards: false,
            })),
        }));

        let physical = planner.plan(&logical).unwrap();
        assert!(physical.columns().contains(&"a".to_string()));
        assert!(physical.columns().contains(&"b".to_string()));
    }

    #[test]
    fn test_plan_expand_with_path_alias() {
        let store = create_test_store();
        let planner = Planner::new(store);

        // MATCH p = (a)-[:KNOWS*1..3]->(b) RETURN a, b
        let logical = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![
                ReturnItem {
                    expression: LogicalExpression::Variable("a".to_string()),
                    alias: None,
                },
                ReturnItem {
                    expression: LogicalExpression::Variable("b".to_string()),
                    alias: None,
                },
            ],
            distinct: false,
            input: Box::new(LogicalOperator::Expand(ExpandOp {
                from_variable: "a".to_string(),
                to_variable: "b".to_string(),
                edge_variable: None,
                direction: ExpandDirection::Outgoing,
                edge_types: vec!["KNOWS".to_string()],
                min_hops: 1,
                max_hops: Some(3),
                repeated: false,
                input: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                    variable: "a".to_string(),
                    label: None,
                    input: None,
                    pushdown_hint: None,
                })),
                path_alias: Some("p".to_string()),
                path_mode: PathMode::Walk,
                backwards: false,
            })),
        }));

        let physical = planner.plan(&logical).unwrap();
        // Verify plan was created successfully with expected output columns
        assert!(physical.columns().contains(&"a".to_string()));
        assert!(physical.columns().contains(&"b".to_string()));
    }

    #[test]
    fn test_plan_expand_incoming() {
        let store = create_test_store();
        let planner = Planner::new(Arc::clone(&store)).with_factorized_execution(false);

        // MATCH (a)<-[:KNOWS]-(b) RETURN a, b
        let logical = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![
                ReturnItem {
                    expression: LogicalExpression::Variable("a".to_string()),
                    alias: None,
                },
                ReturnItem {
                    expression: LogicalExpression::Variable("b".to_string()),
                    alias: None,
                },
            ],
            distinct: false,
            input: Box::new(LogicalOperator::Expand(ExpandOp {
                from_variable: "a".to_string(),
                to_variable: "b".to_string(),
                edge_variable: None,
                direction: ExpandDirection::Incoming,
                edge_types: vec!["KNOWS".to_string()],
                min_hops: 1,
                max_hops: Some(1),
                repeated: false,
                input: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                    variable: "a".to_string(),
                    label: None,
                    input: None,
                    pushdown_hint: None,
                })),
                path_alias: None,
                path_mode: PathMode::Walk,
                backwards: false,
            })),
        }));

        let physical = planner.plan(&logical).unwrap();
        assert!(physical.columns().contains(&"a".to_string()));
        assert!(physical.columns().contains(&"b".to_string()));
    }

    #[test]
    fn test_plan_expand_both_directions() {
        let store = create_test_store();
        let planner = Planner::new(Arc::clone(&store)).with_factorized_execution(false);

        // MATCH (a)-[:KNOWS]-(b) RETURN a, b
        let logical = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![
                ReturnItem {
                    expression: LogicalExpression::Variable("a".to_string()),
                    alias: None,
                },
                ReturnItem {
                    expression: LogicalExpression::Variable("b".to_string()),
                    alias: None,
                },
            ],
            distinct: false,
            input: Box::new(LogicalOperator::Expand(ExpandOp {
                from_variable: "a".to_string(),
                to_variable: "b".to_string(),
                edge_variable: None,
                direction: ExpandDirection::Both,
                edge_types: vec!["KNOWS".to_string()],
                min_hops: 1,
                max_hops: Some(1),
                repeated: false,
                input: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                    variable: "a".to_string(),
                    label: None,
                    input: None,
                    pushdown_hint: None,
                })),
                path_alias: None,
                path_mode: PathMode::Walk,
                backwards: false,
            })),
        }));

        let physical = planner.plan(&logical).unwrap();
        assert!(physical.columns().contains(&"a".to_string()));
        assert!(physical.columns().contains(&"b".to_string()));
    }

    // ==================== With Context Tests ====================

    #[test]
    fn test_planner_with_context() {
        use crate::transaction::TransactionManager;

        let store = create_test_store();
        let transaction_manager = Arc::new(TransactionManager::new());
        let transaction_id = transaction_manager.begin();
        let epoch = transaction_manager.current_epoch();

        let planner = Planner::with_context(
            Arc::clone(&store),
            Arc::clone(&transaction_manager),
            Some(transaction_id),
            epoch,
        );

        assert_eq!(planner.transaction_id(), Some(transaction_id));
        assert!(planner.transaction_manager().is_some());
        assert_eq!(planner.viewing_epoch(), epoch);
    }

    #[test]
    fn test_planner_with_factorized_execution_disabled() {
        let store = create_test_store();
        let planner = Planner::new(Arc::clone(&store)).with_factorized_execution(false);

        // Two consecutive expands - should NOT use factorized execution
        let logical = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![
                ReturnItem {
                    expression: LogicalExpression::Variable("a".to_string()),
                    alias: None,
                },
                ReturnItem {
                    expression: LogicalExpression::Variable("c".to_string()),
                    alias: None,
                },
            ],
            distinct: false,
            input: Box::new(LogicalOperator::Expand(ExpandOp {
                from_variable: "b".to_string(),
                to_variable: "c".to_string(),
                edge_variable: None,
                direction: ExpandDirection::Outgoing,
                edge_types: vec![],
                min_hops: 1,
                max_hops: Some(1),
                repeated: false,
                input: Box::new(LogicalOperator::Expand(ExpandOp {
                    from_variable: "a".to_string(),
                    to_variable: "b".to_string(),
                    edge_variable: None,
                    direction: ExpandDirection::Outgoing,
                    edge_types: vec![],
                    min_hops: 1,
                    max_hops: Some(1),
                    repeated: false,
                    input: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                        variable: "a".to_string(),
                        label: None,
                        input: None,
                        pushdown_hint: None,
                    })),
                    path_alias: None,
                    path_mode: PathMode::Walk,
                    backwards: false,
                })),
                path_alias: None,

                backwards: false,
                path_mode: PathMode::Walk,
            })),
        }));

        let physical = planner.plan(&logical).unwrap();
        assert!(physical.columns().contains(&"a".to_string()));
        assert!(physical.columns().contains(&"c".to_string()));
    }

    // ==================== Sort with Property Tests ====================

    #[test]
    fn test_plan_sort_by_property() {
        let store = create_test_store();
        let planner = Planner::new(store);

        // MATCH (n) RETURN n ORDER BY n.name ASC
        let logical = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![ReturnItem {
                expression: LogicalExpression::Variable("n".to_string()),
                alias: None,
            }],
            distinct: false,
            input: Box::new(LogicalOperator::Sort(SortOp {
                keys: vec![SortKey {
                    expression: LogicalExpression::Property {
                        variable: "n".to_string(),
                        property: "name".to_string(),
                    },
                    order: SortOrder::Ascending,
                    nulls: None,
                }],
                input: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                    variable: "n".to_string(),
                    label: None,
                    input: None,
                    pushdown_hint: None,
                })),
            })),
        }));

        let physical = planner.plan(&logical).unwrap();
        // Should have the property column projected
        assert!(physical.columns().contains(&"n".to_string()));
    }

    // ==================== Scan with Input Tests ====================

    #[test]
    fn test_plan_scan_with_input() {
        let store = create_test_store();
        let planner = Planner::new(store);

        // A scan with another scan as input (for chained patterns)
        let logical = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![
                ReturnItem {
                    expression: LogicalExpression::Variable("a".to_string()),
                    alias: None,
                },
                ReturnItem {
                    expression: LogicalExpression::Variable("b".to_string()),
                    alias: None,
                },
            ],
            distinct: false,
            input: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                variable: "b".to_string(),
                label: Some("Company".to_string()),
                input: Some(Box::new(LogicalOperator::NodeScan(NodeScanOp {
                    variable: "a".to_string(),
                    label: Some("Person".to_string()),
                    input: None,
                    pushdown_hint: None,
                }))),
                pushdown_hint: None,
            })),
        }));

        let physical = planner.plan(&logical).unwrap();
        assert!(physical.columns().contains(&"a".to_string()));
        assert!(physical.columns().contains(&"b".to_string()));
    }

    // ==================== NodeByIdSeek Planner Tests ====================

    #[test]
    fn test_plan_id_seek_equality() {
        let store = create_test_store();
        let planner = Planner::new(store);

        // MATCH (n) WHERE id(n) = 0 RETURN n
        // Uses FunctionCall form (as GQL translator produces)
        let logical = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![ReturnItem {
                expression: LogicalExpression::Variable("n".to_string()),
                alias: None,
            }],
            distinct: false,
            input: Box::new(LogicalOperator::Filter(FilterOp {
                predicate: LogicalExpression::Binary {
                    left: Box::new(LogicalExpression::FunctionCall {
                        name: "id".to_string(),
                        args: vec![LogicalExpression::Variable("n".to_string())],
                        distinct: false,
                    }),
                    op: BinaryOp::Eq,
                    right: Box::new(LogicalExpression::Literal(Value::Int64(0))),
                },
                input: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                    variable: "n".to_string(),
                    label: None,
                    input: None,
                    pushdown_hint: None,
                })),
                pushdown_hint: None,
            })),
        }));

        let physical = planner.plan(&logical).unwrap();
        assert_eq!(physical.columns(), &["n"]);
    }

    #[test]
    fn test_plan_id_seek_with_id_expression() {
        let store = create_test_store();
        let planner = Planner::new(store);

        // Test with LogicalExpression::Id form (GraphQL/Gremlin path)
        let logical = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![ReturnItem {
                expression: LogicalExpression::Variable("n".to_string()),
                alias: None,
            }],
            distinct: false,
            input: Box::new(LogicalOperator::Filter(FilterOp {
                predicate: LogicalExpression::Binary {
                    left: Box::new(LogicalExpression::Id("n".to_string())),
                    op: BinaryOp::Eq,
                    right: Box::new(LogicalExpression::Literal(Value::Int64(0))),
                },
                input: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                    variable: "n".to_string(),
                    label: None,
                    input: None,
                    pushdown_hint: None,
                })),
                pushdown_hint: None,
            })),
        }));

        let physical = planner.plan(&logical).unwrap();
        assert_eq!(physical.columns(), &["n"]);
    }

    #[test]
    fn test_plan_id_seek_nonexistent() {
        let store = create_test_store();
        let planner = Planner::new(store);

        // MATCH (n) WHERE id(n) = 99999 RETURN n — node doesn't exist
        let logical = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![ReturnItem {
                expression: LogicalExpression::Variable("n".to_string()),
                alias: None,
            }],
            distinct: false,
            input: Box::new(LogicalOperator::Filter(FilterOp {
                predicate: LogicalExpression::Binary {
                    left: Box::new(LogicalExpression::FunctionCall {
                        name: "id".to_string(),
                        args: vec![LogicalExpression::Variable("n".to_string())],
                        distinct: false,
                    }),
                    op: BinaryOp::Eq,
                    right: Box::new(LogicalExpression::Literal(Value::Int64(99999))),
                },
                input: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                    variable: "n".to_string(),
                    label: None,
                    input: None,
                    pushdown_hint: None,
                })),
                pushdown_hint: None,
            })),
        }));

        let physical = planner.plan(&logical).unwrap();
        assert_eq!(physical.columns(), &["n"]);
    }

    #[test]
    fn test_plan_id_seek_range() {
        let store = create_test_store();
        let planner = Planner::new(store);

        // MATCH (n) WHERE id(n) >= 0 AND id(n) < 2 RETURN n
        let logical = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![ReturnItem {
                expression: LogicalExpression::Variable("n".to_string()),
                alias: None,
            }],
            distinct: false,
            input: Box::new(LogicalOperator::Filter(FilterOp {
                predicate: LogicalExpression::Binary {
                    left: Box::new(LogicalExpression::Binary {
                        left: Box::new(LogicalExpression::FunctionCall {
                            name: "id".to_string(),
                            args: vec![LogicalExpression::Variable("n".to_string())],
                            distinct: false,
                        }),
                        op: BinaryOp::Ge,
                        right: Box::new(LogicalExpression::Literal(Value::Int64(0))),
                    }),
                    op: BinaryOp::And,
                    right: Box::new(LogicalExpression::Binary {
                        left: Box::new(LogicalExpression::FunctionCall {
                            name: "id".to_string(),
                            args: vec![LogicalExpression::Variable("n".to_string())],
                            distinct: false,
                        }),
                        op: BinaryOp::Lt,
                        right: Box::new(LogicalExpression::Literal(Value::Int64(2))),
                    }),
                },
                input: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                    variable: "n".to_string(),
                    label: None,
                    input: None,
                    pushdown_hint: None,
                })),
                pushdown_hint: None,
            })),
        }));

        let physical = planner.plan(&logical).unwrap();
        assert_eq!(physical.columns(), &["n"]);
    }

    // ==================== Correlated Index Seek (chantier #95) ====================

    /// Construit le plan logique de `MATCH (a:A) MATCH (b:B {k: a.fk})` :
    /// Filter(b.k = a.fk, NodeScan(b:B, input: NodeScan(a:A))).
    fn correlated_filter_op() -> FilterOp {
        FilterOp {
            predicate: LogicalExpression::Binary {
                left: Box::new(LogicalExpression::Property {
                    variable: "b".to_string(),
                    property: "k".to_string(),
                }),
                op: BinaryOp::Eq,
                right: Box::new(LogicalExpression::Property {
                    variable: "a".to_string(),
                    property: "fk".to_string(),
                }),
            },
            input: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                variable: "b".to_string(),
                label: Some("B".to_string()),
                input: Some(Box::new(LogicalOperator::NodeScan(NodeScanOp {
                    variable: "a".to_string(),
                    label: Some("A".to_string()),
                    input: None,
                    pushdown_hint: None,
                }))),
                pushdown_hint: None,
            })),
            pushdown_hint: None,
        }
    }

    /// FORME du plan : la jointure correlee sur propriete indexee doit
    /// produire un IndexSeekJoin, pas le produit cartesien NestedLoopJoin.
    #[test]
    fn test_correlated_index_seek_plan_shape() {
        let store = Arc::new(SubstrateStore::open_tempfile().unwrap());
        let a1 = store.create_node(&["A"]);
        store.set_node_property(a1, "fk", Value::from("x1"));
        let b1 = store.create_node(&["B"]);
        store.set_node_property(b1, "k", Value::from("x1"));
        store.create_property_index("k");

        let planner = Planner::new(store as Arc<dyn GraphStoreMut>);
        let (op, columns) = planner.plan_filter(&correlated_filter_op()).unwrap();

        assert_eq!(
            op.name(),
            "IndexSeekJoin",
            "jointure correlee indexee : seek attendu, pas de produit cartesien"
        );
        assert_eq!(columns, vec!["a".to_string(), "b".to_string()]);
    }

    /// Sans index sur la propriete, l'operateur cherche dans une table des noeuds du label
    /// (`Reserve`) : pas de produit cartesien, et pas d'index bati a la premiere demande.
    #[test]
    fn test_correlated_seek_without_index() {
        let store = Arc::new(SubstrateStore::open_tempfile().unwrap());
        let a1 = store.create_node(&["A"]);
        store.set_node_property(a1, "fk", Value::from("x1"));
        let b1 = store.create_node(&["B"]);
        store.set_node_property(b1, "k", Value::from("x1"));
        for _ in 0..3 {
            store.create_node(&["B"]);
        }

        let planner = Planner::new(Arc::clone(&store) as Arc<dyn GraphStoreMut>);
        let (mut op, _columns) = planner.plan_filter(&correlated_filter_op()).unwrap();

        assert_eq!(op.name(), "IndexSeekJoin");
        let lignes = op.next().unwrap().expect("a1 et b1 ont la meme cle");
        assert_eq!(lignes.row_count(), 1);
        assert_eq!(lignes.column(1).unwrap().get_node_id(0), Some(b1));
        assert!(op.next().unwrap().is_none());
        assert!(!store.has_property_index("k"));
    }

    /// Cle NULL/absente : logique trivaluee — zero ligne appariee pour la
    /// ligne externe sans propriete, pas d'erreur, l'index n'est jamais
    /// sonde avec Null.
    #[test]
    fn test_correlated_index_seek_null_key_zero_rows() {
        let store = Arc::new(SubstrateStore::open_tempfile().unwrap());
        let a1 = store.create_node(&["A"]);
        store.set_node_property(a1, "fk", Value::from("x1"));
        // a2 : PAS de propriete fk -> cle NULL -> zero appariement
        let _a2 = store.create_node(&["A"]);
        let b1 = store.create_node(&["B"]);
        store.set_node_property(b1, "k", Value::from("x1"));
        let b2 = store.create_node(&["B"]);
        store.set_node_property(b2, "k", Value::from("x2"));
        store.create_property_index("k");

        let planner = Planner::new(store as Arc<dyn GraphStoreMut>);
        let (mut op, _columns) = planner.plan_filter(&correlated_filter_op()).unwrap();
        assert_eq!(op.name(), "IndexSeekJoin");

        let mut rows = 0;
        while let Some(chunk) = op.next().unwrap() {
            rows += chunk.row_count();
        }
        assert_eq!(
            rows, 1,
            "seule la paire (a1, b1) ; a2 (cle NULL) ne s'apparie pas"
        );
    }
}
