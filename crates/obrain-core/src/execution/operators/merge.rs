//! Merge operator for MERGE clause execution.
//!
//! The MERGE operator implements the Cypher MERGE semantics:
//! 1. Try to match the pattern in the graph
//! 2. If found, return existing element (optionally apply ON MATCH SET)
//! 3. If not found, create the element (optionally apply ON CREATE SET)

use super::{
    ConstraintValidator, Operator, OperatorError, OperatorResult, PropertySource,
    SharedWriteTracker,
};
use crate::execution::chunk::{DataChunk, DataChunkBuilder};
use crate::graph::{GraphStore, GraphStoreMut};
use obrain_common::types::{
    EdgeId, EpochId, LogicalType, NodeId, PropertyKey, TransactionId, Value,
};
use std::sync::Arc;

/// Configuration for a node merge operation.
pub struct MergeConfig {
    /// Variable name for the merged node.
    pub variable: String,
    /// Labels to match/create.
    pub labels: Vec<String>,
    /// Properties that must match (also used for creation).
    pub match_properties: Vec<(String, PropertySource)>,
    /// Properties to set on CREATE.
    pub on_create_properties: Vec<(String, PropertySource)>,
    /// Properties to set on MATCH.
    pub on_match_properties: Vec<(String, PropertySource)>,
    /// Output schema (input columns + node column).
    pub output_schema: Vec<LogicalType>,
    /// Column index where the merged node ID is placed.
    pub output_column: usize,
    /// If the merge variable was already bound in the input, this column index
    /// is used to detect NULL references (e.g., from unmatched OPTIONAL MATCH).
    /// `None` for standalone MERGE that introduces a new variable.
    pub bound_variable_column: Option<usize>,
}

/// Merge operator for MERGE clause.
///
/// Tries to match a node with the given labels and properties.
/// If found, returns the existing node. If not found, creates a new node.
///
/// When an input operator is provided (chained MERGE), input rows are
/// passed through with the merged node ID appended as an additional column.
pub struct MergeOperator {
    /// The graph store.
    store: Arc<dyn GraphStoreMut>,
    /// Optional input operator (for chained MERGE patterns).
    input: Option<Box<dyn Operator>>,
    /// Merge configuration.
    config: MergeConfig,
    /// Whether we've already executed (standalone mode only).
    executed: bool,
    /// Epoch for MVCC versioning.
    viewing_epoch: Option<EpochId>,
    /// Transaction ID for undo log tracking.
    transaction_id: Option<TransactionId>,
    /// Optional constraint validator for schema enforcement.
    validator: Option<Arc<dyn ConstraintValidator>>,
    /// Optional write tracker for conflict detection.
    write_tracker: Option<SharedWriteTracker>,
}

impl MergeOperator {
    /// Creates a new merge operator.
    pub fn new(
        store: Arc<dyn GraphStoreMut>,
        input: Option<Box<dyn Operator>>,
        config: MergeConfig,
    ) -> Self {
        Self {
            store,
            input,
            config,
            executed: false,
            viewing_epoch: None,
            transaction_id: None,
            validator: None,
            write_tracker: None,
        }
    }

    /// Returns the variable name for the merged node.
    #[must_use]
    pub fn variable(&self) -> &str {
        &self.config.variable
    }

    /// Sets the transaction context for versioned mutations.
    pub fn with_transaction_context(
        mut self,
        epoch: EpochId,
        transaction_id: Option<TransactionId>,
    ) -> Self {
        self.viewing_epoch = Some(epoch);
        self.transaction_id = transaction_id;
        self
    }

    /// Sets the constraint validator for schema enforcement.
    pub fn with_validator(mut self, validator: Arc<dyn ConstraintValidator>) -> Self {
        self.validator = Some(validator);
        self
    }

    /// Sets the write tracker for conflict detection.
    pub fn with_write_tracker(mut self, tracker: SharedWriteTracker) -> Self {
        self.write_tracker = Some(tracker);
        self
    }

    /// Resolves property sources to concrete values for a given row.
    ///
    /// `Err` = faute d'evaluation d'une source `Expression` (arithmetique
    /// gardee) : la requete est refusee, jamais un NULL ecrit a la place.
    fn resolve_properties(
        props: &[(String, PropertySource)],
        chunk: Option<&DataChunk>,
        row: usize,
        store: &dyn GraphStore,
    ) -> Result<Vec<(String, Value)>, super::OperatorError> {
        props
            .iter()
            .map(|(name, source)| {
                let value = if let Some(chunk) = chunk {
                    source.resolve(chunk, row, store)?
                } else {
                    // Standalone mode: only constants are valid
                    match source {
                        PropertySource::Constant(v) => v.clone(),
                        _ => Value::Null,
                    }
                };
                Ok((name.clone(), value))
            })
            .collect()
    }

    /// Tries to find a matching node with the given resolved properties.
    fn find_matching_node(&self, resolved_match_props: &[(String, Value)]) -> Option<NodeId> {
        // (2026-08-17, unicite MERGE) Selection DETERMINISTE : le porteur
        // de PLUS PETIT NodeId gagne. Avant, l'ordre d'iteration du
        // HashSet de l'index decidait — sur une base poluee de doublons
        // (jusqu'a 46 porteurs vivants du meme id logique mesures sur la
        // base agent), deux MERGE successifs pouvaient cibler deux noeuds
        // DIFFERENTS. La regle min-NodeId est stable, converge, et c'est
        // la meme que la resolution de course post-creation ci-dessous.
        self.porteurs_du_motif(resolved_match_props)
            .into_iter()
            .min()
    }

    /// (2026-08-17, unicite MERGE) TOUS les porteurs VIVANTS du motif de
    /// match (labels + proprietes) — l'ancien corps de find_matching_node,
    /// qui s'arretait au premier.
    ///
    /// T17b (2026-08-05) : si une des proprietes de match est indexee
    /// (`MERGE (n:Label {id: ...})` — LE motif chaud de production, 46 059
    /// occurrences lentes mesurees), on prend les candidats de l'index
    /// (typiquement 0 ou 1) au lieu de balayer tout le label et de
    /// materialiser chaque noeud. La boucle de verification en dessous
    /// reste inchangee : labels ET toutes les proprietes sont recontrolees
    /// sur chaque candidat, l'index n'est qu'un accelerateur.
    fn porteurs_du_motif(&self, resolved_match_props: &[(String, Value)]) -> Vec<NodeId> {
        let candidates: Vec<NodeId> = if let Some((key, value)) = resolved_match_props
            .iter()
            .find(|(k, _)| self.store.has_property_index(k))
        {
            self.store.find_nodes_by_property(key, value)
        } else if let Some(first_label) = self.config.labels.first() {
            self.store.nodes_by_label(first_label)
        } else {
            self.store.node_ids()
        };

        let mut porteurs = Vec::new();
        for node_id in candidates {
            if let Some(node) = self.store.get_node(node_id) {
                let has_all_labels = self.config.labels.iter().all(|label| node.has_label(label));
                if !has_all_labels {
                    continue;
                }

                // Revérification par l'égalité STRUCTURELLE — celle par laquelle
                // le store a sélectionné ces candidats (`find_nodes_by_properties`).
                //
                // CHOIX TRANCHÉ (revue 3, M3) : un motif `MERGE (n {x: v})` est une
                // CLASSE D'ÉQUIVALENCE de valeurs, comme DISTINCT ou IN — pas le
                // prédicat `n.x = v`. Deux NaN sont donc le MÊME motif : un MERGE
                // sur NaN retrouve le porteur NaN au lieu d'en créer un à chaque
                // appel, et c'est aussi ce que rend le pushdown `MATCH (n {x: v})`
                // du store. `WHERE n.x = v`, lui, reste IEEE : NaN = NaN est faux. L'ancien `v ==
                // expected_value` (égalité stricte de `Value`) rejetait un
                // porteur `5.0` pour un MERGE sur `5`, ou une date écrite dans
                // un autre fuseau : le MERGE créait alors un DOUBLON d'un nœud
                // que `MATCH` trouvait.
                let has_all_props = resolved_match_props.iter().all(|(key, expected_value)| {
                    node.properties
                        .get(&PropertyKey::new(key.as_str()))
                        .is_some_and(|v| {
                            obrain_common::types::value_cmp::egalite_structurelle(v, expected_value)
                        })
                });

                if has_all_props {
                    porteurs.push(node_id);
                }
            }
        }
        porteurs
    }

    /// Creates a new node with the specified labels and resolved properties.
    fn create_node(
        &self,
        resolved_match_props: &[(String, Value)],
        resolved_create_props: &[(String, Value)],
    ) -> Result<NodeId, super::OperatorError> {
        // The EFFECTIVE property set — the one actually written — is built
        // FIRST: `ON CREATE SET` may overwrite a pattern property, so a key
        // can appear in both lists. Validation and the write below must see
        // the same single value per key; validating the chained lists instead
        // would check the pattern value (`a = 1`) and write the `ON CREATE`
        // one (`a = 2`), letting a duplicate through a UNIQUE constraint.
        let mut effective_props: Vec<(String, Value)> = resolved_match_props.to_vec();
        for (k, v) in resolved_create_props {
            if let Some(existing) = effective_props.iter_mut().find(|(key, _)| key == k) {
                existing.1 = v.clone();
            } else {
                effective_props.push((k.clone(), v.clone()));
            }
        }

        // Validate constraints before creating the node
        if let Some(ref validator) = self.validator {
            validator.validate_node_labels_allowed(&self.config.labels)?;

            for (name, value) in &effective_props {
                validator.validate_node_property(&self.config.labels, name, value)?;
            }
            validator.check_unique_node_properties(&self.config.labels, &effective_props, None)?;
            validator.validate_node_complete(&self.config.labels, &effective_props)?;
        }

        let all_props: Vec<(PropertyKey, Value)> = effective_props
            .into_iter()
            .map(|(k, v)| (PropertyKey::new(k.as_str()), v))
            .collect();

        let labels: Vec<&str> = self.config.labels.iter().map(String::as_str).collect();
        if let Some(tx) = self.transaction_id {
            let epoch = self
                .viewing_epoch
                .unwrap_or_else(|| self.store.current_epoch());
            let id = self
                .store
                .create_node_with_props_versioned(&labels, &all_props, epoch, tx);
            if let Some(ref tracker) = self.write_tracker {
                tracker.record_node_write(tx, id)?;
            }
            Ok(id)
        } else {
            Ok(self.store.create_node_with_props(&labels, &all_props))
        }
    }

    /// Finds or creates a matching node for a single row, applying ON MATCH/ON CREATE.
    fn merge_node_for_row(
        &self,
        chunk: Option<&DataChunk>,
        row: usize,
    ) -> Result<NodeId, super::OperatorError> {
        // (2026-09-05) Sérialisation PAR STORE du composé find→create→re-query :
        // sans elle, deux MERGE concurrents peuvent créer chacun un nœud et
        // requêter l'index AVANT que l'insertion de l'autre soit visible →
        // chacun se croit vainqueur → doublons (flaky unicite_merge ~1/10).
        if let Some(g) = self.store.merge_guard() {
            let _guard = g.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            self.merge_node_for_row_impl(chunk, row)
        } else {
            self.merge_node_for_row_impl(chunk, row)
        }
    }

    fn merge_node_for_row_impl(
        &self,
        chunk: Option<&DataChunk>,
        row: usize,
    ) -> Result<NodeId, super::OperatorError> {
        let store_ref: &dyn GraphStore = self.store.as_ref();
        let resolved_match =
            Self::resolve_properties(&self.config.match_properties, chunk, row, store_ref)?;

        if let Some(existing_id) = self.find_matching_node(&resolved_match) {
            let resolved_on_match =
                Self::resolve_properties(&self.config.on_match_properties, chunk, row, store_ref)?;
            self.apply_on_match(existing_id, &resolved_on_match)?;
            Ok(existing_id)
        } else {
            let resolved_on_create =
                Self::resolve_properties(&self.config.on_create_properties, chunk, row, store_ref)?;
            let cree = self.create_node(&resolved_match, &resolved_on_create)?;

            // ── (2026-08-17) UNICITE MERGE : re-verification apres creation ──
            //
            // Deux MERGE concurrents pouvaient tous deux ne rien trouver,
            // puis creer CHACUN leur noeud — le chemin de secours createur
            // des doublons (jusqu'a 46 porteurs vivants du meme id logique
            // mesures sur la base agent, nes des tempetes de conflits).
            //
            // Regle de course DETERMINISTE, la meme que find_matching_node :
            // le porteur de PLUS PETIT NodeId gagne. Un createur qui se
            // decouvre perdant EFFACE son propre noeud et adopte le gagnant
            // en semantique MATCH (ON MATCH appliquee, pas ON CREATE — pour
            // ce statement, le noeud existait). Les deux perdants d'une
            // course triple appliquent la meme regle : etat final, UN seul
            // porteur. Un conflit d'ecriture sur l'adoption remonte comme
            // d'habitude (la re-tentative auto-commit rejoue le statement).
            //
            // NB : CREATE explicite reste PERMISSIF — deux CREATE du meme
            // id posent deux noeuds, c'est l'outil imperatif ; seule la
            // garantie MERGE est renforcee (nomme dans la doc du module).
            let survivant = self
                .porteurs_du_motif(&resolved_match)
                .into_iter()
                .min()
                .unwrap_or(cree);
            if survivant != cree {
                if let Some(tid) = self.transaction_id {
                    self.store.delete_node_versioned(
                        cree,
                        self.viewing_epoch
                            .unwrap_or_else(|| self.store.current_epoch()),
                        tid,
                    );
                } else {
                    self.store.delete_node(cree);
                }
                let resolved_on_match = Self::resolve_properties(
                    &self.config.on_match_properties,
                    chunk,
                    row,
                    store_ref,
                )?;
                self.apply_on_match(survivant, &resolved_on_match)?;
                return Ok(survivant);
            }
            Ok(cree)
        }
    }

    /// Applies ON MATCH properties to an existing node.
    ///
    /// `ON MATCH SET` écrit sur un nœud existant comme le fait `SET` : il est
    /// soumis au même contrôle d'unicité, jugé sur l'état qu'aura le nœud
    /// (colonnes contraintes non écrites lues sur le nœud, nœud lui-même
    /// exclu). Le contrôle n'est pas atomique vis-à-vis d'un écrivain
    /// concurrent : `merge_node_for_row` ne tient son verrou que pour le
    /// composé chercher-puis-créer, pas pour cette écriture.
    fn apply_on_match(
        &self,
        node_id: NodeId,
        resolved_on_match: &[(String, Value)],
    ) -> Result<(), super::OperatorError> {
        if let Some(tx) = self.transaction_id {
            let epoch = self
                .viewing_epoch
                .unwrap_or_else(|| self.store.current_epoch());
            // Un porteur concurrent doit empêcher la création d'un doublon.
            // Le conflit laisse l'auto-commit rejouer après sa validation.
            if !self.store.is_node_visible_versioned(node_id, epoch, tx) {
                return Err(OperatorError::WriteConflict(format!(
                    "MERGE node {node_id:?}"
                )));
            }
            if let Some(ref tracker) = self.write_tracker
                && !resolved_on_match.is_empty()
            {
                tracker.record_node_write(tx, node_id)?;
            }
        }
        if let Some(ref validator) = self.validator
            && !resolved_on_match.is_empty()
        {
            let store = self.store.as_ref() as &dyn GraphStore;
            let labels = super::mutation::labels_du_noeud(store, node_id);
            let maj = super::mutation::MiseAJourNoeud {
                noeud: node_id,
                labels: &labels,
                ecrites: resolved_on_match,
                remplace_tout: false,
                entre_sous_labels: false,
            };
            if let Some(colonnes) =
                super::mutation::colonnes_uniques_touchees(validator.as_ref(), &maj)
            {
                super::mutation::controler_unicite_apres_mise_a_jour(
                    validator.as_ref(),
                    store,
                    &maj,
                    colonnes,
                )?;
            }
        }
        for (key, value) in resolved_on_match {
            if let Some(tid) = self.transaction_id {
                self.store
                    .set_node_property_versioned(node_id, key.as_str(), value.clone(), tid);
            } else {
                self.store
                    .set_node_property(node_id, key.as_str(), value.clone());
            }
        }
        Ok(())
    }
}

impl Operator for MergeOperator {
    fn next(&mut self) -> OperatorResult {
        // When we have an input operator, pass through input rows with the
        // merged node ID appended (used for chained inline MERGE patterns).
        if let Some(ref mut input) = self.input {
            if let Some(chunk) = input.next()? {
                let mut builder =
                    DataChunkBuilder::with_capacity(&self.config.output_schema, chunk.row_count());

                for row in chunk.selected_indices() {
                    // Reject NULL bound variables (e.g., from unmatched OPTIONAL MATCH)
                    if let Some(bound_col) = self.config.bound_variable_column {
                        let is_null = chunk.column(bound_col).map_or(true, |col| col.is_null(row));
                        if is_null {
                            return Err(super::OperatorError::TypeMismatch {
                                expected: format!(
                                    "non-null node for MERGE variable '{}'",
                                    self.config.variable
                                ),
                                found: "NULL".to_string(),
                            });
                        }
                    }

                    // Merge the node per-row: resolve properties from this row
                    let node_id = self.merge_node_for_row(Some(&chunk), row)?;

                    // Copy input columns to output
                    for col_idx in 0..chunk.column_count() {
                        if let (Some(src), Some(dst)) =
                            (chunk.column(col_idx), builder.column_mut(col_idx))
                        {
                            if let Some(val) = src.get_value(row) {
                                dst.push_value(val);
                            } else {
                                dst.push_value(Value::Null);
                            }
                        }
                    }

                    // Append the merged node ID
                    if let Some(dst) = builder.column_mut(self.config.output_column) {
                        dst.push_node_id(node_id);
                    }

                    builder.advance_row();
                }

                return Ok(Some(builder.finish()));
            }
            return Ok(None);
        }

        // Standalone mode (no input operator)
        if self.executed {
            return Ok(None);
        }
        self.executed = true;

        let node_id = self.merge_node_for_row(None, 0)?;

        let mut builder = DataChunkBuilder::new(&self.config.output_schema);
        if let Some(dst) = builder.column_mut(self.config.output_column) {
            dst.push_node_id(node_id);
        }
        builder.advance_row();

        Ok(Some(builder.finish()))
    }

    fn reset(&mut self) {
        self.executed = false;
        if let Some(ref mut input) = self.input {
            input.reset();
        }
    }

    fn name(&self) -> &'static str {
        "Merge"
    }
}

/// Configuration for a relationship merge operation.
pub struct MergeRelationshipConfig {
    /// Column index for the source node ID in the input.
    pub source_column: usize,
    /// Column index for the target node ID in the input.
    pub target_column: usize,
    /// Variable name for the source node (for error messages).
    pub source_variable: String,
    /// Variable name for the target node (for error messages).
    pub target_variable: String,
    /// Relationship type to match/create.
    pub edge_type: String,
    /// Properties that must match (also used for creation).
    pub match_properties: Vec<(String, PropertySource)>,
    /// Properties to set on CREATE.
    pub on_create_properties: Vec<(String, PropertySource)>,
    /// Properties to set on MATCH.
    pub on_match_properties: Vec<(String, PropertySource)>,
    /// Output schema (input columns + edge column).
    pub output_schema: Vec<LogicalType>,
    /// Column index for the edge variable in the output.
    pub edge_output_column: usize,
}

/// Merge operator for relationship patterns.
///
/// Takes input rows containing source and target node IDs, then for each row:
/// 1. Searches for an existing relationship matching the type and properties
/// 2. If found, applies ON MATCH properties and returns the existing edge
/// 3. If not found, creates a new relationship and applies ON CREATE properties
pub struct MergeRelationshipOperator {
    /// The graph store.
    store: Arc<dyn GraphStoreMut>,
    /// Input operator providing rows with source/target node columns.
    input: Box<dyn Operator>,
    /// Merge configuration.
    config: MergeRelationshipConfig,
    /// Epoch for MVCC versioning.
    viewing_epoch: Option<EpochId>,
    /// Transaction ID for undo log tracking.
    transaction_id: Option<TransactionId>,
    /// Optional constraint validator for schema enforcement.
    validator: Option<Arc<dyn ConstraintValidator>>,
    /// Optional write tracker for conflict detection.
    write_tracker: Option<SharedWriteTracker>,
}

impl MergeRelationshipOperator {
    /// Creates a new merge relationship operator.
    pub fn new(
        store: Arc<dyn GraphStoreMut>,
        input: Box<dyn Operator>,
        config: MergeRelationshipConfig,
    ) -> Self {
        Self {
            store,
            input,
            config,
            viewing_epoch: None,
            transaction_id: None,
            validator: None,
            write_tracker: None,
        }
    }

    /// Sets the transaction context for versioned mutations.
    pub fn with_transaction_context(
        mut self,
        epoch: EpochId,
        transaction_id: Option<TransactionId>,
    ) -> Self {
        self.viewing_epoch = Some(epoch);
        self.transaction_id = transaction_id;
        self
    }

    /// Sets the constraint validator for schema enforcement.
    pub fn with_validator(mut self, validator: Arc<dyn ConstraintValidator>) -> Self {
        self.validator = Some(validator);
        self
    }

    /// Sets the write tracker for conflict detection.
    pub fn with_write_tracker(mut self, tracker: SharedWriteTracker) -> Self {
        self.write_tracker = Some(tracker);
        self
    }

    /// Tries to find a matching relationship between source and target.
    fn find_matching_edge(
        &self,
        src: NodeId,
        dst: NodeId,
        resolved_match_props: &[(String, Value)],
    ) -> Option<EdgeId> {
        use crate::graph::Direction;

        for (target, edge_id) in self.store.edges_from(src, Direction::Outgoing) {
            if target != dst {
                continue;
            }

            if let Some(edge) = self.store.get_edge(edge_id) {
                if edge.edge_type.as_str() != self.config.edge_type {
                    continue;
                }

                let has_all_props = resolved_match_props
                    .iter()
                    .all(|(key, expected)| edge.get_property(key).is_some_and(|v| v == expected));

                if has_all_props {
                    return Some(edge_id);
                }
            }
        }

        None
    }

    /// Creates a new edge with resolved match and on_create properties.
    fn create_edge(
        &self,
        src: NodeId,
        dst: NodeId,
        resolved_match_props: &[(String, Value)],
        resolved_create_props: &[(String, Value)],
    ) -> Result<EdgeId, super::OperatorError> {
        // Validate constraints before creating the edge
        if let Some(ref validator) = self.validator {
            validator.validate_edge_type_allowed(&self.config.edge_type)?;

            let all_props: Vec<(String, Value)> = resolved_match_props
                .iter()
                .chain(resolved_create_props.iter())
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            for (name, value) in &all_props {
                validator.validate_edge_property(&self.config.edge_type, name, value)?;
            }
            validator.validate_edge_complete(&self.config.edge_type, &all_props)?;
        }

        let mut all_props: Vec<(PropertyKey, Value)> = resolved_match_props
            .iter()
            .map(|(k, v)| (PropertyKey::new(k.as_str()), v.clone()))
            .collect();

        for (k, v) in resolved_create_props {
            if let Some(existing) = all_props.iter_mut().find(|(key, _)| key.as_str() == k) {
                existing.1 = v.clone();
            } else {
                all_props.push((PropertyKey::new(k.as_str()), v.clone()));
            }
        }

        if let Some(tx) = self.transaction_id {
            let epoch = self
                .viewing_epoch
                .unwrap_or_else(|| self.store.current_epoch());
            let id = self
                .store
                .create_edge_versioned(src, dst, &self.config.edge_type, epoch, tx);
            if let Some(ref tracker) = self.write_tracker {
                tracker.record_edge_write(tx, id)?;
            }
            for (key, value) in all_props {
                self.store
                    .set_edge_property_versioned(id, key.as_str(), value, tx);
            }
            Ok(id)
        } else {
            Ok(self
                .store
                .create_edge_with_props(src, dst, &self.config.edge_type, &all_props))
        }
    }

    /// Applies ON MATCH properties to an existing edge.
    fn apply_on_match_edge(
        &self,
        edge_id: EdgeId,
        resolved_on_match: &[(String, Value)],
    ) -> Result<(), OperatorError> {
        if self.store.edge_created_by_other_transaction(
            edge_id,
            self.transaction_id.unwrap_or(TransactionId::SYSTEM),
        ) {
            return Err(OperatorError::WriteConflict(format!(
                "MERGE edge {edge_id:?}"
            )));
        }
        if let (Some(tracker), Some(tx)) = (&self.write_tracker, self.transaction_id)
            && !resolved_on_match.is_empty()
        {
            tracker.record_edge_write(tx, edge_id)?;
        }
        for (key, value) in resolved_on_match {
            if let Some(tid) = self.transaction_id {
                self.store
                    .set_edge_property_versioned(edge_id, key.as_str(), value.clone(), tid);
            } else {
                self.store
                    .set_edge_property(edge_id, key.as_str(), value.clone());
            }
        }
        Ok(())
    }
}

impl Operator for MergeRelationshipOperator {
    fn next(&mut self) -> OperatorResult {
        use super::OperatorError;

        if let Some(chunk) = self.input.next()? {
            let mut builder =
                DataChunkBuilder::with_capacity(&self.config.output_schema, chunk.row_count());

            for row in chunk.selected_indices() {
                let src_val = chunk
                    .column(self.config.source_column)
                    .and_then(|c| c.get_node_id(row))
                    .ok_or_else(|| OperatorError::TypeMismatch {
                        expected: format!(
                            "non-null node for MERGE variable '{}'",
                            self.config.source_variable
                        ),
                        found: "NULL".to_string(),
                    })?;

                let dst_val = chunk
                    .column(self.config.target_column)
                    .and_then(|c| c.get_node_id(row))
                    .ok_or_else(|| OperatorError::TypeMismatch {
                        expected: format!(
                            "non-null node for MERGE variable '{}'",
                            self.config.target_variable
                        ),
                        found: "None".to_string(),
                    })?;

                let store_ref: &dyn GraphStore = self.store.as_ref();
                let resolved_match = MergeOperator::resolve_properties(
                    &self.config.match_properties,
                    Some(&chunk),
                    row,
                    store_ref,
                )?;

                let merge_guard = self.store.merge_guard();
                let _guard = merge_guard.as_ref().map(|guard| {
                    guard
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                });
                let edge_id = if let Some(existing) =
                    self.find_matching_edge(src_val, dst_val, &resolved_match)
                {
                    let resolved_on_match = MergeOperator::resolve_properties(
                        &self.config.on_match_properties,
                        Some(&chunk),
                        row,
                        store_ref,
                    )?;
                    self.apply_on_match_edge(existing, &resolved_on_match)?;
                    existing
                } else {
                    let resolved_on_create = MergeOperator::resolve_properties(
                        &self.config.on_create_properties,
                        Some(&chunk),
                        row,
                        store_ref,
                    )?;
                    self.create_edge(src_val, dst_val, &resolved_match, &resolved_on_create)?
                };

                // Copy input columns to output, then add the edge column
                for col_idx in 0..self.config.output_schema.len() {
                    if col_idx == self.config.edge_output_column {
                        if let Some(dst_col) = builder.column_mut(col_idx) {
                            dst_col.push_edge_id(edge_id);
                        }
                    } else if let (Some(src_col), Some(dst_col)) =
                        (chunk.column(col_idx), builder.column_mut(col_idx))
                        && let Some(val) = src_col.get_value(row)
                    {
                        dst_col.push_value(val);
                    }
                }

                builder.advance_row();
            }

            return Ok(Some(builder.finish()));
        }

        Ok(None)
    }

    fn reset(&mut self) {
        self.input.reset();
    }

    fn name(&self) -> &'static str {
        "MergeRelationship"
    }
}

// Tests relocated to `crates/obrain-substrate/tests/operators_merge.rs`
// (T17 Step 3 W2 Class-2 migration — decision `b1dfe229`). obrain-core cannot
// take obrain-substrate as a dev-dep (dev-dep cycle, gotcha `598dda40`), so
// the LPG-era fixtures are rebuilt against SubstrateStore in an integration
// test of obrain-substrate.
#[cfg(test)]
mod tests {}
