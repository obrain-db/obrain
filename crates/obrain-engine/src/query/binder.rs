//! Semantic validation - catching errors before execution.
//!
//! The binder walks the logical plan and validates that everything makes sense:
//! - Is that variable actually defined? (You can't use `RETURN x` if `x` wasn't matched)
//! - Does that property access make sense? (Accessing `.age` on an integer fails)
//! - Are types compatible? (Can't compare a string to an integer)
//!
//! Better to catch these errors early than waste time executing a broken query.

use crate::query::plan::{
    ExpandOp, FilterOp, LogicalExpression, LogicalOperator, LogicalPlan, NodeScanOp, ReturnItem,
    ReturnOp, TripleComponent,
};
use obrain_common::types::LogicalType;
use obrain_common::utils::error::{Error, QueryError, QueryErrorKind, Result};
use obrain_common::utils::strings::{find_similar, format_suggestion};
use std::collections::HashMap;

/// Creates a semantic binding error.
fn binding_error(message: impl Into<String>) -> Error {
    Error::Query(QueryError::new(QueryErrorKind::Semantic, message))
}

/// Creates a semantic binding error with a hint.
fn binding_error_with_hint(message: impl Into<String>, hint: impl Into<String>) -> Error {
    Error::Query(QueryError::new(QueryErrorKind::Semantic, message).with_hint(hint))
}

/// Creates an "undefined variable" error with a suggestion if a similar variable exists.
fn undefined_variable_error(variable: &str, context: &BindingContext, suffix: &str) -> Error {
    let candidates: Vec<String> = context.variable_names().to_vec();
    let candidates_ref: Vec<&str> = candidates.iter().map(|s| s.as_str()).collect();

    if let Some(suggestion) = find_similar(variable, &candidates_ref) {
        binding_error_with_hint(
            format!("Undefined variable '{variable}'{suffix}"),
            format_suggestion(suggestion),
        )
    } else {
        binding_error(format!("Undefined variable '{variable}'{suffix}"))
    }
}

/// Information about a bound variable.
#[derive(Debug, Clone)]
pub struct VariableInfo {
    /// The name of the variable.
    pub name: String,
    /// The inferred type of the variable.
    pub data_type: LogicalType,
    /// Whether this variable is a node.
    pub is_node: bool,
    /// Whether this variable is an edge.
    pub is_edge: bool,
}

/// Context containing all bound variables and their information.
#[derive(Debug, Clone, Default)]
pub struct BindingContext {
    /// Map from variable name to its info.
    variables: HashMap<String, VariableInfo>,
    /// Variables in order of definition.
    order: Vec<String>,
}

impl BindingContext {
    /// Creates a new empty binding context.
    #[must_use]
    pub fn new() -> Self {
        Self {
            variables: HashMap::new(),
            order: Vec::new(),
        }
    }

    /// Adds a variable to the context.
    pub fn add_variable(&mut self, name: String, info: VariableInfo) {
        if !self.variables.contains_key(&name) {
            self.order.push(name.clone());
        }
        self.variables.insert(name, info);
    }

    /// Looks up a variable by name.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&VariableInfo> {
        self.variables.get(name)
    }

    /// Checks if a variable is defined.
    #[must_use]
    pub fn contains(&self, name: &str) -> bool {
        self.variables.contains_key(name)
    }

    /// Returns all variable names in definition order.
    #[must_use]
    pub fn variable_names(&self) -> &[String] {
        &self.order
    }

    /// Returns the number of bound variables.
    #[must_use]
    pub fn len(&self) -> usize {
        self.variables.len()
    }

    /// Returns true if no variables are bound.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.variables.is_empty()
    }

    /// Removes a variable from the context (used for temporary scoping).
    pub fn remove_variable(&mut self, name: &str) {
        self.variables.remove(name);
        self.order.retain(|n| n != name);
    }
}

/// Semantic binder for query plans.
///
/// The binder walks the logical plan and:
/// 1. Collects all variable definitions
/// 2. Validates that all variable references are valid
/// 3. Infers types where possible
/// 4. Reports semantic errors
pub struct Binder {
    /// The current binding context.
    context: BindingContext,
}

impl Binder {
    /// Creates a new binder.
    #[must_use]
    pub fn new() -> Self {
        Self {
            context: BindingContext::new(),
        }
    }

    /// Binds a logical plan, returning the binding context.
    ///
    /// # Errors
    ///
    /// Returns an error if semantic validation fails.
    pub fn bind(&mut self, plan: &LogicalPlan) -> Result<BindingContext> {
        self.bind_operator(&plan.root)?;
        Ok(self.context.clone())
    }

    /// Binds a single logical operator.
    fn bind_operator(&mut self, op: &LogicalOperator) -> Result<()> {
        match op {
            LogicalOperator::NodeScan(scan) => self.bind_node_scan(scan),
            LogicalOperator::Expand(expand) => self.bind_expand(expand),
            LogicalOperator::Filter(filter) => self.bind_filter(filter),
            LogicalOperator::Return(ret) => self.bind_return(ret),
            LogicalOperator::Project(project) => {
                self.bind_operator(&project.input)?;
                for projection in &project.projections {
                    self.validate_expression(&projection.expression)?;
                    // Add the projection alias to the context (for WITH clause support)
                    if let Some(ref alias) = projection.alias {
                        // `f AS g` : l'alias désigne ce que `f` désigne — un nœud
                        // reste un nœud (le planificateur type la colonne
                        // `Node`, et l'expansion suivante en part). Le lieur
                        // disait `g` « not a node » et refusait `MATCH (c)-->(g)`
                        // après `WITH f AS g`.
                        let (data_type, is_node, is_edge) = match &projection.expression {
                            LogicalExpression::Variable(name) => match self.context.get(name) {
                                Some(info) => (info.data_type.clone(), info.is_node, info.is_edge),
                                None => (
                                    self.infer_expression_type(&projection.expression),
                                    false,
                                    false,
                                ),
                            },
                            expression => (self.infer_expression_type(expression), false, false),
                        };
                        self.context.add_variable(
                            alias.clone(),
                            VariableInfo {
                                name: alias.clone(),
                                data_type,
                                is_node,
                                is_edge,
                            },
                        );
                        self.renommer_un_chemin(&projection.expression, alias);
                    }
                }
                Ok(())
            }
            LogicalOperator::Limit(limit) => self.bind_operator(&limit.input),
            LogicalOperator::Skip(skip) => self.bind_operator(&skip.input),
            LogicalOperator::Sort(sort) => {
                self.bind_operator(&sort.input)?;
                for key in &sort.keys {
                    self.validate_expression(&key.expression)?;
                }
                Ok(())
            }
            LogicalOperator::CreateNode(create) => {
                // CreateNode introduces a new variable
                if let Some(ref input) = create.input {
                    self.bind_operator(input)?;
                }
                self.context.add_variable(
                    create.variable.clone(),
                    VariableInfo {
                        name: create.variable.clone(),
                        data_type: LogicalType::Node,
                        is_node: true,
                        is_edge: false,
                    },
                );
                // Validate property expressions
                for (_, expr) in &create.properties {
                    self.validate_expression(expr)?;
                }
                Ok(())
            }
            LogicalOperator::EdgeScan(scan) => {
                if let Some(ref input) = scan.input {
                    self.bind_operator(input)?;
                }
                self.context.add_variable(
                    scan.variable.clone(),
                    VariableInfo {
                        name: scan.variable.clone(),
                        data_type: LogicalType::Edge,
                        is_node: false,
                        is_edge: true,
                    },
                );
                Ok(())
            }
            LogicalOperator::Distinct(distinct) => self.bind_operator(&distinct.input),
            LogicalOperator::Join(join) => self.bind_join(join),
            LogicalOperator::Aggregate(agg) => self.bind_aggregate(agg),
            LogicalOperator::CreateExternalEdge(create) => {
                self.bind_operator(&create.input)?;
                if !self.context.contains(&create.from_variable) {
                    return Err(undefined_variable_error(
                        &create.from_variable,
                        &self.context,
                        " (source d'une arete inter-bases)",
                    ));
                }
                Ok(())
            }
            LogicalOperator::CreateEdge(create) => {
                self.bind_operator(&create.input)?;
                // Validate that source and target variables are defined
                if !self.context.contains(&create.from_variable) {
                    return Err(undefined_variable_error(
                        &create.from_variable,
                        &self.context,
                        " (source in CREATE EDGE)",
                    ));
                }
                if !self.context.contains(&create.to_variable) {
                    return Err(undefined_variable_error(
                        &create.to_variable,
                        &self.context,
                        " (target in CREATE EDGE)",
                    ));
                }
                // Add edge variable if present
                if let Some(ref var) = create.variable {
                    self.context.add_variable(
                        var.clone(),
                        VariableInfo {
                            name: var.clone(),
                            data_type: LogicalType::Edge,
                            is_node: false,
                            is_edge: true,
                        },
                    );
                }
                // Validate property expressions
                for (_, expr) in &create.properties {
                    self.validate_expression(expr)?;
                }
                Ok(())
            }
            LogicalOperator::DeleteNode(delete) => {
                self.bind_operator(&delete.input)?;
                // Validate that the variable to delete is defined
                if !self.context.contains(&delete.variable) {
                    return Err(undefined_variable_error(
                        &delete.variable,
                        &self.context,
                        " in DELETE",
                    ));
                }
                Ok(())
            }
            LogicalOperator::DeleteEdge(delete) => {
                self.bind_operator(&delete.input)?;
                // Validate that the variable to delete is defined
                if !self.context.contains(&delete.variable) {
                    return Err(undefined_variable_error(
                        &delete.variable,
                        &self.context,
                        " in DELETE",
                    ));
                }
                Ok(())
            }
            LogicalOperator::SetProperty(set) => {
                self.bind_operator(&set.input)?;
                // Validate that the variable to update is defined
                if !self.context.contains(&set.variable) {
                    return Err(undefined_variable_error(
                        &set.variable,
                        &self.context,
                        " in SET",
                    ));
                }
                // Validate property value expressions
                for (_, expr) in &set.properties {
                    self.validate_expression(expr)?;
                }
                Ok(())
            }
            LogicalOperator::Empty => Ok(()),

            LogicalOperator::Unwind(unwind) => {
                // First bind the input
                self.bind_operator(&unwind.input)?;
                // Validate the expression being unwound
                self.validate_expression(&unwind.expression)?;
                // Add the new variable to the context
                self.context.add_variable(
                    unwind.variable.clone(),
                    VariableInfo {
                        name: unwind.variable.clone(),
                        data_type: LogicalType::Any, // Unwound elements can be any type
                        is_node: false,
                        is_edge: false,
                    },
                );
                // Add ORDINALITY variable if present (1-based index)
                if let Some(ref ord_var) = unwind.ordinality_var {
                    self.context.add_variable(
                        ord_var.clone(),
                        VariableInfo {
                            name: ord_var.clone(),
                            data_type: LogicalType::Int64,
                            is_node: false,
                            is_edge: false,
                        },
                    );
                }
                // Add OFFSET variable if present (0-based index)
                if let Some(ref off_var) = unwind.offset_var {
                    self.context.add_variable(
                        off_var.clone(),
                        VariableInfo {
                            name: off_var.clone(),
                            data_type: LogicalType::Int64,
                            is_node: false,
                            is_edge: false,
                        },
                    );
                }
                Ok(())
            }

            // RDF/SPARQL operators
            LogicalOperator::TripleScan(scan) => self.bind_rdf_scan(
                scan.input.as_deref(),
                [&scan.subject, &scan.predicate, &scan.object]
                    .into_iter()
                    .chain(&scan.graph),
            ),
            LogicalOperator::PathScan(scan) => self.bind_rdf_scan(
                scan.input.as_deref(),
                [&scan.subject, &scan.object].into_iter().chain(&scan.graph),
            ),
            LogicalOperator::Union(union) => {
                let mut first_col_count: Option<usize> = None;
                for input in &union.inputs {
                    self.bind_operator(input)?;
                    if let Some(count) = Self::return_column_count(input) {
                        if let Some(first) = first_col_count {
                            if count != first {
                                return Err(binding_error(format!(
                                    "UNION branches must return the same number of columns (left: {}, right: {})",
                                    first, count
                                )));
                            }
                        } else {
                            first_col_count = Some(count);
                        }
                    }
                }
                Ok(())
            }
            LogicalOperator::LeftJoin(lj) => {
                self.bind_operator(&lj.left)?;
                self.bind_operator(&lj.right)?;
                if let Some(ref cond) = lj.condition {
                    self.validate_expression(cond)?;
                }
                Ok(())
            }
            LogicalOperator::AntiJoin(aj) => {
                self.bind_operator(&aj.left)?;
                self.bind_operator(&aj.right)?;
                Ok(())
            }
            LogicalOperator::Bind(bind) => {
                self.bind_operator(&bind.input)?;
                self.validate_expression(&bind.expression)?;
                self.context.add_variable(
                    bind.variable.clone(),
                    VariableInfo {
                        name: bind.variable.clone(),
                        data_type: LogicalType::Any,
                        is_node: false,
                        is_edge: false,
                    },
                );
                Ok(())
            }
            LogicalOperator::Merge(merge) => {
                // First bind the input
                self.bind_operator(&merge.input)?;
                // Validate the match property expressions
                for (_, expr) in &merge.match_properties {
                    self.validate_expression(expr)?;
                }
                // Validate the ON CREATE property expressions
                for (_, expr) in &merge.on_create {
                    self.validate_expression(expr)?;
                }
                // Validate the ON MATCH property expressions
                for (_, expr) in &merge.on_match {
                    self.validate_expression(expr)?;
                }
                // MERGE introduces a new variable
                self.context.add_variable(
                    merge.variable.clone(),
                    VariableInfo {
                        name: merge.variable.clone(),
                        data_type: LogicalType::Node,
                        is_node: true,
                        is_edge: false,
                    },
                );
                self.lier_le_temoin(merge.created_flag.as_ref());
                Ok(())
            }
            LogicalOperator::MergeRelationship(merge_rel) => {
                self.bind_operator(&merge_rel.input)?;
                // Validate source and target variables exist
                if !self.context.contains(&merge_rel.source_variable) {
                    return Err(undefined_variable_error(
                        &merge_rel.source_variable,
                        &self.context,
                        " in MERGE relationship source",
                    ));
                }
                if !self.context.contains(&merge_rel.target_variable) {
                    return Err(undefined_variable_error(
                        &merge_rel.target_variable,
                        &self.context,
                        " in MERGE relationship target",
                    ));
                }
                for (_, expr) in &merge_rel.match_properties {
                    self.validate_expression(expr)?;
                }
                for (_, expr) in &merge_rel.on_create {
                    self.validate_expression(expr)?;
                }
                for (_, expr) in &merge_rel.on_match {
                    self.validate_expression(expr)?;
                }
                // MERGE relationship introduces the edge variable
                self.context.add_variable(
                    merge_rel.variable.clone(),
                    VariableInfo {
                        name: merge_rel.variable.clone(),
                        data_type: LogicalType::Edge,
                        is_node: false,
                        is_edge: true,
                    },
                );
                self.lier_le_temoin(merge_rel.created_flag.as_ref());
                Ok(())
            }
            LogicalOperator::AddLabel(add_label) => {
                self.bind_operator(&add_label.input)?;
                // Validate that the variable exists
                if !self.context.contains(&add_label.variable) {
                    return Err(undefined_variable_error(
                        &add_label.variable,
                        &self.context,
                        " in SET labels",
                    ));
                }
                Ok(())
            }
            LogicalOperator::RemoveLabel(remove_label) => {
                self.bind_operator(&remove_label.input)?;
                // Validate that the variable exists
                if !self.context.contains(&remove_label.variable) {
                    return Err(undefined_variable_error(
                        &remove_label.variable,
                        &self.context,
                        " in REMOVE labels",
                    ));
                }
                Ok(())
            }
            LogicalOperator::ShortestPath(sp) => {
                // First bind the input
                self.bind_operator(&sp.input)?;
                // Validate that source and target variables are defined
                if !self.context.contains(&sp.source_var) {
                    return Err(undefined_variable_error(
                        &sp.source_var,
                        &self.context,
                        " (source in shortestPath)",
                    ));
                }
                if !self.context.contains(&sp.target_var) {
                    return Err(undefined_variable_error(
                        &sp.target_var,
                        &self.context,
                        " (target in shortestPath)",
                    ));
                }
                self.declarer_un_chemin(&sp.path_alias);
                if let Some(relation) = &sp.edge_variable {
                    self.declarer_une_relation(relation);
                }
                Ok(())
            }
            // SPARQL Update operators - these don't require variable binding
            LogicalOperator::InsertTriple(insert) => {
                if let Some(ref input) = insert.input {
                    self.bind_operator(input)?;
                }
                Ok(())
            }
            LogicalOperator::DeleteTriple(delete) => {
                if let Some(ref input) = delete.input {
                    self.bind_operator(input)?;
                }
                Ok(())
            }
            LogicalOperator::Modify(modify) => {
                self.bind_operator(&modify.where_clause)?;
                Ok(())
            }
            LogicalOperator::ClearGraph(_)
            | LogicalOperator::CreateGraph(_)
            | LogicalOperator::DropGraph(_)
            | LogicalOperator::LoadGraph(_)
            | LogicalOperator::CopyGraph(_)
            | LogicalOperator::MoveGraph(_)
            | LogicalOperator::AddGraph(_) => Ok(()),
            // L'agrégat pris sur la liste d'un chemin ne liait ni son entrée ni sa colonne : la
            // projection qui le suit ne connaissait aucune variable (`RETURN c.id, sum(e.w)` :
            // « Undefined variable 'c' », obrain#589).
            LogicalOperator::HorizontalAggregate(agregat) => {
                self.bind_operator(&agregat.input)?;
                self.context.add_variable(
                    agregat.alias.clone(),
                    VariableInfo {
                        name: agregat.alias.clone(),
                        data_type: LogicalType::Any,
                        is_node: false,
                        is_edge: false,
                    },
                );
                Ok(())
            }
            LogicalOperator::MapCollect(mc) => {
                self.bind_operator(&mc.input)?;
                self.context.add_variable(
                    mc.alias.clone(),
                    VariableInfo {
                        name: mc.alias.clone(),
                        data_type: LogicalType::Any,
                        is_node: false,
                        is_edge: false,
                    },
                );
                Ok(())
            }
            LogicalOperator::Except(except) => {
                self.bind_operator(&except.left)?;
                self.bind_operator(&except.right)?;
                Ok(())
            }
            LogicalOperator::Intersect(intersect) => {
                self.bind_operator(&intersect.left)?;
                self.bind_operator(&intersect.right)?;
                Ok(())
            }
            LogicalOperator::Otherwise(otherwise) => {
                self.bind_operator(&otherwise.left)?;
                self.bind_operator(&otherwise.right)?;
                Ok(())
            }
            LogicalOperator::Apply(apply) => {
                self.bind_operator(&apply.input)?;
                self.bind_operator(&apply.subplan)?;
                // Register output columns from the subplan so the outer Return
                // can reference them (e.g., VALUE subquery lifting).
                Self::register_subplan_columns(&apply.subplan, &mut self.context);
                Ok(())
            }
            LogicalOperator::MultiWayJoin(mwj) => {
                for input in &mwj.inputs {
                    self.bind_operator(input)?;
                }
                for cond in &mwj.conditions {
                    self.validate_expression(&cond.left)?;
                    self.validate_expression(&cond.right)?;
                }
                Ok(())
            }
            LogicalOperator::ParameterScan(param_scan) => {
                // Register parameter columns as variables (injected by outer Apply). One
                // that the outer row already bound keeps its kind.
                for col in &param_scan.columns {
                    if self.context.contains(col) {
                        continue;
                    }
                    self.context.add_variable(
                        col.clone(),
                        VariableInfo {
                            name: col.clone(),
                            data_type: LogicalType::Any,
                            is_node: true,
                            is_edge: false,
                        },
                    );
                }
                Ok(())
            }
            // DDL operators don't need binding: they're handled before the binder
            LogicalOperator::CreatePropertyGraph(_) => Ok(()),
            // Procedure calls: register yielded columns as variables for downstream operators
            LogicalOperator::CallProcedure(call) => {
                if let Some(yields) = &call.yield_items {
                    for item in yields {
                        let var_name = item.alias.as_deref().unwrap_or(&item.field_name);
                        self.context.add_variable(
                            var_name.to_string(),
                            VariableInfo {
                                name: var_name.to_string(),
                                data_type: LogicalType::Any,
                                is_node: false,
                                is_edge: false,
                            },
                        );
                    }
                }
                Ok(())
            }
            LogicalOperator::LoadData(load) => {
                // The row variable is bound as Any (Map or List depending on WITH HEADERS)
                self.context.add_variable(
                    load.variable.clone(),
                    VariableInfo {
                        name: load.variable.clone(),
                        data_type: LogicalType::Any,
                        is_node: false,
                        is_edge: false,
                    },
                );
                Ok(())
            }
        }
    }

    /// Lie la colonne où un `MERGE` dit s'il a créé, quand il en a une.
    fn lier_le_temoin(&mut self, created_flag: Option<&String>) {
        if let Some(temoin) = created_flag {
            self.context.add_variable(
                temoin.clone(),
                VariableInfo {
                    name: temoin.clone(),
                    data_type: LogicalType::Bool,
                    is_node: false,
                    is_edge: false,
                },
            );
        }
    }

    /// Binds the input and the variables of an RDF scan.
    fn bind_rdf_scan<'a>(
        &mut self,
        input: Option<&LogicalOperator>,
        components: impl IntoIterator<Item = &'a TripleComponent>,
    ) -> Result<()> {
        if let Some(input) = input {
            self.bind_operator(input)?;
        }
        for component in components {
            if let TripleComponent::Variable(name) = component
                && !self.context.contains(name)
            {
                self.context.add_variable(
                    name.clone(),
                    VariableInfo {
                        name: name.clone(),
                        data_type: LogicalType::Any, // RDF term
                        is_node: false,
                        is_edge: false,
                    },
                );
            }
        }
        Ok(())
    }

    /// Binds a node scan operator.
    fn bind_node_scan(&mut self, scan: &NodeScanOp) -> Result<()> {
        // First bind the input if present
        if let Some(ref input) = scan.input {
            self.bind_operator(input)?;
        }

        // Add the scanned variable to scope
        self.context.add_variable(
            scan.variable.clone(),
            VariableInfo {
                name: scan.variable.clone(),
                data_type: LogicalType::Node,
                is_node: true,
                is_edge: false,
            },
        );

        Ok(())
    }

    /// Binds an expand operator.
    fn bind_expand(&mut self, expand: &ExpandOp) -> Result<()> {
        // First bind the input
        self.bind_operator(&expand.input)?;

        // Validate that the source variable is defined
        if !self.context.contains(&expand.from_variable) {
            return Err(undefined_variable_error(
                &expand.from_variable,
                &self.context,
                " in EXPAND",
            ));
        }

        // Validate that the source is a node
        if let Some(info) = self.context.get(&expand.from_variable)
            && !info.is_node
        {
            return Err(binding_error(format!(
                "Variable '{}' is not a node, cannot expand from it",
                expand.from_variable
            )));
        }

        // Add edge variable if present
        if let Some(ref edge_var) = expand.edge_variable {
            self.context.add_variable(
                edge_var.clone(),
                VariableInfo {
                    name: edge_var.clone(),
                    data_type: LogicalType::Edge,
                    is_node: false,
                    is_edge: true,
                },
            );
        }

        // Add target variable
        self.context.add_variable(
            expand.to_variable.clone(),
            VariableInfo {
                name: expand.to_variable.clone(),
                data_type: LogicalType::Node,
                is_node: true,
                is_edge: false,
            },
        );

        // Add path variables for variable-length paths
        if let Some(ref path_alias) = expand.path_alias {
            self.declarer_un_chemin(path_alias);
        }

        Ok(())
    }

    fn declarer_une_relation(&mut self, nom: &str) {
        self.context.add_variable(
            nom.to_string(),
            VariableInfo {
                name: nom.to_string(),
                data_type: LogicalType::Edge,
                is_node: false,
                is_edge: true,
            },
        );
    }

    /// Déclare un chemin nommé et les colonnes qui le portent : `length(p)`, `nodes(p)` et
    /// `edges(p)` se lisent dans les leurs.
    fn declarer_un_chemin(&mut self, alias: &str) {
        for (nom, data_type) in [
            (alias.to_string(), LogicalType::Any),
            (format!("_path_length_{alias}"), LogicalType::Int64),
            (format!("_path_nodes_{alias}"), LogicalType::Any),
            (format!("_path_edges_{alias}"), LogicalType::Any),
        ] {
            self.context.add_variable(
                nom.clone(),
                VariableInfo {
                    name: nom,
                    data_type,
                    is_node: false,
                    is_edge: false,
                },
            );
        }
    }

    /// Binds a filter operator.
    fn bind_filter(&mut self, filter: &FilterOp) -> Result<()> {
        // First bind the input
        self.bind_operator(&filter.input)?;

        // Validate the predicate expression
        self.validate_expression(&filter.predicate)?;

        Ok(())
    }

    /// Registers output columns from a subplan into the binding context.
    /// Walks through wrapping operators to find a Return and extracts column names.
    fn register_subplan_columns(plan: &LogicalOperator, ctx: &mut BindingContext) {
        match plan {
            LogicalOperator::Return(ret) => {
                for item in &ret.items {
                    let col_name = if let Some(alias) = &item.alias {
                        alias.clone()
                    } else {
                        match &item.expression {
                            LogicalExpression::Variable(name) => name.clone(),
                            LogicalExpression::Property { variable, property } => {
                                format!("{variable}.{property}")
                            }
                            _ => continue,
                        }
                    };
                    // Une variable rendue telle quelle désigne toujours ce qu'elle désignait
                    // dans le sous-plan, qui vient d'être lié : un nœud reste un nœud (#582).
                    let rendue = match &item.expression {
                        LogicalExpression::Variable(nom) => ctx.get(nom),
                        _ => None,
                    };
                    let (data_type, is_node, is_edge) = match rendue {
                        Some(info) => (info.data_type.clone(), info.is_node, info.is_edge),
                        None => (LogicalType::Any, false, false),
                    };
                    ctx.add_variable(
                        col_name.clone(),
                        VariableInfo {
                            name: col_name,
                            data_type,
                            is_node,
                            is_edge,
                        },
                    );
                }
            }
            LogicalOperator::Sort(s) => Self::register_subplan_columns(&s.input, ctx),
            LogicalOperator::Limit(l) => Self::register_subplan_columns(&l.input, ctx),
            LogicalOperator::Distinct(d) => Self::register_subplan_columns(&d.input, ctx),
            LogicalOperator::Aggregate(agg) => {
                // Aggregate produces named output columns
                for expr in &agg.aggregates {
                    if let Some(alias) = &expr.alias {
                        ctx.add_variable(
                            alias.clone(),
                            VariableInfo {
                                name: alias.clone(),
                                data_type: LogicalType::Any,
                                is_node: false,
                                is_edge: false,
                            },
                        );
                    }
                }
            }
            _ => {}
        }
    }

    /// `p AS q` : un chemin nommé garde ses colonnes cachées (longueur, nœuds, arêtes) sous
    /// le nouvel alias.
    fn renommer_un_chemin(&mut self, expression: &LogicalExpression, alias: &str) {
        let LogicalExpression::Variable(source) = expression else {
            return;
        };
        for (prefixe, data_type) in [
            ("_path_length_", LogicalType::Int64),
            ("_path_nodes_", LogicalType::Any),
            ("_path_edges_", LogicalType::Any),
        ] {
            if self.context.contains(&format!("{prefixe}{source}")) {
                let name = format!("{prefixe}{alias}");
                self.context.add_variable(
                    name.clone(),
                    VariableInfo {
                        name,
                        data_type,
                        is_node: false,
                        is_edge: false,
                    },
                );
            }
        }
    }

    /// Binds a return operator.
    fn bind_return(&mut self, ret: &ReturnOp) -> Result<()> {
        // First bind the input
        self.bind_operator(&ret.input)?;

        // Validate all return expressions and register aliases
        // (aliases must be visible to parent Sort for ORDER BY resolution)
        for item in &ret.items {
            self.validate_return_item(item)?;
            if let Some(ref alias) = item.alias {
                let data_type = self.infer_expression_type(&item.expression);
                // `RETURN z AS x` : `x` désigne ce que désignait `z`. La clause qui suit le
                // `CALL { … }` peut en partir (#582).
                let (is_node, is_edge) = match &item.expression {
                    LogicalExpression::Variable(nom) => (self.context.get(nom))
                        .map_or((false, false), |info| (info.is_node, info.is_edge)),
                    _ => (false, false),
                };
                self.context.add_variable(
                    alias.clone(),
                    VariableInfo {
                        name: alias.clone(),
                        data_type,
                        is_node,
                        is_edge,
                    },
                );
                self.renommer_un_chemin(&item.expression, alias);
            }
        }

        Ok(())
    }

    /// Validates a return item.
    fn validate_return_item(&mut self, item: &ReturnItem) -> Result<()> {
        self.validate_expression(&item.expression)
    }

    /// Validates that an expression only references defined variables.
    fn validate_expression(&mut self, expr: &LogicalExpression) -> Result<()> {
        match expr {
            LogicalExpression::Variable(name) => {
                // "*" is a wildcard marker for RETURN *, expanded by the planner
                if name == "*" {
                    return Ok(());
                }
                if !self.context.contains(name) && !name.starts_with("_anon_") {
                    return Err(undefined_variable_error(name, &self.context, ""));
                }
                Ok(())
            }
            LogicalExpression::Property { variable, .. } => {
                if !self.context.contains(variable) && !variable.starts_with("_anon_") {
                    return Err(undefined_variable_error(
                        variable,
                        &self.context,
                        " in property access",
                    ));
                }
                Ok(())
            }
            LogicalExpression::Literal(_) => Ok(()),
            LogicalExpression::Binary { left, right, .. } => {
                self.validate_expression(left)?;
                self.validate_expression(right)
            }
            LogicalExpression::Unary { operand, .. } => self.validate_expression(operand),
            LogicalExpression::FunctionCall { args, .. } => {
                for arg in args {
                    self.validate_expression(arg)?;
                }
                Ok(())
            }
            LogicalExpression::List(items) => {
                for item in items {
                    self.validate_expression(item)?;
                }
                Ok(())
            }
            LogicalExpression::Map(pairs) => {
                for (_, value) in pairs {
                    self.validate_expression(value)?;
                }
                Ok(())
            }
            LogicalExpression::IndexAccess { base, index } => {
                self.validate_expression(base)?;
                self.validate_expression(index)
            }
            LogicalExpression::SliceAccess { base, start, end } => {
                self.validate_expression(base)?;
                if let Some(s) = start {
                    self.validate_expression(s)?;
                }
                if let Some(e) = end {
                    self.validate_expression(e)?;
                }
                Ok(())
            }
            LogicalExpression::Case {
                operand,
                when_clauses,
                else_clause,
            } => {
                if let Some(op) = operand {
                    self.validate_expression(op)?;
                }
                for (cond, result) in when_clauses {
                    self.validate_expression(cond)?;
                    self.validate_expression(result)?;
                }
                if let Some(else_expr) = else_clause {
                    self.validate_expression(else_expr)?;
                }
                Ok(())
            }
            // Parameter references are validated externally
            LogicalExpression::Parameter(_) => Ok(()),
            // labels(n), type(e), id(n) need the variable to be defined
            LogicalExpression::Labels(var)
            | LogicalExpression::Type(var)
            | LogicalExpression::Id(var) => {
                if !self.context.contains(var) && !var.starts_with("_anon_") {
                    return Err(undefined_variable_error(var, &self.context, " in function"));
                }
                Ok(())
            }
            LogicalExpression::ListComprehension { list_expr, .. } => {
                // Validate the list expression against the outer context.
                // The filter and map expressions use the iteration variable
                // which is locally scoped, so we skip validating them here.
                self.validate_expression(list_expr)?;
                Ok(())
            }
            LogicalExpression::ListPredicate { list_expr, .. } => {
                // Validate the list expression against the outer context.
                // The predicate uses the iteration variable which is locally
                // scoped, so we skip validating it against the outer context.
                self.validate_expression(list_expr)?;
                Ok(())
            }
            LogicalExpression::ExistsSubquery(subquery)
            | LogicalExpression::CountSubquery(subquery)
            | LogicalExpression::ValueSubquery(subquery) => {
                // Subqueries have their own binding context
                // For now, just validate the structure exists
                let _ = subquery; // Would need recursive binding
                Ok(())
            }
            LogicalExpression::PatternComprehension {
                subplan,
                projection,
            } => {
                // Bind the subplan to register pattern variables (e.g., `f` in `(p)-[:KNOWS]->(f)`)
                self.bind_operator(subplan)?;
                // Now validate the projection expression (e.g., `f.name`)
                self.validate_expression(projection)
            }
            LogicalExpression::MapProjection { base, entries } => {
                if !self.context.contains(base) && !base.starts_with("_anon_") {
                    return Err(undefined_variable_error(
                        base,
                        &self.context,
                        " in map projection",
                    ));
                }
                for entry in entries {
                    if let crate::query::plan::MapProjectionEntry::LiteralEntry(_, expr) = entry {
                        self.validate_expression(expr)?;
                    }
                }
                Ok(())
            }
            LogicalExpression::Reduce {
                accumulator,
                initial,
                variable,
                list,
                expression,
            } => {
                self.validate_expression(initial)?;
                self.validate_expression(list)?;
                // accumulator and variable are locally scoped: inject them
                // into context, validate body, then remove
                let had_acc = self.context.contains(accumulator);
                let had_var = self.context.contains(variable);
                if !had_acc {
                    self.context.add_variable(
                        accumulator.clone(),
                        VariableInfo {
                            name: accumulator.clone(),
                            data_type: LogicalType::Any,
                            is_node: false,
                            is_edge: false,
                        },
                    );
                }
                if !had_var {
                    self.context.add_variable(
                        variable.clone(),
                        VariableInfo {
                            name: variable.clone(),
                            data_type: LogicalType::Any,
                            is_node: false,
                            is_edge: false,
                        },
                    );
                }
                self.validate_expression(expression)?;
                if !had_acc {
                    self.context.remove_variable(accumulator);
                }
                if !had_var {
                    self.context.remove_variable(variable);
                }
                Ok(())
            }
        }
    }

    /// Infers the type of an expression for use in WITH clause aliasing.
    fn infer_expression_type(&self, expr: &LogicalExpression) -> LogicalType {
        match expr {
            LogicalExpression::Variable(name) => {
                // Look up the variable type from context
                self.context
                    .get(name)
                    .map_or(LogicalType::Any, |info| info.data_type.clone())
            }
            LogicalExpression::Property { .. } => LogicalType::Any, // Properties can be any type
            LogicalExpression::Literal(value) => {
                // Infer type from literal value
                use obrain_common::types::Value;
                match value {
                    Value::Bool(_) => LogicalType::Bool,
                    Value::Int64(_) => LogicalType::Int64,
                    Value::Float64(_) => LogicalType::Float64,
                    Value::String(_) => LogicalType::String,
                    Value::List(_) => LogicalType::Any, // Complex type
                    Value::Map(_) => LogicalType::Any,  // Complex type
                    Value::Null => LogicalType::Any,
                    _ => LogicalType::Any,
                }
            }
            LogicalExpression::Binary { .. } => LogicalType::Any, // Could be bool or numeric
            LogicalExpression::Unary { .. } => LogicalType::Any,
            LogicalExpression::FunctionCall { name, .. } => {
                // Infer based on function name
                match name.to_lowercase().as_str() {
                    "count" | "sum" | "id" => LogicalType::Int64,
                    "avg" => LogicalType::Float64,
                    "type" => LogicalType::String,
                    // List-returning functions use Any since we don't track element type
                    "labels" | "collect" => LogicalType::Any,
                    _ => LogicalType::Any,
                }
            }
            LogicalExpression::List(_) => LogicalType::Any, // Complex type
            LogicalExpression::Map(_) => LogicalType::Any,  // Complex type
            _ => LogicalType::Any,
        }
    }

    /// Binds a join operator.
    fn bind_join(&mut self, join: &crate::query::plan::JoinOp) -> Result<()> {
        // Bind both sides of the join
        self.bind_operator(&join.left)?;
        self.bind_operator(&join.right)?;

        // Validate join conditions
        for condition in &join.conditions {
            self.validate_expression(&condition.left)?;
            self.validate_expression(&condition.right)?;
        }

        Ok(())
    }

    /// Binds an aggregate operator.
    fn bind_aggregate(&mut self, agg: &crate::query::plan::AggregateOp) -> Result<()> {
        // Bind the input first
        self.bind_operator(&agg.input)?;

        // Validate group by expressions
        for expr in &agg.group_by {
            self.validate_expression(expr)?;
        }

        // Validate aggregate expressions
        for agg_expr in &agg.aggregates {
            if let Some(ref expr) = agg_expr.expression {
                self.validate_expression(expr)?;
            }
            // Add the alias as a new variable if present
            if let Some(ref alias) = agg_expr.alias {
                self.context.add_variable(
                    alias.clone(),
                    VariableInfo {
                        name: alias.clone(),
                        data_type: LogicalType::Any,
                        is_node: false,
                        is_edge: false,
                    },
                );
            }
        }

        // Register group-by output column names so ORDER BY / HAVING
        // can reference them (e.g. "n.city" from Property(n, city)).
        for col_name in crate::query::planner::common::group_key_column_names(&agg.group_by) {
            if !self.context.contains(&col_name) {
                self.context.add_variable(
                    col_name.clone(),
                    VariableInfo {
                        name: col_name,
                        data_type: LogicalType::Any,
                        is_node: false,
                        is_edge: false,
                    },
                );
            }
        }

        Ok(())
    }

    /// Returns the number of RETURN columns from the outermost Return operator
    /// in a logical operator tree, or `None` if no Return is found.
    fn return_column_count(op: &LogicalOperator) -> Option<usize> {
        match op {
            LogicalOperator::Return(ret) => Some(ret.items.len()),
            LogicalOperator::Distinct(d) => Self::return_column_count(&d.input),
            LogicalOperator::Sort(s) => Self::return_column_count(&s.input),
            LogicalOperator::Limit(l) => Self::return_column_count(&l.input),
            LogicalOperator::Skip(s) => Self::return_column_count(&s.input),
            _ => None,
        }
    }
}

impl Default for Binder {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::plan::{BinaryOp, FilterOp};

    #[test]
    fn test_bind_simple_scan() {
        let plan = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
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

        let mut binder = Binder::new();
        let result = binder.bind(&plan);

        assert!(result.is_ok());
        let ctx = result.unwrap();
        assert!(ctx.contains("n"));
        assert!(ctx.get("n").unwrap().is_node);
    }

    #[test]
    fn test_bind_undefined_variable() {
        let plan = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![ReturnItem {
                expression: LogicalExpression::Variable("undefined".to_string()),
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

        let mut binder = Binder::new();
        let result = binder.bind(&plan);

        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.to_string().contains("Undefined variable"));
    }

    #[test]
    fn test_bind_property_access() {
        let plan = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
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

        let mut binder = Binder::new();
        let result = binder.bind(&plan);

        assert!(result.is_ok());
    }

    #[test]
    fn test_bind_filter_with_undefined_variable() {
        let plan = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![ReturnItem {
                expression: LogicalExpression::Variable("n".to_string()),
                alias: None,
            }],
            distinct: false,
            input: Box::new(LogicalOperator::Filter(FilterOp {
                predicate: LogicalExpression::Binary {
                    left: Box::new(LogicalExpression::Property {
                        variable: "m".to_string(), // undefined!
                        property: "age".to_string(),
                    }),
                    op: BinaryOp::Gt,
                    right: Box::new(LogicalExpression::Literal(
                        obrain_common::types::Value::Int64(30),
                    )),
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

        let mut binder = Binder::new();
        let result = binder.bind(&plan);

        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.to_string().contains("Undefined variable 'm'"));
    }

    #[test]
    fn test_bind_expand() {
        use crate::query::plan::{ExpandDirection, ExpandOp, PathMode};

        let plan = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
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
                edge_variable: Some("e".to_string()),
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

        let mut binder = Binder::new();
        let result = binder.bind(&plan);

        assert!(result.is_ok());
        let ctx = result.unwrap();
        assert!(ctx.contains("a"));
        assert!(ctx.contains("b"));
        assert!(ctx.contains("e"));
        assert!(ctx.get("a").unwrap().is_node);
        assert!(ctx.get("b").unwrap().is_node);
        assert!(ctx.get("e").unwrap().is_edge);
    }

    #[test]
    fn test_bind_expand_from_undefined_variable() {
        // Tests that expanding from an undefined variable produces a clear error
        use crate::query::plan::{ExpandDirection, ExpandOp, PathMode};

        let plan = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![ReturnItem {
                expression: LogicalExpression::Variable("b".to_string()),
                alias: None,
            }],
            distinct: false,
            input: Box::new(LogicalOperator::Expand(ExpandOp {
                from_variable: "undefined".to_string(), // not defined!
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
        }));

        let mut binder = Binder::new();
        let result = binder.bind(&plan);

        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(
            err.to_string().contains("Undefined variable 'undefined'"),
            "Expected error about undefined variable, got: {}",
            err
        );
    }

    #[test]
    fn test_bind_return_with_aggregate_and_non_aggregate() {
        // Tests binding of aggregate functions alongside regular expressions
        let plan = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![
                ReturnItem {
                    expression: LogicalExpression::FunctionCall {
                        name: "count".to_string(),
                        args: vec![LogicalExpression::Variable("n".to_string())],
                        distinct: false,
                    },
                    alias: Some("cnt".to_string()),
                },
                ReturnItem {
                    expression: LogicalExpression::Literal(obrain_common::types::Value::Int64(1)),
                    alias: Some("one".to_string()),
                },
            ],
            distinct: false,
            input: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                variable: "n".to_string(),
                label: Some("Person".to_string()),
                input: None,
                pushdown_hint: None,
            })),
        }));

        let mut binder = Binder::new();
        let result = binder.bind(&plan);

        // This should succeed - count(n) with literal is valid
        assert!(result.is_ok());
    }

    #[test]
    fn test_bind_nested_property_access() {
        // Tests that nested property access on the same variable works
        let plan = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![
                ReturnItem {
                    expression: LogicalExpression::Property {
                        variable: "n".to_string(),
                        property: "name".to_string(),
                    },
                    alias: None,
                },
                ReturnItem {
                    expression: LogicalExpression::Property {
                        variable: "n".to_string(),
                        property: "age".to_string(),
                    },
                    alias: None,
                },
            ],
            distinct: false,
            input: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                variable: "n".to_string(),
                label: Some("Person".to_string()),
                input: None,
                pushdown_hint: None,
            })),
        }));

        let mut binder = Binder::new();
        let result = binder.bind(&plan);

        assert!(result.is_ok());
    }

    #[test]
    fn test_bind_binary_expression_with_undefined() {
        // Tests that binary expressions with undefined variables produce errors
        let plan = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![ReturnItem {
                expression: LogicalExpression::Binary {
                    left: Box::new(LogicalExpression::Property {
                        variable: "n".to_string(),
                        property: "age".to_string(),
                    }),
                    op: BinaryOp::Add,
                    right: Box::new(LogicalExpression::Property {
                        variable: "m".to_string(), // undefined!
                        property: "age".to_string(),
                    }),
                },
                alias: Some("total".to_string()),
            }],
            distinct: false,
            input: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                variable: "n".to_string(),
                label: None,
                input: None,
                pushdown_hint: None,
            })),
        }));

        let mut binder = Binder::new();
        let result = binder.bind(&plan);

        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("Undefined variable 'm'")
        );
    }

    #[test]
    fn test_bind_duplicate_variable_definition() {
        // Tests behavior when the same variable is defined twice (via two NodeScans)
        // This is typically not allowed or the second shadows the first
        use crate::query::plan::{JoinOp, JoinType};

        let plan = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![ReturnItem {
                expression: LogicalExpression::Variable("n".to_string()),
                alias: None,
            }],
            distinct: false,
            input: Box::new(LogicalOperator::Join(JoinOp {
                left: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                    variable: "n".to_string(),
                    label: Some("A".to_string()),
                    input: None,
                    pushdown_hint: None,
                })),
                right: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                    variable: "m".to_string(), // different variable is fine
                    label: Some("B".to_string()),
                    input: None,
                    pushdown_hint: None,
                })),
                join_type: JoinType::Inner,
                conditions: vec![],
            })),
        }));

        let mut binder = Binder::new();
        let result = binder.bind(&plan);

        // Join with different variables should work
        assert!(result.is_ok());
        let ctx = result.unwrap();
        assert!(ctx.contains("n"));
        assert!(ctx.contains("m"));
    }

    #[test]
    fn test_bind_function_with_wrong_arity() {
        // Tests that functions with wrong number of arguments are handled
        // (behavior depends on whether binder validates arity)
        let plan = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![ReturnItem {
                expression: LogicalExpression::FunctionCall {
                    name: "count".to_string(),
                    args: vec![], // count() needs an argument
                    distinct: false,
                },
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

        let mut binder = Binder::new();
        let result = binder.bind(&plan);

        // The binder may or may not catch this - if it passes, execution will fail
        // This test documents current behavior
        // If binding fails, that's fine; if it passes, execution will handle it
        let _ = result; // We're just testing it doesn't panic
    }

    // --- Mutation operator validation ---

    #[test]
    fn test_create_edge_rejects_undefined_source() {
        use crate::query::plan::CreateEdgeOp;

        let plan = LogicalPlan::new(LogicalOperator::CreateEdge(CreateEdgeOp {
            variable: Some("e".to_string()),
            from_variable: "ghost".to_string(), // not defined!
            to_variable: "b".to_string(),
            edge_type: "KNOWS".to_string(),
            properties: vec![],
            input: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                variable: "b".to_string(),
                label: None,
                input: None,
                pushdown_hint: None,
            })),
        }));

        let mut binder = Binder::new();
        let err = binder.bind(&plan).unwrap_err();
        assert!(
            err.to_string().contains("Undefined variable 'ghost'"),
            "Should reject undefined source variable, got: {err}"
        );
    }

    #[test]
    fn test_create_edge_rejects_undefined_target() {
        use crate::query::plan::CreateEdgeOp;

        let plan = LogicalPlan::new(LogicalOperator::CreateEdge(CreateEdgeOp {
            variable: None,
            from_variable: "a".to_string(),
            to_variable: "missing".to_string(), // not defined!
            edge_type: "KNOWS".to_string(),
            properties: vec![],
            input: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                variable: "a".to_string(),
                label: None,
                input: None,
                pushdown_hint: None,
            })),
        }));

        let mut binder = Binder::new();
        let err = binder.bind(&plan).unwrap_err();
        assert!(
            err.to_string().contains("Undefined variable 'missing'"),
            "Should reject undefined target variable, got: {err}"
        );
    }

    #[test]
    fn test_create_edge_validates_property_expressions() {
        use crate::query::plan::CreateEdgeOp;

        // Source and target defined, but property references undefined variable
        let plan = LogicalPlan::new(LogicalOperator::CreateEdge(CreateEdgeOp {
            variable: Some("e".to_string()),
            from_variable: "a".to_string(),
            to_variable: "b".to_string(),
            edge_type: "KNOWS".to_string(),
            properties: vec![(
                "since".to_string(),
                LogicalExpression::Property {
                    variable: "x".to_string(), // undefined!
                    property: "year".to_string(),
                },
            )],
            input: Box::new(LogicalOperator::Join(crate::query::plan::JoinOp {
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
                join_type: crate::query::plan::JoinType::Inner,
                conditions: vec![],
            })),
        }));

        let mut binder = Binder::new();
        let err = binder.bind(&plan).unwrap_err();
        assert!(err.to_string().contains("Undefined variable 'x'"));
    }

    #[test]
    fn test_set_property_rejects_undefined_variable() {
        use crate::query::plan::SetPropertyOp;

        let plan = LogicalPlan::new(LogicalOperator::SetProperty(SetPropertyOp {
            variable: "ghost".to_string(),
            properties: vec![(
                "name".to_string(),
                LogicalExpression::Literal(obrain_common::types::Value::String("Alix".into())),
            )],
            replace: false,
            is_edge: false,
            remove: false,
            input: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                variable: "n".to_string(),
                label: None,
                input: None,
                pushdown_hint: None,
            })),
        }));

        let mut binder = Binder::new();
        let err = binder.bind(&plan).unwrap_err();
        assert!(
            err.to_string().contains("in SET"),
            "Error should indicate SET context, got: {err}"
        );
    }

    #[test]
    fn test_delete_node_rejects_undefined_variable() {
        use crate::query::plan::DeleteNodeOp;

        let plan = LogicalPlan::new(LogicalOperator::DeleteNode(DeleteNodeOp {
            variable: "phantom".to_string(),
            detach: false,
            input: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                variable: "n".to_string(),
                label: None,
                input: None,
                pushdown_hint: None,
            })),
        }));

        let mut binder = Binder::new();
        let err = binder.bind(&plan).unwrap_err();
        assert!(err.to_string().contains("Undefined variable 'phantom'"));
    }

    #[test]
    fn test_delete_edge_rejects_undefined_variable() {
        use crate::query::plan::DeleteEdgeOp;

        let plan = LogicalPlan::new(LogicalOperator::DeleteEdge(DeleteEdgeOp {
            variable: "gone".to_string(),
            input: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                variable: "n".to_string(),
                label: None,
                input: None,
                pushdown_hint: None,
            })),
        }));

        let mut binder = Binder::new();
        let err = binder.bind(&plan).unwrap_err();
        assert!(err.to_string().contains("Undefined variable 'gone'"));
    }

    // --- WITH/Project clause ---

    #[test]
    fn test_project_alias_becomes_available_downstream() {
        use crate::query::plan::{ProjectOp, Projection};

        // WITH n.name AS person_name RETURN person_name
        let plan = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![ReturnItem {
                expression: LogicalExpression::Variable("person_name".to_string()),
                alias: None,
            }],
            distinct: false,
            input: Box::new(LogicalOperator::Project(ProjectOp {
                projections: vec![Projection {
                    expression: LogicalExpression::Property {
                        variable: "n".to_string(),
                        property: "name".to_string(),
                    },
                    alias: Some("person_name".to_string()),
                }],
                input: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                    variable: "n".to_string(),
                    label: None,
                    input: None,
                    pushdown_hint: None,
                })),
                pass_through_input: false,
            })),
        }));

        let mut binder = Binder::new();
        let ctx = binder.bind(&plan).unwrap();
        assert!(
            ctx.contains("person_name"),
            "WITH alias should be available to RETURN"
        );
    }

    #[test]
    fn test_project_rejects_undefined_expression() {
        use crate::query::plan::{ProjectOp, Projection};

        let plan = LogicalPlan::new(LogicalOperator::Project(ProjectOp {
            projections: vec![Projection {
                expression: LogicalExpression::Variable("nope".to_string()),
                alias: Some("x".to_string()),
            }],
            input: Box::new(LogicalOperator::Empty),
            pass_through_input: false,
        }));

        let mut binder = Binder::new();
        let result = binder.bind(&plan);
        assert!(result.is_err(), "WITH on undefined variable should fail");
    }

    // --- UNWIND ---

    #[test]
    fn test_unwind_adds_element_variable() {
        use crate::query::plan::UnwindOp;

        let plan = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![ReturnItem {
                expression: LogicalExpression::Variable("item".to_string()),
                alias: None,
            }],
            distinct: false,
            input: Box::new(LogicalOperator::Unwind(UnwindOp {
                expression: LogicalExpression::List(vec![
                    LogicalExpression::Literal(obrain_common::types::Value::Int64(1)),
                    LogicalExpression::Literal(obrain_common::types::Value::Int64(2)),
                ]),
                variable: "item".to_string(),
                ordinality_var: None,
                offset_var: None,
                input: Box::new(LogicalOperator::Empty),
            })),
        }));

        let mut binder = Binder::new();
        let ctx = binder.bind(&plan).unwrap();
        assert!(ctx.contains("item"), "UNWIND variable should be in scope");
        let info = ctx.get("item").unwrap();
        assert!(
            !info.is_node && !info.is_edge,
            "UNWIND variable is not a graph element"
        );
    }

    // --- MERGE ---

    #[test]
    fn test_merge_adds_variable_and_validates_properties() {
        use crate::query::plan::MergeOp;

        let plan = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![ReturnItem {
                expression: LogicalExpression::Variable("m".to_string()),
                alias: None,
            }],
            distinct: false,
            input: Box::new(LogicalOperator::Merge(MergeOp {
                variable: "m".to_string(),
                labels: vec!["Person".to_string()],
                match_properties: vec![(
                    "name".to_string(),
                    LogicalExpression::Literal(obrain_common::types::Value::String("Alix".into())),
                )],
                on_create: vec![(
                    "created".to_string(),
                    LogicalExpression::Literal(obrain_common::types::Value::Bool(true)),
                )],
                on_match: vec![(
                    "updated".to_string(),
                    LogicalExpression::Literal(obrain_common::types::Value::Bool(true)),
                )],
                created_flag: None,
                input: Box::new(LogicalOperator::Empty),
            })),
        }));

        let mut binder = Binder::new();
        let ctx = binder.bind(&plan).unwrap();
        assert!(ctx.contains("m"));
        assert!(
            ctx.get("m").unwrap().is_node,
            "MERGE variable should be a node"
        );
    }

    #[test]
    fn test_merge_rejects_undefined_in_on_create() {
        use crate::query::plan::MergeOp;

        let plan = LogicalPlan::new(LogicalOperator::Merge(MergeOp {
            variable: "m".to_string(),
            labels: vec![],
            match_properties: vec![],
            on_create: vec![(
                "name".to_string(),
                LogicalExpression::Property {
                    variable: "other".to_string(), // undefined!
                    property: "name".to_string(),
                },
            )],
            on_match: vec![],
            created_flag: None,
            input: Box::new(LogicalOperator::Empty),
        }));

        let mut binder = Binder::new();
        let result = binder.bind(&plan);
        assert!(
            result.is_err(),
            "ON CREATE referencing undefined variable should fail"
        );
    }

    // --- ShortestPath ---

    #[test]
    fn test_shortest_path_rejects_undefined_source() {
        use crate::query::plan::{ExpandDirection, ShortestPathOp};

        let plan = LogicalPlan::new(LogicalOperator::ShortestPath(ShortestPathOp {
            input: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                variable: "b".to_string(),
                label: None,
                input: None,
                pushdown_hint: None,
            })),
            source_var: "missing".to_string(), // not defined
            target_var: "b".to_string(),
            edge_types: vec![],
            direction: ExpandDirection::Both,
            path_alias: "p".to_string(),
            edge_variable: None,
            all_paths: false,
            selection: Default::default(),
            min_hops: 1,
            max_hops: None,
        }));

        let mut binder = Binder::new();
        let err = binder.bind(&plan).unwrap_err();
        assert!(
            err.to_string().contains("source in shortestPath"),
            "Error should mention shortestPath source context, got: {err}"
        );
    }

    #[test]
    fn test_shortest_path_adds_path_and_length_variables() {
        use crate::query::plan::{ExpandDirection, JoinOp, JoinType, ShortestPathOp};

        let plan = LogicalPlan::new(LogicalOperator::ShortestPath(ShortestPathOp {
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
            source_var: "a".to_string(),
            target_var: "b".to_string(),
            edge_types: vec!["ROAD".to_string()],
            direction: ExpandDirection::Outgoing,
            path_alias: "p".to_string(),
            edge_variable: None,
            all_paths: false,
            selection: Default::default(),
            min_hops: 1,
            max_hops: None,
        }));

        let mut binder = Binder::new();
        let ctx = binder.bind(&plan).unwrap();
        assert!(ctx.contains("p"), "Path alias should be bound");
        for cachee in ["_path_length_p", "_path_nodes_p", "_path_edges_p"] {
            assert!(ctx.contains(cachee), "{cachee} should be auto-created");
        }
    }

    // --- Expression validation edge cases ---

    #[test]
    fn test_case_expression_validates_all_branches() {
        let plan = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![ReturnItem {
                expression: LogicalExpression::Case {
                    operand: None,
                    when_clauses: vec![
                        (
                            LogicalExpression::Binary {
                                left: Box::new(LogicalExpression::Property {
                                    variable: "n".to_string(),
                                    property: "age".to_string(),
                                }),
                                op: BinaryOp::Gt,
                                right: Box::new(LogicalExpression::Literal(
                                    obrain_common::types::Value::Int64(18),
                                )),
                            },
                            LogicalExpression::Literal(obrain_common::types::Value::String(
                                "adult".into(),
                            )),
                        ),
                        (
                            // This branch references undefined variable
                            LogicalExpression::Property {
                                variable: "ghost".to_string(),
                                property: "flag".to_string(),
                            },
                            LogicalExpression::Literal(obrain_common::types::Value::String(
                                "flagged".into(),
                            )),
                        ),
                    ],
                    else_clause: Some(Box::new(LogicalExpression::Literal(
                        obrain_common::types::Value::String("other".into()),
                    ))),
                },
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

        let mut binder = Binder::new();
        let err = binder.bind(&plan).unwrap_err();
        assert!(
            err.to_string().contains("ghost"),
            "CASE should validate all when-clause conditions"
        );
    }

    #[test]
    fn test_case_expression_validates_else_clause() {
        let plan = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![ReturnItem {
                expression: LogicalExpression::Case {
                    operand: None,
                    when_clauses: vec![(
                        LogicalExpression::Literal(obrain_common::types::Value::Bool(true)),
                        LogicalExpression::Literal(obrain_common::types::Value::Int64(1)),
                    )],
                    else_clause: Some(Box::new(LogicalExpression::Property {
                        variable: "missing".to_string(),
                        property: "x".to_string(),
                    })),
                },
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

        let mut binder = Binder::new();
        let err = binder.bind(&plan).unwrap_err();
        assert!(
            err.to_string().contains("missing"),
            "CASE ELSE should validate its expression too"
        );
    }

    #[test]
    fn test_slice_access_validates_expressions() {
        let plan = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![ReturnItem {
                expression: LogicalExpression::SliceAccess {
                    base: Box::new(LogicalExpression::Variable("n".to_string())),
                    start: Some(Box::new(LogicalExpression::Variable(
                        "undefined_start".to_string(),
                    ))),
                    end: None,
                },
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

        let mut binder = Binder::new();
        let err = binder.bind(&plan).unwrap_err();
        assert!(err.to_string().contains("undefined_start"));
    }

    #[test]
    fn test_list_comprehension_validates_list_source() {
        let plan = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![ReturnItem {
                expression: LogicalExpression::ListComprehension {
                    variable: "x".to_string(),
                    list_expr: Box::new(LogicalExpression::Variable("not_defined".to_string())),
                    filter_expr: None,
                    map_expr: Box::new(LogicalExpression::Variable("x".to_string())),
                },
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

        let mut binder = Binder::new();
        let err = binder.bind(&plan).unwrap_err();
        assert!(
            err.to_string().contains("not_defined"),
            "List comprehension should validate source list expression"
        );
    }

    #[test]
    fn test_labels_type_id_reject_undefined() {
        // labels(x) where x is not defined
        let plan = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![ReturnItem {
                expression: LogicalExpression::Labels("x".to_string()),
                alias: None,
            }],
            distinct: false,
            input: Box::new(LogicalOperator::Empty),
        }));

        let mut binder = Binder::new();
        assert!(
            binder.bind(&plan).is_err(),
            "labels(x) on undefined x should fail"
        );

        // type(e) where e is not defined
        let plan2 = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![ReturnItem {
                expression: LogicalExpression::Type("e".to_string()),
                alias: None,
            }],
            distinct: false,
            input: Box::new(LogicalOperator::Empty),
        }));

        let mut binder2 = Binder::new();
        assert!(
            binder2.bind(&plan2).is_err(),
            "type(e) on undefined e should fail"
        );

        // id(n) where n is not defined
        let plan3 = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![ReturnItem {
                expression: LogicalExpression::Id("n".to_string()),
                alias: None,
            }],
            distinct: false,
            input: Box::new(LogicalOperator::Empty),
        }));

        let mut binder3 = Binder::new();
        assert!(
            binder3.bind(&plan3).is_err(),
            "id(n) on undefined n should fail"
        );
    }

    #[test]
    fn test_expand_rejects_non_node_source() {
        use crate::query::plan::{ExpandDirection, ExpandOp, PathMode, UnwindOp};

        // UNWIND [1,2] AS x  -- x is not a node
        // MATCH (x)-[:E]->(b)  -- should fail: x isn't a node
        let plan = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![ReturnItem {
                expression: LogicalExpression::Variable("b".to_string()),
                alias: None,
            }],
            distinct: false,
            input: Box::new(LogicalOperator::Expand(ExpandOp {
                from_variable: "x".to_string(),
                to_variable: "b".to_string(),
                edge_variable: None,
                direction: ExpandDirection::Outgoing,
                edge_types: vec![],
                min_hops: 1,
                max_hops: Some(1),
                repeated: false,
                input: Box::new(LogicalOperator::Unwind(UnwindOp {
                    expression: LogicalExpression::List(vec![]),
                    variable: "x".to_string(),
                    ordinality_var: None,
                    offset_var: None,
                    input: Box::new(LogicalOperator::Empty),
                })),
                path_alias: None,
                path_mode: PathMode::Walk,
                backwards: false,
            })),
        }));

        let mut binder = Binder::new();
        let err = binder.bind(&plan).unwrap_err();
        assert!(
            err.to_string().contains("not a node"),
            "Expanding from non-node should fail, got: {err}"
        );
    }

    #[test]
    fn test_add_label_rejects_undefined_variable() {
        use crate::query::plan::AddLabelOp;

        let plan = LogicalPlan::new(LogicalOperator::AddLabel(AddLabelOp {
            variable: "missing".to_string(),
            labels: vec!["Admin".to_string()],
            input: Box::new(LogicalOperator::Empty),
        }));

        let mut binder = Binder::new();
        let err = binder.bind(&plan).unwrap_err();
        assert!(err.to_string().contains("SET labels"));
    }

    #[test]
    fn test_remove_label_rejects_undefined_variable() {
        use crate::query::plan::RemoveLabelOp;

        let plan = LogicalPlan::new(LogicalOperator::RemoveLabel(RemoveLabelOp {
            variable: "missing".to_string(),
            labels: vec!["Admin".to_string()],
            input: Box::new(LogicalOperator::Empty),
        }));

        let mut binder = Binder::new();
        let err = binder.bind(&plan).unwrap_err();
        assert!(err.to_string().contains("REMOVE labels"));
    }

    #[test]
    fn test_sort_validates_key_expressions() {
        use crate::query::plan::{SortKey, SortOp, SortOrder};

        let plan = LogicalPlan::new(LogicalOperator::Sort(SortOp {
            keys: vec![SortKey {
                expression: LogicalExpression::Property {
                    variable: "missing".to_string(),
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
        }));

        let mut binder = Binder::new();
        assert!(
            binder.bind(&plan).is_err(),
            "ORDER BY on undefined variable should fail"
        );
    }

    #[test]
    fn test_create_node_adds_variable_before_property_validation() {
        use crate::query::plan::CreateNodeOp;

        // CREATE (n:Person {friend: n.name}) - referencing the node being created
        // The variable should be available for property expressions (self-reference)
        let plan = LogicalPlan::new(LogicalOperator::CreateNode(CreateNodeOp {
            variable: "n".to_string(),
            labels: vec!["Person".to_string()],
            properties: vec![(
                "self_ref".to_string(),
                LogicalExpression::Property {
                    variable: "n".to_string(),
                    property: "name".to_string(),
                },
            )],
            input: None,
        }));

        let mut binder = Binder::new();
        // This should succeed because CreateNode adds the variable before validating properties
        let ctx = binder.bind(&plan).unwrap();
        assert!(ctx.get("n").unwrap().is_node);
    }

    #[test]
    fn test_undefined_variable_suggests_similar() {
        // 'person' is defined, user types 'persn' - should get a suggestion
        let plan = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![ReturnItem {
                expression: LogicalExpression::Variable("persn".to_string()),
                alias: None,
            }],
            distinct: false,
            input: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                variable: "person".to_string(),
                label: None,
                input: None,
                pushdown_hint: None,
            })),
        }));

        let mut binder = Binder::new();
        let err = binder.bind(&plan).unwrap_err();
        let msg = err.to_string();
        // The error should contain the variable name at minimum
        assert!(
            msg.contains("persn"),
            "Error should mention the undefined variable"
        );
    }

    #[test]
    fn test_anon_variables_skip_validation() {
        // Variables starting with _anon_ are anonymous and should be silently accepted
        let plan = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![ReturnItem {
                expression: LogicalExpression::Variable("_anon_42".to_string()),
                alias: None,
            }],
            distinct: false,
            input: Box::new(LogicalOperator::Empty),
        }));

        let mut binder = Binder::new();
        let result = binder.bind(&plan);
        assert!(
            result.is_ok(),
            "Anonymous variables should bypass validation"
        );
    }

    #[test]
    fn test_map_expression_validates_values() {
        let plan = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![ReturnItem {
                expression: LogicalExpression::Map(vec![(
                    "key".to_string(),
                    LogicalExpression::Variable("undefined".to_string()),
                )]),
                alias: None,
            }],
            distinct: false,
            input: Box::new(LogicalOperator::Empty),
        }));

        let mut binder = Binder::new();
        assert!(
            binder.bind(&plan).is_err(),
            "Map values should be validated"
        );
    }
}

/// Tests de couverture du lieur : `BindingContext`, les bras de
/// `bind_operator` que les tests existants ne construisent pas (scan d'arêtes,
/// jointures, agrégat, ensemblistes, `Apply` et ses colonnes de sous-plan,
/// `Union` et l'arité de ses branches, `Bind`, `MapCollect`, `MergeRelationship`,
/// `CreateExternalEdge`, `ParameterScan`, `CallProcedure`, `LoadData`,
/// opérateurs de graphe), les variables de chemin de `bind_expand`, les formes
/// d'expression de `validate_expression` et les types inférés d'un alias de
/// `RETURN`. Plans construits à la main, aucune requête analysée.
#[cfg(test)]
mod tests_couverture_binder {
    #[allow(clippy::wildcard_imports)]
    use crate::query::plan::*;
    use obrain_common::types::Value;

    use super::*;

    fn var(name: &str) -> LogicalExpression {
        LogicalExpression::Variable(name.into())
    }

    fn int(n: i64) -> LogicalExpression {
        LogicalExpression::Literal(Value::Int64(n))
    }

    fn prop(variable: &str, property: &str) -> LogicalExpression {
        LogicalExpression::Property {
            variable: variable.into(),
            property: property.into(),
        }
    }

    fn scan(variable: &str) -> LogicalOperator {
        LogicalOperator::NodeScan(NodeScanOp {
            variable: variable.into(),
            label: None,
            input: None,
            pushdown_hint: None,
        })
    }

    fn boxed_scan(variable: &str) -> Box<LogicalOperator> {
        Box::new(scan(variable))
    }

    fn retour(
        items: Vec<(LogicalExpression, Option<&str>)>,
        input: Box<LogicalOperator>,
    ) -> LogicalOperator {
        LogicalOperator::Return(ReturnOp {
            items: items
                .into_iter()
                .map(|(expression, alias)| ReturnItem {
                    expression,
                    alias: alias.map(str::to_string),
                })
                .collect(),
            distinct: false,
            input,
        })
    }

    fn lie(op: LogicalOperator) -> Result<BindingContext> {
        Binder::new().bind(&LogicalPlan::new(op))
    }

    fn contexte(op: LogicalOperator) -> BindingContext {
        lie(op).expect("liaison sans erreur")
    }

    fn erreur(op: LogicalOperator, attendu: &str) {
        let err = lie(op).expect_err(attendu);
        let texte = format!("{err:?}");
        assert!(texte.contains(attendu), "{texte}");
    }

    fn filtre(predicate: LogicalExpression) -> LogicalOperator {
        LogicalOperator::Filter(FilterOp {
            predicate,
            input: boxed_scan("n"),
            pushdown_hint: None,
        })
    }

    // --- RDF ---

    #[test]
    fn un_parcours_rdf_lie_ses_variables_et_celles_de_son_entree() {
        use crate::query::plan::{PathScanOp, RdfPath, TripleScanOp};

        let variable = |nom: &str| TripleComponent::Variable(nom.to_string());
        let triplet = LogicalOperator::TripleScan(TripleScanOp {
            subject: variable("s"),
            predicate: variable("p"),
            object: TripleComponent::Iri("http://e/o".to_string()),
            graph: Some(variable("g")),
            input: None,
        });
        let chemin = LogicalOperator::PathScan(PathScanOp {
            subject: variable("s"),
            path: RdfPath::Predicate("http://e/p".to_string()),
            object: variable("x"),
            graph: None,
            input: Some(Box::new(triplet)),
        });
        assert_eq!(contexte(chemin).variable_names(), ["s", "p", "g", "x"]);
    }

    // --- BindingContext ---

    #[test]
    fn binding_context_ordre_remplacement_et_retrait() {
        let mut ctx = BindingContext::new();
        assert!(ctx.is_empty());
        assert_eq!(ctx.len(), 0);
        let info = |name: &str, is_node: bool| VariableInfo {
            name: name.into(),
            data_type: if is_node {
                LogicalType::Node
            } else {
                LogicalType::Any
            },
            is_node,
            is_edge: false,
        };
        ctx.add_variable("b".into(), info("b", true));
        ctx.add_variable("a".into(), info("a", false));
        ctx.add_variable("b".into(), info("b", false));
        assert_eq!(ctx.len(), 2, "réinsérer remplace sans dupliquer");
        assert_eq!(
            ctx.variable_names(),
            ["b".to_string(), "a".to_string()],
            "ordre d'insertion conservé"
        );
        assert!(
            !ctx.get("b").unwrap().is_node,
            "la seconde définition remplace la première"
        );
        assert!(ctx.contains("a"));
        assert!(!ctx.contains("z"));
        assert!(ctx.get("z").is_none());
        ctx.remove_variable("b");
        assert_eq!(ctx.variable_names(), ["a".to_string()]);
        assert!(!ctx.contains("b"));
        ctx.remove_variable("inconnue");
        assert_eq!(ctx.len(), 1);

        let defaut = Binder::default()
            .bind(&LogicalPlan::new(scan("n")))
            .unwrap();
        assert!(defaut.get("n").unwrap().is_node);
    }

    // --- bind_operator : opérateurs non construits par les tests existants ---

    #[test]
    fn scan_d_aretes_lie_une_variable_d_arete() {
        let ctx = contexte(LogicalOperator::EdgeScan(EdgeScanOp {
            variable: "r".into(),
            edge_types: vec![],
            input: Some(boxed_scan("n")),
        }));
        let r = ctx.get("r").expect("r liée");
        assert!(r.is_edge && !r.is_node);
        assert_eq!(r.data_type, LogicalType::Edge);
        assert!(ctx.contains("n"), "l'entrée a été liée d'abord");
    }

    #[test]
    fn pagination_distinct_et_vide() {
        let ctx = contexte(LogicalOperator::Limit(LimitOp {
            count: 1usize.into(),
            input: Box::new(LogicalOperator::Skip(SkipOp {
                count: 2usize.into(),
                input: Box::new(LogicalOperator::Distinct(DistinctOp {
                    input: boxed_scan("n"),
                    columns: None,
                })),
            })),
        }));
        assert!(ctx.contains("n"));
        assert!(contexte(LogicalOperator::Empty).is_empty());
    }

    #[test]
    fn jointure_valide_ses_conditions() {
        let jointure = |condition: LogicalExpression| {
            LogicalOperator::Join(JoinOp {
                left: boxed_scan("a"),
                right: boxed_scan("b"),
                join_type: JoinType::Inner,
                conditions: vec![JoinCondition {
                    left: prop("a", "id"),
                    right: condition,
                }],
            })
        };
        let ctx = contexte(jointure(prop("b", "id")));
        assert!(ctx.contains("a") && ctx.contains("b"));
        erreur(
            jointure(prop("z", "id")),
            "Undefined variable 'z' in property access",
        );
    }

    #[test]
    fn jointure_gauche_anti_et_ensemblistes() {
        let ctx = contexte(LogicalOperator::LeftJoin(LeftJoinOp {
            left: boxed_scan("a"),
            right: boxed_scan("b"),
            condition: Some(prop("a", "x")),
        }));
        assert!(ctx.contains("a") && ctx.contains("b"));
        erreur(
            LogicalOperator::LeftJoin(LeftJoinOp {
                left: boxed_scan("a"),
                right: boxed_scan("b"),
                condition: Some(var("z")),
            }),
            "Undefined variable 'z'",
        );
        assert!(
            contexte(LogicalOperator::LeftJoin(LeftJoinOp {
                left: boxed_scan("a"),
                right: boxed_scan("b"),
                condition: None,
            }))
            .contains("b")
        );

        let deux_cotes: Vec<LogicalOperator> = vec![
            LogicalOperator::AntiJoin(AntiJoinOp {
                left: boxed_scan("a"),
                right: boxed_scan("b"),
            }),
            LogicalOperator::Except(ExceptOp {
                left: boxed_scan("a"),
                right: boxed_scan("b"),
                all: false,
            }),
            LogicalOperator::Intersect(IntersectOp {
                left: boxed_scan("a"),
                right: boxed_scan("b"),
                all: true,
            }),
            LogicalOperator::Otherwise(OtherwiseOp {
                left: boxed_scan("a"),
                right: boxed_scan("b"),
            }),
        ];
        for op in deux_cotes {
            let nom = op.display_label();
            let ctx = contexte(op);
            assert!(ctx.contains("a") && ctx.contains("b"), "{nom}");
        }
    }

    #[test]
    fn agregat_lie_les_alias_et_les_cles_calculees() {
        let agregat = |expression: Option<LogicalExpression>| {
            LogicalOperator::Aggregate(AggregateOp {
                group_by: vec![prop("n", "city"), var("n")],
                aggregates: vec![
                    AggregateExpr {
                        function: AggregateFunction::Count,
                        expression,
                        expression2: None,
                        distinct: false,
                        alias: Some("nb".into()),
                        percentile: None,
                        separator: None,
                    },
                    AggregateExpr {
                        function: AggregateFunction::Sum,
                        expression: Some(prop("n", "age")),
                        expression2: None,
                        distinct: false,
                        alias: None,
                        percentile: None,
                        separator: None,
                    },
                ],
                input: boxed_scan("n"),
                having: None,
                semantics: obrain_core::execution::operators::AggregateSemantics::default(),
            })
        };
        let ctx = contexte(agregat(None));
        assert!(ctx.contains("nb"), "alias d'agrégat lié");
        assert!(ctx.contains("n"), "clé nominale déjà liée, pas dupliquée");
        let cles =
            crate::query::planner::common::group_key_column_names(&[prop("n", "city"), var("n")]);
        for cle in &cles {
            assert!(ctx.contains(cle), "clé calculée {cle} liée");
        }
        erreur(agregat(Some(var("z"))), "Undefined variable 'z'");
    }

    #[test]
    fn union_exige_la_meme_arite_entre_branches() {
        let branche = |n: usize| {
            let items = (0..n).map(|i| (int(i as i64), None)).collect();
            retour(items, boxed_scan("n"))
        };
        assert!(
            contexte(LogicalOperator::Union(UnionOp {
                inputs: vec![branche(2), branche(2)],
            }))
            .contains("n")
        );
        erreur(
            LogicalOperator::Union(UnionOp {
                inputs: vec![branche(2), branche(3)],
            }),
            "UNION branches must return the same number of columns (left: 2, right: 3)",
        );
        // L'arité se lit à travers Distinct / Sort / Limit / Skip ; une branche
        // sans RETURN n'a pas d'arité connue et n'est pas comparée.
        let enveloppee = LogicalOperator::Distinct(DistinctOp {
            input: Box::new(LogicalOperator::Sort(SortOp {
                keys: vec![],
                input: Box::new(LogicalOperator::Limit(LimitOp {
                    count: 1usize.into(),
                    input: Box::new(LogicalOperator::Skip(SkipOp {
                        count: 0usize.into(),
                        input: Box::new(branche(1)),
                    })),
                })),
            })),
            columns: None,
        });
        erreur(
            LogicalOperator::Union(UnionOp {
                inputs: vec![branche(2), enveloppee],
            }),
            "(left: 2, right: 1)",
        );
        assert!(
            contexte(LogicalOperator::Union(UnionOp {
                inputs: vec![branche(2), scan("m"), branche(2)],
            }))
            .contains("m")
        );
    }

    #[test]
    fn bind_et_map_collect_lient_leur_variable() {
        let ctx = contexte(LogicalOperator::Bind(BindOp {
            expression: prop("n", "age"),
            variable: "age".into(),
            input: boxed_scan("n"),
        }));
        assert_eq!(ctx.get("age").unwrap().data_type, LogicalType::Any);
        erreur(
            LogicalOperator::Bind(BindOp {
                expression: var("z"),
                variable: "x".into(),
                input: boxed_scan("n"),
            }),
            "Undefined variable 'z'",
        );
        let ctx = contexte(LogicalOperator::MapCollect(MapCollectOp {
            key_var: "k".into(),
            value_var: "v".into(),
            alias: "m".into(),
            input: boxed_scan("n"),
        }));
        assert!(ctx.contains("m") && ctx.contains("n"));
    }

    #[test]
    fn merge_relationship_exige_source_et_cible_liees() {
        let merge = |source: &str, target: &str, on_match: LogicalExpression| {
            LogicalOperator::MergeRelationship(MergeRelationshipOp {
                variable: "r".into(),
                source_variable: source.into(),
                target_variable: target.into(),
                undirected: false,
                edge_type: "KNOWS".into(),
                match_properties: vec![("a".into(), int(1))],
                on_create: vec![("b".into(), int(2))],
                on_match: vec![("c".into(), on_match)],
                created_flag: None,
                input: Box::new(LogicalOperator::Join(JoinOp {
                    left: boxed_scan("a"),
                    right: boxed_scan("b"),
                    join_type: JoinType::Cross,
                    conditions: vec![],
                })),
            })
        };
        let ctx = contexte(merge("a", "b", int(3)));
        let r = ctx.get("r").expect("relation liée");
        assert!(r.is_edge);
        assert_eq!(r.data_type, LogicalType::Edge);
        erreur(
            merge("z", "b", int(3)),
            "Undefined variable 'z' in MERGE relationship source",
        );
        erreur(
            merge("a", "z", int(3)),
            "Undefined variable 'z' in MERGE relationship target",
        );
        erreur(merge("a", "b", var("z")), "Undefined variable 'z'");
    }

    #[test]
    fn arete_inter_bases_exige_une_source_liee() {
        let externe = |from: &str| {
            LogicalOperator::CreateExternalEdge(CreateExternalEdgeOp {
                from_variable: from.into(),
                edge_type: "REF".into(),
                to_host: None,
                to_store: "s".into(),
                to_key: "k".into(),
                merge: false,
                input: boxed_scan("a"),
            })
        };
        assert!(contexte(externe("a")).contains("a"));
        erreur(
            externe("z"),
            "Undefined variable 'z' (source d'une arete inter-bases)",
        );
    }

    #[test]
    fn apply_rend_visibles_les_colonnes_du_sous_plan() {
        let sous_plan = LogicalOperator::Distinct(DistinctOp {
            input: Box::new(LogicalOperator::Sort(SortOp {
                keys: vec![],
                input: Box::new(LogicalOperator::Limit(LimitOp {
                    count: 5usize.into(),
                    input: Box::new(retour(
                        vec![
                            (var("m"), Some("alias_m")),
                            (var("m"), None),
                            (prop("m", "name"), None),
                            (int(1), None),
                        ],
                        boxed_scan("m"),
                    )),
                })),
            })),
            columns: None,
        });
        let ctx = contexte(LogicalOperator::Apply(ApplyOp {
            input: boxed_scan("n"),
            subplan: Box::new(sous_plan),
            shared_variables: vec![],
            optional: false,
        }));
        for colonne in ["alias_m", "m", "m.name"] {
            assert!(ctx.contains(colonne), "{colonne} visible après Apply");
        }
        // Une variable rendue telle quelle garde ce qu'elle désigne (#582) ; une propriété
        // est une valeur.
        for colonne in ["alias_m", "m"] {
            let info = ctx.get(colonne).unwrap();
            assert_eq!((&info.data_type, info.is_node), (&LogicalType::Node, true));
        }
        let info = ctx.get("m.name").unwrap();
        assert_eq!((&info.data_type, info.is_node), (&LogicalType::Any, false));

        let agregat = LogicalOperator::Aggregate(AggregateOp {
            group_by: vec![],
            aggregates: vec![AggregateExpr {
                function: AggregateFunction::Count,
                expression: None,
                expression2: None,
                distinct: false,
                alias: Some("total".into()),
                percentile: None,
                separator: None,
            }],
            input: boxed_scan("m"),
            having: None,
            semantics: obrain_core::execution::operators::AggregateSemantics::default(),
        });
        let ctx = contexte(LogicalOperator::Apply(ApplyOp {
            input: boxed_scan("n"),
            subplan: Box::new(agregat),
            shared_variables: vec![],
            optional: true,
        }));
        assert!(ctx.contains("total"));

        // Sous-plan sans projection : rien d'autre que ses propres variables.
        let ctx = contexte(LogicalOperator::Apply(ApplyOp {
            input: boxed_scan("n"),
            subplan: boxed_scan("m"),
            shared_variables: vec![],
            optional: false,
        }));
        assert_eq!(ctx.len(), 2);
    }

    #[test]
    fn multi_way_join_valide_ses_conditions() {
        let multi = |condition: LogicalExpression| {
            LogicalOperator::MultiWayJoin(MultiWayJoinOp {
                inputs: vec![scan("a"), scan("b"), scan("c")],
                conditions: vec![JoinCondition {
                    left: prop("a", "id"),
                    right: condition,
                }],
                shared_variables: vec![],
            })
        };
        let ctx = contexte(multi(prop("c", "id")));
        assert_eq!(ctx.len(), 3);
        erreur(multi(var("z")), "Undefined variable 'z'");
    }

    #[test]
    fn parameter_scan_call_procedure_et_load_data_lient_leurs_colonnes() {
        let ctx = contexte(LogicalOperator::ParameterScan(ParameterScanOp {
            columns: vec!["p1".into(), "p2".into()],
        }));
        assert!(ctx.get("p1").unwrap().is_node && ctx.contains("p2"));

        let ctx = contexte(LogicalOperator::CallProcedure(CallProcedureOp {
            name: vec!["obrain".into(), "proc".into()],
            arguments: vec![],
            yield_items: Some(vec![
                ProcedureYield {
                    field_name: "score".into(),
                    alias: None,
                },
                ProcedureYield {
                    field_name: "node".into(),
                    alias: Some("n".into()),
                },
            ]),
        }));
        assert!(ctx.contains("score") && ctx.contains("n") && !ctx.contains("node"));
        assert!(
            contexte(LogicalOperator::CallProcedure(CallProcedureOp {
                name: vec!["p".into()],
                arguments: vec![],
                yield_items: None,
            }))
            .is_empty()
        );

        let ctx = contexte(LogicalOperator::LoadData(LoadDataOp {
            format: LoadDataFormat::Csv,
            with_headers: true,
            path: "/tmp/x.csv".into(),
            variable: "ligne".into(),
            field_terminator: None,
        }));
        assert_eq!(ctx.get("ligne").unwrap().data_type, LogicalType::Any);
    }

    #[test]
    fn operateurs_de_graphe_ne_lient_rien_et_agregat_horizontal_lie_sa_colonne() {
        let vide = contexte(LogicalOperator::ClearGraph(ClearGraphOp {
            graph: None,
            silent: true,
        }));
        assert!(vide.is_empty());
        let vide = contexte(LogicalOperator::CreatePropertyGraph(
            CreatePropertyGraphOp {
                name: "g".into(),
                node_tables: vec![],
                edge_tables: vec![],
            },
        ));
        assert!(vide.is_empty());
        let lie = contexte(LogicalOperator::HorizontalAggregate(
            HorizontalAggregateOp {
                list_column: "l".into(),
                entity_kind: EntityKind::Node,
                function: AggregateFunction::Count,
                property: "p".into(),
                alias: "a".into(),
                semantics: obrain_core::execution::operators::AggregateSemantics::default(),
                input: boxed_scan("n"),
            },
        ));
        // Son entrée et sa colonne : la projection qui le suit les lit (obrain#589).
        assert!(lie.get("n").is_some(), "l'entrée est liée");
        assert_eq!(lie.get("a").unwrap().data_type, LogicalType::Any);
    }

    // --- bind_expand : variables d'arête et de chemin ---

    #[test]
    fn expand_lie_arete_et_variables_de_chemin() {
        let ctx = contexte(LogicalOperator::Expand(ExpandOp {
            from_variable: "n".into(),
            to_variable: "m".into(),
            edge_variable: Some("r".into()),
            direction: ExpandDirection::Outgoing,
            edge_types: vec![],
            min_hops: 1,
            max_hops: Some(3),
            repeated: false,
            input: boxed_scan("n"),
            path_alias: Some("p".into()),
            path_mode: PathMode::Trail,
            backwards: false,
        }));
        assert_eq!(ctx.get("r").unwrap().data_type, LogicalType::Edge);
        assert!(ctx.get("m").unwrap().is_node);
        assert_eq!(ctx.get("p").unwrap().data_type, LogicalType::Any);
        assert_eq!(
            ctx.get("_path_length_p").unwrap().data_type,
            LogicalType::Int64
        );
        assert_eq!(
            ctx.get("_path_nodes_p").unwrap().data_type,
            LogicalType::Any
        );
        assert_eq!(
            ctx.get("_path_edges_p").unwrap().data_type,
            LogicalType::Any
        );
        assert_eq!(ctx.len(), 7);
    }

    // --- validate_expression ---

    #[test]
    fn validation_etoile_parametre_litteral_et_formes_composees() {
        assert!(contexte(filtre(var("*"))).contains("n"));
        assert!(contexte(filtre(LogicalExpression::Parameter("p".into()))).contains("n"));
        assert!(contexte(filtre(int(1))).contains("n"));
        assert!(
            contexte(filtre(LogicalExpression::Unary {
                op: UnaryOp::Not,
                operand: Box::new(var("n")),
            }))
            .contains("n")
        );
        erreur(
            filtre(LogicalExpression::Unary {
                op: UnaryOp::Not,
                operand: Box::new(var("z")),
            }),
            "Undefined variable 'z'",
        );
        erreur(
            filtre(LogicalExpression::FunctionCall {
                name: "size".into(),
                args: vec![var("n"), var("z")],
                distinct: false,
            }),
            "Undefined variable 'z'",
        );
        erreur(
            filtre(LogicalExpression::List(vec![var("n"), var("z")])),
            "Undefined variable 'z'",
        );
        erreur(
            filtre(LogicalExpression::IndexAccess {
                base: Box::new(var("n")),
                index: Box::new(var("z")),
            }),
            "Undefined variable 'z'",
        );
    }

    #[test]
    fn validation_des_comprehensions_predicats_et_sous_requetes() {
        let comprehension = |liste: LogicalExpression| LogicalExpression::ListComprehension {
            variable: "x".into(),
            list_expr: Box::new(liste),
            filter_expr: Some(Box::new(var("inconnue_ignoree"))),
            map_expr: Box::new(var("x")),
        };
        assert!(contexte(filtre(comprehension(var("n")))).contains("n"));
        erreur(filtre(comprehension(var("z"))), "Undefined variable 'z'");

        let predicat = |liste: LogicalExpression| LogicalExpression::ListPredicate {
            kind: ListPredicateKind::All,
            variable: "x".into(),
            list_expr: Box::new(liste),
            predicate: Box::new(var("x")),
        };
        assert!(contexte(filtre(predicat(var("n")))).contains("n"));
        erreur(filtre(predicat(var("z"))), "Undefined variable 'z'");

        // Les sous-requêtes ne sont pas liées récursivement : une variable
        // indéfinie à l'intérieur ne fait pas échouer la liaison.
        let sous_plan = || Box::new(filtre(var("z")));
        for sous_requete in [
            LogicalExpression::ExistsSubquery(sous_plan()),
            LogicalExpression::CountSubquery(sous_plan()),
            LogicalExpression::ValueSubquery(sous_plan()),
        ] {
            assert!(contexte(filtre(sous_requete)).contains("n"));
        }

        // La compréhension de motif, elle, lie son sous-plan.
        let motif = |projection: LogicalExpression| LogicalExpression::PatternComprehension {
            subplan: boxed_scan("m"),
            projection: Box::new(projection),
        };
        let ctx = contexte(filtre(motif(var("m"))));
        assert!(
            ctx.contains("m"),
            "le sous-plan du motif est lié dans le contexte"
        );
        erreur(filtre(motif(var("z"))), "Undefined variable 'z'");
    }

    #[test]
    fn validation_de_la_projection_de_map_et_du_reduce() {
        let projection = |base: &str, entree: LogicalExpression| LogicalExpression::MapProjection {
            base: base.into(),
            entries: vec![
                MapProjectionEntry::PropertySelector("name".into()),
                MapProjectionEntry::LiteralEntry("k".into(), entree),
                MapProjectionEntry::AllProperties,
            ],
        };
        assert!(contexte(filtre(projection("n", int(1)))).contains("n"));
        erreur(
            filtre(projection("z", int(1))),
            "Undefined variable 'z' in map projection",
        );
        erreur(filtre(projection("n", var("z"))), "Undefined variable 'z'");

        let reduce = |initial: LogicalExpression,
                      liste: LogicalExpression,
                      expression: LogicalExpression| {
            LogicalExpression::Reduce {
                accumulator: "acc".into(),
                initial: Box::new(initial),
                variable: "x".into(),
                list: Box::new(liste),
                expression: Box::new(expression),
            }
        };
        let somme = LogicalExpression::Binary {
            left: Box::new(var("acc")),
            op: BinaryOp::Add,
            right: Box::new(var("x")),
        };
        let ctx = contexte(filtre(reduce(int(0), var("n"), somme.clone())));
        assert!(
            !ctx.contains("acc") && !ctx.contains("x"),
            "acc et x retirés après le reduce"
        );
        erreur(
            filtre(reduce(var("z"), var("n"), somme.clone())),
            "Undefined variable 'z'",
        );
        erreur(
            filtre(reduce(int(0), var("z"), somme.clone())),
            "Undefined variable 'z'",
        );
        erreur(
            filtre(reduce(int(0), var("n"), var("z"))),
            "Undefined variable 'z'",
        );

        // acc déjà lié avant le reduce : il reste lié après.
        let avec_acc = LogicalOperator::Filter(FilterOp {
            predicate: reduce(int(0), var("n"), somme),
            input: Box::new(LogicalOperator::Bind(BindOp {
                expression: int(0),
                variable: "acc".into(),
                input: boxed_scan("n"),
            })),
            pushdown_hint: None,
        });
        assert!(contexte(avec_acc).contains("acc"));
    }

    // --- infer_expression_type via l'alias d'un RETURN ---

    #[test]
    fn type_infere_d_un_alias_de_return() {
        let appel = |nom: &str| LogicalExpression::FunctionCall {
            name: nom.into(),
            args: vec![var("n")],
            distinct: false,
        };
        let cas: Vec<(LogicalExpression, LogicalType)> = vec![
            (var("n"), LogicalType::Node),
            (var("_anon_x"), LogicalType::Any),
            (prop("n", "age"), LogicalType::Any),
            (
                LogicalExpression::Literal(Value::Bool(true)),
                LogicalType::Bool,
            ),
            (int(1), LogicalType::Int64),
            (
                LogicalExpression::Literal(Value::Float64(1.5)),
                LogicalType::Float64,
            ),
            (
                LogicalExpression::Literal(Value::String("s".into())),
                LogicalType::String,
            ),
            (LogicalExpression::Literal(Value::Null), LogicalType::Any),
            (
                LogicalExpression::Binary {
                    left: Box::new(int(1)),
                    op: BinaryOp::Add,
                    right: Box::new(int(2)),
                },
                LogicalType::Any,
            ),
            (
                LogicalExpression::Unary {
                    op: UnaryOp::Neg,
                    operand: Box::new(int(1)),
                },
                LogicalType::Any,
            ),
            (appel("COUNT"), LogicalType::Int64),
            (appel("sum"), LogicalType::Int64),
            (appel("id"), LogicalType::Int64),
            (appel("avg"), LogicalType::Float64),
            (appel("type"), LogicalType::String),
            (appel("labels"), LogicalType::Any),
            (appel("collect"), LogicalType::Any),
            (appel("size"), LogicalType::Any),
            (LogicalExpression::List(vec![int(1)]), LogicalType::Any),
            (LogicalExpression::Map(vec![]), LogicalType::Any),
            (LogicalExpression::Parameter("p".into()), LogicalType::Any),
        ];
        for (expression, attendu) in cas {
            let description = format!("{expression:?}");
            let ctx = contexte(retour(vec![(expression, Some("x"))], boxed_scan("n")));
            assert_eq!(ctx.get("x").unwrap().data_type, attendu, "{description}");
        }
    }
}
