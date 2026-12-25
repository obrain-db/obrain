//! RDF Query Planner.
//!
//! Converts logical plans with RDF operators (TripleScan, etc.) to physical
//! operators that execute against an RDF store.
//!
//! This planner follows the same push-based, vectorized execution model as
//! the LPG planner for consistent performance characteristics.

use std::collections::HashMap;
use std::sync::Arc;

use obrain_common::types::{LogicalType, Timestamp, TransactionId, Value};
use obrain_common::utils::error::{Error, QueryError, QueryErrorKind, Result};
use obrain_core::execution::DataChunk;
use obrain_core::execution::operators::{
    FilterOperator, Operator, OperatorError, Predicate, ProjectExpr, ProjectOperator,
    SingleRowOperator,
};
use obrain_core::graph::rdf::{RdfStore, Term, Triple, TriplePattern};

use crate::query::plan::{
    AddGraphOp, AggregateOp, AntiJoinOp, BinaryOp, BindOp, ClearGraphOp, CopyGraphOp,
    CreateGraphOp, DeleteTripleOp, DistinctOp, DropGraphOp, FilterOp, InsertTripleOp, JoinOp,
    JoinType, LeftJoinOp, LimitOp, LogicalExpression, LogicalOperator, LogicalPlan, ModifyOp,
    MoveGraphOp, PathScanOp, SkipOp, SortOp, SortOrder, TripleComponent, TripleScanOp,
    TripleTemplate, UnaryOp,
};
use crate::query::plan_rdf;
use crate::query::planner::PhysicalPlan;
use crate::query::planner::common::expression_to_string;
use crate::query::rdf_valeur;

mod chemins;
mod decimal;
mod expressions;
mod operateurs;
mod termes;
use chemins::{Bout, Etat, Graphes, PathScanOperator};
use expressions::Expression;
use operateurs::{Agregat, Calcul, Colonne, Colonnes, Garde, Jointure, Lecteur, Rendre, Tri};
use termes::{en_terme, en_valeur};

/// Default chunk size for morsel-driven execution.
const DEFAULT_CHUNK_SIZE: usize = 1024;

/// Journalise `record` puis synchronise le journal, et RENVOIE l'erreur.
///
/// Sans journal (`None` : base en mémoire), il n'y a rien à faire. À appeler AVANT de
/// toucher à la mémoire : si le journal échoue, rien n'est appliqué. Une trame a pu
/// être écrite avant l'échec : l'état durable est alors indéterminé, et le message le
/// dit. Une écriture « journalisée sans être synchronisée » n'est pas acquittable : un
/// processus qui sort, sans fermer la base, la perdrait.
#[cfg(feature = "wal")]
fn journaliser_et_synchroniser(
    wal: &Option<Arc<RdfWal>>,
    record: &obrain_adapters::storage::wal::WalRecord,
) -> std::result::Result<(), OperatorError> {
    let Some(wal) = wal else {
        return Ok(());
    };
    wal.log(record).and_then(|()| wal.sync()).map_err(|err| {
        OperatorError::Execution(format!(
            "journal RDF en échec : rien n'est appliqué en mémoire, mais l'état durable \
                 de cette écriture est indéterminé (la trame a pu être écrite) : {err}"
        ))
    })
}

/// Une écriture élémentaire d'une mise à jour SPARQL : un triplet à poser ou à
/// retirer, dans le graphe par défaut (`graph == None`) ou un graphe nommé.
///
/// `INSERT/DELETE … WHERE`, `COPY`, `MOVE` et `ADD` se ramènent toutes à une suite
/// de ces écritures, rangées dans l'ordre où elles s'appliquent. Elles prennent
/// alors les voies de `INSERT DATA` / `DELETE DATA` : tampon de transaction
/// (annulable, journalisé au commit) ou application directe et journal (obrain#520).
struct Ecriture {
    graph: Option<String>,
    insert: bool,
    triple: Triple,
}

/// Applique `ecritures` comme le font `INSERT DATA` et `DELETE DATA`.
///
/// - Dans une transaction explicite : elles vont au tampon de leur graphe, ni
///   journalisées ni visibles des autres ; un `ROLLBACK` les jette, un `COMMIT` les
///   journalise (`Session::commit_rdf_transaction`) puis les applique.
/// - Hors transaction : journal d'abord, puis synchronisation, puis mémoire. Une
///   erreur de journal ou de synchronisation est RENDUE, avant toute modification
///   en mémoire. Des trames ont pu être écrites avant l'échec : le message dit
///   combien, et que l'état durable est alors indéterminé.
fn appliquer_ecritures(
    store: &Arc<RdfStore>,
    transaction_id: Option<TransactionId>,
    ecritures: &[Ecriture],
    #[cfg(feature = "wal")] wal: &Option<Arc<RdfWal>>,
) -> std::result::Result<(), OperatorError> {
    let cible = |graph: &Option<String>| match graph {
        Some(nom) => store.graph_or_create(nom),
        None => Arc::clone(store),
    };

    if let Some(transaction_id) = transaction_id {
        for e in ecritures {
            let dans = cible(&e.graph);
            if e.insert {
                dans.insert_in_transaction(transaction_id, e.triple.clone());
            } else {
                dans.remove_in_transaction(transaction_id, e.triple.clone());
            }
        }
        return Ok(());
    }

    #[cfg(feature = "wal")]
    if let Some(wal) = wal {
        use obrain_adapters::storage::wal::WalRecord;
        let total = ecritures.len();
        let mut ecrites = 0_usize;
        let echec = |ecrites: usize, err: &dyn std::fmt::Display| {
            OperatorError::Execution(format!(
                "journal RDF en échec après {ecrites} trame(s) écrite(s) sur {total} : rien \
                 n'est appliqué en mémoire, mais l'état durable de cette mise à jour est \
                 indéterminé (un préfixe peut être rejoué à la réouverture) : {err}"
            ))
        };
        for e in ecritures {
            let (subject, predicate, object) = (
                term_to_wal(e.triple.subject()),
                term_to_wal(e.triple.predicate()),
                term_to_wal(e.triple.object()),
            );
            let record = if e.insert {
                WalRecord::InsertRdfTriple {
                    subject,
                    predicate,
                    object,
                    graph: e.graph.clone(),
                }
            } else {
                WalRecord::DeleteRdfTriple {
                    subject,
                    predicate,
                    object,
                    graph: e.graph.clone(),
                }
            };
            wal.log(&record).map_err(|err| echec(ecrites, &err))?;
            ecrites += 1;
        }
        if !ecritures.is_empty() {
            wal.sync().map_err(|err| echec(ecrites, &err))?;
        }
    }

    for e in ecritures {
        if e.insert {
            cible(&e.graph).insert(e.triple.clone());
        } else if let Some(nom) = &e.graph {
            if let Some(dans) = store.graph(nom) {
                dans.remove(&e.triple);
            }
        } else {
            store.remove(&e.triple);
        }
    }
    Ok(())
}

/// Les triplets d'un graphe : le graphe par défaut (`None`) ou un graphe nommé
/// (vide s'il n'existe pas).
fn triplets_du_graphe(store: &Arc<RdfStore>, graph: Option<&str>) -> Vec<Triple> {
    let tous = match graph {
        None => store.triples(),
        Some(nom) => store.graph(nom).map(|g| g.triples()).unwrap_or_default(),
    };
    tous.into_iter().map(|t| (*t).clone()).collect()
}

/// Contrôles de `COPY`, `MOVE` et `ADD` AVANT toute écriture. `Ok(false)` : rien à faire.
///
/// - Source nommée absente : avec `SILENT`, aucun effet (la destination n'est pas
///   vidée) ; sans, une erreur.
/// - Dans une transaction, une source ou une destination qui a déjà des opérations en
///   attente : refusé. Le calcul lit l'état validé, il ignorerait ces opérations et
///   pourrait en défaire ou en perdre.
fn preparer_graphes(
    store: &Arc<RdfStore>,
    source: Option<&str>,
    destination: Option<&str>,
    silent: bool,
    transaction_id: Option<TransactionId>,
) -> std::result::Result<bool, OperatorError> {
    if let Some(nom) = source
        && store.graph(nom).is_none()
    {
        if silent {
            return Ok(false);
        }
        return Err(OperatorError::Execution(format!(
            "Source graph <{nom}> does not exist"
        )));
    }
    if let Some(transaction_id) = transaction_id {
        let en_attente = |graph: Option<&str>| match graph {
            None => store.has_pending_ops(transaction_id),
            Some(nom) => store
                .graph(nom)
                .is_some_and(|g| g.has_pending_ops(transaction_id)),
        };
        if en_attente(source) || en_attente(destination) {
            return Err(OperatorError::Execution(
                "COPY, MOVE et ADD refusés : la source ou la destination a des opérations \
                 en attente dans cette transaction (leur lecture ignorerait ces opérations). \
                 Validez ou annulez d'abord."
                    .to_string(),
            ));
        }
    }
    Ok(true)
}

/// Les écritures de `COPY` (`vider` la destination, puis y poser la source), de
/// `ADD` (`vider` faux : la poser seule) et, avec `retirer_la_source`, de `MOVE`.
/// Une source égale à la destination ne change rien.
fn ecritures_de_graphe(
    store: &Arc<RdfStore>,
    source: Option<&str>,
    destination: Option<&str>,
    vider: bool,
    retirer_la_source: bool,
) -> Vec<Ecriture> {
    if source == destination {
        return Vec::new();
    }
    let depuis = triplets_du_graphe(store, source);
    let mut ecritures = Vec::new();
    if vider {
        ecritures.extend(
            triplets_du_graphe(store, destination)
                .into_iter()
                .map(|triple| Ecriture {
                    graph: destination.map(str::to_owned),
                    insert: false,
                    triple,
                }),
        );
    }
    ecritures.extend(depuis.iter().cloned().map(|triple| Ecriture {
        graph: destination.map(str::to_owned),
        insert: true,
        triple,
    }));
    if retirer_la_source {
        ecritures.extend(depuis.into_iter().map(|triple| Ecriture {
            graph: source.map(str::to_owned),
            insert: false,
            triple,
        }));
    }
    ecritures
}

/// Converts a Term to its N-Triples string for WAL serialization.
#[cfg(feature = "wal")]
fn term_to_wal(term: &Term) -> String {
    term.to_string()
}

/// Converts logical plans with RDF operators to physical operators.
///
/// This planner produces push-based operators that process data in chunks
/// (morsels) for cache efficiency and parallelism compatibility.
/// Type alias for the WAL used by the RDF planner.
#[cfg(feature = "wal")]
type RdfWal = obrain_adapters::storage::wal::LpgWal;

/// Un côté planifié d'une jointure, et le plan d'où il vient.
struct Cote<'a> {
    operateur: Box<dyn Operator>,
    colonnes: Vec<String>,
    plan: &'a LogicalOperator,
}

/// Converts logical plans with RDF operators to physical operators.
///
/// This planner produces push-based operators that process data in chunks
/// (morsels) for cache efficiency and parallelism compatibility.
pub struct RdfPlanner {
    /// The RDF store to query.
    store: Arc<RdfStore>,
    /// Chunk size for vectorized execution.
    chunk_size: usize,
    /// Optional transaction ID for transactional operations.
    transaction_id: Option<TransactionId>,
    /// Ce que rend `NOW()`, le même partout dans la requête.
    maintenant: Timestamp,
    /// When true, each physical operator is wrapped in `ProfiledOperator`.
    profiling: std::cell::Cell<bool>,
    /// Profile entries collected during planning (post-order).
    profile_entries: std::cell::RefCell<Vec<crate::query::profile::ProfileEntry>>,
    /// Profondeur de l'appel de `plan_operator` en cours (0 à la racine) :
    /// même rôle que dans le planificateur LPG (#189).
    profondeur_profil: std::cell::Cell<usize>,
    /// Optional WAL for logging RDF mutations.
    #[cfg(feature = "wal")]
    wal: Option<Arc<RdfWal>>,
}

impl RdfPlanner {
    /// Creates a new RDF planner with the given store.
    #[must_use]
    pub fn new(store: Arc<RdfStore>) -> Self {
        Self {
            store,
            chunk_size: DEFAULT_CHUNK_SIZE,
            transaction_id: None,
            maintenant: Timestamp::now(),
            profiling: std::cell::Cell::new(false),
            profile_entries: std::cell::RefCell::new(Vec::new()),
            profondeur_profil: std::cell::Cell::new(0),
            #[cfg(feature = "wal")]
            wal: None,
        }
    }

    /// Sets the chunk size for vectorized execution.
    #[must_use]
    pub fn with_chunk_size(mut self, chunk_size: usize) -> Self {
        self.chunk_size = chunk_size;
        self
    }

    /// Sets the transaction ID for transactional operations.
    #[must_use]
    pub fn with_transaction_id(mut self, transaction_id: Option<TransactionId>) -> Self {
        self.transaction_id = transaction_id;
        self
    }

    /// WAL to journal this plan's mutations into.
    ///
    /// Explicit transactions are not journaled here: their inserts and deletes
    /// are buffered until commit, and journaling them at execution time would
    /// persist work that a rollback later discards.
    #[cfg(feature = "wal")]
    fn journal(&self) -> Option<Arc<RdfWal>> {
        if self.transaction_id.is_some() {
            None
        } else {
            self.wal.clone()
        }
    }

    /// Sets the WAL for logging RDF mutations.
    #[cfg(feature = "wal")]
    #[must_use]
    pub fn with_wal(mut self, wal: Option<Arc<RdfWal>>) -> Self {
        self.wal = wal;
        self
    }

    /// Plans a logical plan into a physical operator tree.
    ///
    /// # Errors
    ///
    /// Returns an error if planning fails.
    pub fn plan(&self, logical_plan: &LogicalPlan) -> Result<PhysicalPlan> {
        Ok(Self::rendre(self.plan_operator(&logical_plan.root)?))
    }

    /// Le plan entier : ses colonnes portent des termes, l'appelant reçoit des valeurs.
    fn rendre((operator, columns): (Box<dyn Operator>, Vec<String>)) -> PhysicalPlan {
        PhysicalPlan {
            operator: Box::new(Rendre(operator)),
            columns,
            adaptive_context: None,
        }
    }

    /// Ce plan a-t-il au moins une solution ?
    fn a_une_solution(&self, plan: &LogicalOperator) -> bool {
        let Ok((mut operateur, _)) = self.plan_operator(plan) else {
            return false;
        };
        while let Ok(Some(lot)) = operateur.next() {
            if lot.selected_indices().next().is_some() {
                return true;
            }
        }
        false
    }

    /// Plans a logical plan with profiling: each physical operator is wrapped
    /// in [`ProfiledOperator`](obrain_core::execution::ProfiledOperator) to
    /// collect row counts and timing.
    pub fn plan_profiled(
        &self,
        logical_plan: &LogicalPlan,
    ) -> Result<(PhysicalPlan, Vec<crate::query::profile::ProfileEntry>)> {
        self.profiling.set(true);
        self.profile_entries.borrow_mut().clear();
        self.profondeur_profil.set(0);

        let result = self.plan_operator(&logical_plan.root);

        self.profiling.set(false);
        let planned = result?;
        let entries = self.profile_entries.borrow_mut().drain(..).collect();

        Ok((Self::rendre(planned), entries))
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
        let profondeur = self.profondeur_profil.get();
        self.profondeur_profil.set(profondeur + 1);
        let result = match op {
            LogicalOperator::TripleScan(scan) => self.plan_triple_scan(scan),
            LogicalOperator::PathScan(scan) => self.plan_path_scan(scan),
            LogicalOperator::Filter(filter) => self.plan_filter(filter),
            LogicalOperator::Project(project) => self.plan_project(project),
            LogicalOperator::Limit(limit) => self.plan_limit(limit),
            LogicalOperator::Skip(skip) => self.plan_skip(skip),
            LogicalOperator::Sort(sort) => self.plan_sort(sort),
            LogicalOperator::Aggregate(agg) => self.plan_aggregate(agg),
            LogicalOperator::Return(ret) => self.plan_return(ret),
            LogicalOperator::Join(join) => self.plan_join(join),
            LogicalOperator::LeftJoin(join) => self.plan_left_join(join),
            LogicalOperator::AntiJoin(join) => self.plan_anti_join(join),
            LogicalOperator::Union(union) => self.plan_union(union),
            LogicalOperator::Distinct(distinct) => self.plan_distinct(distinct),
            LogicalOperator::InsertTriple(insert) => self.plan_insert_triple(insert),
            LogicalOperator::DeleteTriple(delete) => self.plan_delete_triple(delete),
            LogicalOperator::Modify(modify) => self.plan_modify(modify),
            LogicalOperator::ClearGraph(clear) => self.plan_clear_graph(clear),
            LogicalOperator::CreateGraph(create) => self.plan_create_graph(create),
            LogicalOperator::DropGraph(drop_op) => self.plan_drop_graph(drop_op),
            LogicalOperator::CopyGraph(copy) => self.plan_copy_graph(copy),
            LogicalOperator::MoveGraph(move_op) => self.plan_move_graph(move_op),
            LogicalOperator::AddGraph(add) => self.plan_add_graph(add),
            LogicalOperator::Bind(bind) => self.plan_bind(bind),
            LogicalOperator::MultiWayJoin(mwj) => self.plan_multi_way_join(mwj),
            LogicalOperator::Empty => {
                let op: Box<dyn Operator> = Box::new(SingleRowOperator::new());
                Ok((op, vec![]))
            }
            _ => Err(Error::Internal(format!(
                "Unsupported RDF operator: {:?}",
                std::mem::discriminant(op)
            ))),
        };
        self.profondeur_profil.set(profondeur);
        self.maybe_profile(result, op, profondeur)
    }

    /// Plans a triple scan operator.
    ///
    /// Creates a lazy scanning operator that reads triples in chunks
    /// for cache-efficient, vectorized processing.
    fn plan_triple_scan(&self, scan: &TripleScanOp) -> Result<(Box<dyn Operator>, Vec<String>)> {
        // Build the triple pattern for querying the store
        let pattern = self.build_triple_pattern(scan);

        // Determine which columns are variables (and thus in output)
        let mut columns = Vec::new();
        let mut output_mask = [false, false, false, false]; // s, p, o, g

        if let TripleComponent::Variable(name) = &scan.subject {
            columns.push(name.clone());
            output_mask[0] = true;
        }
        if let TripleComponent::Variable(name) = &scan.predicate {
            columns.push(name.clone());
            output_mask[1] = true;
        }
        if let TripleComponent::Variable(name) = &scan.object {
            columns.push(name.clone());
            output_mask[2] = true;
        }
        if let Some(TripleComponent::Variable(name)) = &scan.graph {
            columns.push(name.clone());
            output_mask[3] = true;
        }

        // Resolve graph context
        let (graph_iri, scan_all_graphs) = match &scan.graph {
            Some(TripleComponent::Variable(_)) => (None, true),
            // Un graphe se nomme par un IRI : rien d'autre n'en désigne un.
            Some(nom) => (Some(nom_d_un_graphe(nom).unwrap_or_default()), false),
            None => (None, false),
        };

        // Create the lazy scanning operator
        let operator = Box::new(RdfTripleScanOperator::new(
            Arc::clone(&self.store),
            pattern,
            output_mask,
            self.chunk_size,
            graph_iri,
            scan_all_graphs,
            self.transaction_id,
        ));

        Ok(Self::one_column_per_variable(operator, columns))
    }

    /// `?x <p> ?x`: a variable written twice has one value. Keeps the rows where its columns
    /// agree, and the first of them.
    fn one_column_per_variable(
        op: Box<dyn Operator>,
        columns: Vec<String>,
    ) -> (Box<dyn Operator>, Vec<String>) {
        let mut kept: Vec<(String, usize)> = Vec::new();
        let mut same: Vec<(usize, usize)> = Vec::new();
        for (idx, name) in columns.iter().enumerate() {
            match kept.iter().find(|(kept, _)| kept == name) {
                Some((_, first)) => same.push((*first, idx)),
                None => kept.push((name.clone(), idx)),
            }
        }
        if same.is_empty() {
            return (op, columns);
        }
        let filtered = Box::new(FilterOperator::new(op, Box::new(SameValues(same))));
        let (columns, indices): (Vec<String>, Vec<usize>) = kept.into_iter().unzip();
        let projections = indices.into_iter().map(ProjectExpr::Column).collect();
        let schema = derive_rdf_schema(&columns);
        let op = ProjectOperator::new(filtered, projections, schema);
        (Box::new(op), columns)
    }

    /// Plans a property path of any length (`p+`, `p*`, `p?`).
    fn plan_path_scan(&self, scan: &PathScanOp) -> Result<(Box<dyn Operator>, Vec<String>)> {
        let Some(input) = &scan.input else {
            return Ok(self.path_scan(scan, None, Vec::new()));
        };
        let (entree, columns) = self.plan_operator(input)?;
        let est_fixe = |bout: &TripleComponent| !matches!(bout, TripleComponent::Variable(_));
        let est_lie = |bout: &TripleComponent| matches!(bout, TripleComponent::Variable(nom) if columns.contains(nom));
        let (sujet, objet) = (&scan.subject, &scan.object);
        // Suivre le chemin depuis chaque ligne, quand elle en dit le départ. Un bout écrit dans
        // la requête donne le même parcours à toutes : le faire une fois, puis joindre.
        let par_ligne = if est_fixe(sujet) || est_fixe(objet) {
            est_fixe(sujet) && est_fixe(objet)
        } else {
            est_lie(sujet) || est_lie(objet)
        };
        if par_ligne {
            return Ok(self.path_scan(scan, Some(entree), columns));
        }
        let seul = LogicalOperator::PathScan(PathScanOp {
            input: None,
            ..scan.clone()
        });
        let gauche = Cote {
            operateur: entree,
            colonnes: columns,
            plan: input,
        };
        self.joindre(gauche, &seul, None, Garde::Accords)
    }

    /// The operator that follows a path for each row of `entree`, whose columns are `columns`.
    fn path_scan(
        &self,
        scan: &PathScanOp,
        entree: Option<Box<dyn Operator>>,
        mut columns: Vec<String>,
    ) -> (Box<dyn Operator>, Vec<String>) {
        let mut bout = |composant: &TripleComponent| {
            let TripleComponent::Variable(nom) = composant else {
                return Bout::Fixe(component_to_term(composant).expect("a constant has a term"));
            };
            let colonne = columns.iter().position(|c| c == nom).unwrap_or_else(|| {
                columns.push(nom.clone());
                columns.len() - 1
            });
            Bout::Variable(colonne)
        };
        let (sujet, objet) = (bout(&scan.subject), bout(&scan.object));
        let graphes = match scan.graph.as_ref().map(bout) {
            None => Graphes::Defaut,
            Some(Bout::Fixe(Term::Iri(nom))) => Graphes::Nomme(nom.as_str().to_string()),
            // Un graphe se nomme par un IRI : rien d'autre n'en désigne un.
            Some(Bout::Fixe(_)) => Graphes::Nomme(String::new()),
            Some(Bout::Variable(colonne)) => Graphes::Tous(colonne),
        };
        let operateur = PathScanOperator {
            store: Arc::clone(&self.store),
            transaction: self.transaction_id,
            chemin: scan.path.clone(),
            sujet,
            objet,
            graphes,
            entree,
            colonnes: columns.len(),
            chunk_size: self.chunk_size,
            etat: Etat::default(),
        };
        (Box::new(operateur), columns)
    }

    /// Builds a TriplePattern from a TripleScanOp.
    fn build_triple_pattern(&self, scan: &TripleScanOp) -> TriplePattern {
        TriplePattern {
            subject: component_to_term(&scan.subject),
            predicate: component_to_term(&scan.predicate),
            object: component_to_term(&scan.object),
        }
    }

    /// Plans a RETURN clause.
    fn plan_return(
        &self,
        ret: &crate::query::plan::ReturnOp,
    ) -> Result<(Box<dyn Operator>, Vec<String>)> {
        let (input_op, _input_columns) = self.plan_operator(&ret.input)?;

        // Extract output column names
        let columns: Vec<String> = ret
            .items
            .iter()
            .map(|item| {
                item.alias
                    .clone()
                    .unwrap_or_else(|| expression_to_string(&item.expression))
            })
            .collect();

        Ok((input_op, columns))
    }

    /// Plans a filter operator.
    ///
    /// `EXISTS { … }` et `NOT EXISTS { … }` y deviennent des jointures, quand leur motif ne lit
    /// de la ligne que ce qu'une jointure compare. Sinon il se joue pour chaque ligne.
    fn plan_filter(&self, filter: &FilterOp) -> Result<(Box<dyn Operator>, Vec<String>)> {
        let mut gauche = self.cote(&filter.input)?;
        let (existes, autres): (Vec<_>, Vec<_>) = plan_rdf::conjoints(&filter.predicate)
            .into_iter()
            .partition(|conjoint| motif_d_un_exists(conjoint).is_some());
        for conjoint in autres {
            gauche = self.filtrer(gauche, conjoint)?;
        }
        for conjoint in existes {
            let (motif, si_accord) = motif_d_un_exists(conjoint).expect("un EXISTS a un motif");
            // Le `FILTER` du motif lit la ligne jointe : ce que lie le motif, et le reste.
            let (condition, motif) = match motif {
                LogicalOperator::Filter(filtre) => (Some(&filtre.predicate), &*filtre.input),
                _ => (None, motif),
            };
            if plan_rdf::lit_dehors(motif, &gauche.colonnes) {
                gauche = self.filtrer(gauche, conjoint)?;
                continue;
            }
            let plan = gauche.plan;
            let garde = Garde::Gauche { si_accord };
            let (operateur, colonnes) = self.joindre(gauche, motif, condition, garde)?;
            gauche = Cote {
                operateur,
                colonnes,
                plan,
            };
        }
        Ok((gauche.operateur, gauche.colonnes))
    }

    /// `cote`, dont il ne reste que les lignes où `condition` est vraie.
    fn filtrer<'a>(&self, cote: Cote<'a>, condition: &LogicalExpression) -> Result<Cote<'a>> {
        let predicate = Expression::preparer(condition, &cote.colonnes, self)?;
        Ok(Cote {
            operateur: Box::new(FilterOperator::new(cote.operateur, Box::new(predicate))),
            ..cote
        })
    }

    /// Joint `gauche` à ce que rend `droite`, avec une condition que vérifie la ligne jointe.
    ///
    /// Un hachage suffit si chaque variable partagée a toujours une valeur, des deux côtés, et
    /// si rien ne lit la ligne jointe. C'est le cas ordinaire.
    fn joindre(
        &self,
        gauche: Cote,
        droite: &LogicalOperator,
        condition: Option<&LogicalExpression>,
        garde: Garde,
    ) -> Result<(Box<dyn Operator>, Vec<String>)> {
        use crate::query::planner::common;

        let Cote {
            operateur: de_gauche,
            colonnes,
            plan,
        } = gauche;
        let (mut de_droite, colonnes_de_droite) = self.plan_operator(droite)?;
        // Ce que la condition ne lit que de la droite la filtre, avant de joindre.
        let sures_a_droite = plan_rdf::certaines(droite);
        let mut sur_la_jointe = Vec::new();
        for conjoint in condition.into_iter().flat_map(plan_rdf::conjoints) {
            let lit_la_gauche = (plan_rdf::lues(conjoint).iter())
                .any(|nom| colonnes.contains(nom) && !sures_a_droite.contains(nom));
            if lit_la_gauche {
                sur_la_jointe.push(conjoint.clone());
            } else {
                let predicate = Expression::preparer(conjoint, &colonnes_de_droite, self)?;
                de_droite = Box::new(FilterOperator::new(de_droite, Box::new(predicate)));
            }
        }

        let mut partagees = Vec::new();
        let mut ajoutees = Vec::new();
        let mut jointes = colonnes.clone();
        for (rang, nom) in colonnes_de_droite.iter().enumerate() {
            match colonnes.iter().position(|colonne| colonne == nom) {
                Some(a_gauche) => partagees.push((a_gauche, rang)),
                None => {
                    ajoutees.push(rang);
                    jointes.push(nom.clone());
                }
            }
        }

        let sures_a_gauche = plan_rdf::certaines(plan);
        let sure = |nom| sures_a_gauche.contains(nom) && sures_a_droite.contains(nom);
        let par_hachage = sur_la_jointe.is_empty()
            && partagees.iter().all(|(rang, _)| sure(&colonnes[*rang]))
            && (garde != Garde::GaucheMoinsDroite || !partagees.is_empty());
        if par_hachage {
            let schema = derive_rdf_schema(&colonnes);
            return Ok(match garde {
                Garde::Accords => {
                    // Estimate cardinalities for build-side selection
                    let cardinalities = estimate_operator_cardinality(plan, &self.store)
                        .zip(estimate_operator_cardinality(droite, &self.store));
                    common::build_inner_join(
                        de_gauche,
                        de_droite,
                        &colonnes,
                        &colonnes_de_droite,
                        derive_rdf_schema,
                        cardinalities,
                    )
                }
                Garde::AccordsOuGauche => common::build_left_join(
                    de_gauche,
                    de_droite,
                    &colonnes,
                    &colonnes_de_droite,
                    derive_rdf_schema,
                ),
                Garde::Gauche { si_accord: true } => common::build_semi_join(
                    de_gauche,
                    de_droite,
                    colonnes,
                    &colonnes_de_droite,
                    schema,
                ),
                Garde::Gauche { si_accord: false } | Garde::GaucheMoinsDroite => {
                    common::build_anti_join(
                        de_gauche,
                        de_droite,
                        colonnes,
                        &colonnes_de_droite,
                        schema,
                    )
                }
            });
        }

        let condition = (sur_la_jointe.into_iter())
            .reduce(|left, right| LogicalExpression::Binary {
                left: Box::new(left),
                op: BinaryOp::And,
                right: Box::new(right),
            })
            .map(|condition| Expression::preparer(&condition, &jointes, self))
            .transpose()?;
        let jointure = Jointure {
            gauche: Lecteur::new(de_gauche, colonnes.len()),
            droite: Lecteur::new(de_droite, colonnes_de_droite.len()),
            garde,
            partagees,
            ajoutees,
            condition,
            etat: operateurs::Etat::default(),
        };
        let rendues = match garde {
            Garde::Accords | Garde::AccordsOuGauche => jointes,
            Garde::Gauche { .. } | Garde::GaucheMoinsDroite => colonnes,
        };
        Ok((Box::new(jointure), rendues))
    }

    /// Planifie le côté gauche d'une jointure.
    fn cote<'a>(&self, plan: &'a LogicalOperator) -> Result<Cote<'a>> {
        let (operateur, colonnes) = self.plan_operator(plan)?;
        Ok(Cote {
            operateur,
            colonnes,
            plan,
        })
    }

    /// Plans a DISTINCT operator.
    fn plan_distinct(&self, distinct: &DistinctOp) -> Result<(Box<dyn Operator>, Vec<String>)> {
        use crate::query::planner::common;
        let (input_op, columns) = self.plan_operator(&distinct.input)?;
        let schema = derive_rdf_schema(&columns);
        Ok(common::build_distinct(
            input_op,
            columns,
            distinct.columns.as_deref(),
            schema,
        ))
    }

    /// Plans a LIMIT operator.
    fn plan_limit(&self, limit: &LimitOp) -> Result<(Box<dyn Operator>, Vec<String>)> {
        use crate::query::planner::common;
        let (input_op, columns) = self.plan_operator(&limit.input)?;
        let schema = derive_rdf_schema(&columns);
        Ok(common::build_limit(
            input_op,
            columns,
            // (revue vague 3) Même garde que le LPG (project.rs:464) :
            // un `CountExpr::Parameter` non substitué doit rendre une
            // erreur sémantique, pas le panic de `value()`.
            limit.count.try_value().map_err(|msg| {
                Error::Query(obrain_common::utils::error::QueryError::new(
                    obrain_common::utils::error::QueryErrorKind::Semantic,
                    msg,
                ))
            })?,
            schema,
        ))
    }

    /// Plans a SKIP operator.
    fn plan_skip(&self, skip: &SkipOp) -> Result<(Box<dyn Operator>, Vec<String>)> {
        use crate::query::planner::common;
        let (input_op, columns) = self.plan_operator(&skip.input)?;
        let schema = derive_rdf_schema(&columns);
        Ok(common::build_skip(
            input_op,
            columns,
            // (revue vague 3) Même garde que le LPG (project.rs:613).
            skip.count.try_value().map_err(|msg| {
                Error::Query(obrain_common::utils::error::QueryError::new(
                    obrain_common::utils::error::QueryErrorKind::Semantic,
                    msg,
                ))
            })?,
            schema,
        ))
    }

    /// Plans a SORT operator.
    fn plan_sort(&self, sort: &SortOp) -> Result<(Box<dyn Operator>, Vec<String>)> {
        let (entree, columns) = self.plan_operator(&sort.input)?;
        let cles = (sort.keys.iter())
            .map(|key| {
                let cle = Expression::preparer(&key.expression, &columns, self)?;
                Ok((cle, key.order == SortOrder::Descending))
            })
            .collect::<Result<_>>()?;
        let tri = Tri {
            entree: Lecteur::new(entree, columns.len()),
            cles,
            triees: None,
        };
        Ok((Box::new(tri), columns))
    }

    /// Plans a PROJECT operator.
    fn plan_project(
        &self,
        project: &crate::query::plan::ProjectOp,
    ) -> Result<(Box<dyn Operator>, Vec<String>)> {
        let (entree, lues) = self.plan_operator(&project.input)?;
        let mut columns = Vec::new();
        let mut colonnes = Vec::new();
        if project.pass_through_input {
            columns.clone_from(&lues);
            colonnes.extend((0..lues.len()).map(Colonne::Copie));
        }
        for projection in &project.projections {
            let nom = (projection.alias.clone())
                .unwrap_or_else(|| expression_to_string(&projection.expression));
            columns.push(nom);
            colonnes.push(
                match Expression::preparer(&projection.expression, &lues, self)? {
                    Expression::Colonne(rang) => Colonne::Copie(rang),
                    calcul => Colonne::Calcul(calcul),
                },
            );
        }
        Ok((Box::new(Colonnes { entree, colonnes }), columns))
    }

    /// Plans a BIND operator: a column computed for each row.
    fn plan_bind(&self, bind: &BindOp) -> Result<(Box<dyn Operator>, Vec<String>)> {
        let (entree, mut columns) = self.plan_operator(&bind.input)?;
        let calcul = Expression::preparer(&bind.expression, &columns, self)?;
        let mut colonnes: Vec<Colonne> = (0..columns.len()).map(Colonne::Copie).collect();
        colonnes.push(Colonne::Calcul(calcul));
        columns.push(bind.variable.clone());
        Ok((Box::new(Colonnes { entree, colonnes }), columns))
    }

    /// Plans an AGGREGATE operator.
    fn plan_aggregate(&self, agg: &AggregateOp) -> Result<(Box<dyn Operator>, Vec<String>)> {
        let (entree, lues) = self.plan_operator(&agg.input)?;
        let mut columns: Vec<String> = agg.group_by.iter().map(expression_to_string).collect();
        let cles = (agg.group_by.iter())
            .map(|cle| Expression::preparer(cle, &lues, self))
            .collect::<Result<_>>()?;
        let mut calculs = Vec::with_capacity(agg.aggregates.len());
        for calcul in &agg.aggregates {
            columns.push(
                (calcul.alias.clone())
                    .unwrap_or_else(|| format!("{:?}(...)", calcul.function).to_lowercase()),
            );
            let argument = (calcul.expression.as_ref())
                .map(|argument| Expression::preparer(argument, &lues, self))
                .transpose()?;
            calculs.push(Calcul {
                fonction: calcul.function,
                argument,
                distinct: calcul.distinct,
                separateur: calcul.separator.clone().unwrap_or_else(|| " ".to_string()),
            });
        }
        // Un `COUNT(DISTINCT *)` ne compare pas ce que la requête n'écrit pas.
        let visibles = (lues.iter().enumerate())
            .filter(|(_, nom)| !nom.starts_with(plan_rdf::CACHEE))
            .map(|(rang, _)| rang)
            .collect();
        let operator: Box<dyn Operator> = Box::new(Agregat {
            entree: Lecteur::new(entree, lues.len()),
            cles,
            calculs,
            visibles,
            groupes: None,
        });
        let Some(having) = &agg.having else {
            return Ok((operator, columns));
        };
        let predicate = Expression::preparer(having, &columns, self)?;
        let filtre = FilterOperator::new(operator, Box::new(predicate));
        Ok((Box::new(filtre), columns))
    }

    /// Plans a JOIN operator.
    fn plan_join(&self, join: &JoinOp) -> Result<(Box<dyn Operator>, Vec<String>)> {
        self.joindre(self.cote(&join.left)?, &join.right, None, Garde::Accords)
    }

    /// Plans a LEFT JOIN operator (SPARQL `OPTIONAL`).
    fn plan_left_join(&self, join: &LeftJoinOp) -> Result<(Box<dyn Operator>, Vec<String>)> {
        let condition = join.condition.as_ref();
        let garde = Garde::AccordsOuGauche;
        self.joindre(self.cote(&join.left)?, &join.right, condition, garde)
    }

    /// Plans an ANTI JOIN operator (SPARQL `MINUS`).
    fn plan_anti_join(&self, join: &AntiJoinOp) -> Result<(Box<dyn Operator>, Vec<String>)> {
        let garde = Garde::GaucheMoinsDroite;
        self.joindre(self.cote(&join.left)?, &join.right, None, garde)
    }

    /// Plans a multi-way join as cascading joins, in the order they are given.
    fn plan_multi_way_join(
        &self,
        mwj: &crate::query::plan::MultiWayJoinOp,
    ) -> Result<(Box<dyn Operator>, Vec<String>)> {
        let cascade = (mwj.inputs.iter().cloned()).reduce(|left, right| {
            LogicalOperator::Join(JoinOp {
                left: Box::new(left),
                right: Box::new(right),
                join_type: JoinType::Inner,
                conditions: Vec::new(),
            })
        });
        let cascade = cascade.ok_or_else(|| {
            Error::Internal("MultiWayJoin requires at least one input".to_string())
        })?;
        self.plan_operator(&cascade)
    }

    /// Plans a UNION operator.
    fn plan_union(
        &self,
        union: &crate::query::plan::UnionOp,
    ) -> Result<(Box<dyn Operator>, Vec<String>)> {
        if union.inputs.is_empty() {
            return Err(Error::Internal("Empty UNION".to_string()));
        }

        // Each branch binds its own variables. The union has them all, in order of appearance ;
        // a variable that a branch leaves unbound is NULL there (SPARQL 1.1, section 18.5).
        let mut columns: Vec<String> = Vec::new();
        let mut branches = Vec::with_capacity(union.inputs.len());
        for input in &union.inputs {
            let (op, cols) = self.plan_operator(input)?;
            for name in &cols {
                if !columns.contains(name) {
                    columns.push(name.clone());
                }
            }
            branches.push((op, cols));
        }
        let operators: Vec<Box<dyn Operator>> = (branches.into_iter())
            .map(|(op, cols)| {
                if cols == columns {
                    return op;
                }
                let projections = (columns.iter())
                    .map(|name| match cols.iter().position(|c| c == name) {
                        Some(idx) => ProjectExpr::Column(idx),
                        None => ProjectExpr::Constant(Value::Null),
                    })
                    .collect();
                let types = vec![LogicalType::Any; columns.len()];
                Box::new(ProjectOperator::new(op, projections, types)) as Box<dyn Operator>
            })
            .collect();

        if operators.len() == 1 {
            return Ok((
                operators
                    .into_iter()
                    .next()
                    .expect("single-element iterator"),
                columns,
            ));
        }

        // Create a chain operator that executes all operators in sequence
        let operator = Box::new(RdfUnionOperator::new(operators));
        Ok((operator, columns))
    }

    /// Plans an INSERT TRIPLE operator.
    fn plan_insert_triple(
        &self,
        insert: &InsertTripleOp,
    ) -> Result<(Box<dyn Operator>, Vec<String>)> {
        let gabarit = TripleTemplate {
            subject: insert.subject.clone(),
            predicate: insert.predicate.clone(),
            object: insert.object.clone(),
            graph: insert.graph.clone(),
        };
        if let Some(input) = &insert.input {
            return self.ecrire_pour_chaque_ligne(input, Vec::new(), vec![gabarit]);
        }
        let operator = Box::new(RdfInsertTripleOperator::new(
            Arc::clone(&self.store),
            triplet_ecrit(&gabarit)?,
            insert.graph.clone(),
            self.transaction_id,
            #[cfg(feature = "wal")]
            self.journal(),
        ));

        // Insert operations don't output columns
        Ok((operator, Vec::new()))
    }

    /// Pose et retire les triplets de ces gabarits, pour chaque ligne de `source`.
    fn ecrire_pour_chaque_ligne(
        &self,
        source: &LogicalOperator,
        a_retirer: Vec<TripleTemplate>,
        a_poser: Vec<TripleTemplate>,
    ) -> Result<(Box<dyn Operator>, Vec<String>)> {
        let (entree, columns) = self.plan_operator(source)?;
        let column_map = (columns.into_iter().enumerate())
            .map(|(rang, nom)| (nom, rang))
            .collect();
        let operator = Box::new(RdfModifyOperator::new(
            Arc::clone(&self.store),
            entree,
            a_retirer,
            a_poser,
            column_map,
            self.transaction_id,
            #[cfg(feature = "wal")]
            self.journal(),
        ));
        Ok((operator, Vec::new()))
    }

    /// Plans a DELETE TRIPLE operator.
    fn plan_delete_triple(
        &self,
        delete: &DeleteTripleOp,
    ) -> Result<(Box<dyn Operator>, Vec<String>)> {
        let gabarit = TripleTemplate {
            subject: delete.subject.clone(),
            predicate: delete.predicate.clone(),
            object: delete.object.clone(),
            graph: delete.graph.clone(),
        };
        if let Some(input) = &delete.input {
            return self.ecrire_pour_chaque_ligne(input, vec![gabarit], Vec::new());
        }
        let operator = Box::new(RdfDeleteTripleOperator::new(
            Arc::clone(&self.store),
            triplet_ecrit(&gabarit)?,
            delete.graph.clone(),
            self.transaction_id,
            #[cfg(feature = "wal")]
            self.journal(),
        ));

        Ok((operator, Vec::new()))
    }

    /// Plans a CLEAR GRAPH operator.
    fn plan_clear_graph(&self, clear: &ClearGraphOp) -> Result<(Box<dyn Operator>, Vec<String>)> {
        // `CLEAR ALL` (« tous les graphes », graphe vide) ne se tamponne pas : refusé
        // dans une transaction plutôt que de rester sans effet ou de vider sans retour.
        if self.transaction_id.is_some() && clear.graph.as_deref() == Some("") {
            return Err(Error::Query(QueryError::new(
                QueryErrorKind::Semantic,
                "CLEAR ALL n'est pas pris en charge dans une transaction explicite",
            )));
        }
        let operator = Box::new(RdfClearGraphOperator::new(
            Arc::clone(&self.store),
            clear.graph.clone(),
            clear.silent,
            self.transaction_id,
            #[cfg(feature = "wal")]
            self.journal(),
        ));
        Ok((operator, Vec::new()))
    }

    /// Plans a CREATE GRAPH operator.
    fn plan_create_graph(
        &self,
        create: &CreateGraphOp,
    ) -> Result<(Box<dyn Operator>, Vec<String>)> {
        // Un graphe créé ne se tamponne pas : sans refus, `CREATE` créait (et journalisait)
        // tout de suite, et un `ROLLBACK` ne le défaisait pas : un succès fictif.
        if self.transaction_id.is_some() {
            return Err(Error::Query(QueryError::new(
                QueryErrorKind::Semantic,
                "CREATE GRAPH n'est pas pris en charge dans une transaction explicite (non \
                 annulable) : le créer hors transaction",
            )));
        }
        let operator = Box::new(RdfCreateGraphOperator::new(
            Arc::clone(&self.store),
            create.graph.clone(),
            create.silent,
            #[cfg(feature = "wal")]
            self.journal(),
        ));
        Ok((operator, Vec::new()))
    }

    /// Plans a DROP GRAPH operator.
    fn plan_drop_graph(&self, drop_op: &DropGraphOp) -> Result<(Box<dyn Operator>, Vec<String>)> {
        // La disparition d'un graphe ne se tamponne pas : sans refus, `DROP` vidait la
        // mémoire sans journal et un `ROLLBACK` ne la rendait pas.
        if self.transaction_id.is_some() {
            return Err(Error::Query(QueryError::new(
                QueryErrorKind::Semantic,
                "DROP n'est pas pris en charge dans une transaction explicite (non annulable) : \
                 utiliser CLEAR, ou DROP hors transaction",
            )));
        }
        let operator = Box::new(RdfDropGraphOperator::new(
            Arc::clone(&self.store),
            drop_op.graph.clone(),
            drop_op.silent,
            #[cfg(feature = "wal")]
            self.journal(),
        ));
        Ok((operator, Vec::new()))
    }

    /// Plans a COPY graph operator.
    fn plan_copy_graph(&self, copy: &CopyGraphOp) -> Result<(Box<dyn Operator>, Vec<String>)> {
        let operator = Box::new(RdfCopyGraphOperator::new(
            Arc::clone(&self.store),
            copy.source.clone(),
            copy.destination.clone(),
            copy.silent,
            self.transaction_id,
            #[cfg(feature = "wal")]
            self.journal(),
        ));
        Ok((operator, Vec::new()))
    }

    /// Plans a MOVE graph operator.
    fn plan_move_graph(&self, move_op: &MoveGraphOp) -> Result<(Box<dyn Operator>, Vec<String>)> {
        let operator = Box::new(RdfMoveGraphOperator::new(
            Arc::clone(&self.store),
            move_op.source.clone(),
            move_op.destination.clone(),
            move_op.silent,
            self.transaction_id,
            #[cfg(feature = "wal")]
            self.journal(),
        ));
        Ok((operator, Vec::new()))
    }

    /// Plans an ADD graph operator.
    fn plan_add_graph(&self, add: &AddGraphOp) -> Result<(Box<dyn Operator>, Vec<String>)> {
        let operator = Box::new(RdfAddGraphOperator::new(
            Arc::clone(&self.store),
            add.source.clone(),
            add.destination.clone(),
            add.silent,
            self.transaction_id,
            #[cfg(feature = "wal")]
            self.journal(),
        ));
        Ok((operator, Vec::new()))
    }

    /// Plans a SPARQL MODIFY operator (DELETE/INSERT WHERE).
    ///
    /// Per SPARQL 1.1 spec:
    /// 1. Evaluate WHERE clause once to get bindings
    /// 2. Apply DELETE templates using those bindings
    /// 3. Apply INSERT templates using the SAME bindings
    fn plan_modify(&self, modify: &ModifyOp) -> Result<(Box<dyn Operator>, Vec<String>)> {
        // (obrain#520) Défense en profondeur, quel que soit le traducteur : un graphe
        // de contexte (`WITH`) ou un graphe-variable ne sont pas pris en charge ; les
        // refuser avant tout effet plutôt que d'écrire dans le mauvais graphe.
        if modify.graph.is_some()
            || modify
                .delete_templates
                .iter()
                .chain(&modify.insert_templates)
                .any(|t| t.graph.as_deref().is_some_and(|g| g.starts_with('?')))
        {
            return Err(Error::Query(QueryError::new(
                QueryErrorKind::Semantic,
                "SPARQL Update refusé : WITH <graphe> et GRAPH ?variable ne sont pas pris en \
                 charge dans DELETE/INSERT … WHERE (ils écriraient dans le mauvais graphe)",
            )));
        }
        self.ecrire_pour_chaque_ligne(
            &modify.where_clause,
            modify.delete_templates.clone(),
            modify.insert_templates.clone(),
        )
    }
}

// ============================================================================
// RDF Insert Triple Operator
// ============================================================================

/// Operator that inserts a triple into the RDF store.
struct RdfInsertTripleOperator {
    store: Arc<RdfStore>,
    triple: Triple,
    graph_name: Option<String>,
    transaction_id: Option<TransactionId>,
    inserted: bool,
    #[cfg(feature = "wal")]
    wal: Option<Arc<RdfWal>>,
}

impl RdfInsertTripleOperator {
    fn new(
        store: Arc<RdfStore>,
        triple: Triple,
        graph_name: Option<String>,
        transaction_id: Option<TransactionId>,
        #[cfg(feature = "wal")] wal: Option<Arc<RdfWal>>,
    ) -> Self {
        Self {
            store,
            triple,
            graph_name,
            transaction_id,
            inserted: false,
            #[cfg(feature = "wal")]
            wal,
        }
    }
}

impl Operator for RdfInsertTripleOperator {
    fn next(&mut self) -> std::result::Result<Option<DataChunk>, OperatorError> {
        if self.inserted {
            return Ok(None);
        }

        // Même voie que `INSERT … WHERE` (obrain#520) : dans une transaction, le tampon
        // (journalisé au COMMIT, jeté au ROLLBACK) ; hors transaction, journal, puis
        // synchronisation, puis mémoire, et l'erreur de journal est rendue.
        appliquer_ecritures(
            &self.store,
            self.transaction_id,
            &[Ecriture {
                graph: self.graph_name.clone(),
                insert: true,
                triple: self.triple.clone(),
            }],
            #[cfg(feature = "wal")]
            &self.wal,
        )?;

        self.inserted = true;

        // Return an empty result (INSERT doesn't produce rows)
        Ok(None)
    }

    fn reset(&mut self) {
        self.inserted = false;
    }

    fn name(&self) -> &'static str {
        "RdfInsertTriple"
    }
}

// ============================================================================
// RDF Delete Triple Operator
// ============================================================================

/// Operator that deletes a triple from the RDF store.
struct RdfDeleteTripleOperator {
    store: Arc<RdfStore>,
    triple: Triple,
    graph_name: Option<String>,
    transaction_id: Option<TransactionId>,
    deleted: bool,
    #[cfg(feature = "wal")]
    wal: Option<Arc<RdfWal>>,
}

impl RdfDeleteTripleOperator {
    fn new(
        store: Arc<RdfStore>,
        triple: Triple,
        graph_name: Option<String>,
        transaction_id: Option<TransactionId>,
        #[cfg(feature = "wal")] wal: Option<Arc<RdfWal>>,
    ) -> Self {
        Self {
            store,
            triple,
            graph_name,
            transaction_id,
            deleted: false,
            #[cfg(feature = "wal")]
            wal,
        }
    }
}

impl Operator for RdfDeleteTripleOperator {
    fn next(&mut self) -> std::result::Result<Option<DataChunk>, OperatorError> {
        if self.deleted {
            return Ok(None);
        }

        // Même voie que `DELETE … WHERE` (obrain#520), voir `RdfInsertTripleOperator`.
        appliquer_ecritures(
            &self.store,
            self.transaction_id,
            &[Ecriture {
                graph: self.graph_name.clone(),
                insert: false,
                triple: self.triple.clone(),
            }],
            #[cfg(feature = "wal")]
            &self.wal,
        )?;

        self.deleted = true;

        // Return an empty result (DELETE doesn't produce rows)
        Ok(None)
    }

    fn reset(&mut self) {
        self.deleted = false;
    }

    fn name(&self) -> &'static str {
        "RdfDeleteTriple"
    }
}

// ============================================================================
// RDF Clear Graph Operator
// ============================================================================

/// Operator that clears triples from a graph in the RDF store.
struct RdfClearGraphOperator {
    store: Arc<RdfStore>,
    graph: Option<String>,
    transaction_id: Option<TransactionId>,
    cleared: bool,
    #[cfg(feature = "wal")]
    wal: Option<Arc<RdfWal>>,
}

impl RdfClearGraphOperator {
    fn new(
        store: Arc<RdfStore>,
        graph: Option<String>,
        _silent: bool,
        transaction_id: Option<TransactionId>,
        #[cfg(feature = "wal")] wal: Option<Arc<RdfWal>>,
    ) -> Self {
        Self {
            store,
            graph,
            transaction_id,
            cleared: false,
            #[cfg(feature = "wal")]
            wal,
        }
    }
}

impl Operator for RdfClearGraphOperator {
    fn next(&mut self) -> std::result::Result<Option<DataChunk>, OperatorError> {
        if self.cleared {
            return Ok(None);
        }

        // Dans une transaction, `CLEAR` retire les triplets un à un dans le tampon : un
        // `ROLLBACK` les rend, un `COMMIT` les journalise.
        if self.transaction_id.is_some() {
            let ecritures: Vec<Ecriture> = triplets_du_graphe(&self.store, self.graph.as_deref())
                .into_iter()
                .map(|triple| Ecriture {
                    graph: self.graph.clone(),
                    insert: false,
                    triple,
                })
                .collect();
            appliquer_ecritures(
                &self.store,
                self.transaction_id,
                &ecritures,
                #[cfg(feature = "wal")]
                &self.wal,
            )?;
            self.cleared = true;
            return Ok(None);
        }

        // Journal, synchronisation, puis mémoire : l'erreur de journal est rendue.
        #[cfg(feature = "wal")]
        journaliser_et_synchroniser(
            &self.wal,
            &obrain_adapters::storage::wal::WalRecord::ClearRdfGraph {
                graph: self.graph.clone(),
            },
        )?;
        self.store.clear_graph(self.graph.as_deref());

        self.cleared = true;

        Ok(None)
    }

    fn reset(&mut self) {
        self.cleared = false;
    }

    fn name(&self) -> &'static str {
        "RdfClearGraph"
    }
}

// ============================================================================
// RDF CREATE/DROP Graph Operators
// ============================================================================

/// Operator that creates a named graph.
struct RdfCreateGraphOperator {
    store: Arc<RdfStore>,
    graph: String,
    silent: bool,
    done: bool,
    #[cfg(feature = "wal")]
    wal: Option<Arc<RdfWal>>,
}

impl RdfCreateGraphOperator {
    fn new(
        store: Arc<RdfStore>,
        graph: String,
        silent: bool,
        #[cfg(feature = "wal")] wal: Option<Arc<RdfWal>>,
    ) -> Self {
        Self {
            store,
            graph,
            silent,
            done: false,
            #[cfg(feature = "wal")]
            wal,
        }
    }
}

impl Operator for RdfCreateGraphOperator {
    fn next(&mut self) -> std::result::Result<Option<DataChunk>, OperatorError> {
        if self.done {
            return Ok(None);
        }
        self.done = true;
        // Le contrôle d'existence, le journal (écrit et synchronisé) et la création se
        // font sous le verrou du catalogue : deux créations concurrentes ne peuvent pas
        // réussir toutes les deux, et le journal ne diverge pas de la mémoire. L'erreur
        // de journal est rendue, avant toute création.
        let creee = self.store.try_create_graph(&self.graph, || {
            #[cfg(feature = "wal")]
            journaliser_et_synchroniser(
                &self.wal,
                &obrain_adapters::storage::wal::WalRecord::CreateRdfGraph {
                    name: self.graph.clone(),
                },
            )?;
            Ok::<(), OperatorError>(())
        })?;
        if !creee && !self.silent {
            return Err(OperatorError::Execution(format!(
                "Graph <{}> already exists",
                self.graph
            )));
        }
        Ok(None)
    }

    fn reset(&mut self) {
        self.done = false;
    }

    fn name(&self) -> &'static str {
        "RdfCreateGraph"
    }
}

/// Operator that drops a named graph.
struct RdfDropGraphOperator {
    store: Arc<RdfStore>,
    graph: Option<String>,
    silent: bool,
    done: bool,
    #[cfg(feature = "wal")]
    wal: Option<Arc<RdfWal>>,
}

impl RdfDropGraphOperator {
    fn new(
        store: Arc<RdfStore>,
        graph: Option<String>,
        silent: bool,
        #[cfg(feature = "wal")] wal: Option<Arc<RdfWal>>,
    ) -> Self {
        Self {
            store,
            graph,
            silent,
            done: false,
            #[cfg(feature = "wal")]
            wal,
        }
    }
}

impl Operator for RdfDropGraphOperator {
    fn next(&mut self) -> std::result::Result<Option<DataChunk>, OperatorError> {
        if self.done {
            return Ok(None);
        }
        self.done = true;
        let journaliser = || {
            #[cfg(feature = "wal")]
            journaliser_et_synchroniser(
                &self.wal,
                &obrain_adapters::storage::wal::WalRecord::DropRdfGraph {
                    name: self.graph.clone(),
                },
            )?;
            Ok::<(), OperatorError>(())
        };
        match &self.graph {
            // DROP DEFAULT : le graphe par défaut n'est pas au catalogue, il est vidé.
            None => {
                journaliser()?;
                self.store.clear();
            }
            // Contrôle d'existence, journal et suppression indivisibles, comme `CREATE`.
            Some(name) => {
                let supprime = self.store.try_drop_graph(name, journaliser)?;
                if !supprime && !self.silent {
                    return Err(OperatorError::Execution(format!(
                        "Graph <{name}> does not exist"
                    )));
                }
            }
        }
        Ok(None)
    }

    fn reset(&mut self) {
        self.done = false;
    }

    fn name(&self) -> &'static str {
        "RdfDropGraph"
    }
}

// ============================================================================
// RDF COPY/MOVE/ADD Graph Operators
// ============================================================================

/// Operator that copies all triples from one graph to another.
struct RdfCopyGraphOperator {
    store: Arc<RdfStore>,
    source: Option<String>,
    destination: Option<String>,
    silent: bool,
    transaction_id: Option<TransactionId>,
    done: bool,
    #[cfg(feature = "wal")]
    wal: Option<Arc<RdfWal>>,
}

impl RdfCopyGraphOperator {
    fn new(
        store: Arc<RdfStore>,
        source: Option<String>,
        destination: Option<String>,
        silent: bool,
        transaction_id: Option<TransactionId>,
        #[cfg(feature = "wal")] wal: Option<Arc<RdfWal>>,
    ) -> Self {
        Self {
            store,
            source,
            destination,
            silent,
            transaction_id,
            done: false,
            #[cfg(feature = "wal")]
            wal,
        }
    }
}

impl Operator for RdfCopyGraphOperator {
    fn next(&mut self) -> std::result::Result<Option<DataChunk>, OperatorError> {
        if self.done {
            return Ok(None);
        }
        self.done = true;

        if !preparer_graphes(
            &self.store,
            self.source.as_deref(),
            self.destination.as_deref(),
            self.silent,
            self.transaction_id,
        )? {
            return Ok(None);
        }

        // COPY, MOVE et ADD se ramènent à des insertions et des suppressions de
        // triplets, appliquées comme `INSERT DATA` / `DELETE DATA` (obrain#520).
        let ecritures = ecritures_de_graphe(
            &self.store,
            self.source.as_deref(),
            self.destination.as_deref(),
            true,
            false,
        );
        appliquer_ecritures(
            &self.store,
            self.transaction_id,
            &ecritures,
            #[cfg(feature = "wal")]
            &self.wal,
        )?;
        Ok(None)
    }

    fn reset(&mut self) {
        self.done = false;
    }

    fn name(&self) -> &'static str {
        "RdfCopyGraph"
    }
}

/// Operator that moves all triples from one graph to another.
struct RdfMoveGraphOperator {
    store: Arc<RdfStore>,
    source: Option<String>,
    destination: Option<String>,
    silent: bool,
    transaction_id: Option<TransactionId>,
    done: bool,
    #[cfg(feature = "wal")]
    wal: Option<Arc<RdfWal>>,
}

impl RdfMoveGraphOperator {
    fn new(
        store: Arc<RdfStore>,
        source: Option<String>,
        destination: Option<String>,
        silent: bool,
        transaction_id: Option<TransactionId>,
        #[cfg(feature = "wal")] wal: Option<Arc<RdfWal>>,
    ) -> Self {
        Self {
            store,
            source,
            destination,
            silent,
            transaction_id,
            done: false,
            #[cfg(feature = "wal")]
            wal,
        }
    }
}

impl Operator for RdfMoveGraphOperator {
    fn next(&mut self) -> std::result::Result<Option<DataChunk>, OperatorError> {
        if self.done {
            return Ok(None);
        }
        self.done = true;

        if !preparer_graphes(
            &self.store,
            self.source.as_deref(),
            self.destination.as_deref(),
            self.silent,
            self.transaction_id,
        )? {
            return Ok(None);
        }

        // COPY, MOVE et ADD se ramènent à des insertions et des suppressions de
        // triplets, appliquées comme `INSERT DATA` / `DELETE DATA` (obrain#520).
        let ecritures = ecritures_de_graphe(
            &self.store,
            self.source.as_deref(),
            self.destination.as_deref(),
            true,
            true,
        );
        appliquer_ecritures(
            &self.store,
            self.transaction_id,
            &ecritures,
            #[cfg(feature = "wal")]
            &self.wal,
        )?;
        // Hors transaction, le graphe source disparaît (comme `drop_graph`), et
        // le journal le dit. Dans une transaction, ses triplets sont retirés au
        // commit ; le graphe vide reste (limite connue).
        if self.transaction_id.is_none()
            && self.source != self.destination
            && let Some(nom) = &self.source
        {
            #[cfg(feature = "wal")]
            if let Some(wal) = &self.wal {
                wal.log(&obrain_adapters::storage::wal::WalRecord::DropRdfGraph {
                    name: Some(nom.clone()),
                })
                .and_then(|()| wal.sync())
                .map_err(|err| {
                    OperatorError::Execution(format!("journal RDF : MOVE non journalisé ({err})"))
                })?;
            }
            self.store.drop_graph(nom);
        }
        Ok(None)
    }

    fn reset(&mut self) {
        self.done = false;
    }

    fn name(&self) -> &'static str {
        "RdfMoveGraph"
    }
}

/// Operator that adds (merges) all triples from one graph into another.
struct RdfAddGraphOperator {
    store: Arc<RdfStore>,
    source: Option<String>,
    destination: Option<String>,
    silent: bool,
    transaction_id: Option<TransactionId>,
    done: bool,
    #[cfg(feature = "wal")]
    wal: Option<Arc<RdfWal>>,
}

impl RdfAddGraphOperator {
    fn new(
        store: Arc<RdfStore>,
        source: Option<String>,
        destination: Option<String>,
        silent: bool,
        transaction_id: Option<TransactionId>,
        #[cfg(feature = "wal")] wal: Option<Arc<RdfWal>>,
    ) -> Self {
        Self {
            store,
            source,
            destination,
            silent,
            transaction_id,
            done: false,
            #[cfg(feature = "wal")]
            wal,
        }
    }
}

impl Operator for RdfAddGraphOperator {
    fn next(&mut self) -> std::result::Result<Option<DataChunk>, OperatorError> {
        if self.done {
            return Ok(None);
        }
        self.done = true;

        if !preparer_graphes(
            &self.store,
            self.source.as_deref(),
            self.destination.as_deref(),
            self.silent,
            self.transaction_id,
        )? {
            return Ok(None);
        }

        // COPY, MOVE et ADD se ramènent à des insertions et des suppressions de
        // triplets, appliquées comme `INSERT DATA` / `DELETE DATA` (obrain#520).
        let ecritures = ecritures_de_graphe(
            &self.store,
            self.source.as_deref(),
            self.destination.as_deref(),
            false,
            false,
        );
        appliquer_ecritures(
            &self.store,
            self.transaction_id,
            &ecritures,
            #[cfg(feature = "wal")]
            &self.wal,
        )?;
        Ok(None)
    }

    fn reset(&mut self) {
        self.done = false;
    }

    fn name(&self) -> &'static str {
        "RdfAddGraph"
    }
}

// ============================================================================
// RDF Modify Operator (SPARQL DELETE/INSERT WHERE)
// ============================================================================

/// Operator that handles SPARQL MODIFY operations (DELETE/INSERT WHERE).
///
/// Per SPARQL 1.1 Update spec:
/// 1. Evaluate WHERE clause once to get all bindings
/// 2. Apply DELETE templates to each binding
/// 3. Apply INSERT templates to each binding (using SAME bindings)
struct RdfModifyOperator {
    store: Arc<RdfStore>,
    input: Box<dyn Operator>,
    delete_templates: Vec<TripleTemplate>,
    insert_templates: Vec<TripleTemplate>,
    column_map: HashMap<String, usize>,
    transaction_id: Option<TransactionId>,
    done: bool,
    #[cfg(feature = "wal")]
    wal: Option<Arc<RdfWal>>,
}

impl RdfModifyOperator {
    fn new(
        store: Arc<RdfStore>,
        input: Box<dyn Operator>,
        delete_templates: Vec<TripleTemplate>,
        insert_templates: Vec<TripleTemplate>,
        column_map: HashMap<String, usize>,
        transaction_id: Option<TransactionId>,
        #[cfg(feature = "wal")] wal: Option<Arc<RdfWal>>,
    ) -> Self {
        Self {
            store,
            input,
            delete_templates,
            insert_templates,
            column_map,
            transaction_id,
            done: false,
            #[cfg(feature = "wal")]
            wal,
        }
    }

    /// Le terme que donne un composant du gabarit, pour cette ligne.
    fn resolve_component(
        &self,
        component: &TripleComponent,
        chunk: &DataChunk,
        row: usize,
    ) -> Option<Term> {
        let TripleComponent::Variable(name) = component else {
            return component_to_term(component);
        };
        let column = chunk.column(*self.column_map.get(name)?)?;
        en_terme(&column.get_value(row)?)
    }
}

impl Operator for RdfModifyOperator {
    fn next(&mut self) -> std::result::Result<Option<DataChunk>, OperatorError> {
        if self.done {
            return Ok(None);
        }

        // Step 1: Collect all bindings from WHERE clause (before any modifications)
        let mut bindings: Vec<(Arc<DataChunk>, usize)> = Vec::new();
        while let Some(chunk) = self.input.next()? {
            let chunk = Arc::new(chunk);
            // Les lignes RETENUES : un FILTER attache une sélection au lot, sans le
            // recopier (obrain#515).
            for row in chunk.selected_indices() {
                bindings.push((Arc::clone(&chunk), row));
            }
        }

        // Étapes 2 et 3 : les suppressions, puis les insertions, avec les MÊMES
        // liaisons. Rangées dans cet ordre, elles prennent les voies de `INSERT DATA`
        // / `DELETE DATA` (obrain#520) : tampon annulable en transaction, journal puis
        // mémoire hors transaction. Le graphe d'un gabarit (`GRAPH <g> { … }`) est celui
        // où il écrit.
        let mut ecritures = Vec::new();
        for (insert, gabarits) in [
            (false, &self.delete_templates),
            (true, &self.insert_templates),
        ] {
            for template in gabarits {
                for (chunk, row) in &bindings {
                    let subject = self.resolve_component(&template.subject, chunk, *row);
                    let predicate = self.resolve_component(&template.predicate, chunk, *row);
                    let object = self.resolve_component(&template.object, chunk, *row);

                    if let (Some(s), Some(p), Some(o)) = (subject, predicate, object) {
                        ecritures.push(Ecriture {
                            graph: template.graph.clone(),
                            insert,
                            triple: Triple::new(s, p, o),
                        });
                    }
                }
            }
        }
        appliquer_ecritures(
            &self.store,
            self.transaction_id,
            &ecritures,
            #[cfg(feature = "wal")]
            &self.wal,
        )?;

        self.done = true;
        Ok(None)
    }

    fn reset(&mut self) {
        self.done = false;
        self.input.reset();
    }

    fn name(&self) -> &'static str {
        "RdfModify"
    }
}

// ============================================================================
// RDF Union Operator
// ============================================================================

/// Operator that executes multiple operators in sequence.
/// Used for UNION of INSERT operations.
struct RdfUnionOperator {
    operators: Vec<Box<dyn Operator>>,
    current_idx: usize,
}

impl RdfUnionOperator {
    fn new(operators: Vec<Box<dyn Operator>>) -> Self {
        Self {
            operators,
            current_idx: 0,
        }
    }
}

impl Operator for RdfUnionOperator {
    fn next(&mut self) -> std::result::Result<Option<DataChunk>, OperatorError> {
        // Execute all operators
        while self.current_idx < self.operators.len() {
            let op = &mut self.operators[self.current_idx];
            match op.next()? {
                Some(chunk) => return Ok(Some(chunk)),
                None => self.current_idx += 1,
            }
        }
        Ok(None)
    }

    fn reset(&mut self) {
        self.current_idx = 0;
        for op in &mut self.operators {
            op.reset();
        }
    }

    fn name(&self) -> &'static str {
        "RdfUnion"
    }
}

// ============================================================================
// RDF Triple Scan Operator
// ============================================================================

/// Lazy triple scan operator that processes triples in chunks.
///
/// This operator queries the RDF store and emits results in DataChunks
/// for efficient vectorized processing.
struct RdfTripleScanOperator {
    /// The RDF store to scan.
    store: Arc<RdfStore>,
    /// The pattern to match.
    pattern: TriplePattern,
    /// Which components to include in output [s, p, o, g].
    output_mask: [bool; 4],
    /// Named graph to query. `None` = default graph, `Some(iri)` = named graph.
    /// When the graph component is a variable, this is `None` and we scan all graphs.
    graph: Option<String>,
    /// Whether to scan every named graph (when GRAPH ?var is used).
    scan_all_graphs: bool,
    /// Chunk size for batching.
    chunk_size: usize,
    /// Transaction explicite de la requête : ses opérations en attente sont lues
    /// (insertions vues, suppressions masquées), dans le graphe scanné seulement.
    transaction_id: Option<TransactionId>,
    /// Cached matching triples with graph names (lazily populated).
    triples: Option<Vec<(Option<String>, Arc<Triple>)>>,
    /// Current position in the triples.
    position: usize,
}

impl RdfTripleScanOperator {
    fn new(
        store: Arc<RdfStore>,
        pattern: TriplePattern,
        output_mask: [bool; 4],
        chunk_size: usize,
        graph: Option<String>,
        scan_all_graphs: bool,
        transaction_id: Option<TransactionId>,
    ) -> Self {
        Self {
            store,
            pattern,
            output_mask,
            graph,
            scan_all_graphs,
            chunk_size,
            transaction_id,
            triples: None,
            position: 0,
        }
    }

    /// Lazily load matching triples on first access.
    fn ensure_triples(&mut self) {
        if self.triples.is_none() {
            let tx = self.transaction_id;
            self.triples = Some(if self.scan_all_graphs {
                // `GRAPH ?g` : chaque graphe nommé. Celui par défaut n'a pas de nom à donner.
                let mut tous: Vec<(Option<String>, Arc<Triple>)> = Vec::new();
                for nom in self.store.graph_names() {
                    if let Some(g) = self.store.graph(&nom) {
                        tous.extend(
                            g.find_with_pending(&self.pattern, tx)
                                .into_iter()
                                .map(|t| (Some(nom.clone()), t)),
                        );
                    }
                }
                tous
            } else if let Some(ref graph_iri) = self.graph {
                // GRAPH <iri> - scan specific named graph
                self.store
                    .graph(graph_iri)
                    .map(|g| {
                        g.find_with_pending(&self.pattern, tx)
                            .into_iter()
                            .map(|t| (Some(graph_iri.clone()), t))
                            .collect()
                    })
                    .unwrap_or_default()
            } else {
                // Default graph
                self.store
                    .find_with_pending(&self.pattern, tx)
                    .into_iter()
                    .map(|t| (None, t))
                    .collect()
            });
        }
    }

    /// Count how many output columns we have.
    fn output_column_count(&self) -> usize {
        self.output_mask.iter().filter(|&&b| b).count()
    }
}

impl Operator for RdfTripleScanOperator {
    fn next(&mut self) -> std::result::Result<Option<DataChunk>, OperatorError> {
        self.ensure_triples();

        let triples = self
            .triples
            .as_ref()
            .expect("triples populated by ensure_triples");

        if self.position >= triples.len() {
            return Ok(None);
        }

        let end = (self.position + self.chunk_size).min(triples.len());
        let batch_size = end - self.position;
        let col_count = self.output_column_count();

        let schema = vec![LogicalType::Any; col_count];
        let mut chunk = DataChunk::with_capacity(&schema, batch_size);

        // Fill the chunk
        for i in self.position..end {
            let (ref graph_name, ref triple) = triples[i];
            let mut col_idx = 0;

            if self.output_mask[0] {
                // Subject
                if let Some(col) = chunk.column_mut(col_idx) {
                    col.push_value(en_valeur(triple.subject()));
                }
                col_idx += 1;
            }
            if self.output_mask[1] {
                // Predicate
                if let Some(col) = chunk.column_mut(col_idx) {
                    col.push_value(en_valeur(triple.predicate()));
                }
                col_idx += 1;
            }
            if self.output_mask[2] {
                // Object
                if let Some(col) = chunk.column_mut(col_idx) {
                    col.push_value(en_valeur(triple.object()));
                }
                col_idx += 1;
            }
            if self.output_mask[3] {
                // Graph
                if let Some(col) = chunk.column_mut(col_idx) {
                    let name = graph_name.as_deref().map(rdf_valeur::iri);
                    col.push_value(name.unwrap_or(Value::Null));
                }
            }
        }

        chunk.set_count(batch_size);
        self.position = end;

        Ok(Some(chunk))
    }

    fn reset(&mut self) {
        self.position = 0;
        // Keep triples cached for re-execution
    }

    fn name(&self) -> &'static str {
        "RdfTripleScan"
    }
}

/// Keeps the rows where each pair of columns holds the same value.
struct SameValues(Vec<(usize, usize)>);

impl Predicate for SameValues {
    fn evaluate(&self, chunk: &DataChunk, row: usize) -> bool {
        let value = |idx| chunk.column(idx).and_then(|column| column.get_value(row));
        (self.0.iter()).all(|(first, second)| value(*first) == value(*second))
    }
}

// ============================================================================
// Helper Functions
// ============================================================================

/// The term that a component names. `None` for a variable.
fn component_to_term(component: &TripleComponent) -> Option<Term> {
    match component {
        TripleComponent::Variable(_) => None,
        TripleComponent::Iri(iri) => Some(Term::iri(iri.clone())),
        // Ce qui n'est pas un terme n'en désigne aucun : son texte ne trouvera rien.
        TripleComponent::Literal(valeur) => {
            Some(en_terme(valeur).unwrap_or_else(|| Term::literal(valeur.to_string())))
        }
    }
}

/// L'IRI d'un graphe que la requête nomme.
fn nom_d_un_graphe(component: &TripleComponent) -> Option<String> {
    match component_to_term(component)? {
        Term::Iri(iri) => Some(iri.as_str().to_string()),
        Term::BlankNode(_) | Term::Literal(_) => None,
    }
}

/// Le triplet qu'écrit un `INSERT DATA`, ou que retire un `DELETE DATA`.
fn triplet_ecrit(gabarit: &TripleTemplate) -> Result<Triple> {
    let terme = |composant: &TripleComponent| match composant {
        TripleComponent::Variable(nom) => {
            Err(expressions::erreur(format!("?{nom} n'a pas de valeur ici")))
        }
        _ => Ok(component_to_term(composant).expect("seule une variable n'est pas un terme")),
    };
    Ok(Triple::new(
        terme(&gabarit.subject)?,
        terme(&gabarit.predicate)?,
        terme(&gabarit.object)?,
    ))
}

/// Le motif d'un `EXISTS { … }`, et s'il doit avoir une solution : non, pour un `NOT EXISTS`.
fn motif_d_un_exists(predicate: &LogicalExpression) -> Option<(&LogicalOperator, bool)> {
    match predicate {
        LogicalExpression::ExistsSubquery(motif) => Some((&**motif, true)),
        LogicalExpression::Unary {
            op: UnaryOp::Not,
            operand,
        } => match &**operand {
            LogicalExpression::ExistsSubquery(motif) => Some((&**motif, false)),
            _ => None,
        },
        _ => None,
    }
}

/// A column holds terms of any type.
fn derive_rdf_schema(columns: &[String]) -> Vec<LogicalType> {
    vec![LogicalType::Any; columns.len()]
}

/// Quick cardinality estimate for a logical operator subtree.
///
/// Uses store index sizes to estimate how many rows an operator produces,
/// without collecting full statistics. Returns `None` if estimation is
/// not possible for this operator type.
fn estimate_operator_cardinality(
    op: &crate::query::plan::LogicalOperator,
    store: &RdfStore,
) -> Option<f64> {
    use crate::query::plan::LogicalOperator;
    match op {
        LogicalOperator::TripleScan(scan) => {
            let stats = store.stats();
            let total = stats.triple_count as f64;
            if total == 0.0 {
                return Some(0.0);
            }

            // Estimate based on which components are bound
            let s_bound = matches!(
                scan.subject,
                crate::query::plan::TripleComponent::Iri(_)
                    | crate::query::plan::TripleComponent::Literal(_)
            );
            let p_bound = matches!(
                scan.predicate,
                crate::query::plan::TripleComponent::Iri(_)
                    | crate::query::plan::TripleComponent::Literal(_)
            );
            let o_bound = matches!(
                scan.object,
                crate::query::plan::TripleComponent::Iri(_)
                    | crate::query::plan::TripleComponent::Literal(_)
            );

            let estimate = match (s_bound, p_bound, o_bound) {
                (true, true, true) => 1.0,
                (true, true, false) => total / stats.subject_count.max(1) as f64,
                (true, false, true) => total / stats.subject_count.max(1) as f64,
                (false, true, true) => total / stats.predicate_count.max(1) as f64,
                (true, false, false) => total / stats.subject_count.max(1) as f64,
                (false, true, false) => total / stats.predicate_count.max(1) as f64,
                (false, false, true) => total / stats.object_count.max(1) as f64,
                (false, false, false) => total,
            };
            Some(estimate.max(1.0))
        }
        LogicalOperator::Filter(f) => {
            estimate_operator_cardinality(&f.input, store).map(|c| (c * 0.33).max(1.0))
        }
        LogicalOperator::Join(j) => {
            let left = estimate_operator_cardinality(&j.left, store)?;
            let right = estimate_operator_cardinality(&j.right, store)?;
            Some((left * right * 0.1).max(1.0))
        }
        LogicalOperator::Limit(l) => {
            if let crate::query::plan::CountExpr::Literal(n) = l.count {
                Some(n as f64)
            } else {
                estimate_operator_cardinality(&l.input, store)
            }
        }
        _ => None,
    }
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::plan::LogicalPlan;

    #[test]
    fn test_rdf_planner_simple_scan() {
        let store = Arc::new(RdfStore::new());

        store.insert(Triple::new(
            Term::iri("http://example.org/alix"),
            Term::iri("http://xmlns.com/foaf/0.1/name"),
            Term::literal("Alix"),
        ));

        let planner = RdfPlanner::new(store);

        let scan = TripleScanOp {
            subject: TripleComponent::Variable("s".to_string()),
            predicate: TripleComponent::Variable("p".to_string()),
            object: TripleComponent::Variable("o".to_string()),
            graph: None,
            input: None,
        };

        let plan = LogicalPlan::new(LogicalOperator::TripleScan(scan));
        let physical = planner.plan(&plan).unwrap();

        assert_eq!(physical.columns, vec!["s", "p", "o"]);
    }

    /// Le profil RDF porte la profondeur de chaque opérateur, comme le LPG :
    /// l'arbre se reconstruit depuis les entrées seules (obrain#189).
    #[test]
    fn le_profil_rdf_se_reconstruit_par_profondeur() {
        let store = Arc::new(RdfStore::new());
        store.insert(Triple::new(
            Term::iri("http://example.org/alix"),
            Term::iri("http://xmlns.com/foaf/0.1/name"),
            Term::literal("Alix"),
        ));
        let planner = RdfPlanner::new(store);
        let scan = LogicalOperator::TripleScan(TripleScanOp {
            subject: TripleComponent::Variable("s".to_string()),
            predicate: TripleComponent::Variable("p".to_string()),
            object: TripleComponent::Variable("o".to_string()),
            graph: None,
            input: None,
        });
        let plan = LogicalPlan::new(LogicalOperator::Limit(crate::query::plan::LimitOp {
            count: 10.into(),
            input: Box::new(scan),
        }));

        // Deux fois de suite : la profondeur repart de zéro à chaque profil.
        for _ in 0..2 {
            let (physical, entries) = planner.plan_profiled(&plan).unwrap();
            assert_eq!(physical.columns, vec!["s", "p", "o"]);
            let profondeurs: Vec<usize> = entries.iter().map(|e| e.profondeur).collect();
            assert_eq!(profondeurs, vec![1, 0], "le scan, puis la limite au-dessus");
            let arbre = crate::query::profile::build_profile_tree(entries);
            assert_eq!(arbre.children.len(), 1, "la limite porte le scan");
            assert!(arbre.children[0].children.is_empty());
        }
    }

    /// Un opérateur remis à zéro rend les mêmes lignes, dans le même ordre.
    #[cfg(feature = "sparql")]
    #[test]
    fn un_plan_rejoue_rend_les_memes_lignes() {
        use std::collections::BTreeSet;

        let store = Arc::new(RdfStore::new());
        let iri = |nom: &str| Term::iri(format!("http://e/{nom}"));
        let entier = |n: i64| {
            let texte = n.to_string();
            Term::typed_literal(texte, format!("{}integer", rdf_valeur::XSD))
        };
        for (sujet, predicat, objet) in [
            ("a", "n", entier(5)),
            ("b", "n", entier(7)),
            ("c", "n", entier(10)),
            ("a", "m", entier(5)),
            ("b", "m", entier(8)),
            ("a", "suit", iri("b")),
            ("b", "suit", iri("c")),
        ] {
            store.insert(Triple::new(iri(sujet), iri(predicat), objet));
        }
        let planificateur = RdfPlanner::new(store);
        let mut noms = BTreeSet::new();
        for (requete, lignes) in [
            (
                "SELECT (?v + 1 AS ?w) WHERE { ?x :n ?v } ORDER BY DESC(?v)",
                3,
            ),
            (
                "SELECT ?x (SUM(?v) AS ?s) WHERE { ?x :n ?v } GROUP BY ?x HAVING(?s > 5)",
                2,
            ),
            // Une jointure, un `OPTIONAL`, un `EXISTS` et un `MINUS`, par hachage puis non.
            (
                "SELECT * WHERE { ?x :n ?v . ?x :m ?w OPTIONAL { ?x :suit ?y } }",
                2,
            ),
            ("SELECT * WHERE { ?x :n ?v FILTER EXISTS { ?x :m ?w } }", 2),
            (
                "SELECT * WHERE { ?x :n ?v FILTER NOT EXISTS { ?x :m ?w } }",
                1,
            ),
            ("SELECT * WHERE { ?x :n ?v MINUS { ?x :m ?w } }", 1),
            (
                "SELECT * WHERE { { ?x :n ?v OPTIONAL { ?x :m ?w } } { ?y :n ?w } }",
                4,
            ),
            (
                "SELECT * WHERE { ?x :n ?v OPTIONAL { ?x :m ?w FILTER(?w > ?v) } }",
                3,
            ),
            (
                "SELECT * WHERE { ?x :n ?v FILTER EXISTS { ?x :m ?w FILTER(?w > ?v) } }",
                1,
            ),
            (
                "SELECT * WHERE { ?x :n ?v FILTER NOT EXISTS { ?x :m ?w FILTER(?w > ?v) } }",
                2,
            ),
            (
                "SELECT * WHERE { ?x :n ?v OPTIONAL { ?x :m ?w } MINUS { ?y :n ?w } }",
                2,
            ),
            (
                "SELECT DISTINCT ?x WHERE { { ?x :suit+ ?y } UNION { ?x :m ?v } }",
                2,
            ),
            ("SELECT * WHERE { ?x ?p ?x }", 0),
        ] {
            let traduite = format!("PREFIX : <http://e/> {requete}");
            let plan = crate::query::translators::sparql::translate(&traduite).unwrap();
            let (mut physique, profil) = planificateur.plan_profiled(&plan).unwrap();
            noms.extend(profil.into_iter().map(|entree| entree.name));
            let mut jouer = || {
                let mut rendues: Vec<Vec<Value>> = Vec::new();
                while let Some(lot) = physique.operator.next().unwrap() {
                    let ligne = |ligne| {
                        let valeur = |rang| lot.column(rang).unwrap().get_value(ligne);
                        (0..lot.column_count()).filter_map(valeur).collect()
                    };
                    rendues.extend(lot.selected_indices().map(ligne));
                }
                physique.operator.reset();
                rendues
            };
            let premiere = jouer();
            assert_eq!(premiere.len(), lignes, "{requete}");
            assert_eq!(jouer(), premiere, "{requete}");
        }
        for attendu in [
            "RdfColonnes",
            "RdfSort",
            "RdfAggregate",
            "RdfJoin",
            "RdfLeftJoin",
            "RdfSemiJoin",
            "RdfAntiJoin",
            "RdfMinus",
        ] {
            assert!(noms.contains(attendu), "{attendu} n'a pas joué : {noms:?}");
        }
        assert_eq!(
            Rendre(Box::new(SingleRowOperator::new())).name(),
            "RdfRendre"
        );
    }

    #[test]
    fn test_rdf_planner_with_pattern() {
        let store = Arc::new(RdfStore::new());

        store.insert(Triple::new(
            Term::iri("http://example.org/alix"),
            Term::iri("http://xmlns.com/foaf/0.1/name"),
            Term::literal("Alix"),
        ));
        store.insert(Triple::new(
            Term::iri("http://example.org/gus"),
            Term::iri("http://xmlns.com/foaf/0.1/name"),
            Term::literal("Gus"),
        ));
        store.insert(Triple::new(
            Term::iri("http://example.org/alix"),
            Term::iri("http://xmlns.com/foaf/0.1/age"),
            Term::typed_literal("30", "http://www.w3.org/2001/XMLSchema#integer"),
        ));

        let planner = RdfPlanner::new(store);

        let scan = TripleScanOp {
            subject: TripleComponent::Variable("s".to_string()),
            predicate: TripleComponent::Iri("http://xmlns.com/foaf/0.1/name".to_string()),
            object: TripleComponent::Variable("o".to_string()),
            graph: None,
            input: None,
        };

        let plan = LogicalPlan::new(LogicalOperator::TripleScan(scan));
        let physical = planner.plan(&plan).unwrap();

        // Only s and o are variables (predicate is fixed)
        assert_eq!(physical.columns, vec!["s", "o"]);
    }

    #[test]
    fn test_rdf_scan_operator_chunking() {
        let store = Arc::new(RdfStore::new());

        // Insert 100 triples
        for i in 0..100 {
            store.insert(Triple::new(
                Term::iri(format!("http://example.org/item{}", i)),
                Term::iri("http://example.org/value"),
                Term::literal(i.to_string()),
            ));
        }

        let pattern = TriplePattern {
            subject: None,
            predicate: None,
            object: None,
        };

        let mut operator = RdfTripleScanOperator::new(
            Arc::clone(&store),
            pattern,
            [true, true, true, false],
            30,
            None,
            false,
            None,
        );

        let mut total_rows = 0;
        while let Ok(Some(chunk)) = operator.next() {
            total_rows += chunk.row_count();
            assert!(chunk.row_count() <= 30); // Respects chunk size
        }

        assert_eq!(total_rows, 100);
    }

    #[test]
    fn test_copy_graph_operator() {
        let store = Arc::new(RdfStore::new());

        // Insert triples into a named graph
        store.create_graph("http://example.org/src");
        let src = store.graph("http://example.org/src").unwrap();
        src.insert(Triple::new(
            Term::iri("http://example.org/a"),
            Term::iri("http://example.org/p"),
            Term::literal("val"),
        ));
        assert_eq!(src.len(), 1);

        // Copy src -> dst via operator
        let plan = LogicalPlan::new(LogicalOperator::CopyGraph(CopyGraphOp {
            source: Some("http://example.org/src".to_string()),
            destination: Some("http://example.org/dst".to_string()),
            silent: false,
        }));
        let planner = RdfPlanner::new(Arc::clone(&store));
        let physical = planner.plan(&plan).unwrap();
        let mut op = physical.operator;
        while op.next().unwrap().is_some() {}

        // Source still has its data
        assert_eq!(store.graph("http://example.org/src").unwrap().len(), 1);
        // Destination has a copy
        assert_eq!(store.graph("http://example.org/dst").unwrap().len(), 1);
    }

    #[test]
    fn test_move_graph_operator() {
        let store = Arc::new(RdfStore::new());

        store.create_graph("http://example.org/src");
        let src = store.graph("http://example.org/src").unwrap();
        src.insert(Triple::new(
            Term::iri("http://example.org/a"),
            Term::iri("http://example.org/p"),
            Term::literal("val"),
        ));

        // Move src -> dst via operator
        let plan = LogicalPlan::new(LogicalOperator::MoveGraph(MoveGraphOp {
            source: Some("http://example.org/src".to_string()),
            destination: Some("http://example.org/dst".to_string()),
            silent: false,
        }));
        let planner = RdfPlanner::new(Arc::clone(&store));
        let physical = planner.plan(&plan).unwrap();
        let mut op = physical.operator;
        while op.next().unwrap().is_some() {}

        // Source is gone (move drops it)
        assert!(store.graph("http://example.org/src").is_none());
        // Destination has the data
        assert_eq!(store.graph("http://example.org/dst").unwrap().len(), 1);
    }

    #[test]
    fn test_add_graph_operator() {
        let store = Arc::new(RdfStore::new());

        // Create src with 1 triple
        store.create_graph("http://example.org/src");
        store
            .graph("http://example.org/src")
            .unwrap()
            .insert(Triple::new(
                Term::iri("http://example.org/a"),
                Term::iri("http://example.org/p"),
                Term::literal("from-src"),
            ));

        // Create dst with 1 different triple
        store.create_graph("http://example.org/dst");
        store
            .graph("http://example.org/dst")
            .unwrap()
            .insert(Triple::new(
                Term::iri("http://example.org/b"),
                Term::iri("http://example.org/q"),
                Term::literal("from-dst"),
            ));

        // Add src -> dst via operator (merges)
        let plan = LogicalPlan::new(LogicalOperator::AddGraph(AddGraphOp {
            source: Some("http://example.org/src".to_string()),
            destination: Some("http://example.org/dst".to_string()),
            silent: false,
        }));
        let planner = RdfPlanner::new(Arc::clone(&store));
        let physical = planner.plan(&plan).unwrap();
        let mut op = physical.operator;
        while op.next().unwrap().is_some() {}

        // Source unchanged
        assert_eq!(store.graph("http://example.org/src").unwrap().len(), 1);
        // Destination has both triples (union)
        assert_eq!(store.graph("http://example.org/dst").unwrap().len(), 2);
    }

    #[test]
    fn test_copy_nonexistent_source_errors_without_silent() {
        let store = Arc::new(RdfStore::new());

        let plan = LogicalPlan::new(LogicalOperator::CopyGraph(CopyGraphOp {
            source: Some("http://example.org/nope".to_string()),
            destination: Some("http://example.org/dst".to_string()),
            silent: false,
        }));
        let planner = RdfPlanner::new(Arc::clone(&store));
        let physical = planner.plan(&plan).unwrap();
        let mut op = physical.operator;

        // Should error because source doesn't exist
        let result = op.next();
        assert!(result.is_err());
    }

    #[test]
    fn test_copy_nonexistent_source_silent_ok() {
        let store = Arc::new(RdfStore::new());

        let plan = LogicalPlan::new(LogicalOperator::CopyGraph(CopyGraphOp {
            source: Some("http://example.org/nope".to_string()),
            destination: Some("http://example.org/dst".to_string()),
            silent: true,
        }));
        let planner = RdfPlanner::new(Arc::clone(&store));
        let physical = planner.plan(&plan).unwrap();
        let mut op = physical.operator;

        // Should succeed silently
        assert!(op.next().is_ok());
    }
}
