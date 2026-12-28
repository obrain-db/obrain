//! Schema metadata - what labels, properties, and indexes exist.
//!
//! The catalog is the "dictionary" of your database. When you write `(:Person)`,
//! the catalog maps "Person" to an internal LabelId. This indirection keeps
//! storage compact while names stay readable.
//!
//! | What it tracks | Why it matters |
//! | -------------- | -------------- |
//! | Labels | Maps "Person" → LabelId for efficient storage |
//! | Property keys | Maps "name" → PropertyKeyId |
//! | Edge types | Maps "KNOWS" → EdgeTypeId |
//! | Indexes | Which properties are indexed for fast lookups |

mod check_eval;
pub(crate) mod durable;
mod suspectes;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use parking_lot::{Mutex, RwLock};

use obrain_common::collections::{ObrainConcurrentMap, obrain_concurrent_map};
use obrain_common::types::{EdgeTypeId, IndexId, LabelId, NodeId, PropertyKeyId, Value};

/// The database's schema dictionary - maps names to compact internal IDs.
///
/// You rarely interact with this directly. The query processor uses it to
/// resolve names like "Person" and "name" to internal IDs.
pub struct Catalog {
    /// Label name-to-ID mappings.
    labels: LabelCatalog,
    /// Property key name-to-ID mappings.
    property_keys: PropertyCatalog,
    /// Edge type name-to-ID mappings.
    edge_types: EdgeTypeCatalog,
    /// Index definitions.
    indexes: IndexCatalog,
    /// Optional schema constraints.
    schema: Option<SchemaCatalog>,
    /// Serialises DDL that rewrites type definitions and their durable copy
    /// (`CREATE`/`DROP CONSTRAINT`, `CREATE`/`DROP NODE TYPE`): without it two
    /// sessions read-modify-write `substrate.typecat` and lose each other's
    /// line, and a rollback restores a snapshot that overwrites a concurrent
    /// change. DDL is rare; the lock is never taken by data writes.
    ddl: parking_lot::Mutex<()>,
    /// Ce qui a été repris du disque, et à quelle génération ([`durable`]).
    durables: Mutex<durable::Durables>,
    generation_lue: std::sync::atomic::AtomicU64,
}

impl Catalog {
    /// Creates a new empty catalog with schema support enabled.
    #[must_use]
    pub fn new() -> Self {
        Self {
            labels: LabelCatalog::new(),
            property_keys: PropertyCatalog::new(),
            edge_types: EdgeTypeCatalog::new(),
            indexes: IndexCatalog::new(),
            schema: Some(SchemaCatalog::new()),
            ddl: parking_lot::Mutex::new(()),
            durables: Mutex::default(),
            generation_lue: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// Takes the DDL lock (see the `ddl` field): hold the guard across the
    /// whole read-modify-persist-rollback sequence of a schema statement.
    pub fn ddl_guard(&self) -> parking_lot::MutexGuard<'_, ()> {
        self.ddl.lock()
    }

    /// [`Self::ddl_guard`], if no schema statement is running.
    pub(crate) fn ddl_libre(&self) -> Option<parking_lot::MutexGuard<'_, ()>> {
        self.ddl.try_lock()
    }

    /// Creates a new catalog with schema constraints enabled.
    ///
    /// This is now equivalent to `new()` since schema is always enabled.
    #[must_use]
    pub fn with_schema() -> Self {
        Self::new()
    }

    // === Label Operations ===

    /// Gets or creates a label ID for the given label name.
    pub fn get_or_create_label(&self, name: &str) -> LabelId {
        self.labels.get_or_create(name)
    }

    /// Gets the label ID for a label name, if it exists.
    #[must_use]
    pub fn get_label_id(&self, name: &str) -> Option<LabelId> {
        self.labels.get_id(name)
    }

    /// Gets the label name for a label ID, if it exists.
    #[must_use]
    pub fn get_label_name(&self, id: LabelId) -> Option<Arc<str>> {
        self.labels.get_name(id)
    }

    /// Returns the number of distinct labels.
    #[must_use]
    pub fn label_count(&self) -> usize {
        self.labels.count()
    }

    /// Returns all label names.
    #[must_use]
    pub fn all_labels(&self) -> Vec<Arc<str>> {
        self.labels.all_names()
    }

    // === Property Key Operations ===

    /// Gets or creates a property key ID for the given property key name.
    pub fn get_or_create_property_key(&self, name: &str) -> PropertyKeyId {
        self.property_keys.get_or_create(name)
    }

    /// Gets the property key ID for a property key name, if it exists.
    #[must_use]
    pub fn get_property_key_id(&self, name: &str) -> Option<PropertyKeyId> {
        self.property_keys.get_id(name)
    }

    /// Gets the property key name for a property key ID, if it exists.
    #[must_use]
    pub fn get_property_key_name(&self, id: PropertyKeyId) -> Option<Arc<str>> {
        self.property_keys.get_name(id)
    }

    /// Returns the number of distinct property keys.
    #[must_use]
    pub fn property_key_count(&self) -> usize {
        self.property_keys.count()
    }

    /// Returns all property key names.
    #[must_use]
    pub fn all_property_keys(&self) -> Vec<Arc<str>> {
        self.property_keys.all_names()
    }

    // === Edge Type Operations ===

    /// Gets or creates an edge type ID for the given edge type name.
    pub fn get_or_create_edge_type(&self, name: &str) -> EdgeTypeId {
        self.edge_types.get_or_create(name)
    }

    /// Gets the edge type ID for an edge type name, if it exists.
    #[must_use]
    pub fn get_edge_type_id(&self, name: &str) -> Option<EdgeTypeId> {
        self.edge_types.get_id(name)
    }

    /// Gets the edge type name for an edge type ID, if it exists.
    #[must_use]
    pub fn get_edge_type_name(&self, id: EdgeTypeId) -> Option<Arc<str>> {
        self.edge_types.get_name(id)
    }

    /// Returns the number of distinct edge types.
    #[must_use]
    pub fn edge_type_count(&self) -> usize {
        self.edge_types.count()
    }

    /// Returns all edge type names.
    #[must_use]
    pub fn all_edge_types(&self) -> Vec<Arc<str>> {
        self.edge_types.all_names()
    }

    // === Index Operations ===

    /// Creates a new index on a label and property key.
    pub fn create_index(
        &self,
        label: LabelId,
        property_key: PropertyKeyId,
        index_type: IndexType,
    ) -> IndexId {
        self.indexes.create(label, property_key, index_type)
    }

    /// Drops an index by ID.
    pub fn drop_index(&self, id: IndexId) -> bool {
        self.indexes.drop(id)
    }

    /// Gets the index definition for an index ID.
    #[must_use]
    pub fn get_index(&self, id: IndexId) -> Option<IndexDefinition> {
        self.indexes.get(id)
    }

    /// Finds indexes for a given label.
    #[must_use]
    pub fn indexes_for_label(&self, label: LabelId) -> Vec<IndexId> {
        self.indexes.for_label(label)
    }

    /// Finds indexes for a given label and property key.
    #[must_use]
    pub fn indexes_for_label_property(
        &self,
        label: LabelId,
        property_key: PropertyKeyId,
    ) -> Vec<IndexId> {
        self.indexes.for_label_property(label, property_key)
    }

    /// Returns all index definitions.
    #[must_use]
    pub fn all_indexes(&self) -> Vec<IndexDefinition> {
        self.indexes.all()
    }

    /// Returns the number of indexes.
    #[must_use]
    pub fn index_count(&self) -> usize {
        self.indexes.count()
    }

    // === Schema Operations ===

    /// Returns whether schema constraints are enabled.
    #[must_use]
    pub fn has_schema(&self) -> bool {
        self.schema.is_some()
    }

    /// Adds a uniqueness constraint.
    ///
    /// Returns an error if schema is not enabled or constraint already exists.
    pub fn add_unique_constraint(
        &self,
        label: LabelId,
        property_key: PropertyKeyId,
    ) -> Result<(), CatalogError> {
        match &self.schema {
            Some(schema) => schema.add_unique_constraint(label, property_key),
            None => Err(CatalogError::SchemaNotEnabled),
        }
    }

    /// Adds a required property constraint (NOT NULL).
    ///
    /// Returns an error if schema is not enabled or constraint already exists.
    pub fn add_required_property(
        &self,
        label: LabelId,
        property_key: PropertyKeyId,
    ) -> Result<(), CatalogError> {
        match &self.schema {
            Some(schema) => schema.add_required_property(label, property_key),
            None => Err(CatalogError::SchemaNotEnabled),
        }
    }

    /// Checks if a property is required for a label.
    #[must_use]
    pub fn is_property_required(&self, label: LabelId, property_key: PropertyKeyId) -> bool {
        self.schema
            .as_ref()
            .is_some_and(|s| s.is_property_required(label, property_key))
    }

    /// Checks if a property must be unique for a label.
    #[must_use]
    pub fn is_property_unique(&self, label: LabelId, property_key: PropertyKeyId) -> bool {
        self.schema
            .as_ref()
            .is_some_and(|s| s.is_property_unique(label, property_key))
    }

    // === Type Definition Operations ===

    /// Returns a reference to the schema catalog.
    #[must_use]
    pub fn schema(&self) -> Option<&SchemaCatalog> {
        self.schema.as_ref()
    }

    /// Registers a node type definition.
    pub fn register_node_type(&self, def: NodeTypeDefinition) -> Result<(), CatalogError> {
        match &self.schema {
            Some(schema) => schema.register_node_type(def),
            None => Err(CatalogError::SchemaNotEnabled),
        }
    }

    /// Registers or replaces a node type definition.
    pub fn register_or_replace_node_type(&self, def: NodeTypeDefinition) {
        if let Some(schema) = &self.schema {
            schema.register_or_replace_node_type(def);
        }
    }

    /// Drops a node type definition.
    pub fn drop_node_type(&self, name: &str) -> Result<(), CatalogError> {
        match &self.schema {
            Some(schema) => schema.drop_node_type(name),
            None => Err(CatalogError::SchemaNotEnabled),
        }
    }

    /// Gets a node type definition by name.
    #[must_use]
    pub fn get_node_type(&self, name: &str) -> Option<NodeTypeDefinition> {
        self.schema.as_ref().and_then(|s| s.get_node_type(name))
    }

    /// Gets a resolved node type with inherited properties from parents.
    #[must_use]
    pub fn resolved_node_type(&self, name: &str) -> Option<NodeTypeDefinition> {
        self.schema
            .as_ref()
            .and_then(|s| s.resolved_node_type(name))
    }

    /// Returns all registered node type names.
    #[must_use]
    pub fn all_node_type_names(&self) -> Vec<String> {
        self.schema
            .as_ref()
            .map(SchemaCatalog::all_node_types)
            .unwrap_or_default()
    }

    /// Returns all registered edge type definition names.
    #[must_use]
    pub fn all_edge_type_names(&self) -> Vec<String> {
        self.schema
            .as_ref()
            .map(SchemaCatalog::all_edge_types)
            .unwrap_or_default()
    }

    /// Registers an edge type definition.
    pub fn register_edge_type_def(&self, def: EdgeTypeDefinition) -> Result<(), CatalogError> {
        match &self.schema {
            Some(schema) => schema.register_edge_type(def),
            None => Err(CatalogError::SchemaNotEnabled),
        }
    }

    /// Registers or replaces an edge type definition.
    pub fn register_or_replace_edge_type_def(&self, def: EdgeTypeDefinition) {
        if let Some(schema) = &self.schema {
            schema.register_or_replace_edge_type(def);
        }
    }

    /// Drops an edge type definition.
    pub fn drop_edge_type_def(&self, name: &str) -> Result<(), CatalogError> {
        match &self.schema {
            Some(schema) => schema.drop_edge_type(name),
            None => Err(CatalogError::SchemaNotEnabled),
        }
    }

    /// Gets an edge type definition by name.
    #[must_use]
    pub fn get_edge_type_def(&self, name: &str) -> Option<EdgeTypeDefinition> {
        self.schema.as_ref().and_then(|s| s.get_edge_type(name))
    }

    /// Registers a graph type definition.
    pub fn register_graph_type(&self, def: GraphTypeDefinition) -> Result<(), CatalogError> {
        match &self.schema {
            Some(schema) => schema.register_graph_type(def),
            None => Err(CatalogError::SchemaNotEnabled),
        }
    }

    /// Registers or replaces a graph type definition.
    pub fn register_or_replace_graph_type(&self, def: GraphTypeDefinition) {
        if let Some(schema) = &self.schema {
            schema.graph_types.write().insert(def.name.clone(), def);
        }
    }

    /// Drops a graph type definition.
    pub fn drop_graph_type(&self, name: &str) -> Result<(), CatalogError> {
        match &self.schema {
            Some(schema) => schema.drop_graph_type(name),
            None => Err(CatalogError::SchemaNotEnabled),
        }
    }

    /// Returns all registered graph type names.
    #[must_use]
    pub fn all_graph_type_names(&self) -> Vec<String> {
        self.schema
            .as_ref()
            .map(SchemaCatalog::all_graph_types)
            .unwrap_or_default()
    }

    /// Gets a graph type definition by name.
    #[must_use]
    pub fn get_graph_type_def(&self, name: &str) -> Option<GraphTypeDefinition> {
        self.schema.as_ref().and_then(|s| s.get_graph_type(name))
    }

    /// Registers a schema namespace.
    pub fn register_schema_namespace(&self, name: String) -> Result<(), CatalogError> {
        match &self.schema {
            Some(schema) => schema.register_schema(name),
            None => Err(CatalogError::SchemaNotEnabled),
        }
    }

    /// Drops a schema namespace.
    pub fn drop_schema_namespace(&self, name: &str) -> Result<(), CatalogError> {
        match &self.schema {
            Some(schema) => schema.drop_schema(name),
            None => Err(CatalogError::SchemaNotEnabled),
        }
    }

    /// Checks whether a schema namespace exists.
    #[must_use]
    pub fn schema_exists(&self, name: &str) -> bool {
        self.schema.as_ref().is_some_and(|s| s.schema_exists(name))
    }

    /// Returns all registered schema namespace names.
    #[must_use]
    pub fn schema_names(&self) -> Vec<String> {
        self.schema
            .as_ref()
            .map(|s| s.schema_names())
            .unwrap_or_default()
    }

    /// Adds a constraint to an existing node type, creating a minimal type if needed.
    pub fn add_constraint_to_type(
        &self,
        label: &str,
        constraint: TypeConstraint,
    ) -> Result<(), CatalogError> {
        match &self.schema {
            Some(schema) => schema.add_constraint_to_type(label, constraint),
            None => Err(CatalogError::SchemaNotEnabled),
        }
    }

    /// Declares the constraints of one `CREATE CONSTRAINT` statement.
    ///
    /// See [`SchemaCatalog::declare_constraint`]: redeclaring an equivalent
    /// constraint changes nothing.
    pub fn declare_constraint(
        &self,
        label: &str,
        name: Option<&str>,
        constraints: Vec<TypeConstraint>,
    ) -> Result<ConstraintDeclaration, CatalogError> {
        let Some(schema) = &self.schema else {
            return Err(CatalogError::SchemaNotEnabled);
        };
        let touched = constraints.clone();
        let outcome = schema.declare_constraint(label, name, constraints)?;
        self.sync_constraint_flags(label, &touched);
        Ok(outcome)
    }

    /// Removes every constraint named `name` from the node types.
    ///
    /// Also clears the per-property unique/required flags that no remaining
    /// constraint of the label justifies.
    pub fn drop_constraint(&self, name: &str) -> Result<Vec<DroppedConstraint>, CatalogError> {
        let Some(schema) = &self.schema else {
            return Err(CatalogError::SchemaNotEnabled);
        };
        let dropped = schema.drop_constraint(name)?;
        for d in &dropped {
            self.sync_constraint_flags(&d.label, &d.removed);
        }
        Ok(dropped)
    }

    /// Re-aligns the per-property unique/required flags of `label` with its
    /// type definition, for the properties of the constraints in `touched`:
    /// a flag is set when a current constraint justifies it, cleared otherwise.
    pub fn sync_constraint_flags(&self, label: &str, touched: &[TypeConstraint]) {
        let Some(schema) = &self.schema else { return };
        let current = schema
            .get_node_type(label)
            .map(|d| d.constraints)
            .unwrap_or_default();
        let label_id = self.get_or_create_label(label);
        for prop in touched.iter().flat_map(TypeConstraint::properties) {
            let prop_id = self.get_or_create_property_key(&prop);
            let unique = current.iter().any(|c| match c {
                TypeConstraint::Unique(ps) | TypeConstraint::PrimaryKey(ps) => ps.contains(&prop),
                _ => false,
            });
            let required = current.iter().any(|c| match c {
                TypeConstraint::NotNull(p) => *p == prop,
                TypeConstraint::PrimaryKey(ps) => ps.contains(&prop),
                _ => false,
            });
            schema.set_constraint_flags(label_id, prop_id, unique, required);
        }
    }

    /// Adds a property to a node type.
    pub fn alter_node_type_add_property(
        &self,
        type_name: &str,
        property: TypedProperty,
    ) -> Result<(), CatalogError> {
        match &self.schema {
            Some(schema) => schema.alter_node_type_add_property(type_name, property),
            None => Err(CatalogError::SchemaNotEnabled),
        }
    }

    /// Drops a property from a node type.
    pub fn alter_node_type_drop_property(
        &self,
        type_name: &str,
        property_name: &str,
    ) -> Result<(), CatalogError> {
        match &self.schema {
            Some(schema) => schema.alter_node_type_drop_property(type_name, property_name),
            None => Err(CatalogError::SchemaNotEnabled),
        }
    }

    /// Adds a property to an edge type.
    pub fn alter_edge_type_add_property(
        &self,
        type_name: &str,
        property: TypedProperty,
    ) -> Result<(), CatalogError> {
        match &self.schema {
            Some(schema) => schema.alter_edge_type_add_property(type_name, property),
            None => Err(CatalogError::SchemaNotEnabled),
        }
    }

    /// Drops a property from an edge type.
    pub fn alter_edge_type_drop_property(
        &self,
        type_name: &str,
        property_name: &str,
    ) -> Result<(), CatalogError> {
        match &self.schema {
            Some(schema) => schema.alter_edge_type_drop_property(type_name, property_name),
            None => Err(CatalogError::SchemaNotEnabled),
        }
    }

    /// Adds a node type to a graph type.
    pub fn alter_graph_type_add_node_type(
        &self,
        graph_type_name: &str,
        node_type: String,
    ) -> Result<(), CatalogError> {
        match &self.schema {
            Some(schema) => schema.alter_graph_type_add_node_type(graph_type_name, node_type),
            None => Err(CatalogError::SchemaNotEnabled),
        }
    }

    /// Drops a node type from a graph type.
    pub fn alter_graph_type_drop_node_type(
        &self,
        graph_type_name: &str,
        node_type: &str,
    ) -> Result<(), CatalogError> {
        match &self.schema {
            Some(schema) => schema.alter_graph_type_drop_node_type(graph_type_name, node_type),
            None => Err(CatalogError::SchemaNotEnabled),
        }
    }

    /// Adds an edge type to a graph type.
    pub fn alter_graph_type_add_edge_type(
        &self,
        graph_type_name: &str,
        edge_type: String,
    ) -> Result<(), CatalogError> {
        match &self.schema {
            Some(schema) => schema.alter_graph_type_add_edge_type(graph_type_name, edge_type),
            None => Err(CatalogError::SchemaNotEnabled),
        }
    }

    /// Drops an edge type from a graph type.
    pub fn alter_graph_type_drop_edge_type(
        &self,
        graph_type_name: &str,
        edge_type: &str,
    ) -> Result<(), CatalogError> {
        match &self.schema {
            Some(schema) => schema.alter_graph_type_drop_edge_type(graph_type_name, edge_type),
            None => Err(CatalogError::SchemaNotEnabled),
        }
    }

    /// Binds a graph instance to a graph type.
    pub fn bind_graph_type(
        &self,
        graph_name: &str,
        graph_type: String,
    ) -> Result<(), CatalogError> {
        match &self.schema {
            Some(schema) => {
                // Verify the graph type exists
                if schema.get_graph_type(&graph_type).is_none() {
                    return Err(CatalogError::TypeNotFound(graph_type));
                }
                schema
                    .graph_type_bindings
                    .write()
                    .insert(graph_name.to_string(), graph_type);
                Ok(())
            }
            None => Err(CatalogError::SchemaNotEnabled),
        }
    }

    /// Removes the graph type binding of a graph instance, if it has one.
    pub fn unbind_graph(&self, graph_name: &str) {
        if let Some(schema) = &self.schema {
            schema.graph_type_bindings.write().remove(graph_name);
        }
    }

    /// Gets the graph type binding for a graph instance.
    pub fn get_graph_type_binding(&self, graph_name: &str) -> Option<String> {
        self.schema
            .as_ref()?
            .graph_type_bindings
            .read()
            .get(graph_name)
            .cloned()
    }

    /// Registers a stored procedure.
    pub fn register_procedure(&self, def: ProcedureDefinition) -> Result<(), CatalogError> {
        match &self.schema {
            Some(schema) => schema.register_procedure(def),
            None => Err(CatalogError::SchemaNotEnabled),
        }
    }

    /// Replaces or creates a stored procedure.
    pub fn replace_procedure(&self, def: ProcedureDefinition) -> Result<(), CatalogError> {
        match &self.schema {
            Some(schema) => {
                schema.replace_procedure(def);
                Ok(())
            }
            None => Err(CatalogError::SchemaNotEnabled),
        }
    }

    /// Drops a stored procedure.
    pub fn drop_procedure(&self, name: &str) -> Result<(), CatalogError> {
        match &self.schema {
            Some(schema) => schema.drop_procedure(name),
            None => Err(CatalogError::SchemaNotEnabled),
        }
    }

    /// Gets a stored procedure by name.
    pub fn get_procedure(&self, name: &str) -> Option<ProcedureDefinition> {
        self.schema.as_ref()?.get_procedure(name)
    }

    /// Returns all registered node type definitions.
    #[must_use]
    pub fn all_node_type_defs(&self) -> Vec<NodeTypeDefinition> {
        self.schema
            .as_ref()
            .map(SchemaCatalog::all_node_type_defs)
            .unwrap_or_default()
    }

    /// Returns all registered edge type definitions.
    #[must_use]
    pub fn all_edge_type_defs(&self) -> Vec<EdgeTypeDefinition> {
        self.schema
            .as_ref()
            .map(SchemaCatalog::all_edge_type_defs)
            .unwrap_or_default()
    }

    /// Returns all registered graph type definitions.
    #[must_use]
    pub fn all_graph_type_defs(&self) -> Vec<GraphTypeDefinition> {
        self.schema
            .as_ref()
            .map(SchemaCatalog::all_graph_type_defs)
            .unwrap_or_default()
    }

    /// Returns all registered procedure definitions.
    #[must_use]
    pub fn all_procedure_defs(&self) -> Vec<ProcedureDefinition> {
        self.schema
            .as_ref()
            .map(SchemaCatalog::all_procedure_defs)
            .unwrap_or_default()
    }

    /// Returns all graph type bindings (graph_name, type_name).
    #[must_use]
    pub fn all_graph_type_bindings(&self) -> Vec<(String, String)> {
        self.schema
            .as_ref()
            .map(SchemaCatalog::all_graph_type_bindings)
            .unwrap_or_default()
    }
}

impl Default for Catalog {
    fn default() -> Self {
        Self::new()
    }
}

// === Label Catalog ===

/// Bidirectional mapping between label names and IDs.
///
/// Uses `DashMap` (shard-level locking) for `name_to_id` so concurrent
/// readers never block each other. A separate `Mutex` serializes the rare
/// create path to keep `id_to_name` consistent.
struct LabelCatalog {
    name_to_id: ObrainConcurrentMap<Arc<str>, LabelId>,
    id_to_name: RwLock<Vec<Arc<str>>>,
    next_id: AtomicU32,
    create_lock: Mutex<()>,
}

impl LabelCatalog {
    fn new() -> Self {
        Self {
            name_to_id: obrain_concurrent_map(),
            id_to_name: RwLock::new(Vec::new()),
            next_id: AtomicU32::new(0),
            create_lock: Mutex::new(()),
        }
    }

    fn get_or_create(&self, name: &str) -> LabelId {
        // Fast path: shard-level read (no global lock)
        if let Some(id) = self.name_to_id.get(name) {
            return *id;
        }

        // Slow path: serialize creates to keep id_to_name consistent
        let _guard = self.create_lock.lock();
        if let Some(id) = self.name_to_id.get(name) {
            return *id;
        }

        let id = LabelId::new(self.next_id.fetch_add(1, Ordering::Relaxed));
        let name: Arc<str> = name.into();
        self.id_to_name.write().push(Arc::clone(&name));
        self.name_to_id.insert(name, id);
        id
    }

    fn get_id(&self, name: &str) -> Option<LabelId> {
        self.name_to_id.get(name).map(|r| *r)
    }

    fn get_name(&self, id: LabelId) -> Option<Arc<str>> {
        self.id_to_name.read().get(id.as_u32() as usize).cloned()
    }

    fn count(&self) -> usize {
        self.id_to_name.read().len()
    }

    fn all_names(&self) -> Vec<Arc<str>> {
        self.id_to_name.read().clone()
    }
}

// === Property Catalog ===

/// Bidirectional mapping between property key names and IDs.
struct PropertyCatalog {
    name_to_id: ObrainConcurrentMap<Arc<str>, PropertyKeyId>,
    id_to_name: RwLock<Vec<Arc<str>>>,
    next_id: AtomicU32,
    create_lock: Mutex<()>,
}

impl PropertyCatalog {
    fn new() -> Self {
        Self {
            name_to_id: obrain_concurrent_map(),
            id_to_name: RwLock::new(Vec::new()),
            next_id: AtomicU32::new(0),
            create_lock: Mutex::new(()),
        }
    }

    fn get_or_create(&self, name: &str) -> PropertyKeyId {
        // Fast path: shard-level read (no global lock)
        if let Some(id) = self.name_to_id.get(name) {
            return *id;
        }

        // Slow path: serialize creates to keep id_to_name consistent
        let _guard = self.create_lock.lock();
        if let Some(id) = self.name_to_id.get(name) {
            return *id;
        }

        let id = PropertyKeyId::new(self.next_id.fetch_add(1, Ordering::Relaxed));
        let name: Arc<str> = name.into();
        self.id_to_name.write().push(Arc::clone(&name));
        self.name_to_id.insert(name, id);
        id
    }

    fn get_id(&self, name: &str) -> Option<PropertyKeyId> {
        self.name_to_id.get(name).map(|r| *r)
    }

    fn get_name(&self, id: PropertyKeyId) -> Option<Arc<str>> {
        self.id_to_name.read().get(id.as_u32() as usize).cloned()
    }

    fn count(&self) -> usize {
        self.id_to_name.read().len()
    }

    fn all_names(&self) -> Vec<Arc<str>> {
        self.id_to_name.read().clone()
    }
}

// === Edge Type Catalog ===

/// Bidirectional mapping between edge type names and IDs.
struct EdgeTypeCatalog {
    name_to_id: ObrainConcurrentMap<Arc<str>, EdgeTypeId>,
    id_to_name: RwLock<Vec<Arc<str>>>,
    next_id: AtomicU32,
    create_lock: Mutex<()>,
}

impl EdgeTypeCatalog {
    fn new() -> Self {
        Self {
            name_to_id: obrain_concurrent_map(),
            id_to_name: RwLock::new(Vec::new()),
            next_id: AtomicU32::new(0),
            create_lock: Mutex::new(()),
        }
    }

    fn get_or_create(&self, name: &str) -> EdgeTypeId {
        // Fast path: shard-level read (no global lock)
        if let Some(id) = self.name_to_id.get(name) {
            return *id;
        }

        // Slow path: serialize creates to keep id_to_name consistent
        let _guard = self.create_lock.lock();
        if let Some(id) = self.name_to_id.get(name) {
            return *id;
        }

        let id = EdgeTypeId::new(self.next_id.fetch_add(1, Ordering::Relaxed));
        let name: Arc<str> = name.into();
        self.id_to_name.write().push(Arc::clone(&name));
        self.name_to_id.insert(name, id);
        id
    }

    fn get_id(&self, name: &str) -> Option<EdgeTypeId> {
        self.name_to_id.get(name).map(|r| *r)
    }

    fn get_name(&self, id: EdgeTypeId) -> Option<Arc<str>> {
        self.id_to_name.read().get(id.as_u32() as usize).cloned()
    }

    fn count(&self) -> usize {
        self.id_to_name.read().len()
    }

    fn all_names(&self) -> Vec<Arc<str>> {
        self.id_to_name.read().clone()
    }
}

// === Index Catalog ===

/// Type of index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexType {
    /// Hash index for equality lookups.
    Hash,
    /// BTree index for range queries.
    BTree,
    /// Full-text index for text search.
    FullText,
}

/// Index definition.
#[derive(Debug, Clone)]
pub struct IndexDefinition {
    /// The index ID.
    pub id: IndexId,
    /// The label this index applies to.
    pub label: LabelId,
    /// The property key being indexed.
    pub property_key: PropertyKeyId,
    /// The type of index.
    pub index_type: IndexType,
}

/// Manages index definitions.
struct IndexCatalog {
    indexes: RwLock<HashMap<IndexId, IndexDefinition>>,
    label_indexes: RwLock<HashMap<LabelId, Vec<IndexId>>>,
    label_property_indexes: RwLock<HashMap<(LabelId, PropertyKeyId), Vec<IndexId>>>,
    next_id: AtomicU32,
}

impl IndexCatalog {
    fn new() -> Self {
        Self {
            indexes: RwLock::new(HashMap::new()),
            label_indexes: RwLock::new(HashMap::new()),
            label_property_indexes: RwLock::new(HashMap::new()),
            next_id: AtomicU32::new(0),
        }
    }

    fn create(
        &self,
        label: LabelId,
        property_key: PropertyKeyId,
        index_type: IndexType,
    ) -> IndexId {
        let id = IndexId::new(self.next_id.fetch_add(1, Ordering::Relaxed));
        let definition = IndexDefinition {
            id,
            label,
            property_key,
            index_type,
        };

        let mut indexes = self.indexes.write();
        let mut label_indexes = self.label_indexes.write();
        let mut label_property_indexes = self.label_property_indexes.write();

        indexes.insert(id, definition);
        label_indexes.entry(label).or_default().push(id);
        label_property_indexes
            .entry((label, property_key))
            .or_default()
            .push(id);

        id
    }

    fn drop(&self, id: IndexId) -> bool {
        let mut indexes = self.indexes.write();
        let mut label_indexes = self.label_indexes.write();
        let mut label_property_indexes = self.label_property_indexes.write();

        if let Some(definition) = indexes.remove(&id) {
            // Remove from label index
            if let Some(ids) = label_indexes.get_mut(&definition.label) {
                ids.retain(|&i| i != id);
            }
            // Remove from label-property index
            if let Some(ids) =
                label_property_indexes.get_mut(&(definition.label, definition.property_key))
            {
                ids.retain(|&i| i != id);
            }
            true
        } else {
            false
        }
    }

    fn get(&self, id: IndexId) -> Option<IndexDefinition> {
        self.indexes.read().get(&id).cloned()
    }

    fn for_label(&self, label: LabelId) -> Vec<IndexId> {
        self.label_indexes
            .read()
            .get(&label)
            .cloned()
            .unwrap_or_default()
    }

    fn for_label_property(&self, label: LabelId, property_key: PropertyKeyId) -> Vec<IndexId> {
        self.label_property_indexes
            .read()
            .get(&(label, property_key))
            .cloned()
            .unwrap_or_default()
    }

    fn count(&self) -> usize {
        self.indexes.read().len()
    }

    fn all(&self) -> Vec<IndexDefinition> {
        self.indexes.read().values().cloned().collect()
    }
}

// === Type Definitions ===

/// Data type for a typed property in a node or edge type definition.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum PropertyDataType {
    /// UTF-8 string.
    String,
    /// 64-bit signed integer.
    Int64,
    /// 64-bit floating point.
    Float64,
    /// Boolean.
    Bool,
    /// Calendar date.
    Date,
    /// Time of day.
    Time,
    /// Timestamp (date + time).
    Timestamp,
    /// Duration / interval.
    Duration,
    /// Ordered list of values (untyped).
    List,
    /// Typed list: `LIST<element_type>` (ISO sec 4.16.9).
    ListTyped(Box<PropertyDataType>),
    /// Key-value map.
    Map,
    /// Raw bytes.
    Bytes,
    /// Node reference type (ISO sec 4.15.1).
    Node,
    /// Edge reference type (ISO sec 4.15.1).
    Edge,
    /// Any type (no enforcement).
    Any,
}

impl PropertyDataType {
    /// Parses a type name string (case-insensitive) into a `PropertyDataType`.
    #[must_use]
    pub fn from_type_name(name: &str) -> Self {
        let upper = name.to_uppercase();
        // Handle parameterized LIST<element_type>
        if let Some(inner) = upper
            .strip_prefix("LIST<")
            .and_then(|s| s.strip_suffix('>'))
        {
            return Self::ListTyped(Box::new(Self::from_type_name(inner)));
        }
        match upper.as_str() {
            "STRING" | "VARCHAR" | "TEXT" => Self::String,
            "INT" | "INT64" | "INTEGER" | "BIGINT" => Self::Int64,
            "FLOAT" | "FLOAT64" | "DOUBLE" | "REAL" => Self::Float64,
            "BOOL" | "BOOLEAN" => Self::Bool,
            "DATE" => Self::Date,
            "TIME" => Self::Time,
            "TIMESTAMP" | "DATETIME" => Self::Timestamp,
            "DURATION" | "INTERVAL" => Self::Duration,
            "LIST" | "ARRAY" => Self::List,
            "MAP" | "RECORD" => Self::Map,
            "BYTES" | "BINARY" | "BLOB" => Self::Bytes,
            "NODE" => Self::Node,
            "EDGE" | "RELATIONSHIP" => Self::Edge,
            _ => Self::Any,
        }
    }

    /// Checks whether a value conforms to this type.
    #[must_use]
    pub fn matches(&self, value: &Value) -> bool {
        match (self, value) {
            (Self::Any, _) | (_, Value::Null) => true,
            (Self::String, Value::String(_)) => true,
            (Self::Int64, Value::Int64(_)) => true,
            (Self::Float64, Value::Float64(_)) => true,
            (Self::Bool, Value::Bool(_)) => true,
            (Self::Date, Value::Date(_)) => true,
            (Self::Time, Value::Time(_)) => true,
            (Self::Timestamp, Value::Timestamp(_)) => true,
            (Self::Duration, Value::Duration(_)) => true,
            (Self::List, Value::List(_)) => true,
            (Self::ListTyped(elem_type), Value::List(items)) => {
                items.iter().all(|item| elem_type.matches(item))
            }
            (Self::Map, Value::Map(_)) => true,
            (Self::Bytes, Value::Bytes(_)) => true,
            // Node/Edge reference types match Map values (graph elements are
            // represented as maps with _id, _labels/_type, and properties)
            (Self::Node | Self::Edge, Value::Map(_)) => true,
            _ => false,
        }
    }
}

impl std::fmt::Display for PropertyDataType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::String => write!(f, "STRING"),
            Self::Int64 => write!(f, "INT64"),
            Self::Float64 => write!(f, "FLOAT64"),
            Self::Bool => write!(f, "BOOLEAN"),
            Self::Date => write!(f, "DATE"),
            Self::Time => write!(f, "TIME"),
            Self::Timestamp => write!(f, "TIMESTAMP"),
            Self::Duration => write!(f, "DURATION"),
            Self::List => write!(f, "LIST"),
            Self::ListTyped(elem) => write!(f, "LIST<{elem}>"),
            Self::Map => write!(f, "MAP"),
            Self::Bytes => write!(f, "BYTES"),
            Self::Node => write!(f, "NODE"),
            Self::Edge => write!(f, "EDGE"),
            Self::Any => write!(f, "ANY"),
        }
    }
}

/// A typed property within a node or edge type definition.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct TypedProperty {
    /// Property name.
    pub name: String,
    /// Expected data type.
    pub data_type: PropertyDataType,
    /// Whether NULL values are allowed.
    pub nullable: bool,
    /// Default value (used when property is not explicitly set).
    pub default_value: Option<Value>,
}

/// A constraint on a node or edge type.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum TypeConstraint {
    /// Primary key (implies UNIQUE + NOT NULL).
    PrimaryKey(Vec<String>),
    /// Uniqueness constraint on one or more properties.
    Unique(Vec<String>),
    /// NOT NULL constraint on a single property.
    NotNull(String),
    /// CHECK constraint with a named expression string.
    Check {
        /// Optional constraint name.
        name: Option<String>,
        /// Expression (stored as string for now).
        expression: String,
    },
}

impl TypeConstraint {
    /// Short keyword naming the constraint kind (`unique`, `node_key`,
    /// `not_null`, `check`), as used in default constraint names and by
    /// `SHOW CONSTRAINTS`.
    #[must_use]
    pub fn kind_str(&self) -> &'static str {
        match self {
            Self::PrimaryKey(_) => "node_key",
            Self::Unique(_) => "unique",
            Self::NotNull(_) => "not_null",
            Self::Check { .. } => "check",
        }
    }

    /// Properties bound by this constraint, in declaration order.
    #[must_use]
    pub fn properties(&self) -> Vec<String> {
        match self {
            Self::PrimaryKey(props) | Self::Unique(props) => props.clone(),
            Self::NotNull(prop) => vec![prop.clone()],
            Self::Check { .. } => Vec::new(),
        }
    }
}

/// The name under which a constraint was declared.
///
/// `DROP CONSTRAINT` designates a constraint by NAME, and [`TypeConstraint`]
/// carries none. The binding is kept beside the constraint list rather than
/// inside the enum so the persisted JSON stays readable by engines that only
/// know `constraints` (they ignore the extra `constraint_names` field).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct NamedConstraint {
    /// Constraint name (explicit, or derived when declared without one).
    pub name: String,
    /// The constraint this name designates (always a member of `constraints`).
    pub constraint: TypeConstraint,
}

/// Derives the name of a constraint declared without one.
///
/// `<label>_<kind>_<properties>`: a pure function of the constraint, so the
/// same constraint gets the same name whether it is created, reloaded or
/// repaired, and whatever order the constraints of the type come in. A numeric
/// suffix is added only when an EXPLICIT name already took the candidate.
/// `taken` says whether a candidate is already used by another constraint.
fn default_constraint_name(
    label: &str,
    kind: &str,
    properties: &[String],
    taken: impl Fn(&str) -> bool,
) -> String {
    // Les colonnes sont jointes par `_`. Quand l'une d'elles en contient un,
    // la jointure devient ambiguë (`UNIQUE (a, b)` et `UNIQUE (a_b)` donnent
    // toutes deux `a_b`) : on y ajoute alors une empreinte des colonnes
    // elles-mêmes, pour que le nom reste une fonction de la contrainte seule
    // — jamais de l'ordre dans lequel les contraintes ont été déclarées.
    let base = if properties.is_empty() {
        format!("{label}_{kind}")
    } else if properties.iter().any(|p| p.contains('_')) {
        let mut empreinte: u64 = 0xcbf2_9ce4_8422_2325;
        for p in properties {
            for octet in p.bytes().chain(std::iter::once(0)) {
                empreinte ^= u64::from(octet);
                empreinte = empreinte.wrapping_mul(0x0100_0000_01b3);
            }
        }
        format!(
            "{label}_{kind}_{}_{:06x}",
            properties.join("_"),
            empreinte & 0xff_ffff
        )
    } else {
        format!("{label}_{kind}_{}", properties.join("_"))
    };
    if !taken(&base) {
        return base;
    }
    let mut n = 2usize;
    loop {
        let candidate = format!("{base}_{n}");
        if !taken(&candidate) {
            return candidate;
        }
        n += 1;
    }
}

/// Outcome of [`Catalog::declare_constraint`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConstraintDeclaration {
    /// The constraint was added under this name.
    Created {
        /// Name the constraint is now known by.
        name: String,
    },
    /// An equivalent constraint (same label, same kind, same properties in
    /// the same order) was already declared: nothing changed.
    AlreadyExists {
        /// Name of the existing equivalent constraint.
        name: String,
    },
}

/// One node type touched by [`Catalog::drop_constraint`].
#[derive(Debug, Clone)]
pub struct DroppedConstraint {
    /// Label of the node type the constraint was removed from.
    pub label: String,
    /// The type definition as it was BEFORE the removal (for rollback).
    pub previous: NodeTypeDefinition,
    /// The constraints that were removed.
    pub removed: Vec<TypeConstraint>,
    /// True when the type was implicit and lost its last constraint: it was
    /// removed from the catalog too.
    pub type_removed: bool,
}

/// Definition of a node type (label schema).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct NodeTypeDefinition {
    /// Type name (corresponds to a label).
    pub name: String,
    /// Typed property definitions.
    pub properties: Vec<TypedProperty>,
    /// Type-level constraints.
    pub constraints: Vec<TypeConstraint>,
    /// Names of the constraints above (one entry per constraint).
    ///
    /// Absent from definitions persisted before constraint names existed:
    /// `#[serde(default)]` reads them as empty and
    /// [`NodeTypeDefinition::normalize_constraints`] derives default names.
    #[serde(default)]
    pub constraint_names: Vec<NamedConstraint>,
    /// True for a type auto-created by `CREATE CONSTRAINT` on a label that had
    /// no `CREATE NODE TYPE`: it only carries constraints. `CREATE NODE TYPE`
    /// completes it (constraints kept) and dropping its last constraint
    /// removes it.
    #[serde(default)]
    pub implicit: bool,
    /// Parent type names for inheritance (GQL `EXTENDS`).
    pub parent_types: Vec<String>,
}

impl NodeTypeDefinition {
    /// Puts the constraint list in canonical form: each constraint appears
    /// ONCE, and each one has exactly one name.
    ///
    /// Repairs definitions persisted by an engine that stacked one copy of
    /// the constraint per `CREATE CONSTRAINT` replay and stored no name.
    /// Returns `true` when the definition was changed.
    pub fn normalize_constraints(&mut self) -> bool {
        let mut constraints: Vec<TypeConstraint> = Vec::with_capacity(self.constraints.len());
        for c in &self.constraints {
            if !constraints.contains(c) {
                constraints.push(c.clone());
            }
        }
        let mut names: Vec<NamedConstraint> = Vec::with_capacity(constraints.len());
        for n in &self.constraint_names {
            if constraints.contains(&n.constraint)
                && !names.iter().any(|m| m.constraint == n.constraint)
            {
                names.push(n.clone());
            }
        }
        for c in &constraints {
            if names.iter().any(|m| m.constraint == *c) {
                continue;
            }
            let name = default_constraint_name(&self.name, c.kind_str(), &c.properties(), |cand| {
                names.iter().any(|m| m.name == cand)
            });
            names.push(NamedConstraint {
                name,
                constraint: c.clone(),
            });
        }
        let changed = constraints != self.constraints || names != self.constraint_names;
        self.constraints = constraints;
        self.constraint_names = names;
        changed
    }

    /// Name of `constraint` on this type, if it has one.
    #[must_use]
    pub fn constraint_name(&self, constraint: &TypeConstraint) -> Option<&str> {
        self.constraint_names
            .iter()
            .find(|n| n.constraint == *constraint)
            .map(|n| n.name.as_str())
    }
}

/// Definition of an edge type (relationship type schema).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct EdgeTypeDefinition {
    /// Type name (corresponds to an edge type / relationship type).
    pub name: String,
    /// Typed property definitions.
    pub properties: Vec<TypedProperty>,
    /// Type-level constraints.
    pub constraints: Vec<TypeConstraint>,
    /// Allowed source node types (empty = any).
    pub source_node_types: Vec<String>,
    /// Allowed target node types (empty = any).
    pub target_node_types: Vec<String>,
}

/// Definition of a graph type (constrains which node/edge types a graph allows).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct GraphTypeDefinition {
    /// Graph type name.
    pub name: String,
    /// Allowed node types (empty = open).
    pub allowed_node_types: Vec<String>,
    /// Allowed edge types (empty = open).
    pub allowed_edge_types: Vec<String>,
    /// Whether unlisted types are permitted.
    pub open: bool,
}

/// Definition of a stored procedure.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ProcedureDefinition {
    /// Procedure name.
    pub name: String,
    /// Parameter definitions: (name, type).
    pub params: Vec<(String, String)>,
    /// Return column definitions: (name, type).
    pub returns: Vec<(String, String)>,
    /// Raw GQL query body.
    pub body: String,
}

// === Schema Catalog ===

/// Schema constraints and type definitions.
pub struct SchemaCatalog {
    /// Properties that must be unique for a given label.
    unique_constraints: RwLock<HashSet<(LabelId, PropertyKeyId)>>,
    /// Properties that are required (NOT NULL) for a given label.
    required_properties: RwLock<HashSet<(LabelId, PropertyKeyId)>>,
    /// Registered node type definitions.
    node_types: RwLock<HashMap<String, NodeTypeDefinition>>,
    /// Registered edge type definitions.
    edge_types: RwLock<HashMap<String, EdgeTypeDefinition>>,
    /// Registered graph type definitions.
    graph_types: RwLock<HashMap<String, GraphTypeDefinition>>,
    /// Schema namespaces.
    schemas: RwLock<Vec<String>>,
    /// Graph instance to graph type bindings.
    graph_type_bindings: RwLock<HashMap<String, String>>,
    /// Stored procedure definitions.
    procedures: RwLock<HashMap<String, ProcedureDefinition>>,
}

impl SchemaCatalog {
    fn new() -> Self {
        Self {
            unique_constraints: RwLock::new(HashSet::new()),
            required_properties: RwLock::new(HashSet::new()),
            node_types: RwLock::new(HashMap::new()),
            edge_types: RwLock::new(HashMap::new()),
            graph_types: RwLock::new(HashMap::new()),
            schemas: RwLock::new(Vec::new()),
            graph_type_bindings: RwLock::new(HashMap::new()),
            procedures: RwLock::new(HashMap::new()),
        }
    }

    // --- Node type operations ---

    /// Registers a new node type definition.
    pub fn register_node_type(&self, def: NodeTypeDefinition) -> Result<(), CatalogError> {
        let mut types = self.node_types.write();
        if types.contains_key(&def.name) {
            return Err(CatalogError::TypeAlreadyExists(def.name));
        }
        types.insert(def.name.clone(), def);
        Ok(())
    }

    /// Registers or replaces a node type definition.
    pub fn register_or_replace_node_type(&self, def: NodeTypeDefinition) {
        self.node_types.write().insert(def.name.clone(), def);
    }

    /// Drops a node type definition by name.
    pub fn drop_node_type(&self, name: &str) -> Result<(), CatalogError> {
        let mut types = self.node_types.write();
        if types.remove(name).is_none() {
            return Err(CatalogError::TypeNotFound(name.to_string()));
        }
        Ok(())
    }

    /// Runs `juger` on what `name` declares, inherited properties and constraints included.
    /// One call per updated row: a type without parents is not copied.
    fn selon_le_type<E>(
        &self,
        name: &str,
        juger: impl FnOnce(&[TypedProperty], &[TypeConstraint]) -> Result<(), E>,
    ) -> Result<(), E> {
        let types = self.node_types.read();
        match types.get(name) {
            None => Ok(()),
            Some(def) if def.parent_types.is_empty() => juger(&def.properties, &def.constraints),
            Some(_) => {
                drop(types);
                (self.resolved_node_type(name))
                    .map_or(Ok(()), |def| juger(&def.properties, &def.constraints))
            }
        }
    }

    /// Whether any node or edge type is declared, explicitly or by a constraint.
    fn a_des_types(&self) -> bool {
        !self.node_types.read().is_empty() || !self.edge_types.read().is_empty()
    }

    /// Gets a node type definition by name.
    #[must_use]
    pub fn get_node_type(&self, name: &str) -> Option<NodeTypeDefinition> {
        self.node_types.read().get(name).cloned()
    }

    /// Gets a resolved node type with inherited properties and constraints from parents.
    ///
    /// Walks the parent chain depth-first, collecting properties and constraints.
    /// Detects cycles via a visited set. Child properties override parent ones
    /// with the same name.
    #[must_use]
    pub fn resolved_node_type(&self, name: &str) -> Option<NodeTypeDefinition> {
        let types = self.node_types.read();
        let base = types.get(name)?;
        if base.parent_types.is_empty() {
            return Some(base.clone());
        }
        let mut visited = HashSet::new();
        visited.insert(name.to_string());
        let mut all_properties = Vec::new();
        let mut all_constraints = Vec::new();
        Self::collect_inherited(
            &types,
            name,
            &mut visited,
            &mut all_properties,
            &mut all_constraints,
        );
        Some(NodeTypeDefinition {
            name: base.name.clone(),
            properties: all_properties,
            constraints: all_constraints,
            constraint_names: base.constraint_names.clone(),
            implicit: base.implicit,
            parent_types: base.parent_types.clone(),
        })
    }

    /// Recursively collects properties and constraints from a type and its parents.
    fn collect_inherited(
        types: &HashMap<String, NodeTypeDefinition>,
        name: &str,
        visited: &mut HashSet<String>,
        properties: &mut Vec<TypedProperty>,
        constraints: &mut Vec<TypeConstraint>,
    ) {
        let Some(def) = types.get(name) else { return };
        // Walk parents first (depth-first) so child properties override
        for parent in &def.parent_types {
            if visited.insert(parent.clone()) {
                Self::collect_inherited(types, parent, visited, properties, constraints);
            }
        }
        // Add own properties, overriding parent ones with same name
        for prop in &def.properties {
            if let Some(pos) = properties.iter().position(|p| p.name == prop.name) {
                properties[pos] = prop.clone();
            } else {
                properties.push(prop.clone());
            }
        }
        // Append own constraints (no dedup, constraints are additive)
        constraints.extend(def.constraints.iter().cloned());
    }

    /// Returns all registered node type names.
    #[must_use]
    pub fn all_node_types(&self) -> Vec<String> {
        let mut noms: Vec<String> = self.node_types.read().keys().cloned().collect();
        noms.sort_unstable();
        noms
    }

    /// Returns all registered node type definitions.
    #[must_use]
    pub fn all_node_type_defs(&self) -> Vec<NodeTypeDefinition> {
        self.node_types.read().values().cloned().collect()
    }

    // --- Edge type operations ---

    /// Registers a new edge type definition.
    pub fn register_edge_type(&self, def: EdgeTypeDefinition) -> Result<(), CatalogError> {
        let mut types = self.edge_types.write();
        if types.contains_key(&def.name) {
            return Err(CatalogError::TypeAlreadyExists(def.name));
        }
        types.insert(def.name.clone(), def);
        Ok(())
    }

    /// Registers or replaces an edge type definition.
    pub fn register_or_replace_edge_type(&self, def: EdgeTypeDefinition) {
        self.edge_types.write().insert(def.name.clone(), def);
    }

    /// Drops an edge type definition by name.
    pub fn drop_edge_type(&self, name: &str) -> Result<(), CatalogError> {
        let mut types = self.edge_types.write();
        if types.remove(name).is_none() {
            return Err(CatalogError::TypeNotFound(name.to_string()));
        }
        Ok(())
    }

    /// Gets an edge type definition by name.
    #[must_use]
    pub fn get_edge_type(&self, name: &str) -> Option<EdgeTypeDefinition> {
        self.edge_types.read().get(name).cloned()
    }

    /// Returns all registered edge type names.
    #[must_use]
    pub fn all_edge_types(&self) -> Vec<String> {
        let mut noms: Vec<String> = self.edge_types.read().keys().cloned().collect();
        noms.sort_unstable();
        noms
    }

    /// Returns all registered edge type definitions.
    #[must_use]
    pub fn all_edge_type_defs(&self) -> Vec<EdgeTypeDefinition> {
        self.edge_types.read().values().cloned().collect()
    }

    // --- Graph type operations ---

    /// Registers a new graph type definition.
    pub fn register_graph_type(&self, def: GraphTypeDefinition) -> Result<(), CatalogError> {
        let mut types = self.graph_types.write();
        if types.contains_key(&def.name) {
            return Err(CatalogError::TypeAlreadyExists(def.name));
        }
        types.insert(def.name.clone(), def);
        Ok(())
    }

    /// Drops a graph type definition by name.
    pub fn drop_graph_type(&self, name: &str) -> Result<(), CatalogError> {
        let mut types = self.graph_types.write();
        if types.remove(name).is_none() {
            return Err(CatalogError::TypeNotFound(name.to_string()));
        }
        Ok(())
    }

    /// Gets a graph type definition by name.
    #[must_use]
    pub fn get_graph_type(&self, name: &str) -> Option<GraphTypeDefinition> {
        self.graph_types.read().get(name).cloned()
    }

    /// Returns all registered graph type names.
    #[must_use]
    pub fn all_graph_types(&self) -> Vec<String> {
        let mut noms: Vec<String> = self.graph_types.read().keys().cloned().collect();
        noms.sort_unstable();
        noms
    }

    /// Returns all registered graph type definitions.
    #[must_use]
    pub fn all_graph_type_defs(&self) -> Vec<GraphTypeDefinition> {
        self.graph_types.read().values().cloned().collect()
    }

    // --- Schema namespace operations ---

    /// Registers a schema namespace.
    pub fn register_schema(&self, name: String) -> Result<(), CatalogError> {
        let mut schemas = self.schemas.write();
        if schemas.contains(&name) {
            return Err(CatalogError::SchemaAlreadyExists(name));
        }
        schemas.push(name);
        Ok(())
    }

    /// Drops a schema namespace.
    pub fn drop_schema(&self, name: &str) -> Result<(), CatalogError> {
        let mut schemas = self.schemas.write();
        if let Some(pos) = schemas.iter().position(|s| s == name) {
            schemas.remove(pos);
            Ok(())
        } else {
            Err(CatalogError::SchemaNotFound(name.to_string()))
        }
    }

    /// Checks whether a schema namespace exists.
    #[must_use]
    pub fn schema_exists(&self, name: &str) -> bool {
        self.schemas
            .read()
            .iter()
            .any(|s| s.eq_ignore_ascii_case(name))
    }

    /// Returns all registered schema namespace names.
    #[must_use]
    pub fn schema_names(&self) -> Vec<String> {
        self.schemas.read().clone()
    }

    // --- ALTER operations ---

    /// Adds a constraint to an existing node type, creating a minimal type if needed.
    pub fn add_constraint_to_type(
        &self,
        label: &str,
        constraint: TypeConstraint,
    ) -> Result<(), CatalogError> {
        // Idempotent: an equivalent constraint is never stacked a second time.
        self.declare_constraint(label, None, vec![constraint])
            .map(|_| ())
    }

    /// Declares the constraints of one `CREATE CONSTRAINT` statement on
    /// `label`, creating a minimal type if needed.
    ///
    /// The identity of a constraint is (label, kind, properties in order):
    /// when every constraint of the statement is already carried by the type,
    /// nothing changes and [`ConstraintDeclaration::AlreadyExists`] is
    /// returned — neither the list nor the names grow. Otherwise the missing
    /// constraints are added under `name`, or under a default name derived
    /// from `kind` when `name` is `None`.
    ///
    /// # Errors
    ///
    /// [`CatalogError::ConstraintNameInUse`] when `name` is explicit and
    /// already designates another constraint (on any node type).
    pub fn declare_constraint(
        &self,
        label: &str,
        name: Option<&str>,
        constraints: Vec<TypeConstraint>,
    ) -> Result<ConstraintDeclaration, CatalogError> {
        let mut types = self.node_types.write();
        for def in types.values_mut() {
            def.normalize_constraints();
        }

        let existing: &[TypeConstraint] = types
            .get(label)
            .map_or(&[][..], |d| d.constraints.as_slice());
        let mut missing: Vec<TypeConstraint> = Vec::new();
        let mut first_existing: Option<TypeConstraint> = None;
        for c in constraints {
            if existing.contains(&c) {
                first_existing.get_or_insert(c);
            } else if !missing.contains(&c) {
                missing.push(c);
            }
        }
        if missing.is_empty() {
            let name = types
                .get(label)
                .zip(first_existing.as_ref())
                .and_then(|(d, c)| d.constraint_name(c))
                .unwrap_or_default()
                .to_string();
            return Ok(ConstraintDeclaration::AlreadyExists { name });
        }

        // Names: the explicit one is shared by every constraint of the
        // statement (`NOT NULL (a, b)` is ONE statement, one name); without
        // one, each constraint gets the deterministic default of its own.
        let mut taken_now: Vec<String> = Vec::new();
        let taken = |candidate: &str, now: &[String]| {
            now.iter().any(|n| n == candidate)
                || types
                    .values()
                    .any(|d| d.constraint_names.iter().any(|n| n.name == candidate))
        };
        if let Some(explicit) = name
            && taken(explicit, &[])
        {
            return Err(CatalogError::ConstraintNameInUse(explicit.to_string()));
        }
        let mut named: Vec<(String, TypeConstraint)> = Vec::with_capacity(missing.len());
        for c in missing {
            let n = match name {
                Some(explicit) => explicit.to_string(),
                None => default_constraint_name(label, c.kind_str(), &c.properties(), |cand| {
                    taken(cand, &taken_now)
                }),
            };
            taken_now.push(n.clone());
            named.push((n, c));
        }
        let created = {
            let mut ns: Vec<String> = Vec::new();
            for (n, _) in &named {
                if !ns.contains(n) {
                    ns.push(n.clone());
                }
            }
            ns.join(", ")
        };

        // Auto-create a minimal type definition for the label. It is marked
        // IMPLICIT: it exists only to carry constraints, so `CREATE NODE TYPE`
        // later completes it instead of failing, and dropping its last
        // constraint removes it.
        let def = types
            .entry(label.to_string())
            .or_insert_with(|| NodeTypeDefinition {
                name: label.to_string(),
                properties: Vec::new(),
                constraints: Vec::new(),
                constraint_names: Vec::new(),
                parent_types: Vec::new(),
                implicit: true,
            });
        for (n, c) in named {
            def.constraint_names.push(NamedConstraint {
                name: n,
                constraint: c.clone(),
            });
            def.constraints.push(c);
        }
        Ok(ConstraintDeclaration::Created { name: created })
    }

    /// Removes every constraint named `name`, on whichever node type carries
    /// it, and returns what was removed (with the prior definitions, so the
    /// caller can roll back if the removal cannot be made durable). An
    /// IMPLICIT type (auto-created by `CREATE CONSTRAINT`) whose last
    /// constraint goes is removed with it.
    ///
    /// # Errors
    ///
    /// [`CatalogError::ConstraintNotFound`] when no constraint has this name.
    pub fn drop_constraint(&self, name: &str) -> Result<Vec<DroppedConstraint>, CatalogError> {
        let mut types = self.node_types.write();
        let mut dropped = Vec::new();
        for def in types.values_mut() {
            def.normalize_constraints();
            let removed: Vec<TypeConstraint> = def
                .constraint_names
                .iter()
                .filter(|n| n.name == name)
                .map(|n| n.constraint.clone())
                .collect();
            if removed.is_empty() {
                continue;
            }
            let previous = def.clone();
            def.constraints.retain(|c| !removed.contains(c));
            def.constraint_names.retain(|n| n.name != name);
            dropped.push(DroppedConstraint {
                label: def.name.clone(),
                previous,
                removed,
                type_removed: def.implicit && def.constraints.is_empty(),
            });
        }
        if dropped.is_empty() {
            return Err(CatalogError::ConstraintNotFound(name.to_string()));
        }
        for d in &dropped {
            if d.type_removed {
                types.remove(&d.label);
            }
        }
        Ok(dropped)
    }

    /// Adds a property to an existing node type.
    pub fn alter_node_type_add_property(
        &self,
        type_name: &str,
        property: TypedProperty,
    ) -> Result<(), CatalogError> {
        let mut types = self.node_types.write();
        let def = types
            .get_mut(type_name)
            .ok_or_else(|| CatalogError::TypeNotFound(type_name.to_string()))?;
        if def.properties.iter().any(|p| p.name == property.name) {
            return Err(CatalogError::TypeAlreadyExists(format!(
                "property {} on {}",
                property.name, type_name
            )));
        }
        def.properties.push(property);
        Ok(())
    }

    /// Drops a property from an existing node type.
    pub fn alter_node_type_drop_property(
        &self,
        type_name: &str,
        property_name: &str,
    ) -> Result<(), CatalogError> {
        let mut types = self.node_types.write();
        let def = types
            .get_mut(type_name)
            .ok_or_else(|| CatalogError::TypeNotFound(type_name.to_string()))?;
        let len_before = def.properties.len();
        def.properties.retain(|p| p.name != property_name);
        if def.properties.len() == len_before {
            return Err(CatalogError::TypeNotFound(format!(
                "property {} on {}",
                property_name, type_name
            )));
        }
        Ok(())
    }

    /// Adds a property to an existing edge type.
    pub fn alter_edge_type_add_property(
        &self,
        type_name: &str,
        property: TypedProperty,
    ) -> Result<(), CatalogError> {
        let mut types = self.edge_types.write();
        let def = types
            .get_mut(type_name)
            .ok_or_else(|| CatalogError::TypeNotFound(type_name.to_string()))?;
        if def.properties.iter().any(|p| p.name == property.name) {
            return Err(CatalogError::TypeAlreadyExists(format!(
                "property {} on {}",
                property.name, type_name
            )));
        }
        def.properties.push(property);
        Ok(())
    }

    /// Drops a property from an existing edge type.
    pub fn alter_edge_type_drop_property(
        &self,
        type_name: &str,
        property_name: &str,
    ) -> Result<(), CatalogError> {
        let mut types = self.edge_types.write();
        let def = types
            .get_mut(type_name)
            .ok_or_else(|| CatalogError::TypeNotFound(type_name.to_string()))?;
        let len_before = def.properties.len();
        def.properties.retain(|p| p.name != property_name);
        if def.properties.len() == len_before {
            return Err(CatalogError::TypeNotFound(format!(
                "property {} on {}",
                property_name, type_name
            )));
        }
        Ok(())
    }

    /// Adds a node type to a graph type.
    pub fn alter_graph_type_add_node_type(
        &self,
        graph_type_name: &str,
        node_type: String,
    ) -> Result<(), CatalogError> {
        let mut types = self.graph_types.write();
        let def = types
            .get_mut(graph_type_name)
            .ok_or_else(|| CatalogError::TypeNotFound(graph_type_name.to_string()))?;
        if !def.allowed_node_types.contains(&node_type) {
            def.allowed_node_types.push(node_type);
        }
        Ok(())
    }

    /// Drops a node type from a graph type.
    pub fn alter_graph_type_drop_node_type(
        &self,
        graph_type_name: &str,
        node_type: &str,
    ) -> Result<(), CatalogError> {
        let mut types = self.graph_types.write();
        let def = types
            .get_mut(graph_type_name)
            .ok_or_else(|| CatalogError::TypeNotFound(graph_type_name.to_string()))?;
        def.allowed_node_types.retain(|t| t != node_type);
        Ok(())
    }

    /// Adds an edge type to a graph type.
    pub fn alter_graph_type_add_edge_type(
        &self,
        graph_type_name: &str,
        edge_type: String,
    ) -> Result<(), CatalogError> {
        let mut types = self.graph_types.write();
        let def = types
            .get_mut(graph_type_name)
            .ok_or_else(|| CatalogError::TypeNotFound(graph_type_name.to_string()))?;
        if !def.allowed_edge_types.contains(&edge_type) {
            def.allowed_edge_types.push(edge_type);
        }
        Ok(())
    }

    /// Drops an edge type from a graph type.
    pub fn alter_graph_type_drop_edge_type(
        &self,
        graph_type_name: &str,
        edge_type: &str,
    ) -> Result<(), CatalogError> {
        let mut types = self.graph_types.write();
        let def = types
            .get_mut(graph_type_name)
            .ok_or_else(|| CatalogError::TypeNotFound(graph_type_name.to_string()))?;
        def.allowed_edge_types.retain(|t| t != edge_type);
        Ok(())
    }

    // --- Procedure operations ---

    /// Registers a stored procedure.
    pub fn register_procedure(&self, def: ProcedureDefinition) -> Result<(), CatalogError> {
        let mut procs = self.procedures.write();
        if procs.contains_key(&def.name) {
            return Err(CatalogError::TypeAlreadyExists(def.name.clone()));
        }
        procs.insert(def.name.clone(), def);
        Ok(())
    }

    /// Replaces or creates a stored procedure.
    pub fn replace_procedure(&self, def: ProcedureDefinition) {
        self.procedures.write().insert(def.name.clone(), def);
    }

    /// Drops a stored procedure.
    pub fn drop_procedure(&self, name: &str) -> Result<(), CatalogError> {
        let mut procs = self.procedures.write();
        if procs.remove(name).is_none() {
            return Err(CatalogError::TypeNotFound(name.to_string()));
        }
        Ok(())
    }

    /// Gets a stored procedure by name.
    pub fn get_procedure(&self, name: &str) -> Option<ProcedureDefinition> {
        self.procedures.read().get(name).cloned()
    }

    /// Returns all registered procedure definitions.
    #[must_use]
    pub fn all_procedure_defs(&self) -> Vec<ProcedureDefinition> {
        self.procedures.read().values().cloned().collect()
    }

    /// Returns all graph type bindings (graph_name, type_name).
    #[must_use]
    pub fn all_graph_type_bindings(&self) -> Vec<(String, String)> {
        self.graph_type_bindings
            .read()
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    fn add_unique_constraint(
        &self,
        label: LabelId,
        property_key: PropertyKeyId,
    ) -> Result<(), CatalogError> {
        let mut constraints = self.unique_constraints.write();
        let key = (label, property_key);
        if !constraints.insert(key) {
            return Err(CatalogError::ConstraintAlreadyExists);
        }
        Ok(())
    }

    fn add_required_property(
        &self,
        label: LabelId,
        property_key: PropertyKeyId,
    ) -> Result<(), CatalogError> {
        let mut required = self.required_properties.write();
        let key = (label, property_key);
        if !required.insert(key) {
            return Err(CatalogError::ConstraintAlreadyExists);
        }
        Ok(())
    }

    /// Sets or clears the unique/required flags of one (label, property).
    fn set_constraint_flags(
        &self,
        label: LabelId,
        property_key: PropertyKeyId,
        unique: bool,
        required: bool,
    ) {
        let key = (label, property_key);
        {
            let mut uniques = self.unique_constraints.write();
            if unique {
                uniques.insert(key);
            } else {
                uniques.remove(&key);
            }
        }
        let mut requireds = self.required_properties.write();
        if required {
            requireds.insert(key);
        } else {
            requireds.remove(&key);
        }
    }

    fn is_property_required(&self, label: LabelId, property_key: PropertyKeyId) -> bool {
        self.required_properties
            .read()
            .contains(&(label, property_key))
    }

    fn is_property_unique(&self, label: LabelId, property_key: PropertyKeyId) -> bool {
        self.unique_constraints
            .read()
            .contains(&(label, property_key))
    }
}

// === Errors ===

/// Catalog-related errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CatalogError {
    /// Schema constraints are not enabled.
    SchemaNotEnabled,
    /// The constraint already exists.
    ConstraintAlreadyExists,
    /// A constraint name already designates another constraint.
    ConstraintNameInUse(String),
    /// No constraint with this name exists.
    ConstraintNotFound(String),
    /// The label does not exist.
    LabelNotFound(String),
    /// The property key does not exist.
    PropertyKeyNotFound(String),
    /// The edge type does not exist.
    EdgeTypeNotFound(String),
    /// The index does not exist.
    IndexNotFound(IndexId),
    /// A type with this name already exists.
    TypeAlreadyExists(String),
    /// No type with this name exists.
    TypeNotFound(String),
    /// A schema with this name already exists.
    SchemaAlreadyExists(String),
    /// No schema with this name exists.
    SchemaNotFound(String),
}

impl std::fmt::Display for CatalogError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SchemaNotEnabled => write!(f, "Schema constraints are not enabled"),
            Self::ConstraintAlreadyExists => write!(f, "Constraint already exists"),
            Self::ConstraintNameInUse(name) => write!(
                f,
                "Constraint already exists: the name '{name}' designates another constraint"
            ),
            Self::ConstraintNotFound(name) => write!(f, "Constraint not found: {name}"),
            Self::LabelNotFound(name) => write!(f, "Label not found: {name}"),
            Self::PropertyKeyNotFound(name) => write!(f, "Property key not found: {name}"),
            Self::EdgeTypeNotFound(name) => write!(f, "Edge type not found: {name}"),
            Self::IndexNotFound(id) => write!(f, "Index not found: {id}"),
            Self::TypeAlreadyExists(name) => write!(f, "Type already exists: {name}"),
            Self::TypeNotFound(name) => write!(f, "Type not found: {name}"),
            Self::SchemaAlreadyExists(name) => write!(f, "Schema already exists: {name}"),
            Self::SchemaNotFound(name) => write!(f, "Schema not found: {name}"),
        }
    }
}

impl std::error::Error for CatalogError {}

// === Constraint Validator ===

use suspectes::Entite;
pub(crate) use suspectes::Suspectes;

use obrain_common::types::EdgeId;
use obrain_core::execution::operators::OperatorError;
use obrain_core::execution::operators::{ConstraintValidator, Ecrites};

impl Catalog {
    fn selon_le_type<E>(
        &self,
        name: &str,
        juger: impl FnOnce(&[TypedProperty], &[TypeConstraint]) -> Result<(), E>,
    ) -> Result<(), E> {
        (self.schema.as_ref()).map_or(Ok(()), |schema| schema.selon_le_type(name, juger))
    }
}

/// Validates schema constraints during mutation operations using the Catalog.
///
/// Checks type definitions, NOT NULL constraints, and UNIQUE constraints
/// against registered node/edge type definitions.
pub struct CatalogConstraintValidator {
    catalog: Arc<Catalog>,
    /// Optional graph name for graph-type-bound validation.
    graph_name: Option<String>,
    /// Optional graph store for UNIQUE constraint enforcement via index lookup.
    store: Option<Arc<dyn obrain_core::graph::GraphStoreMut>>,
    /// Où noter ce qu'une mise à jour a mis en défaut, jugé à la fin de l'instruction.
    suspectes: Option<Arc<Suspectes>>,
}

impl CatalogConstraintValidator {
    /// Creates a new validator wrapping the given catalog.
    pub fn new(catalog: Arc<Catalog>) -> Self {
        Self {
            catalog,
            graph_name: None,
            store: None,
            suspectes: None,
        }
    }

    /// Sets the graph name for graph-type-bound validation.
    pub fn with_graph_name(mut self, name: String) -> Self {
        self.graph_name = Some(name);
        self
    }

    /// Checks updates of existing entities when the statement ends, through `suspectes`.
    #[must_use]
    pub(crate) fn avec_suspectes(mut self, suspectes: Arc<Suspectes>) -> Self {
        self.suspectes = Some(suspectes);
        self
    }

    /// Attaches a graph store for UNIQUE constraint enforcement.
    pub fn with_store(mut self, store: Arc<dyn obrain_core::graph::GraphStoreMut>) -> Self {
        self.store = Some(store);
        self
    }
}

impl ConstraintValidator for CatalogConstraintValidator {
    fn surveille_les_mises_a_jour(&self) -> bool {
        self.suspectes.is_some()
            && self
                .catalog
                .schema
                .as_ref()
                .is_some_and(|s| s.a_des_types())
    }

    fn noeud_ecrit(&self, noeud: NodeId, ecrites: Ecrites<'_>) {
        if let (Some(suspectes), Some(store)) = (&self.suspectes, &self.store) {
            suspectes.examiner(&self.catalog, store, Entite::Noeud(noeud), ecrites);
        }
    }

    fn relation_ecrite(&self, relation: EdgeId, ecrites: Ecrites<'_>) {
        if let (Some(suspectes), Some(store)) = (&self.suspectes, &self.store) {
            suspectes.examiner(&self.catalog, store, Entite::Relation(relation), ecrites);
        }
    }

    fn validate_node_property(
        &self,
        labels: &[String],
        key: &str,
        value: &Value,
    ) -> Result<(), OperatorError> {
        for label in labels {
            if let Some(type_def) = self.catalog.resolved_node_type(label)
                && let Some(typed_prop) = type_def.properties.iter().find(|p| p.name == key)
            {
                // Check NOT NULL
                if !typed_prop.nullable && *value == Value::Null {
                    return Err(OperatorError::ConstraintViolation(format!(
                        "property '{key}' on :{label} is NOT NULL, cannot set to null"
                    )));
                }
                // Check type compatibility
                if *value != Value::Null && !typed_prop.data_type.matches(value) {
                    return Err(OperatorError::ConstraintViolation(format!(
                        "property '{key}' on :{label} expects {:?}, got {:?}",
                        typed_prop.data_type, value
                    )));
                }
            }
        }
        Ok(())
    }

    fn validate_node_complete(
        &self,
        labels: &[String],
        properties: &[(String, Value)],
    ) -> Result<(), OperatorError> {
        let prop_names: std::collections::HashSet<&str> =
            properties.iter().map(|(n, _)| n.as_str()).collect();

        for label in labels {
            if let Some(type_def) = self.catalog.resolved_node_type(label) {
                // Check that all NOT NULL properties are present
                for typed_prop in &type_def.properties {
                    if !typed_prop.nullable
                        && typed_prop.default_value.is_none()
                        && !prop_names.contains(typed_prop.name.as_str())
                    {
                        return Err(OperatorError::ConstraintViolation(format!(
                            "missing required property '{}' on :{label}",
                            typed_prop.name
                        )));
                    }
                }
                // Check type-level constraints
                for constraint in &type_def.constraints {
                    match constraint {
                        TypeConstraint::NotNull(prop_name) => {
                            if !prop_names.contains(prop_name.as_str()) {
                                return Err(OperatorError::ConstraintViolation(format!(
                                    "missing required property '{prop_name}' on :{label} (NOT NULL constraint)"
                                )));
                            }
                        }
                        TypeConstraint::PrimaryKey(key_props) => {
                            for pk in key_props {
                                if !prop_names.contains(pk.as_str()) {
                                    return Err(OperatorError::ConstraintViolation(format!(
                                        "missing primary key property '{pk}' on :{label}"
                                    )));
                                }
                            }
                        }
                        TypeConstraint::Check { name, expression } => {
                            match check_eval::evaluate_check(expression, properties) {
                                Ok(true) => {}
                                Ok(false) => {
                                    let constraint_name = name.as_deref().unwrap_or("unnamed");
                                    return Err(OperatorError::ConstraintViolation(format!(
                                        "CHECK constraint '{constraint_name}' violated on :{label}"
                                    )));
                                }
                                Err(err) => {
                                    return Err(OperatorError::ConstraintViolation(format!(
                                        "CHECK constraint evaluation error: {err}"
                                    )));
                                }
                            }
                        }
                        TypeConstraint::Unique(_) => {}
                    }
                }
            }
        }
        Ok(())
    }

    fn check_unique_node_properties(
        &self,
        labels: &[String],
        properties: &[(String, Value)],
        exclude: Option<NodeId>,
    ) -> Result<(), OperatorError> {
        // NULL values are never duplicates: keep only the non-NULL members of
        // the candidate tuple.
        let non_null: Vec<(&str, &Value)> = properties
            .iter()
            .filter(|(_, v)| !matches!(v, Value::Null))
            .map(|(k, v)| (k.as_str(), v))
            .collect();

        for label in labels {
            if let Some(type_def) = self.catalog.resolved_node_type(label) {
                for constraint in &type_def.constraints {
                    let props: &[String] = match constraint {
                        TypeConstraint::Unique(props) | TypeConstraint::PrimaryKey(props) => props,
                        _ => continue,
                    };
                    // A UNIQUE/PK constraint binds the WHOLE tuple: it only
                    // collides when every constrained property is present
                    // (non-NULL) in the candidate node. A missing/NULL member
                    // means the tuple cannot be a duplicate.
                    let mut conditions: Vec<(&str, Value)> = Vec::with_capacity(props.len());
                    let mut complete = true;
                    for p in props {
                        match non_null.iter().find(|(k, _)| *k == p.as_str()) {
                            Some((_, v)) => conditions.push((p.as_str(), (*v).clone())),
                            None => {
                                complete = false;
                                break;
                            }
                        }
                    }
                    if !complete {
                        continue;
                    }
                    if let Some(ref store) = self.store {
                        // The lookup is the store's COMPLETE one for this label:
                        // it uses an index only where the index provably holds
                        // every language-equal carrier, and scans the label
                        // otherwise (a uniqueness check that misses a carrier
                        // accepts a duplicate).
                        let autrui = store.attente_d_autrui();
                        let existing = store.find_nodes_by_properties_for_label(label, &conditions);
                        for node_id in existing {
                            // A node being updated is not its own duplicate.
                            if exclude == Some(node_id) {
                                continue;
                            }
                            if store.node_has_label(node_id, label) == Some(true) {
                                let tuple: Vec<String> =
                                    conditions.iter().map(|(_, v)| format!("{v}")).collect();
                                return Err(OperatorError::ConstraintViolation(format!(
                                    "UNIQUE constraint violation: properties {} \
                                     already exist on :{label} with value ({}) \
                                     (node {})",
                                    props.join(", "),
                                    tuple.join(", "),
                                    node_id.0
                                )));
                            }
                        }
                        // Le tuple est libre pour cette session, mais une autre
                        // transaction est en train de le poser (obrain#532) : elle
                        // peut encore l'annuler, c'est donc un conflit, que la
                        // validation automatique rejoue, et non une violation.
                        if let Some(brut) = autrui {
                            for node_id in
                                brut.find_nodes_by_properties_for_label(label, &conditions)
                            {
                                if exclude != Some(node_id)
                                    && brut.node_has_label(node_id, label) == Some(true)
                                {
                                    return Err(OperatorError::WriteConflict(format!(
                                        "UNIQUE {} on :{label}: node {}",
                                        props.join(", "),
                                        node_id.0
                                    )));
                                }
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn unique_constrained_properties(&self, labels: &[String]) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for label in labels {
            let Some(type_def) = self.catalog.resolved_node_type(label) else {
                continue;
            };
            for constraint in &type_def.constraints {
                if let TypeConstraint::Unique(props) | TypeConstraint::PrimaryKey(props) =
                    constraint
                {
                    for p in props {
                        if !out.contains(p) {
                            out.push(p.clone());
                        }
                    }
                }
            }
        }
        out
    }

    fn validate_edge_property(
        &self,
        edge_type: &str,
        key: &str,
        value: &Value,
    ) -> Result<(), OperatorError> {
        if let Some(type_def) = self.catalog.get_edge_type_def(edge_type)
            && let Some(typed_prop) = type_def.properties.iter().find(|p| p.name == key)
        {
            // Check NOT NULL
            if !typed_prop.nullable && *value == Value::Null {
                return Err(OperatorError::ConstraintViolation(format!(
                    "property '{key}' on :{edge_type} is NOT NULL, cannot set to null"
                )));
            }
            // Check type compatibility
            if *value != Value::Null && !typed_prop.data_type.matches(value) {
                return Err(OperatorError::ConstraintViolation(format!(
                    "property '{key}' on :{edge_type} expects {:?}, got {:?}",
                    typed_prop.data_type, value
                )));
            }
        }
        Ok(())
    }

    fn validate_edge_complete(
        &self,
        edge_type: &str,
        properties: &[(String, Value)],
    ) -> Result<(), OperatorError> {
        if let Some(type_def) = self.catalog.get_edge_type_def(edge_type) {
            let prop_names: std::collections::HashSet<&str> =
                properties.iter().map(|(n, _)| n.as_str()).collect();

            for typed_prop in &type_def.properties {
                if !typed_prop.nullable
                    && typed_prop.default_value.is_none()
                    && !prop_names.contains(typed_prop.name.as_str())
                {
                    return Err(OperatorError::ConstraintViolation(format!(
                        "missing required property '{}' on :{edge_type}",
                        typed_prop.name
                    )));
                }
            }

            for constraint in &type_def.constraints {
                if let TypeConstraint::Check { name, expression } = constraint {
                    match check_eval::evaluate_check(expression, properties) {
                        Ok(true) => {}
                        Ok(false) => {
                            let constraint_name = name.as_deref().unwrap_or("unnamed");
                            return Err(OperatorError::ConstraintViolation(format!(
                                "CHECK constraint '{constraint_name}' violated on :{edge_type}"
                            )));
                        }
                        Err(err) => {
                            return Err(OperatorError::ConstraintViolation(format!(
                                "CHECK constraint evaluation error: {err}"
                            )));
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn validate_node_labels_allowed(&self, labels: &[String]) -> Result<(), OperatorError> {
        let Some(ref graph_name) = self.graph_name else {
            return Ok(());
        };
        let Some(type_name) = self.catalog.get_graph_type_binding(graph_name) else {
            return Ok(());
        };
        let Some(gt) = self
            .catalog
            .schema()
            .and_then(|s| s.get_graph_type(&type_name))
        else {
            return Ok(());
        };
        if !gt.open && !gt.allowed_node_types.is_empty() {
            let allowed = labels
                .iter()
                .any(|l| gt.allowed_node_types.iter().any(|a| a == l));
            if !allowed {
                return Err(OperatorError::ConstraintViolation(format!(
                    "node labels {labels:?} are not allowed by graph type '{}'",
                    gt.name
                )));
            }
        }
        Ok(())
    }

    fn validate_edge_type_allowed(&self, edge_type: &str) -> Result<(), OperatorError> {
        let Some(ref graph_name) = self.graph_name else {
            return Ok(());
        };
        let Some(type_name) = self.catalog.get_graph_type_binding(graph_name) else {
            return Ok(());
        };
        let Some(gt) = self
            .catalog
            .schema()
            .and_then(|s| s.get_graph_type(&type_name))
        else {
            return Ok(());
        };
        if !gt.open && !gt.allowed_edge_types.is_empty() {
            let allowed = gt.allowed_edge_types.iter().any(|a| a == edge_type);
            if !allowed {
                return Err(OperatorError::ConstraintViolation(format!(
                    "edge type '{edge_type}' is not allowed by graph type '{}'",
                    gt.name
                )));
            }
        }
        Ok(())
    }

    fn validate_edge_endpoints(
        &self,
        edge_type: &str,
        source_labels: &[String],
        target_labels: &[String],
    ) -> Result<(), OperatorError> {
        let Some(type_def) = self.catalog.get_edge_type_def(edge_type) else {
            return Ok(());
        };
        if !type_def.source_node_types.is_empty() {
            let source_ok = source_labels
                .iter()
                .any(|l| type_def.source_node_types.iter().any(|s| s == l));
            if !source_ok {
                return Err(OperatorError::ConstraintViolation(format!(
                    "source node labels {source_labels:?} are not allowed for edge type '{edge_type}', \
                     expected one of {:?}",
                    type_def.source_node_types
                )));
            }
        }
        if !type_def.target_node_types.is_empty() {
            let target_ok = target_labels
                .iter()
                .any(|l| type_def.target_node_types.iter().any(|t| t == l));
            if !target_ok {
                return Err(OperatorError::ConstraintViolation(format!(
                    "target node labels {target_labels:?} are not allowed for edge type '{edge_type}', \
                     expected one of {:?}",
                    type_def.target_node_types
                )));
            }
        }
        Ok(())
    }

    fn inject_defaults(&self, labels: &[String], properties: &mut Vec<(String, Value)>) {
        for label in labels {
            if let Some(type_def) = self.catalog.resolved_node_type(label) {
                for typed_prop in &type_def.properties {
                    if let Some(ref default) = typed_prop.default_value {
                        let already_set = properties.iter().any(|(n, _)| n == &typed_prop.name);
                        if !already_set {
                            properties.push((typed_prop.name.clone(), default.clone()));
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn test_catalog_labels() {
        let catalog = Catalog::new();

        // Get or create labels
        let person_id = catalog.get_or_create_label("Person");
        let company_id = catalog.get_or_create_label("Company");

        // IDs should be different
        assert_ne!(person_id, company_id);

        // Getting the same label should return the same ID
        assert_eq!(catalog.get_or_create_label("Person"), person_id);

        // Should be able to look up by name
        assert_eq!(catalog.get_label_id("Person"), Some(person_id));
        assert_eq!(catalog.get_label_id("Company"), Some(company_id));
        assert_eq!(catalog.get_label_id("Unknown"), None);

        // Should be able to look up by ID
        assert_eq!(catalog.get_label_name(person_id).as_deref(), Some("Person"));
        assert_eq!(
            catalog.get_label_name(company_id).as_deref(),
            Some("Company")
        );

        // Count should be correct
        assert_eq!(catalog.label_count(), 2);
    }

    #[test]
    fn test_catalog_property_keys() {
        let catalog = Catalog::new();

        let name_id = catalog.get_or_create_property_key("name");
        let age_id = catalog.get_or_create_property_key("age");

        assert_ne!(name_id, age_id);
        assert_eq!(catalog.get_or_create_property_key("name"), name_id);
        assert_eq!(catalog.get_property_key_id("name"), Some(name_id));
        assert_eq!(
            catalog.get_property_key_name(name_id).as_deref(),
            Some("name")
        );
        assert_eq!(catalog.property_key_count(), 2);
    }

    #[test]
    fn test_catalog_edge_types() {
        let catalog = Catalog::new();

        let knows_id = catalog.get_or_create_edge_type("KNOWS");
        let works_at_id = catalog.get_or_create_edge_type("WORKS_AT");

        assert_ne!(knows_id, works_at_id);
        assert_eq!(catalog.get_or_create_edge_type("KNOWS"), knows_id);
        assert_eq!(catalog.get_edge_type_id("KNOWS"), Some(knows_id));
        assert_eq!(
            catalog.get_edge_type_name(knows_id).as_deref(),
            Some("KNOWS")
        );
        assert_eq!(catalog.edge_type_count(), 2);
    }

    #[test]
    fn test_catalog_indexes() {
        let catalog = Catalog::new();

        let person_id = catalog.get_or_create_label("Person");
        let name_id = catalog.get_or_create_property_key("name");
        let age_id = catalog.get_or_create_property_key("age");

        // Create indexes
        let idx1 = catalog.create_index(person_id, name_id, IndexType::Hash);
        let idx2 = catalog.create_index(person_id, age_id, IndexType::BTree);

        assert_ne!(idx1, idx2);
        assert_eq!(catalog.index_count(), 2);

        // Look up by label
        let label_indexes = catalog.indexes_for_label(person_id);
        assert_eq!(label_indexes.len(), 2);
        assert!(label_indexes.contains(&idx1));
        assert!(label_indexes.contains(&idx2));

        // Look up by label and property
        let name_indexes = catalog.indexes_for_label_property(person_id, name_id);
        assert_eq!(name_indexes.len(), 1);
        assert_eq!(name_indexes[0], idx1);

        // Get definition
        let def = catalog.get_index(idx1).unwrap();
        assert_eq!(def.label, person_id);
        assert_eq!(def.property_key, name_id);
        assert_eq!(def.index_type, IndexType::Hash);

        // Drop index
        assert!(catalog.drop_index(idx1));
        assert_eq!(catalog.index_count(), 1);
        assert!(catalog.get_index(idx1).is_none());
        assert_eq!(catalog.indexes_for_label(person_id).len(), 1);
    }

    #[test]
    fn test_catalog_schema_constraints() {
        let catalog = Catalog::with_schema();

        let person_id = catalog.get_or_create_label("Person");
        let email_id = catalog.get_or_create_property_key("email");
        let name_id = catalog.get_or_create_property_key("name");

        // Add constraints
        assert!(catalog.add_unique_constraint(person_id, email_id).is_ok());
        assert!(catalog.add_required_property(person_id, name_id).is_ok());

        // Check constraints
        assert!(catalog.is_property_unique(person_id, email_id));
        assert!(!catalog.is_property_unique(person_id, name_id));
        assert!(catalog.is_property_required(person_id, name_id));
        assert!(!catalog.is_property_required(person_id, email_id));

        // Duplicate constraint should fail
        assert_eq!(
            catalog.add_unique_constraint(person_id, email_id),
            Err(CatalogError::ConstraintAlreadyExists)
        );
    }

    #[test]
    fn test_catalog_schema_always_enabled() {
        // Catalog::new() always enables schema
        let catalog = Catalog::new();
        assert!(catalog.has_schema());

        let person_id = catalog.get_or_create_label("Person");
        let email_id = catalog.get_or_create_property_key("email");

        // Should succeed with schema enabled
        assert_eq!(catalog.add_unique_constraint(person_id, email_id), Ok(()));
    }

    // === Additional tests for comprehensive coverage ===

    #[test]
    fn test_catalog_default() {
        let catalog = Catalog::default();
        assert!(catalog.has_schema());
        assert_eq!(catalog.label_count(), 0);
        assert_eq!(catalog.property_key_count(), 0);
        assert_eq!(catalog.edge_type_count(), 0);
        assert_eq!(catalog.index_count(), 0);
    }

    #[test]
    fn test_catalog_all_labels() {
        let catalog = Catalog::new();

        catalog.get_or_create_label("Person");
        catalog.get_or_create_label("Company");
        catalog.get_or_create_label("Product");

        let all = catalog.all_labels();
        assert_eq!(all.len(), 3);
        assert!(all.iter().any(|l| l.as_ref() == "Person"));
        assert!(all.iter().any(|l| l.as_ref() == "Company"));
        assert!(all.iter().any(|l| l.as_ref() == "Product"));
    }

    #[test]
    fn test_catalog_all_property_keys() {
        let catalog = Catalog::new();

        catalog.get_or_create_property_key("name");
        catalog.get_or_create_property_key("age");
        catalog.get_or_create_property_key("email");

        let all = catalog.all_property_keys();
        assert_eq!(all.len(), 3);
        assert!(all.iter().any(|k| k.as_ref() == "name"));
        assert!(all.iter().any(|k| k.as_ref() == "age"));
        assert!(all.iter().any(|k| k.as_ref() == "email"));
    }

    #[test]
    fn test_catalog_all_edge_types() {
        let catalog = Catalog::new();

        catalog.get_or_create_edge_type("KNOWS");
        catalog.get_or_create_edge_type("WORKS_AT");
        catalog.get_or_create_edge_type("LIVES_IN");

        let all = catalog.all_edge_types();
        assert_eq!(all.len(), 3);
        assert!(all.iter().any(|t| t.as_ref() == "KNOWS"));
        assert!(all.iter().any(|t| t.as_ref() == "WORKS_AT"));
        assert!(all.iter().any(|t| t.as_ref() == "LIVES_IN"));
    }

    #[test]
    fn test_catalog_invalid_id_lookup() {
        let catalog = Catalog::new();

        // Create one label to ensure IDs are allocated
        let _ = catalog.get_or_create_label("Person");

        // Try to look up non-existent IDs
        let invalid_label = LabelId::new(999);
        let invalid_property = PropertyKeyId::new(999);
        let invalid_edge_type = EdgeTypeId::new(999);
        let invalid_index = IndexId::new(999);

        assert!(catalog.get_label_name(invalid_label).is_none());
        assert!(catalog.get_property_key_name(invalid_property).is_none());
        assert!(catalog.get_edge_type_name(invalid_edge_type).is_none());
        assert!(catalog.get_index(invalid_index).is_none());
    }

    #[test]
    fn test_catalog_drop_nonexistent_index() {
        let catalog = Catalog::new();
        let invalid_index = IndexId::new(999);
        assert!(!catalog.drop_index(invalid_index));
    }

    #[test]
    fn test_catalog_indexes_for_nonexistent_label() {
        let catalog = Catalog::new();
        let invalid_label = LabelId::new(999);
        let invalid_property = PropertyKeyId::new(999);

        assert!(
            catalog.indexes_for_label(invalid_label).is_empty(),
            "résultat attendu vide"
        );
        assert!(
            catalog
                .indexes_for_label_property(invalid_label, invalid_property)
                .is_empty(),
            "résultat attendu"
        );
    }

    #[test]
    fn test_catalog_multiple_indexes_same_property() {
        let catalog = Catalog::new();

        let person_id = catalog.get_or_create_label("Person");
        let name_id = catalog.get_or_create_property_key("name");

        // Create multiple indexes on the same property with different types
        let hash_idx = catalog.create_index(person_id, name_id, IndexType::Hash);
        let btree_idx = catalog.create_index(person_id, name_id, IndexType::BTree);
        let fulltext_idx = catalog.create_index(person_id, name_id, IndexType::FullText);

        assert_eq!(catalog.index_count(), 3);

        let indexes = catalog.indexes_for_label_property(person_id, name_id);
        assert_eq!(indexes.len(), 3);
        assert!(indexes.contains(&hash_idx));
        assert!(indexes.contains(&btree_idx));
        assert!(indexes.contains(&fulltext_idx));

        // Verify each has the correct type
        assert_eq!(
            catalog.get_index(hash_idx).unwrap().index_type,
            IndexType::Hash
        );
        assert_eq!(
            catalog.get_index(btree_idx).unwrap().index_type,
            IndexType::BTree
        );
        assert_eq!(
            catalog.get_index(fulltext_idx).unwrap().index_type,
            IndexType::FullText
        );
    }

    #[test]
    fn test_catalog_schema_required_property_duplicate() {
        let catalog = Catalog::with_schema();

        let person_id = catalog.get_or_create_label("Person");
        let name_id = catalog.get_or_create_property_key("name");

        // First should succeed
        assert!(catalog.add_required_property(person_id, name_id).is_ok());

        // Duplicate should fail
        assert_eq!(
            catalog.add_required_property(person_id, name_id),
            Err(CatalogError::ConstraintAlreadyExists)
        );
    }

    #[test]
    fn test_catalog_schema_check_without_constraints() {
        let catalog = Catalog::new();

        let person_id = catalog.get_or_create_label("Person");
        let name_id = catalog.get_or_create_property_key("name");

        // Without schema enabled, these should return false
        assert!(!catalog.is_property_unique(person_id, name_id));
        assert!(!catalog.is_property_required(person_id, name_id));
    }

    #[test]
    fn test_catalog_has_schema() {
        // Both new() and with_schema() enable schema by default
        let catalog = Catalog::new();
        assert!(catalog.has_schema());

        let with_schema = Catalog::with_schema();
        assert!(with_schema.has_schema());
    }

    #[test]
    fn test_catalog_error_display() {
        assert_eq!(
            CatalogError::SchemaNotEnabled.to_string(),
            "Schema constraints are not enabled"
        );
        assert_eq!(
            CatalogError::ConstraintAlreadyExists.to_string(),
            "Constraint already exists"
        );
        assert_eq!(
            CatalogError::LabelNotFound("Person".to_string()).to_string(),
            "Label not found: Person"
        );
        assert_eq!(
            CatalogError::PropertyKeyNotFound("name".to_string()).to_string(),
            "Property key not found: name"
        );
        assert_eq!(
            CatalogError::EdgeTypeNotFound("KNOWS".to_string()).to_string(),
            "Edge type not found: KNOWS"
        );
        let idx = IndexId::new(42);
        assert!(CatalogError::IndexNotFound(idx).to_string().contains("42"));
    }

    #[test]
    fn test_catalog_concurrent_label_creation() {
        use std::sync::Arc;

        let catalog = Arc::new(Catalog::new());
        let mut handles = vec![];

        // Spawn multiple threads trying to create the same labels
        for i in 0..10 {
            let catalog = Arc::clone(&catalog);
            handles.push(thread::spawn(move || {
                let label_name = format!("Label{}", i % 3); // Only 3 unique labels
                catalog.get_or_create_label(&label_name)
            }));
        }

        let mut ids: Vec<LabelId> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        ids.sort_by_key(|id| id.as_u32());
        ids.dedup();

        // Should only have 3 unique label IDs
        assert_eq!(ids.len(), 3);
        assert_eq!(catalog.label_count(), 3);
    }

    #[test]
    fn test_catalog_concurrent_property_key_creation() {
        use std::sync::Arc;

        let catalog = Arc::new(Catalog::new());
        let mut handles = vec![];

        for i in 0..10 {
            let catalog = Arc::clone(&catalog);
            handles.push(thread::spawn(move || {
                let key_name = format!("key{}", i % 4);
                catalog.get_or_create_property_key(&key_name)
            }));
        }

        let mut ids: Vec<PropertyKeyId> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        ids.sort_by_key(|id| id.as_u32());
        ids.dedup();

        assert_eq!(ids.len(), 4);
        assert_eq!(catalog.property_key_count(), 4);
    }

    #[test]
    fn test_catalog_concurrent_index_operations() {
        use std::sync::Arc;

        let catalog = Arc::new(Catalog::new());
        let label = catalog.get_or_create_label("Node");

        let mut handles = vec![];

        // Create indexes concurrently
        for i in 0..5 {
            let catalog = Arc::clone(&catalog);
            handles.push(thread::spawn(move || {
                let prop = PropertyKeyId::new(i);
                catalog.create_index(label, prop, IndexType::Hash)
            }));
        }

        let ids: Vec<IndexId> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert_eq!(ids.len(), 5);
        assert_eq!(catalog.index_count(), 5);
    }

    #[test]
    fn test_catalog_special_characters_in_names() {
        let catalog = Catalog::new();

        // Test with various special characters
        let label1 = catalog.get_or_create_label("Label With Spaces");
        let label2 = catalog.get_or_create_label("Label-With-Dashes");
        let label3 = catalog.get_or_create_label("Label_With_Underscores");
        let label4 = catalog.get_or_create_label("LabelWithUnicode\u{00E9}");

        assert_ne!(label1, label2);
        assert_ne!(label2, label3);
        assert_ne!(label3, label4);

        assert_eq!(
            catalog.get_label_name(label1).as_deref(),
            Some("Label With Spaces")
        );
        assert_eq!(
            catalog.get_label_name(label4).as_deref(),
            Some("LabelWithUnicode\u{00E9}")
        );
    }

    #[test]
    fn test_catalog_empty_names() {
        let catalog = Catalog::new();

        // Empty names should be valid (edge case)
        let empty_label = catalog.get_or_create_label("");
        let empty_prop = catalog.get_or_create_property_key("");
        let empty_edge = catalog.get_or_create_edge_type("");

        assert_eq!(catalog.get_label_name(empty_label).as_deref(), Some(""));
        assert_eq!(
            catalog.get_property_key_name(empty_prop).as_deref(),
            Some("")
        );
        assert_eq!(catalog.get_edge_type_name(empty_edge).as_deref(), Some(""));

        // Calling again should return same ID
        assert_eq!(catalog.get_or_create_label(""), empty_label);
    }

    #[test]
    fn test_catalog_large_number_of_entries() {
        let catalog = Catalog::new();

        // Create many labels
        for i in 0..1000 {
            catalog.get_or_create_label(&format!("Label{}", i));
        }

        assert_eq!(catalog.label_count(), 1000);

        // Verify we can retrieve them all
        let all = catalog.all_labels();
        assert_eq!(all.len(), 1000);

        // Verify a specific one
        let id = catalog.get_label_id("Label500").unwrap();
        assert_eq!(catalog.get_label_name(id).as_deref(), Some("Label500"));
    }

    #[test]
    fn test_index_definition_debug() {
        let def = IndexDefinition {
            id: IndexId::new(1),
            label: LabelId::new(2),
            property_key: PropertyKeyId::new(3),
            index_type: IndexType::Hash,
        };

        // Should be able to debug print
        let debug_str = format!("{:?}", def);
        assert!(debug_str.contains("IndexDefinition"));
        assert!(debug_str.contains("Hash"));
    }

    #[test]
    fn test_index_type_equality() {
        assert_eq!(IndexType::Hash, IndexType::Hash);
        assert_ne!(IndexType::Hash, IndexType::BTree);
        assert_ne!(IndexType::BTree, IndexType::FullText);

        // Clone
        let t = IndexType::Hash;
        let t2 = t;
        assert_eq!(t, t2);
    }

    #[test]
    fn test_catalog_error_equality() {
        assert_eq!(
            CatalogError::SchemaNotEnabled,
            CatalogError::SchemaNotEnabled
        );
        assert_eq!(
            CatalogError::ConstraintAlreadyExists,
            CatalogError::ConstraintAlreadyExists
        );
        assert_eq!(
            CatalogError::LabelNotFound("X".to_string()),
            CatalogError::LabelNotFound("X".to_string())
        );
        assert_ne!(
            CatalogError::LabelNotFound("X".to_string()),
            CatalogError::LabelNotFound("Y".to_string())
        );
    }

    /// Le nom par défaut est une fonction de la contrainte seule : le même à la
    /// création et à la réparation d'une définition sans noms, quel que soit
    /// l'ordre des contraintes (ou le mot-clé `EXISTS`/`NOT NULL` employé).
    #[test]
    fn noms_par_defaut_deterministes_creation_et_reparation() {
        let contraintes = vec![
            TypeConstraint::NotNull("b".into()),
            TypeConstraint::Unique(vec!["a".into(), "b".into()]),
            TypeConstraint::NotNull("a".into()),
        ];
        // Réparation : définition sans noms, dans deux ordres.
        let reparer = |cs: Vec<TypeConstraint>| {
            let mut def = NodeTypeDefinition {
                name: "T".into(),
                properties: Vec::new(),
                constraints: cs,
                constraint_names: Vec::new(),
                parent_types: Vec::new(),
                implicit: false,
            };
            def.normalize_constraints();
            let mut v: Vec<(String, TypeConstraint)> = def
                .constraint_names
                .into_iter()
                .map(|n| (n.name, n.constraint))
                .collect();
            v.sort_by(|a, b| a.0.cmp(&b.0));
            v
        };
        let mut inverse = contraintes.clone();
        inverse.reverse();
        assert_eq!(reparer(contraintes.clone()), reparer(inverse));

        // Création sans nom : mêmes noms que la réparation.
        let schema = SchemaCatalog::new();
        for c in &contraintes {
            schema
                .declare_constraint("T", None, vec![c.clone()])
                .unwrap();
        }
        let mut crees: Vec<(String, TypeConstraint)> = schema
            .get_node_type("T")
            .unwrap()
            .constraint_names
            .into_iter()
            .map(|n| (n.name, n.constraint))
            .collect();
        crees.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(crees, reparer(contraintes));
        assert_eq!(crees[0].0, "T_not_null_a");

        // Une colonne contenant `_` rend la jointure ambiguë : `UNIQUE (a, b)`
        // et `UNIQUE (a_b)` reçoivent des noms DISTINCTS, quel que soit l'ordre
        // de déclaration.
        let ab = TypeConstraint::Unique(vec!["a".into(), "b".into()]);
        let a_b = TypeConstraint::Unique(vec!["a_b".into()]);
        let noms = |premier: &TypeConstraint, second: &TypeConstraint| {
            let schema = SchemaCatalog::new();
            schema
                .declare_constraint("T", None, vec![premier.clone()])
                .unwrap();
            schema
                .declare_constraint("T", None, vec![second.clone()])
                .unwrap();
            let def = schema.get_node_type("T").unwrap();
            (
                def.constraint_name(&ab).unwrap().to_string(),
                def.constraint_name(&a_b).unwrap().to_string(),
            )
        };
        let (n_ab, n_a_b) = noms(&ab, &a_b);
        assert_ne!(n_ab, n_a_b);
        assert_eq!(n_ab, "T_unique_a_b");
        assert_eq!(noms(&a_b, &ab), (n_ab, n_a_b), "indépendant de l'ordre");
    }
}

/// Tests de couverture du schéma du catalogue : types de graphe, espaces de
/// noms, définitions de types de nœuds et d'arêtes (héritage compris),
/// contraintes nommées, `alter_*`, procédures, liaisons de type de graphe,
/// `PropertyDataType`, `TypeConstraint`, et le validateur de contraintes sans
/// store. Tout est en mémoire. Les branches `SchemaNotEnabled` ne sont pas
/// exercées : `Catalog::new()` crée toujours un `SchemaCatalog`.
#[cfg(test)]
mod tests_couverture_catalog {
    use super::*;

    fn prop(name: &str, data_type: PropertyDataType, nullable: bool) -> TypedProperty {
        TypedProperty {
            name: name.into(),
            data_type,
            nullable,
            default_value: None,
        }
    }

    fn node_type(
        name: &str,
        properties: Vec<TypedProperty>,
        parents: &[&str],
    ) -> NodeTypeDefinition {
        NodeTypeDefinition {
            name: name.into(),
            properties,
            constraints: vec![],
            constraint_names: vec![],
            implicit: false,
            parent_types: parents.iter().map(|p| (*p).to_string()).collect(),
        }
    }

    fn edge_type(name: &str, properties: Vec<TypedProperty>) -> EdgeTypeDefinition {
        EdgeTypeDefinition {
            name: name.into(),
            properties,
            constraints: vec![],
            source_node_types: vec![],
            target_node_types: vec![],
        }
    }

    fn graph_type(name: &str) -> GraphTypeDefinition {
        GraphTypeDefinition {
            name: name.into(),
            allowed_node_types: vec![],
            allowed_edge_types: vec![],
            open: false,
        }
    }

    fn procedure(name: &str) -> ProcedureDefinition {
        ProcedureDefinition {
            name: name.into(),
            params: vec![("x".into(), "INT".into())],
            returns: vec![],
            body: "RETURN 1".into(),
        }
    }

    fn s(v: &str) -> Value {
        Value::String(v.into())
    }

    // --- types de graphe ---

    #[test]
    fn types_de_graphe_enregistrement_lecture_suppression() {
        let catalog = Catalog::new();
        assert_eq!(catalog.all_graph_type_names().len(), 0);
        assert_eq!(catalog.register_graph_type(graph_type("Social")), Ok(()));
        assert_eq!(
            catalog.register_graph_type(graph_type("Social")),
            Err(CatalogError::TypeAlreadyExists("Social".into()))
        );
        assert_eq!(catalog.all_graph_type_names(), vec!["Social".to_string()]);
        assert_eq!(catalog.all_graph_type_defs().len(), 1);
        assert!(catalog.get_graph_type_def("Social").is_some());
        assert!(catalog.get_graph_type_def("Autre").is_none());
        assert_eq!(catalog.drop_graph_type("Social"), Ok(()));
        assert_eq!(
            catalog.drop_graph_type("Social"),
            Err(CatalogError::TypeNotFound("Social".into()))
        );
        assert_eq!(catalog.all_graph_type_defs().len(), 0);
    }

    #[test]
    fn types_de_graphe_alter_noeuds_et_aretes_autorises() {
        let catalog = Catalog::new();
        catalog.register_graph_type(graph_type("G")).unwrap();
        assert_eq!(
            catalog.alter_graph_type_add_node_type("G", "Person".into()),
            Ok(())
        );
        assert_eq!(
            catalog.alter_graph_type_add_node_type("G", "Person".into()),
            Ok(())
        );
        assert_eq!(
            catalog.alter_graph_type_add_edge_type("G", "KNOWS".into()),
            Ok(())
        );
        assert_eq!(
            catalog.alter_graph_type_add_edge_type("G", "KNOWS".into()),
            Ok(())
        );
        let def = catalog.get_graph_type_def("G").unwrap();
        assert_eq!(
            def.allowed_node_types,
            vec!["Person".to_string()],
            "ajout idempotent"
        );
        assert_eq!(def.allowed_edge_types, vec!["KNOWS".to_string()]);

        assert_eq!(
            catalog.alter_graph_type_drop_node_type("G", "Person"),
            Ok(())
        );
        assert_eq!(
            catalog.alter_graph_type_drop_edge_type("G", "KNOWS"),
            Ok(())
        );
        let def = catalog.get_graph_type_def("G").unwrap();
        assert_eq!(def.allowed_node_types.len(), 0);
        assert_eq!(def.allowed_edge_types.len(), 0);

        let absent = Err(CatalogError::TypeNotFound("X".into()));
        assert_eq!(
            catalog.alter_graph_type_add_node_type("X", "P".into()),
            absent.clone()
        );
        assert_eq!(
            catalog.alter_graph_type_drop_node_type("X", "P"),
            absent.clone()
        );
        assert_eq!(
            catalog.alter_graph_type_add_edge_type("X", "E".into()),
            absent.clone()
        );
        assert_eq!(catalog.alter_graph_type_drop_edge_type("X", "E"), absent);
    }

    #[test]
    fn liaison_d_un_graphe_a_un_type_de_graphe() {
        let catalog = Catalog::new();
        assert_eq!(
            catalog.bind_graph_type("g1", "Inconnu".into()),
            Err(CatalogError::TypeNotFound("Inconnu".into()))
        );
        catalog.register_graph_type(graph_type("Social")).unwrap();
        assert_eq!(catalog.bind_graph_type("g1", "Social".into()), Ok(()));
        assert_eq!(
            catalog.get_graph_type_binding("g1"),
            Some("Social".to_string())
        );
        assert_eq!(catalog.get_graph_type_binding("g2"), None);
        assert_eq!(
            catalog.all_graph_type_bindings(),
            vec![("g1".to_string(), "Social".to_string())]
        );
    }

    // --- espaces de noms ---

    #[test]
    fn espaces_de_noms_du_schema() {
        let catalog = Catalog::new();
        assert!(!catalog.schema_exists("app"));
        assert_eq!(catalog.schema_names().len(), 0);
        assert_eq!(catalog.register_schema_namespace("app".into()), Ok(()));
        assert_eq!(
            catalog.register_schema_namespace("app".into()),
            Err(CatalogError::SchemaAlreadyExists("app".into()))
        );
        assert!(catalog.schema_exists("app"));
        assert_eq!(catalog.schema_names(), vec!["app".to_string()]);
        assert_eq!(catalog.drop_schema_namespace("app"), Ok(()));
        assert_eq!(
            catalog.drop_schema_namespace("app"),
            Err(CatalogError::SchemaNotFound("app".into()))
        );
        assert!(!catalog.schema_exists("app"));
    }

    // --- définitions de types de nœuds ---

    #[test]
    fn types_de_noeuds_enregistrement_remplacement_suppression() {
        let catalog = Catalog::new();
        let personne = node_type(
            "Person",
            vec![prop("name", PropertyDataType::String, false)],
            &[],
        );
        assert_eq!(catalog.register_node_type(personne.clone()), Ok(()));
        assert_eq!(
            catalog.register_node_type(personne),
            Err(CatalogError::TypeAlreadyExists("Person".into()))
        );
        assert_eq!(catalog.get_node_type("Person").unwrap().properties.len(), 1);

        catalog.register_or_replace_node_type(node_type("Person", vec![], &[]));
        assert!(
            catalog
                .get_node_type("Person")
                .unwrap()
                .properties
                .is_empty()
        );

        assert_eq!(catalog.all_node_type_names(), vec!["Person".to_string()]);
        assert_eq!(catalog.all_node_type_defs().len(), 1);
        assert_eq!(catalog.drop_node_type("Person"), Ok(()));
        assert_eq!(
            catalog.drop_node_type("Person"),
            Err(CatalogError::TypeNotFound("Person".into()))
        );
        assert!(catalog.get_node_type("Person").is_none());
        assert!(catalog.resolved_node_type("Person").is_none());
    }

    #[test]
    fn type_resolu_herite_des_parents_et_surcharge_leurs_proprietes() {
        let catalog = Catalog::new();
        let mut base = node_type(
            "Base",
            vec![
                prop("id", PropertyDataType::Int64, false),
                prop("name", PropertyDataType::String, true),
            ],
            &[],
        );
        base.constraints.push(TypeConstraint::NotNull("id".into()));
        catalog.register_node_type(base).unwrap();
        let mut enfant = node_type(
            "Enfant",
            vec![prop("name", PropertyDataType::String, false)],
            &["Base", "Inexistant"],
        );
        enfant
            .constraints
            .push(TypeConstraint::Unique(vec!["name".into()]));
        catalog.register_node_type(enfant).unwrap();

        let resolu = catalog.resolved_node_type("Enfant").expect("type résolu");
        assert_eq!(resolu.name, "Enfant");
        let noms: Vec<&str> = resolu.properties.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(noms, vec!["id", "name"], "parent d'abord, puis l'enfant");
        let name = resolu.properties.iter().find(|p| p.name == "name").unwrap();
        assert!(
            !name.nullable,
            "la propriété de l'enfant surcharge celle du parent"
        );
        assert_eq!(
            resolu.constraints.len(),
            2,
            "les contraintes s'additionnent"
        );
        assert_eq!(
            resolu.parent_types,
            vec!["Base".to_string(), "Inexistant".to_string()]
        );

        let sans_parent = catalog.resolved_node_type("Base").unwrap();
        assert_eq!(sans_parent.properties.len(), 2);
    }

    #[test]
    fn type_resolu_tolere_un_cycle_de_parents() {
        let catalog = Catalog::new();
        catalog
            .register_node_type(node_type(
                "A",
                vec![prop("a", PropertyDataType::Any, true)],
                &["B"],
            ))
            .unwrap();
        catalog
            .register_node_type(node_type(
                "B",
                vec![prop("b", PropertyDataType::Any, true)],
                &["A"],
            ))
            .unwrap();
        let resolu = catalog
            .resolved_node_type("A")
            .expect("pas de boucle infinie");
        let noms: Vec<&str> = resolu.properties.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(noms, vec!["b", "a"]);
    }

    // --- définitions de types d'arêtes ---

    #[test]
    fn types_d_aretes_enregistrement_remplacement_suppression() {
        let catalog = Catalog::new();
        let knows = edge_type("KNOWS", vec![prop("since", PropertyDataType::Date, true)]);
        assert_eq!(catalog.register_edge_type_def(knows.clone()), Ok(()));
        assert_eq!(
            catalog.register_edge_type_def(knows),
            Err(CatalogError::TypeAlreadyExists("KNOWS".into()))
        );
        assert_eq!(
            catalog.get_edge_type_def("KNOWS").unwrap().properties.len(),
            1
        );
        catalog.register_or_replace_edge_type_def(edge_type("KNOWS", vec![]));
        assert!(
            catalog
                .get_edge_type_def("KNOWS")
                .unwrap()
                .properties
                .is_empty()
        );
        assert_eq!(catalog.all_edge_type_names(), vec!["KNOWS".to_string()]);
        assert_eq!(catalog.all_edge_type_defs().len(), 1);
        assert_eq!(catalog.drop_edge_type_def("KNOWS"), Ok(()));
        assert_eq!(
            catalog.drop_edge_type_def("KNOWS"),
            Err(CatalogError::TypeNotFound("KNOWS".into()))
        );
    }

    // --- alter_* : propriétés des types ---

    #[test]
    fn alter_proprietes_des_types_de_noeuds_et_d_aretes() {
        let catalog = Catalog::new();
        catalog
            .register_node_type(node_type("Person", vec![], &[]))
            .unwrap();
        catalog
            .register_edge_type_def(edge_type("KNOWS", vec![]))
            .unwrap();

        let age = || prop("age", PropertyDataType::Int64, true);
        assert_eq!(
            catalog.alter_node_type_add_property("Person", age()),
            Ok(())
        );
        assert_eq!(
            catalog.alter_node_type_add_property("Person", age()),
            Err(CatalogError::TypeAlreadyExists(
                "property age on Person".into()
            ))
        );
        assert_eq!(
            catalog.alter_node_type_add_property("Absent", age()),
            Err(CatalogError::TypeNotFound("Absent".into()))
        );
        assert_eq!(
            catalog.alter_node_type_drop_property("Person", "age"),
            Ok(())
        );
        assert_eq!(
            catalog.alter_node_type_drop_property("Person", "age"),
            Err(CatalogError::TypeNotFound("property age on Person".into()))
        );
        assert_eq!(
            catalog.alter_node_type_drop_property("Absent", "age"),
            Err(CatalogError::TypeNotFound("Absent".into()))
        );

        assert_eq!(catalog.alter_edge_type_add_property("KNOWS", age()), Ok(()));
        assert_eq!(
            catalog.alter_edge_type_add_property("KNOWS", age()),
            Err(CatalogError::TypeAlreadyExists(
                "property age on KNOWS".into()
            ))
        );
        assert_eq!(
            catalog.alter_edge_type_add_property("Absent", age()),
            Err(CatalogError::TypeNotFound("Absent".into()))
        );
        assert_eq!(
            catalog.alter_edge_type_drop_property("KNOWS", "age"),
            Ok(())
        );
        assert_eq!(
            catalog.alter_edge_type_drop_property("KNOWS", "age"),
            Err(CatalogError::TypeNotFound("property age on KNOWS".into()))
        );
        assert_eq!(
            catalog.alter_edge_type_drop_property("Absent", "age"),
            Err(CatalogError::TypeNotFound("Absent".into()))
        );
    }

    // --- contraintes nommées ---

    #[test]
    fn declarer_une_contrainte_cree_un_type_implicite_et_pose_les_drapeaux() {
        let catalog = Catalog::new();
        let email_unique = TypeConstraint::Unique(vec!["email".into()]);
        let declaration = catalog
            .declare_constraint("Person", None, vec![email_unique.clone()])
            .unwrap();
        assert_eq!(
            declaration,
            ConstraintDeclaration::Created {
                name: "Person_unique_email".into()
            }
        );
        let def = catalog
            .get_node_type("Person")
            .expect("type implicite créé");
        assert!(def.implicit);
        assert_eq!(
            def.constraint_name(&email_unique),
            Some("Person_unique_email")
        );

        let person = catalog
            .get_label_id("Person")
            .expect("label créé par la synchro");
        let email = catalog.get_property_key_id("email").expect("clé créée");
        assert!(catalog.is_property_unique(person, email));
        assert!(!catalog.is_property_required(person, email));

        // Redéclarer la même contrainte : déjà là, sous son nom.
        assert_eq!(
            catalog.declare_constraint("Person", None, vec![email_unique.clone()]),
            Ok(ConstraintDeclaration::AlreadyExists {
                name: "Person_unique_email".into()
            })
        );
        // add_constraint_to_type est idempotent.
        assert_eq!(
            catalog.add_constraint_to_type("Person", email_unique),
            Ok(())
        );
        assert_eq!(
            catalog.get_node_type("Person").unwrap().constraints.len(),
            1
        );
    }

    #[test]
    fn declarer_avec_un_nom_explicite_et_refuser_un_nom_pris() {
        let catalog = Catalog::new();
        let cle = TypeConstraint::PrimaryKey(vec!["id".into()]);
        let declaration = catalog
            .declare_constraint("Person", Some("pk_person"), vec![cle.clone()])
            .unwrap();
        assert_eq!(
            declaration,
            ConstraintDeclaration::Created {
                name: "pk_person".into()
            }
        );
        let person = catalog.get_label_id("Person").unwrap();
        let id = catalog.get_property_key_id("id").unwrap();
        assert!(
            catalog.is_property_unique(person, id),
            "clé primaire ⇒ unique"
        );
        assert!(
            catalog.is_property_required(person, id),
            "clé primaire ⇒ requise"
        );

        assert_eq!(
            catalog.declare_constraint(
                "Company",
                Some("pk_person"),
                vec![TypeConstraint::NotNull("name".into())]
            ),
            Err(CatalogError::ConstraintNameInUse("pk_person".into()))
        );

        // Deux contraintes dans une déclaration sans nom : deux noms par défaut.
        let deux = catalog
            .declare_constraint(
                "Company",
                None,
                vec![
                    TypeConstraint::NotNull("name".into()),
                    TypeConstraint::Unique(vec!["siren".into()]),
                ],
            )
            .unwrap();
        assert_eq!(
            deux,
            ConstraintDeclaration::Created {
                name: "Company_not_null_name, Company_unique_siren".into()
            }
        );
    }

    #[test]
    fn supprimer_une_contrainte_retire_le_type_implicite_devenu_vide() {
        let catalog = Catalog::new();
        catalog
            .declare_constraint(
                "Person",
                None,
                vec![TypeConstraint::Unique(vec!["email".into()])],
            )
            .unwrap();
        let supprimees = catalog.drop_constraint("Person_unique_email").unwrap();
        assert_eq!(supprimees.len(), 1);
        assert_eq!(supprimees[0].label, "Person");
        assert!(
            supprimees[0].type_removed,
            "type implicite sans contrainte : retiré"
        );
        assert_eq!(
            supprimees[0].removed,
            vec![TypeConstraint::Unique(vec!["email".into()])]
        );
        assert!(supprimees[0].previous.implicit);
        assert!(catalog.get_node_type("Person").is_none());
        let person = catalog.get_label_id("Person").unwrap();
        let email = catalog.get_property_key_id("email").unwrap();
        assert!(
            !catalog.is_property_unique(person, email),
            "drapeau resynchronisé"
        );

        assert!(matches!(
            catalog.drop_constraint("Person_unique_email"),
            Err(CatalogError::ConstraintNotFound(n)) if n == "Person_unique_email"
        ));
    }

    #[test]
    fn supprimer_une_contrainte_d_un_type_explicite_le_conserve() {
        let catalog = Catalog::new();
        catalog
            .register_node_type(node_type(
                "Person",
                vec![prop("name", PropertyDataType::String, true)],
                &[],
            ))
            .unwrap();
        catalog
            .declare_constraint(
                "Person",
                Some("nom_requis"),
                vec![TypeConstraint::NotNull("name".into())],
            )
            .unwrap();
        let supprimees = catalog.drop_constraint("nom_requis").unwrap();
        assert!(!supprimees[0].type_removed);
        let def = catalog
            .get_node_type("Person")
            .expect("type explicite conservé");
        assert_eq!(def.constraints.len(), 0);
        assert_eq!(def.constraint_names.len(), 0);
    }

    #[test]
    fn normalisation_dedoublonne_et_nomme_les_contraintes() {
        let mut def = node_type("Person", vec![], &[]);
        def.constraints = vec![
            TypeConstraint::Unique(vec!["email".into()]),
            TypeConstraint::Unique(vec!["email".into()]),
            TypeConstraint::NotNull("name".into()),
            TypeConstraint::Check {
                name: Some("majeur".into()),
                expression: "age >= 18".into(),
            },
        ];
        assert!(def.normalize_constraints(), "quelque chose a changé");
        assert_eq!(def.constraints.len(), 3);
        assert_eq!(def.constraint_names.len(), 3);
        assert_eq!(
            def.constraint_name(&TypeConstraint::Unique(vec!["email".into()])),
            Some("Person_unique_email")
        );
        assert_eq!(
            def.constraint_name(&TypeConstraint::NotNull("name".into())),
            Some("Person_not_null_name")
        );
        assert_eq!(
            def.constraint_name(&TypeConstraint::Check {
                name: Some("majeur".into()),
                expression: "age >= 18".into(),
            }),
            Some("Person_check")
        );
        assert!(
            !def.normalize_constraints(),
            "déjà normalisé : rien ne change"
        );
        assert_eq!(
            def.constraint_name(&TypeConstraint::NotNull("absent".into())),
            None
        );
    }

    #[test]
    fn nom_par_defaut_avec_soulignement_porte_une_empreinte() {
        let catalog = Catalog::new();
        let declaration = catalog
            .declare_constraint(
                "Person",
                None,
                vec![TypeConstraint::Unique(vec![
                    "first_name".into(),
                    "last".into(),
                ])],
            )
            .unwrap();
        let ConstraintDeclaration::Created { name } = declaration else {
            panic!("création attendue");
        };
        assert!(name.starts_with("Person_unique_first_name_last_"), "{name}");
        let suffixe = name.rsplit('_').next().unwrap();
        assert_eq!(
            suffixe.len(),
            6,
            "empreinte hexadécimale sur 6 chiffres : {name}"
        );
        assert!(suffixe.chars().all(|c| c.is_ascii_hexdigit()), "{name}");
    }

    #[test]
    fn type_constraint_kind_et_proprietes() {
        assert_eq!(
            TypeConstraint::PrimaryKey(vec!["a".into()]).kind_str(),
            "node_key"
        );
        assert_eq!(
            TypeConstraint::Unique(vec!["a".into()]).kind_str(),
            "unique"
        );
        assert_eq!(TypeConstraint::NotNull("a".into()).kind_str(), "not_null");
        let check = TypeConstraint::Check {
            name: None,
            expression: "a > 0".into(),
        };
        assert_eq!(check.kind_str(), "check");
        assert_eq!(
            TypeConstraint::PrimaryKey(vec!["a".into(), "b".into()]).properties(),
            vec!["a".to_string(), "b".to_string()]
        );
        assert_eq!(
            TypeConstraint::NotNull("a".into()).properties(),
            vec!["a".to_string()]
        );
        assert_eq!(check.properties().len(), 0);
    }

    // --- procédures ---

    #[test]
    fn procedures_enregistrement_remplacement_suppression() {
        let catalog = Catalog::new();
        assert!(catalog.get_procedure("p").is_none());
        assert_eq!(catalog.register_procedure(procedure("p")), Ok(()));
        assert_eq!(
            catalog.register_procedure(procedure("p")),
            Err(CatalogError::TypeAlreadyExists("p".into()))
        );
        let mut v2 = procedure("p");
        v2.body = "RETURN 2".into();
        assert_eq!(catalog.replace_procedure(v2), Ok(()));
        assert_eq!(catalog.get_procedure("p").unwrap().body, "RETURN 2");
        assert_eq!(catalog.all_procedure_defs().len(), 1);
        assert_eq!(catalog.drop_procedure("p"), Ok(()));
        assert_eq!(
            catalog.drop_procedure("p"),
            Err(CatalogError::TypeNotFound("p".into()))
        );
        assert_eq!(catalog.all_procedure_defs().len(), 0);
    }

    // --- PropertyDataType ---

    #[test]
    fn property_data_type_depuis_un_nom() {
        use PropertyDataType as T;
        let cas = [
            ("string", T::String),
            ("VARCHAR", T::String),
            ("text", T::String),
            ("INT", T::Int64),
            ("int64", T::Int64),
            ("INTEGER", T::Int64),
            ("BIGINT", T::Int64),
            ("FLOAT", T::Float64),
            ("float64", T::Float64),
            ("DOUBLE", T::Float64),
            ("REAL", T::Float64),
            ("BOOL", T::Bool),
            ("boolean", T::Bool),
            ("DATE", T::Date),
            ("TIME", T::Time),
            ("TIMESTAMP", T::Timestamp),
            ("DATETIME", T::Timestamp),
            ("DURATION", T::Duration),
            ("INTERVAL", T::Duration),
            ("LIST", T::List),
            ("ARRAY", T::List),
            ("MAP", T::Map),
            ("RECORD", T::Map),
            ("BYTES", T::Bytes),
            ("BINARY", T::Bytes),
            ("BLOB", T::Bytes),
            ("NODE", T::Node),
            ("EDGE", T::Edge),
            ("RELATIONSHIP", T::Edge),
            ("n'importe quoi", T::Any),
        ];
        for (nom, attendu) in cas {
            assert_eq!(
                T::from_type_name(nom).to_string(),
                attendu.to_string(),
                "{nom}"
            );
        }
        assert_eq!(T::from_type_name("LIST<INT>").to_string(), "LIST<INT64>");
        assert_eq!(
            T::from_type_name("list<list<string>>").to_string(),
            "LIST<LIST<STRING>>"
        );
    }

    #[test]
    fn property_data_type_affichage() {
        use PropertyDataType as T;
        let cas = [
            (T::String, "STRING"),
            (T::Int64, "INT64"),
            (T::Float64, "FLOAT64"),
            (T::Bool, "BOOLEAN"),
            (T::Date, "DATE"),
            (T::Time, "TIME"),
            (T::Timestamp, "TIMESTAMP"),
            (T::Duration, "DURATION"),
            (T::List, "LIST"),
            (T::Map, "MAP"),
            (T::Bytes, "BYTES"),
            (T::Node, "NODE"),
            (T::Edge, "EDGE"),
            (T::Any, "ANY"),
        ];
        for (t, attendu) in cas {
            assert_eq!(t.to_string(), attendu);
        }
    }

    #[test]
    fn property_data_type_correspondance_des_valeurs() {
        use PropertyDataType as T;
        assert!(T::Any.matches(&Value::Int64(1)));
        assert!(
            T::Int64.matches(&Value::Null),
            "NULL correspond à tout type"
        );
        assert!(T::String.matches(&s("x")));
        assert!(!T::String.matches(&Value::Int64(1)));
        assert!(T::Int64.matches(&Value::Int64(1)));
        assert!(T::Float64.matches(&Value::Float64(1.5)));
        assert!(!T::Float64.matches(&Value::Int64(1)));
        assert!(T::Bool.matches(&Value::Bool(true)));
        assert!(T::Date.matches(&Value::Date(obrain_common::types::Date::from_days(0))));
        assert!(T::Time.matches(&Value::Time(
            obrain_common::types::Time::from_hms(1, 2, 3).unwrap()
        )));
        assert!(T::Timestamp.matches(&Value::Timestamp(
            obrain_common::types::Timestamp::from_secs(0)
        )));
        assert!(
            T::Duration.matches(&Value::Duration(obrain_common::types::Duration::from_days(
                1
            )))
        );
        let liste = Value::List(Arc::from(vec![Value::Int64(1), Value::Int64(2)]));
        assert!(T::List.matches(&liste));
        assert!(T::ListTyped(Box::new(T::Int64)).matches(&liste));
        assert!(!T::ListTyped(Box::new(T::String)).matches(&liste));
        assert!(T::Bytes.matches(&Value::Bytes(Arc::from(vec![1u8]))));
        let map = Value::Map(Arc::new(Default::default()));
        assert!(T::Node.matches(&map));
        assert!(T::Edge.matches(&map));
        assert!(!T::Map.matches(&Value::Int64(1)));
    }

    // --- validateur de contraintes (sans store) ---

    fn catalogue_personne() -> Arc<Catalog> {
        let catalog = Catalog::new();
        let mut personne = node_type(
            "Person",
            vec![
                prop("name", PropertyDataType::String, false),
                prop("age", PropertyDataType::Int64, true),
                TypedProperty {
                    name: "pays".into(),
                    data_type: PropertyDataType::String,
                    nullable: false,
                    default_value: Some(s("FR")),
                },
            ],
            &[],
        );
        personne.constraints = vec![
            TypeConstraint::NotNull("name".into()),
            TypeConstraint::PrimaryKey(vec!["id".into()]),
            TypeConstraint::Unique(vec!["email".into()]),
            TypeConstraint::Check {
                name: Some("majeur".into()),
                expression: "age >= 18".into(),
            },
        ];
        catalog.register_node_type(personne).unwrap();
        let mut knows = edge_type("KNOWS", vec![prop("since", PropertyDataType::Int64, false)]);
        knows.constraints = vec![TypeConstraint::Check {
            name: None,
            expression: "since > 2000".into(),
        }];
        catalog.register_edge_type_def(knows).unwrap();
        Arc::new(catalog)
    }

    fn violation(resultat: Result<(), OperatorError>, attendu: &str) {
        let err = resultat.expect_err(attendu);
        let texte = format!("{err:?}");
        assert!(texte.contains(attendu), "{texte}");
    }

    #[test]
    fn validateur_propriete_de_noeud() {
        let validateur =
            CatalogConstraintValidator::new(catalogue_personne()).with_graph_name("g".into());
        let labels = ["Person".to_string()];
        assert!(
            validateur
                .validate_node_property(&labels, "name", &s("Alix"))
                .is_ok()
        );
        assert!(
            validateur
                .validate_node_property(&labels, "age", &Value::Null)
                .is_ok()
        );
        assert!(
            validateur
                .validate_node_property(&labels, "inconnue", &Value::Int64(1))
                .is_ok()
        );
        assert!(
            validateur
                .validate_node_property(&["Autre".to_string()], "name", &Value::Null)
                .is_ok(),
            "label sans type : rien à vérifier"
        );
        violation(
            validateur.validate_node_property(&labels, "name", &Value::Null),
            "is NOT NULL",
        );
        violation(
            validateur.validate_node_property(&labels, "age", &s("trente")),
            "expects Int64",
        );
    }

    #[test]
    fn validateur_noeud_complet() {
        let validateur = CatalogConstraintValidator::new(catalogue_personne());
        let labels = ["Person".to_string()];
        let complet = vec![
            ("name".to_string(), s("Alix")),
            ("id".to_string(), Value::Int64(1)),
            ("age".to_string(), Value::Int64(30)),
        ];
        assert!(validateur.validate_node_complete(&labels, &complet).is_ok());
        assert!(
            validateur
                .validate_node_complete(&["Autre".to_string()], &[])
                .is_ok()
        );
        // `pays` a une valeur par défaut : son absence n'est pas une faute.
        violation(
            validateur.validate_node_complete(&labels, &[("id".to_string(), Value::Int64(1))]),
            "missing required property 'name'",
        );
        violation(
            validateur.validate_node_complete(
                &labels,
                &[
                    ("name".to_string(), s("Alix")),
                    ("age".to_string(), Value::Int64(30)),
                ],
            ),
            "missing primary key property 'id'",
        );
        violation(
            validateur.validate_node_complete(
                &labels,
                &[
                    ("name".to_string(), s("Alix")),
                    ("id".to_string(), Value::Int64(1)),
                    ("age".to_string(), Value::Int64(12)),
                ],
            ),
            "CHECK constraint 'majeur' violated",
        );
    }

    #[test]
    fn validateur_noeud_complet_not_null_par_contrainte_et_check_en_erreur() {
        let catalog = Catalog::new();
        let mut t = node_type("T", vec![], &[]);
        t.constraints = vec![
            TypeConstraint::NotNull("x".into()),
            TypeConstraint::Check {
                name: None,
                expression: "x >".into(),
            },
        ];
        catalog.register_node_type(t).unwrap();
        let validateur = CatalogConstraintValidator::new(Arc::new(catalog));
        let labels = ["T".to_string()];
        violation(
            validateur.validate_node_complete(&labels, &[]),
            "(NOT NULL constraint)",
        );
        violation(
            validateur.validate_node_complete(&labels, &[("x".to_string(), Value::Int64(1))]),
            "CHECK constraint evaluation error",
        );
    }

    #[test]
    fn validateur_unicite_sans_store_ne_bloque_rien() {
        let validateur = CatalogConstraintValidator::new(catalogue_personne());
        let labels = ["Person".to_string()];
        assert!(
            validateur
                .check_unique_node_properties(
                    &labels,
                    &[
                        ("email".to_string(), s("a@b")),
                        ("name".to_string(), s("Alix"))
                    ],
                    None
                )
                .is_ok()
        );
        assert!(
            validateur
                .check_unique_node_properties(&labels, &[("email".to_string(), Value::Null)], None)
                .is_ok()
        );
    }

    #[test]
    fn validateur_arete_propriete_et_complet() {
        let validateur = CatalogConstraintValidator::new(catalogue_personne());
        assert!(
            validateur
                .validate_edge_property("KNOWS", "since", &Value::Int64(2020))
                .is_ok()
        );
        assert!(
            validateur
                .validate_edge_property("KNOWS", "autre", &Value::Null)
                .is_ok()
        );
        assert!(
            validateur
                .validate_edge_property("INCONNU", "since", &Value::Null)
                .is_ok()
        );
        violation(
            validateur.validate_edge_property("KNOWS", "since", &Value::Null),
            "is NOT NULL",
        );
        violation(
            validateur.validate_edge_property("KNOWS", "since", &s("hier")),
            "expects Int64",
        );

        assert!(
            validateur
                .validate_edge_complete("KNOWS", &[("since".to_string(), Value::Int64(2020))])
                .is_ok()
        );
        assert!(validateur.validate_edge_complete("INCONNU", &[]).is_ok());
        violation(
            validateur.validate_edge_complete("KNOWS", &[]),
            "missing required property 'since'",
        );
        violation(
            validateur
                .validate_edge_complete("KNOWS", &[("since".to_string(), Value::Int64(1999))]),
            "CHECK constraint 'unnamed' violated",
        );
    }
}
