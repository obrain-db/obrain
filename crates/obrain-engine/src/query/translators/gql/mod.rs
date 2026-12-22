//! GQL to LogicalPlan translator.
//!
//! Translates GQL AST to the common logical plan representation.

mod aggregate;
mod expression;
mod pattern;

use obrain_core::execution::operators::AggregateSemantics;
use std::collections::{HashMap, HashSet};

use super::common::{
    AggregateItem, VariableKind, bornes_du_plus_court_chemin, build_left_join_with_predicates,
    check_bound_kind, combine_with_and, finalize_aggregate_projection, is_aggregate_function,
    is_binary_set_function, to_aggregate_function, unicite_a_confronter, visible_variables,
    wrap_distinct, wrap_filter, wrap_limit, wrap_return, wrap_skip, wrap_sort,
};
use crate::query::plan::{
    self as plan, AddLabelOp, AggregateExpr, AggregateFunction, AggregateOp, ApplyOp, BinaryOp,
    CallProcedureOp, CreateEdgeOp, CreateExternalEdgeOp, CreateNodeOp, DeleteNodeOp, EntityKind,
    ExceptOp, ExpandDirection, ExpandOp, HorizontalAggregateOp, IntersectOp, JoinCondition, JoinOp,
    JoinType, LeftJoinOp, LoadDataFormat, LoadDataOp, LogicalExpression, LogicalOperator,
    LogicalPlan, MergeOp, MergeRelationshipOp, NodeScanOp, NullsOrdering, OtherwiseOp,
    ParameterScanOp, PathMode, ProcedureYield, ProjectOp, Projection, RemoveLabelOp, ReturnItem,
    SetPropertyOp, ShortestPathOp, SortKey, SortOrder, UnaryOp, UnionOp, UnwindOp,
};
#[cfg(test)]
use crate::query::plan::{FilterOp, LimitOp, SkipOp};
use obrain_adapters::query::gql::{self, ast};
use obrain_common::types::Value;
use obrain_common::utils::error::{Error, QueryError, QueryErrorKind, Result};

/// Result of translating a GQL query: either a logical plan, session command, or schema command.
#[derive(Debug)]
pub enum GqlTranslationResult {
    /// A query plan to execute (or EXPLAIN if `plan.explain` is true).
    Plan(LogicalPlan),
    /// A session or transaction command (not a query plan).
    SessionCommand(ast::SessionCommand),
    /// A schema DDL command (CREATE/DROP TYPE, INDEX, CONSTRAINT).
    SchemaCommand(ast::SchemaStatement),
}

/// Translates a GQL query string to a logical plan.
///
/// Session/transaction commands (USE GRAPH, COMMIT, etc.) return an error.
/// Use [`translate_full`] to handle both plans and session commands.
///
/// # Errors
///
/// Returns an error if the query cannot be parsed or translated.
pub fn translate(query: &str) -> Result<LogicalPlan> {
    match translate_full(query)? {
        GqlTranslationResult::Plan(plan) => Ok(plan),
        GqlTranslationResult::SessionCommand(_) => Err(Error::Query(QueryError::new(
            QueryErrorKind::Semantic,
            "Session commands cannot be executed as queries",
        ))),
        GqlTranslationResult::SchemaCommand(_) => Err(Error::Query(QueryError::new(
            QueryErrorKind::Semantic,
            "Schema DDL commands cannot be executed as queries",
        ))),
    }
}

/// Translates a GQL query string, returning either a logical plan or session command.
///
/// # Errors
///
/// Returns an error if the query cannot be parsed or translated.
pub fn translate_full(query: &str) -> Result<GqlTranslationResult> {
    let statement = gql::parse(query)?;
    let marqueur = crate::query::plan::marqueur_segment_pour(query);
    let translator = GqlTranslator::new(marqueur);
    translator.translate_statement_full(&statement)
}

/// Translator from GQL AST to LogicalPlan.
struct GqlTranslator {
    /// Edge variables from variable-length expand patterns (group-list variables).
    /// Maps edge variable name to the path alias used for `_path_edges_{alias}` lookup.
    group_list_variables: std::cell::RefCell<HashMap<String, String>>,
    /// Counter for generating unique anonymous variable names.
    anon_counter: std::cell::Cell<usize>,
    /// (obrain#189) Marqueur des alias internes de segment : absent du texte de
    /// la requete (voir `marqueur_segment_pour`).
    marqueur_segment: String,
}

impl GqlTranslator {
    fn new(marqueur_segment: String) -> Self {
        Self {
            group_list_variables: std::cell::RefCell::new(HashMap::new()),
            anon_counter: std::cell::Cell::new(0),
            marqueur_segment,
        }
    }

    /// Generates a unique anonymous variable name.
    fn next_anon_var(&self) -> String {
        let id = self.anon_counter.get();
        self.anon_counter.set(id + 1);
        format!("_anon_{id}")
    }

    /// Extracts the anchor (start) variable from a pattern subplan.
    fn extract_anchor_variable(op: &LogicalOperator) -> Option<String> {
        match op {
            LogicalOperator::NodeScan(scan) if scan.input.is_none() => Some(scan.variable.clone()),
            LogicalOperator::NodeScan(scan) => Self::extract_anchor_variable(scan.input.as_ref()?),
            LogicalOperator::Expand(expand) => Self::extract_anchor_variable(&expand.input),
            LogicalOperator::Filter(filter) => Self::extract_anchor_variable(&filter.input),
            _ => None,
        }
    }

    /// Replaces the leaf `NodeScan(variable)` in a pattern subplan with
    /// `ParameterScan(columns: [variable])`, for correlated execution.
    fn replace_anchor_with_parameter_scan(op: LogicalOperator, anchor: &str) -> LogicalOperator {
        match op {
            LogicalOperator::NodeScan(scan) if scan.variable == anchor && scan.input.is_none() => {
                LogicalOperator::ParameterScan(ParameterScanOp {
                    columns: vec![anchor.to_string()],
                })
            }
            LogicalOperator::Expand(mut expand) => {
                let new_input = Self::replace_anchor_with_parameter_scan(*expand.input, anchor);
                expand.input = Box::new(new_input);
                LogicalOperator::Expand(expand)
            }
            LogicalOperator::Filter(mut filter) => {
                let new_input = Self::replace_anchor_with_parameter_scan(*filter.input, anchor);
                filter.input = Box::new(new_input);
                LogicalOperator::Filter(filter)
            }
            other => other,
        }
    }

    /// Rewrites pattern comprehensions in return items into Apply + Aggregate.
    /// Handles both top-level PCs and PCs nested inside wrapper expressions like `size([...])`.
    fn rewrite_pattern_comprehensions(
        &self,
        input: LogicalOperator,
        items: Vec<ReturnItem>,
    ) -> Result<(LogicalOperator, Vec<ReturnItem>)> {
        let mut current_input = input;
        let mut rewritten_items = Vec::with_capacity(items.len());

        for item in items {
            if Self::expr_contains_pattern_comprehension(&item.expression) {
                let alias = item.alias.clone().unwrap_or_else(|| self.next_anon_var());
                let (new_input, new_expr) = self.rewrite_expr_pattern_comprehension(
                    current_input,
                    item.expression,
                    &alias,
                )?;
                current_input = new_input;
                rewritten_items.push(ReturnItem {
                    expression: new_expr,
                    alias: Some(alias),
                });
            } else {
                rewritten_items.push(item);
            }
        }

        Ok((current_input, rewritten_items))
    }

    /// Checks recursively if a LogicalExpression contains a PatternComprehension.
    fn expr_contains_pattern_comprehension(expr: &LogicalExpression) -> bool {
        match expr {
            LogicalExpression::PatternComprehension { .. } => true,
            LogicalExpression::FunctionCall { args, .. } => {
                args.iter().any(Self::expr_contains_pattern_comprehension)
            }
            LogicalExpression::Binary { left, right, .. } => {
                Self::expr_contains_pattern_comprehension(left)
                    || Self::expr_contains_pattern_comprehension(right)
            }
            LogicalExpression::Unary { operand, .. } => {
                Self::expr_contains_pattern_comprehension(operand)
            }
            _ => false,
        }
    }

    /// Rewrites a single expression that contains a PatternComprehension.
    /// Returns the updated input plan and the rewritten expression.
    fn rewrite_expr_pattern_comprehension(
        &self,
        input: LogicalOperator,
        expr: LogicalExpression,
        alias: &str,
    ) -> Result<(LogicalOperator, LogicalExpression)> {
        match expr {
            LogicalExpression::PatternComprehension {
                subplan,
                projection,
            } => {
                let anchor = Self::extract_anchor_variable(&subplan).ok_or_else(|| {
                    Error::Query(QueryError::new(
                        QueryErrorKind::Semantic,
                        "Pattern comprehension must start with a node pattern",
                    ))
                })?;

                let rewritten_subplan = Self::replace_anchor_with_parameter_scan(*subplan, &anchor);

                let inner_plan = LogicalOperator::Aggregate(AggregateOp {
                    semantics: AggregateSemantics::Gql,
                    group_by: vec![],
                    aggregates: vec![AggregateExpr {
                        function: AggregateFunction::Collect,
                        expression: Some(*projection),
                        expression2: None,
                        distinct: false,
                        alias: Some(alias.to_string()),
                        percentile: None,
                        separator: None,
                    }],
                    input: Box::new(rewritten_subplan),
                    having: None,
                });

                let new_input = LogicalOperator::Apply(ApplyOp {
                    input: Box::new(input),
                    subplan: Box::new(inner_plan),
                    shared_variables: vec![anchor],
                    optional: false,
                });

                Ok((new_input, LogicalExpression::Variable(alias.to_string())))
            }
            LogicalExpression::FunctionCall {
                name,
                args,
                distinct,
            } => {
                let mut current_input = input;
                let mut new_args = Vec::with_capacity(args.len());
                for arg in args {
                    if Self::expr_contains_pattern_comprehension(&arg) {
                        let inner_alias = self.next_anon_var();
                        let (updated_input, rewritten_arg) = self
                            .rewrite_expr_pattern_comprehension(current_input, arg, &inner_alias)?;
                        current_input = updated_input;
                        new_args.push(rewritten_arg);
                    } else {
                        new_args.push(arg);
                    }
                }
                Ok((
                    current_input,
                    LogicalExpression::FunctionCall {
                        name,
                        args: new_args,
                        distinct,
                    },
                ))
            }
            LogicalExpression::Binary { left, op, right } => {
                let mut current_input = input;
                let new_left = if Self::expr_contains_pattern_comprehension(&left) {
                    let inner_alias = self.next_anon_var();
                    let (updated, rewritten) = self.rewrite_expr_pattern_comprehension(
                        current_input,
                        *left,
                        &inner_alias,
                    )?;
                    current_input = updated;
                    Box::new(rewritten)
                } else {
                    left
                };
                let new_right = if Self::expr_contains_pattern_comprehension(&right) {
                    let inner_alias = self.next_anon_var();
                    let (updated, rewritten) = self.rewrite_expr_pattern_comprehension(
                        current_input,
                        *right,
                        &inner_alias,
                    )?;
                    current_input = updated;
                    Box::new(rewritten)
                } else {
                    right
                };
                Ok((
                    current_input,
                    LogicalExpression::Binary {
                        left: new_left,
                        op,
                        right: new_right,
                    },
                ))
            }
            other => Ok((input, other)),
        }
    }

    fn translate_statement_full(&self, stmt: &ast::Statement) -> Result<GqlTranslationResult> {
        match stmt {
            ast::Statement::SessionCommand(cmd) => {
                Ok(GqlTranslationResult::SessionCommand(cmd.clone()))
            }
            ast::Statement::Schema(schema) => {
                Ok(GqlTranslationResult::SchemaCommand(schema.clone()))
            }
            ast::Statement::Explain(inner) => {
                let mut plan = self.translate_statement(inner)?;
                plan.explain = true;
                Ok(GqlTranslationResult::Plan(plan))
            }
            ast::Statement::Profile(inner) => {
                let mut plan = self.translate_statement(inner)?;
                plan.profile = true;
                Ok(GqlTranslationResult::Plan(plan))
            }
            other => self
                .translate_statement(other)
                .map(GqlTranslationResult::Plan),
        }
    }

    fn translate_statement(&self, stmt: &ast::Statement) -> Result<LogicalPlan> {
        match stmt {
            ast::Statement::Query(query) => self.translate_query(query),
            ast::Statement::DataModification(dm) => self.translate_data_modification(dm),
            ast::Statement::Schema(_) => Err(Error::Query(QueryError::new(
                QueryErrorKind::Semantic,
                "Schema DDL commands are handled before query planning",
            ))),
            ast::Statement::Call(call) => self.translate_call(call),
            ast::Statement::CompositeQuery { left, op, right } => {
                self.translate_composite_query(left, *op, right)
            }
            ast::Statement::SessionCommand(_) => Err(Error::Query(QueryError::new(
                QueryErrorKind::Semantic,
                "Session commands cannot be executed as queries",
            ))),
            ast::Statement::Explain(inner) | ast::Statement::Profile(inner) => {
                self.translate_statement(inner)
            }
        }
    }

    fn translate_composite_query(
        &self,
        left: &ast::Statement,
        op: ast::CompositeOp,
        right: &ast::Statement,
    ) -> Result<LogicalPlan> {
        let left_plan = self.translate_statement(left)?;
        let right_plan = self.translate_statement(right)?;

        match op {
            ast::CompositeOp::Union | ast::CompositeOp::UnionAll => {
                let union_op = LogicalOperator::Union(UnionOp {
                    inputs: vec![left_plan.root, right_plan.root],
                });
                let root = if op == ast::CompositeOp::UnionAll {
                    union_op
                } else {
                    wrap_distinct(union_op)
                };
                Ok(LogicalPlan::new(root))
            }
            ast::CompositeOp::Except | ast::CompositeOp::ExceptAll => {
                let root = LogicalOperator::Except(ExceptOp {
                    left: Box::new(left_plan.root),
                    right: Box::new(right_plan.root),
                    all: matches!(op, ast::CompositeOp::ExceptAll),
                });
                Ok(LogicalPlan::new(root))
            }
            ast::CompositeOp::Intersect | ast::CompositeOp::IntersectAll => {
                let root = LogicalOperator::Intersect(IntersectOp {
                    left: Box::new(left_plan.root),
                    right: Box::new(right_plan.root),
                    all: matches!(op, ast::CompositeOp::IntersectAll),
                });
                Ok(LogicalPlan::new(root))
            }
            ast::CompositeOp::Otherwise => {
                let root = LogicalOperator::Otherwise(OtherwiseOp {
                    left: Box::new(left_plan.root),
                    right: Box::new(right_plan.root),
                });
                Ok(LogicalPlan::new(root))
            }
            ast::CompositeOp::Next => {
                // NEXT (linear composition): output of left feeds as input to right.
                // Translate as Apply: for each row from left, execute right with bound variables.
                let root = LogicalOperator::Apply(ApplyOp {
                    input: Box::new(left_plan.root),
                    subplan: Box::new(right_plan.root),
                    shared_variables: Vec::new(),
                    optional: false,
                });
                Ok(LogicalPlan::new(root))
            }
        }
    }

    fn translate_call(&self, call: &ast::CallStatement) -> Result<LogicalPlan> {
        let arguments = call
            .arguments
            .iter()
            .map(|a| self.translate_expression(a))
            .collect::<Result<Vec<_>>>()?;

        let yield_items = call.yield_items.as_ref().map(|items| {
            items
                .iter()
                .map(|item| ProcedureYield {
                    field_name: item.field_name.clone(),
                    alias: item.alias.clone(),
                })
                .collect()
        });

        let mut plan = LogicalOperator::CallProcedure(CallProcedureOp {
            name: call.procedure_name.clone(),
            arguments,
            yield_items,
        });

        // Apply WHERE filter on yielded rows
        if let Some(where_clause) = &call.where_clause {
            let predicate = self.translate_expression(&where_clause.expression)?;
            plan = wrap_filter(plan, predicate);
        }

        // Apply RETURN clause (with ORDER BY, SKIP, LIMIT)
        // Order: RETURN first (closest to input), then Sort, Skip, Limit wrap it.
        // This ensures RETURN aliases are visible to ORDER BY in the binder.
        if let Some(return_clause) = &call.return_clause {
            // Apply RETURN projection first (only when explicit items are present)
            if !return_clause.items.is_empty() {
                let return_items = return_clause
                    .items
                    .iter()
                    .map(|item| {
                        Ok(ReturnItem {
                            expression: self.translate_expression(&item.expression)?,
                            alias: item.alias.clone(),
                        })
                    })
                    .collect::<Result<Vec<_>>>()?;

                // Rewrite pattern comprehensions into Apply + Aggregate(Collect)
                let has_pattern_comp = return_items
                    .iter()
                    .any(|p| Self::expr_contains_pattern_comprehension(&p.expression));
                let (rewritten_plan, return_items) = if has_pattern_comp {
                    self.rewrite_pattern_comprehensions(plan, return_items)?
                } else {
                    (plan, return_items)
                };
                plan = wrap_return(rewritten_plan, return_items, return_clause.distinct);
            }

            // Apply ORDER BY (wraps Return so aliases are visible)
            if let Some(order_by) = &return_clause.order_by {
                let keys = order_by
                    .items
                    .iter()
                    .map(|item| {
                        Ok(SortKey {
                            expression: self.translate_expression(&item.expression)?,
                            order: match item.order {
                                ast::SortOrder::Asc => SortOrder::Ascending,
                                ast::SortOrder::Desc => SortOrder::Descending,
                            },
                            nulls: item.nulls.map(|n| match n {
                                ast::NullsOrdering::First => NullsOrdering::First,
                                ast::NullsOrdering::Last => NullsOrdering::Last,
                            }),
                        })
                    })
                    .collect::<Result<Vec<_>>>()?;

                plan = wrap_sort(plan, keys);
            }

            // Apply SKIP
            if let Some(skip_expr) = &return_clause.skip {
                plan = wrap_skip(plan, self.translate_count_expr(skip_expr, "SKIP")?);
            }

            // Apply LIMIT
            if let Some(limit_expr) = &return_clause.limit {
                plan = wrap_limit(plan, self.translate_count_expr(limit_expr, "LIMIT")?);
            }
        }

        Ok(LogicalPlan::new(plan))
    }

    fn translate_query(&self, query: &ast::QueryStatement) -> Result<LogicalPlan> {
        let mut plan = LogicalOperator::Empty;
        let mut where_applied = false;

        // Process clauses in source order for correct variable scoping.
        // When ordered_clauses is populated, use it; otherwise fall back to
        // the legacy field-based ordering (for backward compatibility).
        if !query.ordered_clauses.is_empty() {
            for clause in &query.ordered_clauses {
                // Apply WHERE filter before the first mutation clause so that
                // MATCH ... WHERE ... CREATE/DELETE operates on filtered rows.
                if !where_applied
                    && matches!(
                        clause,
                        ast::QueryClause::Create(_)
                            | ast::QueryClause::Delete(_)
                            | ast::QueryClause::Set(_)
                            | ast::QueryClause::Remove(_)
                            | ast::QueryClause::Merge(_)
                            | ast::QueryClause::ForEach(_)
                            | ast::QueryClause::With(_)
                    )
                {
                    if let Some(where_clause) = &query.where_clause {
                        let predicate = self.translate_expression(&where_clause.expression)?;
                        plan = self.apply_where_with_left_join_awareness(plan, predicate);
                    }
                    where_applied = true;
                }

                match clause {
                    ast::QueryClause::Match(match_clause) => {
                        if matches!(plan, LogicalOperator::Empty) && match_clause.optional {
                            // OPTIONAL MATCH as the first clause: left join with
                            // an implicit unit table so unmatched patterns produce
                            // a single row of NULLs instead of zero rows.
                            let match_plan = self.translate_match(match_clause)?;
                            plan = LogicalOperator::LeftJoin(LeftJoinOp {
                                left: Box::new(LogicalOperator::Empty),
                                right: Box::new(match_plan),
                                condition: None,
                            });
                        } else if matches!(plan, LogicalOperator::Empty) {
                            // No prior input: standard MATCH
                            plan = self.translate_match(match_clause)?;
                        } else if match_clause.optional {
                            // OPTIONAL MATCH: left join (prior vars on left, match on right)
                            let match_plan = self.translate_match(match_clause)?;
                            plan = LogicalOperator::LeftJoin(LeftJoinOp {
                                left: Box::new(plan),
                                right: Box::new(match_plan),
                                condition: None,
                            });
                        } else {
                            // Non-optional MATCH after prior clauses (UNWIND, etc.)
                            // Pass current plan as input so the MATCH's NodeScan creates
                            // a nested loop join, keeping prior variables (like UNWIND
                            // variables) in scope for property filters.
                            let input = std::mem::replace(&mut plan, LogicalOperator::Empty);
                            plan = self.translate_match_with_input(match_clause, Some(input))?;
                        }
                    }
                    ast::QueryClause::With(with_clause) => {
                        plan = self.translate_with_clause(with_clause, plan)?;
                    }
                    ast::QueryClause::Where(where_clause) => {
                        let predicate = self.translate_expression(&where_clause.expression)?;
                        plan = self.apply_where_with_left_join_awareness(plan, predicate);
                    }
                    ast::QueryClause::Unwind(unwind_clause) => {
                        let expression = self.translate_expression(&unwind_clause.expression)?;
                        plan = LogicalOperator::Unwind(UnwindOp {
                            expression,
                            variable: unwind_clause.alias.clone(),
                            ordinality_var: None,
                            offset_var: None,
                            input: Box::new(plan),
                        });
                    }
                    ast::QueryClause::For(unwind_clause) => {
                        let expression = self.translate_expression(&unwind_clause.expression)?;
                        plan = LogicalOperator::Unwind(UnwindOp {
                            expression,
                            variable: unwind_clause.alias.clone(),
                            ordinality_var: unwind_clause.ordinality_var.clone(),
                            offset_var: unwind_clause.offset_var.clone(),
                            input: Box::new(plan),
                        });
                    }
                    ast::QueryClause::Create(create_clause) => {
                        plan = self.translate_create_patterns(&create_clause.patterns, plan)?;
                    }
                    ast::QueryClause::Delete(delete_clause) => {
                        plan = self.translate_delete_targets(
                            &delete_clause.targets,
                            delete_clause.detach,
                            plan,
                        )?;
                    }
                    ast::QueryClause::Set(set_clause) => {
                        for assignment in &set_clause.assignments {
                            let value = self.translate_expression(&assignment.value)?;
                            plan = LogicalOperator::SetProperty(SetPropertyOp {
                                variable: assignment.variable.clone(),
                                properties: vec![(assignment.property.clone(), value)],
                                replace: false,
                                is_edge: false,
                                remove: false,
                                input: Box::new(plan),
                            });
                        }
                        for map_assign in &set_clause.map_assignments {
                            let value = self.translate_expression(&map_assign.map_expr)?;
                            plan = LogicalOperator::SetProperty(SetPropertyOp {
                                variable: map_assign.variable.clone(),
                                properties: vec![("*".to_string(), value)],
                                replace: map_assign.replace,
                                is_edge: false,
                                remove: false,
                                input: Box::new(plan),
                            });
                        }
                        for label_op in &set_clause.label_operations {
                            plan = LogicalOperator::AddLabel(AddLabelOp {
                                variable: label_op.variable.clone(),
                                labels: label_op.labels.clone(),
                                input: Box::new(plan),
                            });
                        }
                    }
                    ast::QueryClause::Remove(remove_clause) => {
                        for label_op in &remove_clause.label_operations {
                            plan = LogicalOperator::RemoveLabel(RemoveLabelOp {
                                variable: label_op.variable.clone(),
                                labels: label_op.labels.clone(),
                                input: Box::new(plan),
                            });
                        }
                        for (variable, property) in &remove_clause.property_removals {
                            // Meme semantique que la voie plate : REMOVE n.x
                            // retire REELLEMENT la cle (remove: true), tombstone
                            // + WAL RemoveNodeProperty/RemoveEdgeProperty, pas
                            // un SET n.x = null. Le Null n'est qu'un porte-nom.
                            plan = LogicalOperator::SetProperty(SetPropertyOp {
                                variable: variable.clone(),
                                properties: vec![(
                                    property.clone(),
                                    LogicalExpression::Literal(Value::Null),
                                )],
                                replace: false,
                                is_edge: false,
                                remove: true,
                                input: Box::new(plan),
                            });
                        }
                    }
                    ast::QueryClause::Merge(merge_clause) => {
                        plan = self.translate_merge(merge_clause, plan)?;
                    }
                    ast::QueryClause::Let(bindings) => {
                        // LET var = expr translates to a Project that adds the bound
                        // variables as additional columns in the current pipeline.
                        let mut projections = Vec::new();
                        for (name, expr) in bindings {
                            let logical_expr = self.translate_expression(expr)?;
                            projections.push(Projection {
                                expression: logical_expr,
                                alias: Some(name.clone()),
                            });
                        }
                        plan = LogicalOperator::Project(ProjectOp {
                            projections,
                            input: Box::new(plan),
                            pass_through_input: true,
                        });
                    }
                    ast::QueryClause::InlineCall { subquery, optional } => {
                        plan = self.translate_inline_call(subquery, plan, *optional)?;
                    }
                    ast::QueryClause::CallProcedure(call_stmt) => {
                        // CALL procedure(...) within a query context
                        let call_plan = self.translate_call(call_stmt)?.root;
                        if matches!(plan, LogicalOperator::Empty) {
                            plan = call_plan;
                        } else {
                            plan = LogicalOperator::Apply(ApplyOp {
                                input: Box::new(plan),
                                subplan: Box::new(call_plan),
                                shared_variables: Vec::new(),
                                optional: false,
                            });
                        }
                    }
                    ast::QueryClause::LoadData(load_clause) => {
                        let load_plan = self.translate_load_data(load_clause);
                        if matches!(plan, LogicalOperator::Empty) {
                            plan = load_plan;
                        } else {
                            // Cross join with existing plan
                            plan = LogicalOperator::Join(JoinOp {
                                left: Box::new(plan),
                                right: Box::new(load_plan),
                                join_type: JoinType::Cross,
                                conditions: vec![],
                            });
                        }
                    }
                    ast::QueryClause::ForEach(foreach_clause) => {
                        // À sa position : un `WITH` écrit avant est déjà traduit,
                        // ses variables sont visibles (l'ancien second passage
                        // « après les WITH » n'a plus lieu d'être).
                        plan = self.translate_foreach_gql(foreach_clause, plan)?;
                    }
                }
            }
        } else {
            // Legacy path: process MATCH, then UNWIND, then MERGE separately
            // (2026-08-31) FIX CORRÉLATION INTER-MATCH (INCIDENT triangle-faux).
            //
            // L'ancien code combinait les clauses MATCH successives par un
            // `Join(Cross, conditions: [])` — un PRODUIT CARTÉSIEN SANS
            // conditions. Quand le 2e MATCH référençait une variable du 1er
            // (ex. `MATCH (a)→(b)→(c) MATCH (c)→(a)`), le plan re-scannait
            // `c` depuis zéro au lieu de le corréler : vérifié, `count(a)`
            // d'un triangle passait de 33 (correct) à 10 778 (faux, ×326).
            // On calcule les variables de la clause courante et on pose les
            // égalités sur celles déjà liées par les clauses précédentes.
            let mut clause_bound_vars: HashSet<String> = HashSet::new();
            for match_clause in &query.match_clauses {
                let match_plan = self.translate_match(match_clause)?;
                // Variables introduites par cette clause (pour le prochain tour).
                let clause_vars: HashSet<String> = match_clause
                    .patterns
                    .iter()
                    .flat_map(|ap| Self::pattern_variables(&ap.pattern))
                    .collect();
                if matches!(plan, LogicalOperator::Empty) && match_clause.optional {
                    plan = LogicalOperator::LeftJoin(LeftJoinOp {
                        left: Box::new(LogicalOperator::Empty),
                        right: Box::new(match_plan),
                        condition: None,
                    });
                } else if matches!(plan, LogicalOperator::Empty) {
                    plan = match_plan;
                } else if match_clause.optional {
                    plan = LogicalOperator::LeftJoin(LeftJoinOp {
                        left: Box::new(plan),
                        right: Box::new(match_plan),
                        condition: None,
                    });
                } else {
                    // Variables partagées avec les clauses précédentes → le
                    // JOIN doit les égaliser (pas un Cross silencieux).
                    let shared: Vec<String> = clause_vars
                        .intersection(&clause_bound_vars)
                        .cloned()
                        .collect();
                    let conditions: Vec<JoinCondition> = shared
                        .iter()
                        .map(|var| JoinCondition {
                            left: LogicalExpression::Variable(var.clone()),
                            right: LogicalExpression::Variable(var.clone()),
                        })
                        .collect();
                    let join_type = if conditions.is_empty() {
                        JoinType::Cross
                    } else {
                        JoinType::Inner
                    };
                    plan = LogicalOperator::Join(JoinOp {
                        left: Box::new(plan),
                        right: Box::new(match_plan),
                        join_type,
                        conditions,
                    });
                }
                clause_bound_vars.extend(clause_vars.iter().cloned());
            }

            for unwind_clause in &query.unwind_clauses {
                let expression = self.translate_expression(&unwind_clause.expression)?;
                plan = LogicalOperator::Unwind(UnwindOp {
                    expression,
                    variable: unwind_clause.alias.clone(),
                    ordinality_var: unwind_clause.ordinality_var.clone(),
                    offset_var: unwind_clause.offset_var.clone(),
                    input: Box::new(plan),
                });
            }

            for merge_clause in &query.merge_clauses {
                plan = self.translate_merge(merge_clause, plan)?;
            }
        }

        // Apply WHERE filter (skip if already applied before a mutation clause)
        if !where_applied && let Some(where_clause) = &query.where_clause {
            let predicate = self.translate_expression(&where_clause.expression)?;
            plan = self.apply_where_with_left_join_awareness(plan, predicate);
        }

        // Legacy path: handle SET/REMOVE/CREATE/DELETE from individual fields.
        // When ordered_clauses is used, these are already processed above.
        if query.ordered_clauses.is_empty() {
            for set_clause in &query.set_clauses {
                for assignment in &set_clause.assignments {
                    let value = self.translate_expression(&assignment.value)?;
                    plan = LogicalOperator::SetProperty(SetPropertyOp {
                        variable: assignment.variable.clone(),
                        properties: vec![(assignment.property.clone(), value)],
                        replace: false,
                        is_edge: false,
                        remove: false,
                        input: Box::new(plan),
                    });
                }
                for map_assign in &set_clause.map_assignments {
                    let value = self.translate_expression(&map_assign.map_expr)?;
                    plan = LogicalOperator::SetProperty(SetPropertyOp {
                        variable: map_assign.variable.clone(),
                        properties: vec![("*".to_string(), value)],
                        replace: map_assign.replace,
                        is_edge: false,
                        remove: false,
                        input: Box::new(plan),
                    });
                }
                for label_op in &set_clause.label_operations {
                    plan = LogicalOperator::AddLabel(AddLabelOp {
                        variable: label_op.variable.clone(),
                        labels: label_op.labels.clone(),
                        input: Box::new(plan),
                    });
                }
            }

            for create_clause in &query.create_clauses {
                plan = self.translate_create_patterns(&create_clause.patterns, plan)?;
            }

            for delete_clause in &query.delete_clauses {
                plan = self.translate_delete_targets(
                    &delete_clause.targets,
                    delete_clause.detach,
                    plan,
                )?;
            }
        }

        // Legacy path: REMOVE clauses from the flat field. When ordered_clauses
        // is populated they were already processed above, in written order.
        if query.ordered_clauses.is_empty() {
            for remove_clause in &query.remove_clauses {
                for label_op in &remove_clause.label_operations {
                    plan = LogicalOperator::RemoveLabel(RemoveLabelOp {
                        variable: label_op.variable.clone(),
                        labels: label_op.labels.clone(),
                        input: Box::new(plan),
                    });
                }
                for (variable, property) in &remove_clause.property_removals {
                    // REMOVE n.x retire REELLEMENT la cle (remove: true) : le
                    // planificateur emet un retrait (tombstone + enregistrement
                    // WAL RemoveNodeProperty/RemoveEdgeProperty), pas un
                    // SET n.x = null. L'expression Null ci-dessous n'est qu'un
                    // porte-nom : seule la cle compte sur ce chemin.
                    plan = LogicalOperator::SetProperty(SetPropertyOp {
                        variable: variable.clone(),
                        properties: vec![(
                            property.clone(),
                            LogicalExpression::Literal(Value::Null),
                        )],
                        replace: false,
                        is_edge: false,
                        remove: true,
                        input: Box::new(plan),
                    });
                }
            }
        }

        // NOTE (T13, gotcha 9ccf0d95): SKIP/LIMIT used to be applied HERE —
        // i.e. BEFORE the ORDER BY wrap below — producing Sort(Limit(…))
        // plans that truncated the input to LIMIT arbitrary rows and then
        // sorted just those. `ORDER BY x ASC LIMIT 1` and `DESC LIMIT 1`
        // returned the same row. They are now applied AFTER wrap_sort, at
        // the end of this function (ORDER BY → SKIP → LIMIT semantics).

        // FINISH: consume input, return empty result (mutations already applied)
        if query.return_clause.is_finish {
            // Wrap in a Limit(0) to consume input but return no rows
            plan = wrap_limit(plan, 0);
            return Ok(LogicalPlan::new(plan));
        }

        // Check if RETURN contains aggregate functions
        let has_aggregates = !query.return_clause.is_wildcard
            && query
                .return_clause
                .items
                .iter()
                .any(|item| contains_aggregate(&item.expression));

        if has_aggregates {
            // Extract aggregate and group-by expressions.
            // When a return item wraps an aggregate in a binary/unary expression
            // (e.g. `count(n) > 0 AS exists`), we decompose it into:
            //   1. An aggregate (`count(n)` with synthetic alias)
            //   2. A post-aggregate projection (`_agg_0 > 0 AS exists`)
            let (aggregates, auto_group_by, post_return) =
                self.extract_aggregates_and_groups(&query.return_clause.items, true)?;

            // Separate horizontal aggregates (over group-list variables from
            // variable-length paths) from regular aggregates.
            let glv = self.group_list_variables.borrow();
            let mut regular_aggregates = Vec::new();
            for agg_expr in aggregates {
                if let Some(ref expr) = agg_expr.expression
                    && let LogicalExpression::Property { variable, property } = expr
                    && let Some(path_alias) = glv.get(variable)
                {
                    let alias = agg_expr.alias.clone().unwrap_or_else(|| {
                        format!("{:?}_{}", agg_expr.function, property).to_lowercase()
                    });
                    plan = LogicalOperator::HorizontalAggregate(HorizontalAggregateOp {
                        semantics: AggregateSemantics::Gql,
                        list_column: format!("_path_edges_{}", path_alias),
                        entity_kind: EntityKind::Edge,
                        function: agg_expr.function,
                        property: property.clone(),
                        alias,
                        input: Box::new(plan),
                    });
                    continue;
                }
                regular_aggregates.push(agg_expr);
            }
            drop(glv);

            // Use explicit GROUP BY if provided, otherwise use auto-detected
            let group_by = if query.return_clause.group_by.is_empty() {
                auto_group_by
            } else {
                query
                    .return_clause
                    .group_by
                    .iter()
                    .map(|e| self.translate_expression(e))
                    .collect::<Result<Vec<_>>>()?
            };

            // Translate HAVING clause if present
            let having = if let Some(having_clause) = &query.having_clause {
                Some(self.translate_expression(&having_clause.expression)?)
            } else {
                None
            };

            let agg_op = if regular_aggregates.is_empty() && group_by.is_empty() {
                // All aggregates were horizontal, no need for a HashAggregate
                plan
            } else {
                LogicalOperator::Aggregate(AggregateOp {
                    semantics: AggregateSemantics::Gql,
                    group_by,
                    aggregates: regular_aggregates,
                    input: Box::new(plan),
                    having,
                })
            };

            // Collect aggregate output column names before post_return is consumed.
            // These are used to rewrite ORDER BY property references (e.g. `a.species`)
            // into flat variable references (e.g. Variable("a.species")) since after
            // aggregation the original entity variable no longer exists.
            let agg_output_columns: std::collections::HashSet<String> = post_return
                .as_ref()
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|ri| {
                            ri.alias.clone().or_else(|| {
                                if let LogicalExpression::Variable(v) = &ri.expression {
                                    Some(v.clone())
                                } else {
                                    None
                                }
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();

            if let Some(return_items) = post_return {
                plan = wrap_return(agg_op, return_items, query.return_clause.distinct);
            } else {
                plan = agg_op;
            }

            // Apply ORDER BY for aggregate queries.
            // Sort keys that reference a property on a match variable (e.g. a.species)
            // are rewritten to a flat variable reference when that property matches
            // an aggregate output column, since the entity variable no longer exists
            // after aggregation.
            if let Some(order_by) = &query.return_clause.order_by {
                let keys = order_by
                    .items
                    .iter()
                    .map(|item| {
                        // ORDER BY <agrégat direct> (`ORDER BY count(*)`) :
                        // routé vers la MÊME résolution que la forme aliasée.
                        // Si l'expression de tri est structurellement
                        // identique à un item du RETURN qui porte un alias,
                        // la clé devient Variable(alias) — exactement ce que
                        // produit `ORDER BY <alias>`. (`ast::Expression` ne
                        // dérive pas PartialEq ; la représentation Debug est
                        // injective sur la structure et sert de comparateur.)
                        if contains_aggregate(&item.expression) {
                            let repr = format!("{:?}", item.expression);
                            if let Some(alias) = query.return_clause.items.iter().find_map(|ri| {
                                ri.alias
                                    .as_ref()
                                    .filter(|_| format!("{:?}", ri.expression) == repr)
                            }) {
                                return Ok(SortKey {
                                    expression: LogicalExpression::Variable(alias.clone()),
                                    order: match item.order {
                                        ast::SortOrder::Asc => SortOrder::Ascending,
                                        ast::SortOrder::Desc => SortOrder::Descending,
                                    },
                                    nulls: item.nulls.map(|n| match n {
                                        ast::NullsOrdering::First => NullsOrdering::First,
                                        ast::NullsOrdering::Last => NullsOrdering::Last,
                                    }),
                                });
                            }
                        }
                        let mut expression = self.translate_expression(&item.expression)?;
                        if let LogicalExpression::Property { .. } = &expression {
                            let col_name =
                                crate::query::planner::common::expression_to_string(&expression);
                            if agg_output_columns.contains(&col_name) {
                                expression = LogicalExpression::Variable(col_name);
                            }
                        }
                        Ok(SortKey {
                            expression,
                            order: match item.order {
                                ast::SortOrder::Asc => SortOrder::Ascending,
                                ast::SortOrder::Desc => SortOrder::Descending,
                            },
                            nulls: item.nulls.map(|n| match n {
                                ast::NullsOrdering::First => NullsOrdering::First,
                                ast::NullsOrdering::Last => NullsOrdering::Last,
                            }),
                        })
                    })
                    .collect::<Result<Vec<_>>>()?;

                plan = wrap_sort(plan, keys);
            }

            // Note: For aggregate queries, we don't add a Return operator
            // because Aggregate already produces the final output
        } else {
            // Apply RETURN first (closest to input), then Sort wraps it.
            // This ensures RETURN aliases are visible to ORDER BY in the binder.
            let mut return_items = if query.return_clause.is_wildcard {
                // RETURN *: emit a wildcard marker that the planner expands
                vec![ReturnItem {
                    expression: LogicalExpression::Variable("*".into()),
                    alias: None,
                }]
            } else {
                query
                    .return_clause
                    .items
                    .iter()
                    .map(|item| {
                        Ok(ReturnItem {
                            expression: self.translate_expression(&item.expression)?,
                            alias: item.alias.clone(),
                        })
                    })
                    .collect::<Result<Vec<_>>>()?
            };

            // Lift VALUE subqueries: wrap with Apply and replace expression
            // with a Variable reference to the inner plan's output column.
            for item in &mut return_items {
                if let LogicalExpression::ValueSubquery(inner_plan) = &item.expression {
                    // Determine the output column name from the inner plan's RETURN
                    let col_name =
                        Self::extract_return_column_name(inner_plan).unwrap_or_else(|| {
                            item.alias.clone().unwrap_or_else(|| "__value".to_string())
                        });

                    plan = LogicalOperator::Apply(ApplyOp {
                        input: Box::new(plan),
                        subplan: inner_plan.clone(),
                        shared_variables: vec![],
                        optional: false,
                    });

                    item.expression = LogicalExpression::Variable(col_name);
                }
            }

            // Rewrite pattern comprehensions into Apply + Aggregate(Collect)
            let has_pattern_comp = return_items
                .iter()
                .any(|p| Self::expr_contains_pattern_comprehension(&p.expression));
            let (rewritten_plan, return_items) = if has_pattern_comp {
                self.rewrite_pattern_comprehensions(plan, return_items)?
            } else {
                (plan, return_items)
            };
            plan = wrap_return(rewritten_plan, return_items, query.return_clause.distinct);

            // Apply ORDER BY (wraps Return so aliases are visible)
            if let Some(order_by) = &query.return_clause.order_by {
                let keys = order_by
                    .items
                    .iter()
                    .map(|item| {
                        Ok(SortKey {
                            expression: self.translate_expression(&item.expression)?,
                            order: match item.order {
                                ast::SortOrder::Asc => SortOrder::Ascending,
                                ast::SortOrder::Desc => SortOrder::Descending,
                            },
                            nulls: item.nulls.map(|n| match n {
                                ast::NullsOrdering::First => NullsOrdering::First,
                                ast::NullsOrdering::Last => NullsOrdering::Last,
                            }),
                        })
                    })
                    .collect::<Result<Vec<_>>>()?;

                plan = wrap_sort(plan, keys);
            }
        }

        // Apply SKIP / LIMIT — MUST wrap the Sort: `ORDER BY … SKIP … LIMIT`
        // sorts the full result set first, then paginates (T13 fix).
        if let Some(skip_expr) = &query.return_clause.skip {
            plan = wrap_skip(plan, self.translate_count_expr(skip_expr, "SKIP")?);
        }
        if let Some(limit_expr) = &query.return_clause.limit {
            plan = wrap_limit(plan, self.translate_count_expr(limit_expr, "LIMIT")?);
        }

        Ok(LogicalPlan::new(plan))
    }

    /// Traduit l'opérande de SKIP/LIMIT.
    ///
    /// GQL (14.12/14.13) n'admet qu'une `<unsigned integer specification>` :
    /// un littéral entier non signé ou un paramètre. Le littéral devient
    /// `CountExpr::Literal`, le paramètre `CountExpr::Parameter` (résolu par
    /// `resolve_count_param` à la substitution). TOUTE autre forme — entier
    /// négatif, expression arithmétique (`LIMIT 2 + 1`), etc. — est REFUSÉE
    /// franchement : l'ancien garde `if let Literal::Integer` sans `else`
    /// jetait la clause en silence et servait un résultat plausible mais
    /// faux (mauvaise fenêtre, mauvaise borne).
    fn translate_count_expr(
        &self,
        expr: &ast::Expression,
        clause: &str,
    ) -> Result<plan::CountExpr> {
        match expr {
            ast::Expression::Literal(ast::Literal::Integer(n)) if *n >= 0 => {
                Ok(plan::CountExpr::Literal(*n as usize))
            }
            ast::Expression::Literal(ast::Literal::Integer(n)) => {
                Err(Error::Query(QueryError::new(
                    QueryErrorKind::Semantic,
                    format!("{clause} must be a non-negative integer, got {n}"),
                )))
            }
            // `SKIP -1` parse en Unary(Neg, 1) : refus avec le même message
            // clair que le littéral négatif absorbé.
            ast::Expression::Unary {
                op: ast::UnaryOp::Neg,
                ..
            } => Err(Error::Query(QueryError::new(
                QueryErrorKind::Semantic,
                format!("{clause} must be a non-negative integer"),
            ))),
            ast::Expression::Parameter(name) => Ok(plan::CountExpr::Parameter(name.clone())),
            other => Err(Error::Query(QueryError::new(
                QueryErrorKind::Semantic,
                format!(
                    "{clause} accepts only an unsigned integer literal or a parameter, \
                     got expression {other:?}"
                ),
            ))),
        }
    }

    /// Recursively replaces `Variable(name)` references in `expr` with the
    /// corresponding binding expression from `bindings`, implementing LET
    /// expression inline substitution.
    fn substitute_let_bindings(
        expr: LogicalExpression,
        bindings: &[(String, LogicalExpression)],
    ) -> LogicalExpression {
        match expr {
            LogicalExpression::Variable(ref name) => {
                for (bind_name, bind_expr) in bindings {
                    if bind_name == name {
                        return bind_expr.clone();
                    }
                }
                expr
            }
            LogicalExpression::Binary { left, op, right } => LogicalExpression::Binary {
                left: Box::new(Self::substitute_let_bindings(*left, bindings)),
                op,
                right: Box::new(Self::substitute_let_bindings(*right, bindings)),
            },
            LogicalExpression::Unary { op, operand } => LogicalExpression::Unary {
                op,
                operand: Box::new(Self::substitute_let_bindings(*operand, bindings)),
            },
            LogicalExpression::FunctionCall {
                name,
                args,
                distinct,
            } => LogicalExpression::FunctionCall {
                name,
                args: args
                    .into_iter()
                    .map(|a| Self::substitute_let_bindings(a, bindings))
                    .collect(),
                distinct,
            },
            other => other,
        }
    }

    /// (2026-08-31) Collecte les variables de NŒUDS produites par un plan
    /// logique (celles sur lesquelles un MATCH suivant peut corréler).
    ///
    /// Le fix de corrélation inter-MATCH : `translate_match_with_input` a
    /// besoin de savoir quelles variables l'input a déjà liées pour JOINter
    /// (au lieu de re-scanner). On parcourt les opérateurs clés :
    /// NodeScan/Expand (variables de nœuds), Join/Apply (les deux côtés),
    /// les wrappers (Filter/Project/etc. → input). Les variables d'arêtes
    /// (`_anon_*`, edge_variable) sont exclues : on ne corrèle que sur les
    /// nœuds.
    /// Variables d'un motif, avec ce qu'elles désignent une fois le motif
    /// traduit : un nœud, une arête (un saut), ou autre chose.
    fn pattern_variable_kinds(pattern: &ast::Pattern) -> HashMap<String, VariableKind> {
        let mut kinds = HashMap::new();
        match pattern {
            ast::Pattern::Node(node) => {
                if let Some(v) = &node.variable {
                    kinds.insert(v.clone(), VariableKind::Node);
                }
            }
            ast::Pattern::Path(path) => {
                if let Some(v) = &path.source.variable {
                    kinds.insert(v.clone(), VariableKind::Node);
                }
                for edge in &path.edges {
                    if let Some(v) = &edge.variable {
                        let single_hop = edge.min_hops.is_none() && edge.max_hops.is_none();
                        kinds.insert(
                            v.clone(),
                            if single_hop {
                                VariableKind::Edge
                            } else {
                                VariableKind::Other
                            },
                        );
                    }
                    if let Some(v) = &edge.target.variable {
                        kinds.insert(v.clone(), VariableKind::Node);
                    }
                }
            }
            ast::Pattern::Quantified {
                pattern,
                subpath_var,
                ..
            } => {
                for (v, _) in Self::pattern_variable_kinds(pattern) {
                    kinds.insert(v, VariableKind::Other);
                }
                if let Some(v) = subpath_var {
                    kinds.insert(v.clone(), VariableKind::Other);
                }
            }
            ast::Pattern::Union(alternatives) | ast::Pattern::MultisetUnion(alternatives) => {
                for alternative in alternatives {
                    kinds.extend(Self::pattern_variable_kinds(alternative));
                }
            }
        }
        kinds
    }

    /// Vrai si le motif peut être chaîné à un plan qui lie `bound` sans rien
    /// perdre : son départ, s'il est déjà lié, est un NŒUD (le planificateur
    /// réutilise la colonne et l'expansion en part — refusé par le lieur pour
    /// une variable d'`UNWIND` ou d'agrégat) ; aucune de ses variables d'arête
    /// n'est déjà liée ; et aucun nœud non lié à propriétés en ligne ne vaut
    /// mieux par son index (voir `prefers_index_join`). Une cible déjà liée
    /// est une fermeture (filtre d'égalité) : son type n'importe pas.
    fn can_anchor(pattern: &ast::Pattern, bound: &HashMap<String, VariableKind>) -> bool {
        let start_ok = |node: &ast::NodePattern| {
            node.variable
                .as_ref()
                .and_then(|v| bound.get(v))
                .is_none_or(|k| matches!(k, VariableKind::Node | VariableKind::Other))
        };
        match pattern {
            ast::Pattern::Node(node) => start_ok(node),
            ast::Pattern::Path(path) => {
                start_ok(&path.source)
                    && path.edges.iter().all(|edge| {
                        edge.variable
                            .as_ref()
                            .is_none_or(|v| !bound.contains_key(v))
                    })
                    && !Self::prefers_index_join(path, bound)
            }
            ast::Pattern::Quantified { .. }
            | ast::Pattern::Union(_)
            | ast::Pattern::MultisetUnion(_) => false,
        }
    }

    /// Vrai si le motif porte un nœud NON lié à propriétés en ligne
    /// (`(c:Commit {sha: 'c3'})`) et retombe sur une variable liée : repartir
    /// de la variable liée parcourrait son voisinage pour chaque ligne, alors
    /// que ce nœud se trouve par son index. Traduit seul, le motif part de
    /// l'index ; la jointure sur la variable partagée fait le reste.
    fn prefers_index_join(path: &ast::PathPattern, bound: &HashMap<String, VariableKind>) -> bool {
        let unbound_with_properties = |node: &ast::NodePattern| {
            !node.properties.is_empty()
                && node
                    .variable
                    .as_ref()
                    .is_none_or(|v| !bound.contains_key(v))
        };
        let shares_a_node = std::iter::once(&path.source)
            .chain(path.edges.iter().map(|edge| &edge.target))
            .any(|node| {
                node.variable
                    .as_ref()
                    .is_some_and(|v| bound.contains_key(v))
            });
        shares_a_node
            && (unbound_with_properties(&path.source)
                || path
                    .edges
                    .iter()
                    .any(|edge| unbound_with_properties(&edge.target)))
    }

    /// Extracts all named variables from a GQL AST pattern.
    fn pattern_variables(pattern: &ast::Pattern) -> HashSet<String> {
        let mut vars = HashSet::new();
        match pattern {
            ast::Pattern::Node(node) => {
                if let Some(v) = &node.variable {
                    vars.insert(v.clone());
                }
            }
            ast::Pattern::Path(path) => {
                if let Some(v) = &path.source.variable {
                    vars.insert(v.clone());
                }
                for edge in &path.edges {
                    if let Some(v) = &edge.variable {
                        vars.insert(v.clone());
                    }
                    if let Some(v) = &edge.target.variable {
                        vars.insert(v.clone());
                    }
                }
            }
            ast::Pattern::Quantified {
                pattern,
                subpath_var,
                ..
            } => {
                if let Some(v) = subpath_var {
                    vars.insert(v.clone());
                }
                vars.extend(Self::pattern_variables(pattern));
            }
            ast::Pattern::Union(patterns) | ast::Pattern::MultisetUnion(patterns) => {
                for p in patterns {
                    vars.extend(Self::pattern_variables(p));
                }
            }
        }
        vars
    }

    /// Translates a MATCH clause with an optional initial input.
    ///
    /// When `initial_input` is provided (e.g. from a preceding UNWIND), the
    /// first pattern's NodeScan receives it as input. This creates a nested
    /// loop join that keeps prior variables (like UNWIND variables) in scope
    /// so that property filters like `{id: x}` can reference them.
    ///
    /// When multiple comma-separated patterns share variables, creates proper
    /// `JoinOp` operators with equality conditions instead of cross products.
    /// Traduit un `WITH` sur le plan courant : projection (ou agrégat), `LET`,
    /// `WHERE`, `DISTINCT`.
    ///
    /// Appelée à la POSITION du `WITH` dans la requête (`QueryClause::With`) :
    /// un `MATCH` écrit après un `WITH` part des colonnes du `WITH`, il ne
    /// s'exécute pas avant lui. Planifié avant, il multipliait les lignes — et
    /// les comptes d'un `WITH` agrégé — par le nombre de ses correspondances.
    /// Variables nommées par une expression GQL. `None` si elle contient une
    /// forme que cette fonction ne parcourt pas : aucun réordonnancement alors.
    fn variables_referencees(expr: &ast::Expression, out: &mut HashSet<String>) -> Option<()> {
        match expr {
            ast::Expression::Literal(_) | ast::Expression::Parameter(_) => Some(()),
            ast::Expression::Variable(v) => {
                out.insert(v.clone());
                Some(())
            }
            ast::Expression::PropertyAccess { variable, .. } => {
                out.insert(variable.clone());
                Some(())
            }
            ast::Expression::Binary { left, right, .. } => {
                Self::variables_referencees(left, out)?;
                Self::variables_referencees(right, out)
            }
            ast::Expression::Unary { operand, .. } => Self::variables_referencees(operand, out),
            ast::Expression::FunctionCall { args, .. } => {
                for a in args {
                    Self::variables_referencees(a, out)?;
                }
                Some(())
            }
            _ => None,
        }
    }

    /// Le `ORDER BY` de ce `WITH` doit-il s'appliquer AVANT la projection ? Oui
    /// quand il ne référence que des variables de la portée d'avant, qu'aucune
    /// n'est une colonne de sortie du `WITH`, et que celui-ci ne regroupe rien.
    fn tri_avant_projection(&self, with: &ast::WithClause, plan: &LogicalOperator) -> bool {
        let Some(ordre) = &with.order_by else {
            return false;
        };
        if with.is_wildcard || with.distinct || !with.let_bindings.is_empty() {
            return false;
        }
        let sorties: HashSet<String> = with
            .items
            .iter()
            .filter_map(|i| match (&i.alias, &i.expression) {
                (Some(a), _) => Some(a.clone()),
                (None, ast::Expression::Variable(v)) => Some(v.clone()),
                _ => None,
            })
            .collect();
        let mut referencees = HashSet::new();
        for item in &ordre.items {
            if Self::variables_referencees(&item.expression, &mut referencees).is_none() {
                return false;
            }
        }
        if referencees.is_empty() {
            return false;
        }
        let visibles = visible_variables(plan);
        referencees
            .iter()
            .all(|v| !sorties.contains(v) && visibles.contains_key(v))
    }

    fn translate_with_clause(
        &self,
        with_clause: &ast::WithClause,
        mut plan: LogicalOperator,
    ) -> Result<LogicalOperator> {
        // ── UN AGRÉGAT DANS `WITH` DOIT ÊTRE AGRÉGÉ, PAS ÉVALUÉ ────────
        // Défaut mesuré le 2026-09-17 : `MATCH (n:WA) WITH sum(n.v) AS
        // total RETURN total` rendait « fonction inconnue : sum » — cette
        // boucle traduisait CHAQUE item en projection scalaire, sans jamais
        // regarder s'il portait un agrégat. Le `RETURN` de GQL le fait
        // (plus bas, `has_aggregates`), et le traducteur Cypher le fait
        // depuis toujours pour son `WITH` (`cypher.rs::translate_with`) :
        // c'est le `WITH` de GQL qui manquait. Un agrégat arrivé intact à
        // l'évaluateur est une fonction scalaire inconnue — donc une erreur
        // d'exécution à la place d'un résultat.
        let has_aggregates = with_clause
            .items
            .iter()
            .any(|item| contains_aggregate(&item.expression));

        // `WITH f, co ORDER BY r.count` : le tri porte sur une variable que le WITH
        // ne projette pas. Il s'applique alors à la portée d'AVANT (Neo4j), donc
        // AVANT la projection ; l'ordre survit à la projection (obrain#195,
        // famille 7). Même règle que le traducteur Cypher.
        let tri_deja_pose = !has_aggregates
            && self.tri_avant_projection(with_clause, &plan)
            && with_clause.order_by.is_some();
        if tri_deja_pose && let Some(order_by) = &with_clause.order_by {
            let keys = order_by
                .items
                .iter()
                .map(|item| {
                    Ok(SortKey {
                        expression: self.translate_expression(&item.expression)?,
                        order: match item.order {
                            ast::SortOrder::Asc => SortOrder::Ascending,
                            ast::SortOrder::Desc => SortOrder::Descending,
                        },
                        nulls: item.nulls.map(|n| match n {
                            ast::NullsOrdering::First => NullsOrdering::First,
                            ast::NullsOrdering::Last => NullsOrdering::Last,
                        }),
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            plan = wrap_sort(plan, keys);
        }

        if has_aggregates {
            let (aggregates, group_by, post_return) =
                self.extract_aggregates_and_groups(&with_clause.items, false)?;
            plan = LogicalOperator::Aggregate(AggregateOp {
                semantics: AggregateSemantics::Gql,
                group_by,
                aggregates,
                input: Box::new(plan),
                // `HAVING` n'existe pas sur un `WITH` : la condition d'un
                // `WITH` est son `WHERE`, appliqué plus bas, APRÈS la
                // projection — comme le veut Cypher/GQL.
                having: None,
            });
            // Les items qui ENVELOPPENT un agrégat (`sum(v) > 10 AS grand`)
            // sont recalculés après l'agrégat, sur les colonnes
            // synthétiques — sinon ils seraient évalués avant lui.
            if let Some(items) = post_return {
                plan = LogicalOperator::Project(ProjectOp {
                    projections: items
                        .into_iter()
                        .map(|item| Projection {
                            expression: item.expression,
                            alias: item.alias,
                        })
                        .collect(),
                    input: Box::new(plan),
                    pass_through_input: false,
                });
            }
        } else if !with_clause.is_wildcard {
            let projections: Vec<Projection> = with_clause
                .items
                .iter()
                .map(|item| {
                    Ok(Projection {
                        expression: self.translate_expression(&item.expression)?,
                        alias: item.alias.clone(),
                    })
                })
                .collect::<Result<_>>()?;

            // Rewrite pattern comprehensions inside WITH projections
            let has_pattern_comp = projections
                .iter()
                .any(|p| Self::expr_contains_pattern_comprehension(&p.expression));
            if has_pattern_comp {
                let items: Vec<ReturnItem> = projections
                    .into_iter()
                    .map(|p| ReturnItem {
                        expression: p.expression,
                        alias: p.alias,
                    })
                    .collect();
                let (rewritten_plan, rewritten_items) =
                    self.rewrite_pattern_comprehensions(plan, items)?;
                let rewritten_projections = rewritten_items
                    .into_iter()
                    .map(|item| Projection {
                        expression: item.expression,
                        alias: item.alias,
                    })
                    .collect();
                plan = LogicalOperator::Project(ProjectOp {
                    projections: rewritten_projections,
                    input: Box::new(rewritten_plan),
                    pass_through_input: false,
                });
            } else {
                plan = LogicalOperator::Project(ProjectOp {
                    projections,
                    input: Box::new(plan),
                    pass_through_input: false,
                });
            }
        }
        // WITH * skips projection: all variables pass through unchanged

        // `DISTINCT` porte sur la projection : AVANT le tri, le saut, la
        // limite et le `WHERE` (posé après eux, `WITH DISTINCT p ORDER BY p
        // SKIP 1` sautait une ligne parmi les doublons, pas parmi les valeurs).
        if with_clause.distinct {
            plan = wrap_distinct(plan);
        }

        // `ORDER BY`, `SKIP`, `LIMIT` du `WITH` : sur sa sortie (ses alias sont
        // visibles), avant son `WHERE`.
        if !tri_deja_pose && let Some(order_by) = &with_clause.order_by {
            let keys = order_by
                .items
                .iter()
                .map(|item| {
                    Ok(SortKey {
                        expression: self.translate_expression(&item.expression)?,
                        order: match item.order {
                            ast::SortOrder::Asc => SortOrder::Ascending,
                            ast::SortOrder::Desc => SortOrder::Descending,
                        },
                        nulls: item.nulls.map(|n| match n {
                            ast::NullsOrdering::First => NullsOrdering::First,
                            ast::NullsOrdering::Last => NullsOrdering::Last,
                        }),
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            plan = wrap_sort(plan, keys);
        }
        if let Some(skip_expr) = &with_clause.skip {
            plan = wrap_skip(plan, self.translate_count_expr(skip_expr, "SKIP")?);
        }
        if let Some(limit_expr) = &with_clause.limit {
            plan = wrap_limit(plan, self.translate_count_expr(limit_expr, "LIMIT")?);
        }

        // Handle LET bindings attached to this WITH clause.
        // LET adds new columns without replacing existing ones.
        if !with_clause.let_bindings.is_empty() {
            let mut let_projections = Vec::new();
            for (name, expr) in &with_clause.let_bindings {
                let logical_expr = self.translate_expression(expr)?;
                let_projections.push(Projection {
                    expression: logical_expr,
                    alias: Some(name.clone()),
                });
            }
            plan = LogicalOperator::Project(ProjectOp {
                projections: let_projections,
                input: Box::new(plan),
                pass_through_input: true,
            });
        }

        // Apply WHERE filter if present in WITH clause
        if let Some(where_clause) = &with_clause.where_clause {
            let predicate = self.translate_expression(&where_clause.expression)?;
            plan = wrap_filter(plan, predicate);
        }

        Ok(plan)
    }

    fn translate_match_with_input(
        &self,
        match_clause: &ast::MatchClause,
        initial_input: Option<LogicalOperator>,
    ) -> Result<LogicalOperator> {
        // Sans mode explicite, la clause est en DIFFERENT EDGES (docs/gql/
        // patterns.md : REPEATABLE ELEMENTS « relâche » l'unicité par défaut) :
        // aucune arête répétée dans un chemin (obrain#182). Les sauts simples
        // sont ramenés à Walk dans la traduction du motif (équivalent).
        let mut path_mode = match match_clause.path_mode {
            Some(ast::PathMode::Walk) => PathMode::Walk,
            None => PathMode::Trail,
            Some(ast::PathMode::Trail) => PathMode::Trail,
            Some(ast::PathMode::Simple) => PathMode::Simple,
            Some(ast::PathMode::Acyclic) => PathMode::Acyclic,
        };

        // Match mode overrides path mode: DIFFERENT EDGES = Trail, REPEATABLE ELEMENTS = Walk
        if let Some(mode) = &match_clause.match_mode {
            match mode {
                ast::MatchMode::DifferentEdges => path_mode = PathMode::Trail,
                ast::MatchMode::RepeatableElements => path_mode = PathMode::Walk,
            }
        }

        // Search prefix determines whether we use shortest path operators
        let use_shortest = matches!(
            &match_clause.search_prefix,
            Some(
                ast::PathSearchPrefix::AnyShortest
                    | ast::PathSearchPrefix::AllShortest
                    | ast::PathSearchPrefix::ShortestK(_)
                    | ast::PathSearchPrefix::ShortestKGroups(_)
            )
        );

        // Isomorphisme des relations DANS cette clause (obrain#182) : deux
        // relations à un saut d'un même MATCH sont distinctes, sauf mode
        // REPEATABLE ELEMENTS. Les anonymes reçoivent un nom pour être comparées.
        let repetables = matches!(
            match_clause.match_mode,
            Some(ast::MatchMode::RepeatableElements)
        );
        let (patterns, relations, longues) = if repetables {
            (match_clause.patterns.clone(), Vec::new(), Vec::new())
        } else {
            self.unicite_des_relations_gql(&match_clause.patterns)
        };

        // Collect variables for each pattern to detect shared variables
        let pattern_vars: Vec<HashSet<String>> = patterns
            .iter()
            .map(|ap| Self::pattern_variables(&ap.pattern))
            .collect();

        let mut plan: Option<LogicalOperator> = initial_input;
        // Ce que les clauses précédentes ont déjà lié, et ce que chaque variable
        // désigne. Lu sur les colonnes de SORTIE du plan (`visible_variables`) :
        // un `WITH f AS g` lie `g`, pas `f`. (2026-08-31, incident
        // triangle-faux : un `bound_vars` vide ignorait les variables de
        // l'input et re-balayait le motif ; `count(a)` d'un triangle rendait
        // 10 778 au lieu de 33.)
        let mut bound: HashMap<String, VariableKind> =
            plan.as_ref().map(visible_variables).unwrap_or_default();

        for (index, aliased_pattern) in patterns.iter().enumerate() {
            // Variable déjà liée à une valeur qui n'est pas un nœud (ou une
            // arête) : erreur de type, comme sous Neo4j.
            for (variable, kind) in Self::pattern_variable_kinds(&aliased_pattern.pattern) {
                if kind != VariableKind::Other {
                    check_bound_kind(&variable, kind, &bound)?;
                }
            }
            let mut shared: Vec<String> = pattern_vars[index]
                .iter()
                .filter(|v| bound.contains_key(*v))
                .cloned()
                .collect();
            shared.sort_unstable();

            // Un motif qui partage des variables avec ce qui précède est
            // CHAÎNÉ quand il peut s'y ancrer (la traduction du chemin repart
            // de la variable liée ou s'y ferme : coût du voisinage, pas d'un
            // balayage) ; sinon il est traduit seul et joint sur les variables
            // partagées. Sans variable partagée : chaîné (produit).
            // Un plus court chemin réutilise ses deux bouts déjà liés. Traduit seul, il se
            // cherchait entre tous les nœuds (obrain#531).
            let plus_court = use_shortest || aliased_pattern.path_function.is_some();
            let chainable = shared.is_empty()
                || if plus_court {
                    Self::partage_ses_seuls_bouts(&aliased_pattern.pattern, &shared)
                } else {
                    Self::can_anchor(&aliased_pattern.pattern, &bound)
                };
            let pattern_input = if chainable { plan.take() } else { None };

            let pattern_plan = if let Some(path_function) = &aliased_pattern.path_function {
                self.translate_shortest_path(
                    &aliased_pattern.pattern,
                    aliased_pattern.alias.as_deref(),
                    *path_function,
                    pattern_input,
                )?
            } else if use_shortest {
                let pf = match &match_clause.search_prefix {
                    Some(ast::PathSearchPrefix::AllShortest) => ast::PathFunction::AllShortestPaths,
                    _ => ast::PathFunction::ShortestPath,
                };
                self.translate_shortest_path(
                    &aliased_pattern.pattern,
                    aliased_pattern.alias.as_deref(),
                    pf,
                    pattern_input,
                )?
            } else {
                self.translate_pattern_with_alias(
                    &aliased_pattern.pattern,
                    pattern_input,
                    aliased_pattern.alias.as_deref(),
                    path_mode,
                )?
            };

            if chainable {
                plan = Some(pattern_plan);
            } else {
                // Join on shared variables
                let left = plan.take().expect("bound non-empty implies plan exists");
                let conditions = shared
                    .iter()
                    .map(|var| JoinCondition {
                        left: LogicalExpression::Variable(var.clone()),
                        right: LogicalExpression::Variable(var.clone()),
                    })
                    .collect();
                plan = Some(LogicalOperator::Join(JoinOp {
                    left: Box::new(left),
                    right: Box::new(pattern_plan),
                    join_type: JoinType::Inner,
                    conditions,
                }));
            }

            bound.extend(Self::pattern_variable_kinds(&aliased_pattern.pattern));
            if let Some(alias) = &aliased_pattern.alias {
                bound.insert(alias.clone(), VariableKind::Other);
            }
        }

        let plan = plan.map(|plan| {
            let mut differences = Vec::new();
            for i in 0..relations.len() {
                for j in (i + 1)..relations.len() {
                    differences.push(LogicalExpression::Binary {
                        left: Box::new(LogicalExpression::Variable(relations[i].clone())),
                        op: BinaryOp::Ne,
                        right: Box::new(LogicalExpression::Variable(relations[j].clone())),
                    });
                }
            }
            for r in &relations {
                for l in &longues {
                    let variable = format!("_arete_{}", rand_id());
                    differences.push(LogicalExpression::ListPredicate {
                        kind: plan::ListPredicateKind::All,
                        variable: variable.clone(),
                        list_expr: Box::new(LogicalExpression::Variable(l.clone())),
                        predicate: Box::new(LogicalExpression::Binary {
                            left: Box::new(LogicalExpression::Variable(variable)),
                            op: BinaryOp::Ne,
                            right: Box::new(LogicalExpression::Variable(r.clone())),
                        }),
                    });
                }
            }
            if differences.is_empty() {
                return plan;
            }
            match combine_with_and(differences) {
                Ok(predicat) => wrap_filter(plan, predicat),
                Err(_) => plan,
            }
        });

        plan.ok_or_else(|| {
            Error::Query(QueryError::new(
                QueryErrorKind::Semantic,
                "Empty MATCH clause",
            ))
        })
    }

    /// Translates `CALL { subquery }` to an Apply operator with proper scope.
    ///
    /// When the subquery starts with `WITH <vars>`, the variables are treated
    /// Translates a `LoadDataClause` to a `LoadData` logical operator.
    fn translate_load_data(&self, load: &ast::LoadDataClause) -> LogicalOperator {
        let format = match load.format {
            ast::LoadFormat::Csv => LoadDataFormat::Csv,
            ast::LoadFormat::Jsonl => LoadDataFormat::Jsonl,
            ast::LoadFormat::Parquet => LoadDataFormat::Parquet,
        };
        LogicalOperator::LoadData(LoadDataOp {
            format,
            with_headers: load.with_headers,
            path: load.path.clone(),
            variable: load.variable.clone(),
            field_terminator: load.field_terminator,
        })
    }

    /// Translates `FOREACH (var IN list | clauses)` to Unwind + mutation pipeline.
    fn translate_foreach_gql(
        &self,
        foreach: &ast::ForEachClause,
        input: LogicalOperator,
    ) -> Result<LogicalOperator> {
        // For standalone FOREACH (no preceding MATCH), use Empty as input
        // which the engine treats as a single-row source.
        let input = if matches!(input, LogicalOperator::Empty) {
            LogicalOperator::Empty
        } else {
            input
        };

        let list_expr = self.translate_expression(&foreach.list)?;

        // Unwind the list into individual rows
        let unwind = LogicalOperator::Unwind(UnwindOp {
            input: Box::new(input),
            expression: list_expr,
            variable: foreach.variable.clone(),
            ordinality_var: None,
            offset_var: None,
        });

        // Chain the inner mutation clauses (reuse ordered-clause translation)
        let mut plan = unwind;
        for clause in &foreach.clauses {
            match clause {
                ast::QueryClause::Create(create_clause) => {
                    plan = self.translate_create_patterns(&create_clause.patterns, plan)?;
                }
                ast::QueryClause::Set(set_clause) => {
                    for assignment in &set_clause.assignments {
                        let value = self.translate_expression(&assignment.value)?;
                        plan = LogicalOperator::SetProperty(SetPropertyOp {
                            variable: assignment.variable.clone(),
                            properties: vec![(assignment.property.clone(), value)],
                            replace: false,
                            is_edge: false,
                            remove: false,
                            input: Box::new(plan),
                        });
                    }
                }
                ast::QueryClause::Delete(delete_clause) => {
                    plan = self.translate_delete_targets(
                        &delete_clause.targets,
                        delete_clause.detach,
                        plan,
                    )?;
                }
                ast::QueryClause::Merge(merge_clause) => {
                    plan = self.translate_merge(merge_clause, plan)?;
                }
                ast::QueryClause::ForEach(inner_foreach) => {
                    plan = self.translate_foreach_gql(inner_foreach, plan)?;
                }
                _ => {
                    return Err(Error::Query(QueryError::new(
                        QueryErrorKind::Semantic,
                        "Only CREATE, SET, DELETE, MERGE, and nested FOREACH are allowed inside FOREACH",
                    )));
                }
            }
        }

        Ok(plan)
    }

    /// as imports from the outer scope: a `ParameterScan` replaces `Empty` as
    /// the inner plan root and `shared_variables` is populated so the planner
    /// can wire them through `ParameterState`.
    fn translate_inline_call(
        &self,
        subquery: &ast::QueryStatement,
        outer: LogicalOperator,
        optional: bool,
    ) -> Result<LogicalOperator> {
        let has_outer = !matches!(outer, LogicalOperator::Empty);

        // Detect importing WITH: extract shared variable names and skip it.
        let mut shared_variables = Vec::new();
        let skip_with = if has_outer && !subquery.with_clauses.is_empty() {
            let first_with = &subquery.with_clauses[0];
            if first_with.is_wildcard {
                shared_variables.push("*".to_string());
                true
            } else {
                for item in &first_with.items {
                    if let ast::Expression::Variable(name) = &item.expression {
                        let var_name = item.alias.as_deref().unwrap_or(name);
                        shared_variables.push(var_name.to_string());
                    }
                }
                !shared_variables.is_empty()
            }
        } else {
            false
        };

        // Build the inner plan: start from ParameterScan when importing variables.
        let inner_plan = if skip_with && !shared_variables.is_empty() {
            // Translate the subquery but override the first WITH clause:
            // start from ParameterScan instead of Empty, skip the importing WITH.
            let mut plan = LogicalOperator::ParameterScan(ParameterScanOp {
                columns: shared_variables.clone(),
            });

            // Process MATCH clauses
            for match_clause in &subquery.match_clauses {
                if match_clause.optional {
                    let match_plan = self.translate_match(match_clause)?;
                    plan = LogicalOperator::LeftJoin(LeftJoinOp {
                        left: Box::new(plan),
                        right: Box::new(match_plan),
                        condition: None,
                    });
                } else {
                    let input = std::mem::replace(&mut plan, LogicalOperator::Empty);
                    plan = self.translate_match_with_input(match_clause, Some(input))?;
                }
            }

            // Apply WHERE filter
            if let Some(where_clause) = &subquery.where_clause {
                let predicate = self.translate_expression(&where_clause.expression)?;
                plan = wrap_filter(plan, predicate);
            }

            // Process remaining WITH clauses (skip the first importing one)
            for with_clause in subquery.with_clauses.iter().skip(1) {
                if !with_clause.is_wildcard {
                    let projections: Vec<Projection> = with_clause
                        .items
                        .iter()
                        .map(|item| {
                            Ok(Projection {
                                expression: self.translate_expression(&item.expression)?,
                                alias: item.alias.clone(),
                            })
                        })
                        .collect::<Result<_>>()?;
                    plan = LogicalOperator::Project(ProjectOp {
                        projections,
                        input: Box::new(plan),
                        pass_through_input: false,
                    });
                }
                // Handle LET bindings in inline call WITH clause
                if !with_clause.let_bindings.is_empty() {
                    let mut let_projections = Vec::new();
                    for (name, expr) in &with_clause.let_bindings {
                        let logical_expr = self.translate_expression(expr)?;
                        let_projections.push(Projection {
                            expression: logical_expr,
                            alias: Some(name.clone()),
                        });
                    }
                    plan = LogicalOperator::Project(ProjectOp {
                        projections: let_projections,
                        input: Box::new(plan),
                        pass_through_input: true,
                    });
                }
                if let Some(wc) = &with_clause.where_clause {
                    let predicate = self.translate_expression(&wc.expression)?;
                    plan = wrap_filter(plan, predicate);
                }
            }

            // Translate RETURN clause
            let has_aggregates = !subquery.return_clause.is_wildcard
                && subquery
                    .return_clause
                    .items
                    .iter()
                    .any(|item| contains_aggregate(&item.expression));

            if has_aggregates {
                let (aggregates, auto_group_by, post_return) =
                    self.extract_aggregates_and_groups(&subquery.return_clause.items, true)?;
                let group_by = if subquery.return_clause.group_by.is_empty() {
                    auto_group_by
                } else {
                    subquery
                        .return_clause
                        .group_by
                        .iter()
                        .map(|e| self.translate_expression(e))
                        .collect::<Result<Vec<_>>>()?
                };
                let agg_op = LogicalOperator::Aggregate(AggregateOp {
                    semantics: AggregateSemantics::Gql,
                    group_by,
                    aggregates,
                    input: Box::new(plan),
                    having: None,
                });
                plan = if let Some(return_items) = post_return {
                    wrap_return(agg_op, return_items, subquery.return_clause.distinct)
                } else {
                    agg_op
                };
            } else {
                let return_items = subquery
                    .return_clause
                    .items
                    .iter()
                    .map(|item| {
                        Ok(ReturnItem {
                            expression: self.translate_expression(&item.expression)?,
                            alias: item.alias.clone(),
                        })
                    })
                    .collect::<Result<Vec<_>>>()?;
                plan = wrap_return(plan, return_items, subquery.return_clause.distinct);
            }
            plan
        } else {
            // No importing WITH: translate the entire subquery independently
            self.translate_query(subquery)?.root
        };

        // Wire the inner plan to the outer plan
        if has_outer {
            Ok(LogicalOperator::Apply(ApplyOp {
                input: Box::new(outer),
                subplan: Box::new(inner_plan),
                shared_variables,
                optional,
            }))
        } else {
            // No outer input: just use the inner plan directly
            Ok(inner_plan)
        }
    }

    /// Nomme les relations à un saut anonymes d'une clause MATCH et renvoie,
    /// avec les motifs réécrits, les variables de relation à différencier.
    /// Les motifs `shortestPath`, les quantifiés et les relations de longueur
    /// variable ne sont pas concernés. Une variable répétée désigne la même
    /// relation (jointure) : elle n'est comparée à aucune autre.
    fn unicite_des_relations_gql(
        &self,
        patterns: &[ast::AliasedPattern],
    ) -> (Vec<ast::AliasedPattern>, Vec<String>, Vec<String>) {
        let mut reecrits = patterns.to_vec();
        let (mut simples, mut longues): (Vec<String>, Vec<String>) = (Vec::new(), Vec::new());
        for aliased in &mut reecrits {
            if aliased.path_function.is_some() {
                continue;
            }
            if let ast::Pattern::Path(path) = &mut aliased.pattern {
                for edge in &mut path.edges {
                    if edge.questioned {
                        continue;
                    }
                    let single_hop = edge.min_hops.is_none() && edge.max_hops.is_none();
                    if edge.variable.is_none() {
                        edge.variable = Some(format!("_arete_{}", rand_id()));
                    }
                    let Some(v) = edge.variable.clone() else {
                        continue;
                    };
                    let liste = if single_hop {
                        &mut simples
                    } else {
                        &mut longues
                    };
                    if !liste.contains(&v) {
                        liste.push(v);
                    }
                }
            }
        }
        if !unicite_a_confronter(&simples, &longues) {
            // Aucune paire à confronter : voir `unicite_a_confronter`.
            return (patterns.to_vec(), Vec::new(), Vec::new());
        }
        (reecrits, simples, longues)
    }

    fn translate_match(&self, match_clause: &ast::MatchClause) -> Result<LogicalOperator> {
        self.translate_match_with_input(match_clause, None)
    }

    /// Applies a WHERE predicate with awareness of LeftJoin semantics.
    ///
    /// When the current plan ends with a LeftJoin (from OPTIONAL MATCH),
    /// right-side predicates are pushed into the join instead of being
    /// placed as a post-filter (which would incorrectly eliminate NULL rows).
    fn apply_where_with_left_join_awareness(
        &self,
        plan: LogicalOperator,
        predicate: LogicalExpression,
    ) -> LogicalOperator {
        if let LogicalOperator::LeftJoin(left_join) = plan {
            let (join, post_filter) =
                build_left_join_with_predicates(*left_join.left, *left_join.right, Some(predicate));
            if let Some(pf) = post_filter {
                wrap_filter(join, pf)
            } else {
                join
            }
        } else {
            wrap_filter(plan, predicate)
        }
    }

    /// Vrai si `pattern` ne partage que ses deux nœuds de bout avec ce qui précède.
    fn partage_ses_seuls_bouts(pattern: &ast::Pattern, partagees: &[String]) -> bool {
        let ast::Pattern::Path(path) = pattern else {
            return false;
        };
        let bouts = [
            path.source.variable.as_ref(),
            path.edges
                .last()
                .and_then(|edge| edge.target.variable.as_ref()),
        ];
        partagees.iter().all(|nom| bouts.contains(&Some(nom)))
    }

    /// Translates a shortestPath pattern into a logical operator.
    fn translate_shortest_path(
        &self,
        pattern: &ast::Pattern,
        alias: Option<&str>,
        path_function: ast::PathFunction,
        input: Option<LogicalOperator>,
    ) -> Result<LogicalOperator> {
        let ast::Pattern::Path(path) = pattern else {
            return Err(Error::Query(QueryError::new(
                QueryErrorKind::Semantic,
                "shortestPath requires a simple path pattern",
            )));
        };
        let (min_hops, max_hops) = match path.edges.first() {
            Some(edge) if edge.min_hops.is_some() || edge.max_hops.is_some() => {
                (edge.min_hops.unwrap_or(1), edge.max_hops)
            }
            _ => (1, Some(1)),
        };
        let conditionnee = (path.edges.iter()).any(|edge| {
            !edge.properties.is_empty() || edge.where_clause.is_some() || edge.questioned
        });
        let (min_hops, max_hops) =
            bornes_du_plus_court_chemin(path.edges.len(), conditionnee, min_hops, max_hops)?;
        let edge = &path.edges[0];
        let nomme = |node: &ast::NodePattern| {
            let mut node = node.clone();
            let variable = node
                .variable
                .get_or_insert_with(|| format!("_anon_{}", rand_id()))
                .clone();
            (node, variable)
        };
        let (source_node, source_var) = nomme(&path.source);
        let (target_node, target_var) = nomme(&edge.target);

        // For shortestPath, we need to scan source and target nodes separately
        // (not expand between them - the ShortestPathOperator will find the path)
        let source_plan = self.translate_node_pattern(&source_node, input)?;
        let target_plan = self.translate_node_pattern(&target_node, Some(source_plan))?;

        // Wrap with ShortestPath operator
        Ok(LogicalOperator::ShortestPath(ShortestPathOp {
            input: Box::new(target_plan),
            source_var,
            target_var,
            edge_types: edge.types.clone(),
            direction: match edge.direction {
                ast::EdgeDirection::Outgoing => ExpandDirection::Outgoing,
                ast::EdgeDirection::Incoming => ExpandDirection::Incoming,
                ast::EdgeDirection::Undirected => ExpandDirection::Both,
            },
            path_alias: alias.unwrap_or("_path").to_string(),
            all_paths: matches!(path_function, ast::PathFunction::AllShortestPaths),
            min_hops,
            max_hops,
        }))
    }

    fn translate_pattern_with_alias(
        &self,
        pattern: &ast::Pattern,
        input: Option<LogicalOperator>,
        path_alias: Option<&str>,
        path_mode: PathMode,
    ) -> Result<LogicalOperator> {
        match pattern {
            ast::Pattern::Node(node) => self.translate_node_pattern(node, input),
            ast::Pattern::Path(path) => {
                self.translate_path_pattern_with_alias(path, input, path_alias, path_mode)
            }
            ast::Pattern::Quantified {
                pattern,
                min,
                max,
                subpath_var,
                path_mode: inner_path_mode,
                where_clause,
            } => {
                // G049: Inner path mode overrides the outer path mode if set.
                let effective_mode = inner_path_mode.as_ref().map_or(path_mode, |m| match m {
                    ast::PathMode::Walk => PathMode::Walk,
                    ast::PathMode::Trail => PathMode::Trail,
                    ast::PathMode::Simple => PathMode::Simple,
                    ast::PathMode::Acyclic => PathMode::Acyclic,
                });

                // G048: subpath_var takes precedence as path alias for the
                // quantified pattern. Fall back to outer path_alias if not set.
                let effective_alias = subpath_var.as_deref().or(path_alias);

                // Quantified path pattern: repeat the inner pattern min..max times.
                // For now, translate as a variable-length expansion if the inner
                // pattern is a simple single-edge path.
                let mut result = match pattern.as_ref() {
                    ast::Pattern::Path(path) if path.edges.len() == 1 => {
                        // Single-edge quantified: equivalent to variable-length edge
                        let mut modified_path = path.clone();
                        let edge = &mut modified_path.edges[0];
                        edge.min_hops = Some(*min);
                        edge.max_hops = *max;
                        self.translate_path_pattern_with_alias(
                            &modified_path,
                            input,
                            effective_alias,
                            effective_mode,
                        )
                    }
                    _ => {
                        // Multi-edge or complex quantified patterns: translate the
                        // inner pattern once (future: iterate with backtracking).
                        self.translate_pattern_with_alias(
                            pattern,
                            input,
                            effective_alias,
                            effective_mode,
                        )
                    }
                }?;

                // G050: Apply WHERE clause as a filter on the quantified pattern output
                if let Some(where_expr) = where_clause {
                    let filter_expr = self.translate_expression(where_expr)?;
                    result = wrap_filter(result, filter_expr);
                }

                Ok(result)
            }
            ast::Pattern::Union(patterns) => {
                // Union of alternative patterns: UNION ALL of each translated pattern
                let inputs: Vec<LogicalOperator> = patterns
                    .iter()
                    .map(|p| {
                        self.translate_pattern_with_alias(p, input.clone(), path_alias, path_mode)
                    })
                    .collect::<Result<Vec<_>>>()?;
                Ok(LogicalOperator::Union(UnionOp { inputs }))
            }
            ast::Pattern::MultisetUnion(patterns) => {
                // G030: Multiset (bag) union preserves duplicates
                let inputs: Vec<LogicalOperator> = patterns
                    .iter()
                    .map(|p| {
                        self.translate_pattern_with_alias(p, input.clone(), path_alias, path_mode)
                    })
                    .collect::<Result<Vec<_>>>()?;
                Ok(LogicalOperator::Union(UnionOp { inputs }))
            }
        }
    }

    fn translate_data_modification(
        &self,
        dm: &ast::DataModificationStatement,
    ) -> Result<LogicalPlan> {
        match dm {
            ast::DataModificationStatement::Insert(insert) => self.translate_insert(insert),
            ast::DataModificationStatement::Delete(delete) => self.translate_delete(delete),
            ast::DataModificationStatement::Set(set) => self.translate_set(set),
        }
    }

    fn translate_delete(&self, delete: &ast::DeleteStatement) -> Result<LogicalPlan> {
        // DELETE requires a preceding MATCH clause to identify what to delete.
        // For standalone DELETE, we need to scan and delete the specified variables.
        // This is typically used as: MATCH (n:Label) DELETE n

        if delete.targets.is_empty() {
            return Err(Error::Query(QueryError::new(
                QueryErrorKind::Semantic,
                "DELETE requires at least one target",
            )));
        }

        // Extract the first variable name for the scan
        let first_var = match &delete.targets[0] {
            ast::DeleteTarget::Variable(name) => name.clone(),
            ast::DeleteTarget::Expression(_) => "__delete_expr_0".to_string(),
        };

        // Create a scan to find the entities to delete
        let scan = LogicalOperator::NodeScan(NodeScanOp {
            variable: first_var.clone(),
            label: None,
            input: None,
            pushdown_hint: None,
        });

        let plan = self.translate_delete_targets(&delete.targets, delete.detach, scan)?;
        Ok(LogicalPlan::new(plan))
    }

    /// Translates a list of delete targets into a chain of delete operators.
    /// For `DeleteTarget::Variable`, emits a `DeleteNodeOp` directly.
    /// For `DeleteTarget::Expression` (GD04), projects the expression into a
    /// synthetic variable then deletes that variable.
    fn translate_delete_targets(
        &self,
        targets: &[ast::DeleteTarget],
        detach: bool,
        mut plan: LogicalOperator,
    ) -> Result<LogicalOperator> {
        for (i, target) in targets.iter().enumerate() {
            match target {
                ast::DeleteTarget::Variable(name) => {
                    plan = LogicalOperator::DeleteNode(DeleteNodeOp {
                        variable: name.clone(),
                        detach,
                        input: Box::new(plan),
                    });
                }
                ast::DeleteTarget::Expression(expr) => {
                    // GD04: evaluate the expression, bind to a synthetic variable,
                    // then delete that variable.
                    let synthetic_var = format!("__delete_expr_{i}");
                    let logical_expr = self.translate_expression(expr)?;
                    plan = LogicalOperator::Project(ProjectOp {
                        projections: vec![Projection {
                            expression: logical_expr,
                            alias: Some(synthetic_var.clone()),
                        }],
                        input: Box::new(plan),
                        pass_through_input: true,
                    });
                    plan = LogicalOperator::DeleteNode(DeleteNodeOp {
                        variable: synthetic_var,
                        detach,
                        input: Box::new(plan),
                    });
                }
            }
        }
        Ok(plan)
    }

    fn translate_set(&self, set: &ast::SetStatement) -> Result<LogicalPlan> {
        // SET requires a preceding MATCH clause to identify what to update.
        // For standalone SET, we error - it should be part of a query.

        if set.assignments.is_empty() {
            return Err(Error::Query(QueryError::new(
                QueryErrorKind::Semantic,
                "SET requires at least one assignment",
            )));
        }

        // Group assignments by variable
        let first_assignment = &set.assignments[0];
        let var = &first_assignment.variable;

        // Create a scan to find the entity to update
        let scan = LogicalOperator::NodeScan(NodeScanOp {
            variable: var.clone(),
            label: None,
            input: None,
            pushdown_hint: None,
        });

        // Build property assignments for this variable
        let properties: Vec<(String, LogicalExpression)> = set
            .assignments
            .iter()
            .filter(|a| &a.variable == var)
            .map(|a| Ok((a.property.clone(), self.translate_expression(&a.value)?)))
            .collect::<Result<_>>()?;

        let plan = LogicalOperator::SetProperty(SetPropertyOp {
            variable: var.clone(),
            properties,
            replace: false,
            is_edge: false,
            remove: false,
            input: Box::new(scan),
        });

        Ok(LogicalPlan::new(plan))
    }

    fn translate_insert(&self, insert: &ast::InsertStatement) -> Result<LogicalPlan> {
        if insert.patterns.is_empty() {
            return Err(Error::Query(QueryError::new(
                QueryErrorKind::Semantic,
                "Empty INSERT statement",
            )));
        }

        // Chain CreateNode operators for all patterns.
        // First pattern gets input: None, subsequent ones chain via input: Some(prev).
        let mut plan: Option<LogicalOperator> = None;
        let mut last_variable = String::new();

        for pattern in &insert.patterns {
            match pattern {
                ast::Pattern::Node(node) => {
                    if node.reference.is_some() {
                        return Err(Self::erreur_ref_hors_cible());
                    }
                    if node.base_qualifier.is_some() {
                        return Err(Self::erreur_in_ecriture());
                    }
                    let variable = node
                        .variable
                        .clone()
                        .unwrap_or_else(|| format!("_anon_{}", rand_id()));

                    let properties = node
                        .properties
                        .iter()
                        .map(|(k, v)| Ok((k.clone(), self.translate_expression(v)?)))
                        .collect::<Result<Vec<_>>>()?;

                    plan = Some(LogicalOperator::CreateNode(CreateNodeOp {
                        variable: variable.clone(),
                        labels: node.labels.clone(),
                        properties,
                        input: plan.map(Box::new),
                    }));
                    last_variable = variable;
                }
                ast::Pattern::Path(path) => {
                    if path.source.reference.is_some() {
                        return Err(Self::erreur_source_ref());
                    }
                    if path.source.base_qualifier.is_some()
                        || path.edges.iter().any(|e| e.target.base_qualifier.is_some())
                    {
                        return Err(Self::erreur_in_ecriture());
                    }
                    // Decompose path into CreateNode + CreateEdge chain
                    let source_var = path
                        .source
                        .variable
                        .clone()
                        .unwrap_or_else(|| format!("_anon_{}", rand_id()));

                    if !path.source.labels.is_empty() {
                        let source_props: Vec<(String, LogicalExpression)> = path
                            .source
                            .properties
                            .iter()
                            .map(|(k, v)| Ok((k.clone(), self.translate_expression(v)?)))
                            .collect::<Result<Vec<_>>>()?;
                        plan = Some(LogicalOperator::CreateNode(CreateNodeOp {
                            variable: source_var.clone(),
                            labels: path.source.labels.clone(),
                            properties: source_props,
                            input: plan.map(Box::new),
                        }));
                    }

                    let mut current_src = source_var;
                    for (edge_idx, edge) in path.edges.iter().enumerate() {
                        // Aretes inter-bases (V1) : cible = ref(...).
                        if let Some(reference) = &edge.target.reference {
                            match edge.direction {
                                ast::EdgeDirection::Outgoing => {}
                                ast::EdgeDirection::Incoming => {
                                    return Err(Self::erreur_source_ref());
                                }
                                ast::EdgeDirection::Undirected => {
                                    return Err(Self::erreur_ref_orientation());
                                }
                            }
                            if !edge.properties.is_empty() || edge.variable.is_some() {
                                return Err(Self::erreur_ref_arete_riche());
                            }
                            if edge_idx + 1 != path.edges.len() {
                                return Err(Error::Query(QueryError::new(
                                    QueryErrorKind::Semantic,
                                    "un ref(...) termine un motif d'ecriture : rien ne \
                                     peut s'enchainer apres une cible d'une autre base",
                                )));
                            }
                            let edge_type = edge.types.first().cloned().ok_or_else(|| {
                                Error::Query(QueryError::new(
                                    QueryErrorKind::Semantic,
                                    "une arete inter-bases exige un type : \
                                         CREATE (a)-[:TYPE]->(ref(...))",
                                ))
                            })?;
                            plan =
                                Some(LogicalOperator::CreateExternalEdge(CreateExternalEdgeOp {
                                    from_variable: current_src.clone(),
                                    edge_type,
                                    to_host: reference.host.clone(),
                                    to_store: reference.store.clone(),
                                    to_key: reference.key.clone(),
                                    merge: false,
                                    input: Box::new(plan.unwrap_or(LogicalOperator::Empty)),
                                }));
                            last_variable.clone_from(&current_src);
                            break;
                        }
                        let target_var = edge
                            .target
                            .variable
                            .clone()
                            .unwrap_or_else(|| format!("_anon_{}", rand_id()));

                        if !edge.target.labels.is_empty() {
                            let target_props: Vec<(String, LogicalExpression)> = edge
                                .target
                                .properties
                                .iter()
                                .map(|(k, v)| Ok((k.clone(), self.translate_expression(v)?)))
                                .collect::<Result<Vec<_>>>()?;
                            plan = Some(LogicalOperator::CreateNode(CreateNodeOp {
                                variable: target_var.clone(),
                                labels: edge.target.labels.clone(),
                                properties: target_props,
                                input: plan.map(Box::new),
                            }));
                        }

                        let edge_type = edge.types.first().cloned().unwrap_or_default();
                        let edge_props: Vec<(String, LogicalExpression)> = edge
                            .properties
                            .iter()
                            .map(|(k, v)| Ok((k.clone(), self.translate_expression(v)?)))
                            .collect::<Result<Vec<_>>>()?;

                        let (from, to) = match edge.direction {
                            ast::EdgeDirection::Incoming => (target_var.clone(), current_src),
                            _ => (current_src, target_var.clone()),
                        };

                        plan = Some(LogicalOperator::CreateEdge(CreateEdgeOp {
                            variable: edge.variable.clone(),
                            edge_type,
                            from_variable: from,
                            to_variable: to,
                            properties: edge_props,
                            input: Box::new(plan.unwrap_or(LogicalOperator::Empty)),
                        }));
                        last_variable.clone_from(&target_var);
                        current_src = target_var;
                    }
                }
                ast::Pattern::Quantified { .. }
                | ast::Pattern::Union(_)
                | ast::Pattern::MultisetUnion(_) => {
                    return Err(Error::Query(QueryError::new(
                        QueryErrorKind::Semantic,
                        "INSERT does not support quantified or union patterns",
                    )));
                }
            }
        }

        let ret = wrap_return(
            plan.expect("plan initialized by non-empty patterns"),
            vec![ReturnItem {
                expression: LogicalExpression::Variable(last_variable),
                alias: None,
            }],
            false,
        );

        Ok(LogicalPlan::new(ret))
    }

    /// Translates a subquery to a logical operator (without Return).
    ///
    /// When the WHERE clause references variables not defined by the inner MATCH
    /// patterns, a `ParameterScan` join is added so the filter planner can set up
    /// correlated execution via `ApplyOperator`.
    fn translate_subquery_to_operator(
        &self,
        query: &ast::QueryStatement,
    ) -> Result<LogicalOperator> {
        let mut plan = LogicalOperator::Empty;

        // Collect variables defined by inner MATCH patterns
        let mut inner_defined = std::collections::HashSet::new();
        for match_clause in &query.match_clauses {
            Self::collect_pattern_variables(&match_clause.patterns, &mut inner_defined);
            let match_plan = self.translate_match(match_clause)?;
            plan = if matches!(plan, LogicalOperator::Empty) {
                match_plan
            } else {
                LogicalOperator::Join(JoinOp {
                    left: Box::new(plan),
                    right: Box::new(match_plan),
                    join_type: JoinType::Cross,
                    conditions: vec![],
                })
            };
        }

        if let Some(where_clause) = &query.where_clause {
            // Detect outer variable references in WHERE
            let mut referenced = std::collections::HashSet::new();
            Self::collect_ast_expression_variables(&where_clause.expression, &mut referenced);
            let outer_refs: Vec<String> = referenced.difference(&inner_defined).cloned().collect();

            // If there are outer references, add ParameterScan for correlation
            if !outer_refs.is_empty() {
                plan = LogicalOperator::Join(JoinOp {
                    left: Box::new(LogicalOperator::ParameterScan(ParameterScanOp {
                        columns: outer_refs,
                    })),
                    right: Box::new(plan),
                    join_type: JoinType::Cross,
                    conditions: vec![],
                });
            }

            let predicate = self.translate_expression(&where_clause.expression)?;
            plan = wrap_filter(plan, predicate);
        }

        Ok(plan)
    }

    /// Returns true if the RETURN clause is a single count() aggregate.
    fn is_count_aggregate_return(ret: &ast::ReturnClause) -> bool {
        if ret.items.len() != 1 {
            return false;
        }
        matches!(
            &ret.items[0].expression,
            ast::Expression::FunctionCall { name, .. } if name.eq_ignore_ascii_case("count")
        )
    }

    /// Extracts the first output column name from a Return operator in a logical plan.
    fn extract_return_column_name(plan: &LogicalOperator) -> Option<String> {
        match plan {
            LogicalOperator::Return(ret) => {
                let item = ret.items.first()?;
                if let Some(alias) = &item.alias {
                    Some(alias.clone())
                } else {
                    // Derive name from expression
                    match &item.expression {
                        LogicalExpression::Variable(name) => Some(name.clone()),
                        LogicalExpression::Property { variable, property } => {
                            Some(format!("{variable}.{property}"))
                        }
                        _ => None,
                    }
                }
            }
            // Walk through wrapping operators to find the Return
            LogicalOperator::Sort(s) => Self::extract_return_column_name(&s.input),
            LogicalOperator::Limit(l) => Self::extract_return_column_name(&l.input),
            LogicalOperator::Distinct(d) => Self::extract_return_column_name(&d.input),
            _ => None,
        }
    }

    /// Collects variable names defined by match patterns (nodes and edges).
    fn collect_pattern_variables(
        patterns: &[ast::AliasedPattern],
        vars: &mut std::collections::HashSet<String>,
    ) {
        for aliased in patterns {
            Self::collect_pattern_vars_inner(&aliased.pattern, vars);
        }
    }

    /// Recursively collects variables from a single Pattern enum.
    fn collect_pattern_vars_inner(
        pattern: &ast::Pattern,
        vars: &mut std::collections::HashSet<String>,
    ) {
        match pattern {
            ast::Pattern::Node(node) => {
                if let Some(v) = &node.variable {
                    vars.insert(v.clone());
                }
            }
            ast::Pattern::Path(path) => {
                if let Some(v) = &path.source.variable {
                    vars.insert(v.clone());
                }
                for edge in &path.edges {
                    if let Some(v) = &edge.variable {
                        vars.insert(v.clone());
                    }
                    if let Some(v) = &edge.target.variable {
                        vars.insert(v.clone());
                    }
                }
            }
            ast::Pattern::Quantified { pattern: inner, .. } => {
                Self::collect_pattern_vars_inner(inner, vars);
            }
            ast::Pattern::Union(patterns) | ast::Pattern::MultisetUnion(patterns) => {
                for p in patterns {
                    Self::collect_pattern_vars_inner(p, vars);
                }
            }
        }
    }

    /// Collects all variable names referenced in an AST expression (for property access).
    fn collect_ast_expression_variables(
        expr: &ast::Expression,
        vars: &mut std::collections::HashSet<String>,
    ) {
        match expr {
            ast::Expression::PropertyAccess { variable, .. } => {
                vars.insert(variable.clone());
            }
            ast::Expression::Variable(name) => {
                vars.insert(name.clone());
            }
            ast::Expression::Binary { left, right, .. } => {
                Self::collect_ast_expression_variables(left, vars);
                Self::collect_ast_expression_variables(right, vars);
            }
            ast::Expression::Unary { operand, .. } => {
                Self::collect_ast_expression_variables(operand, vars);
            }
            ast::Expression::FunctionCall { args, .. } => {
                for arg in args {
                    Self::collect_ast_expression_variables(arg, vars);
                }
            }
            _ => {}
        }
    }
}

/// Generate a simple random-ish ID for anonymous variables.
fn rand_id() -> u32 {
    use std::sync::atomic::{AtomicU32, Ordering};
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    COUNTER.fetch_add(1, Ordering::Relaxed)
}

use aggregate::contains_aggregate;

#[cfg(test)]
mod tests {
    use super::*;

    // === Basic MATCH Tests ===

    #[test]
    fn test_translate_simple_match() {
        let query = "MATCH (n:Person) RETURN n";
        let result = translate(query);
        assert!(result.is_ok());

        let plan = result.unwrap();
        if let LogicalOperator::Return(ret) = &plan.root {
            assert_eq!(ret.items.len(), 1);
            assert!(!ret.distinct);
        } else {
            panic!("Expected Return operator");
        }
    }

    #[test]
    fn test_translate_match_with_where() {
        let query = "MATCH (n:Person) WHERE n.age > 30 RETURN n.name";
        let result = translate(query);
        assert!(result.is_ok());

        let plan = result.unwrap();
        if let LogicalOperator::Return(ret) = &plan.root {
            // Should have Filter as input
            if let LogicalOperator::Filter(filter) = ret.input.as_ref() {
                if let LogicalExpression::Binary { op, .. } = &filter.predicate {
                    assert_eq!(*op, BinaryOp::Gt);
                } else {
                    panic!("Expected binary expression");
                }
            } else {
                panic!("Expected Filter operator");
            }
        } else {
            panic!("Expected Return operator");
        }
    }

    #[test]
    fn test_translate_match_without_label() {
        let query = "MATCH (n) RETURN n";
        let result = translate(query);
        assert!(result.is_ok());

        let plan = result.unwrap();
        if let LogicalOperator::Return(ret) = &plan.root {
            if let LogicalOperator::NodeScan(scan) = ret.input.as_ref() {
                assert!(scan.label.is_none());
            } else {
                panic!("Expected NodeScan operator");
            }
        } else {
            panic!("Expected Return operator");
        }
    }

    #[test]
    fn test_translate_match_distinct() {
        let query = "MATCH (n:Person) RETURN DISTINCT n.name";
        let result = translate(query);
        assert!(result.is_ok());

        let plan = result.unwrap();
        if let LogicalOperator::Return(ret) = &plan.root {
            assert!(ret.distinct);
        } else {
            panic!("Expected Return operator");
        }
    }

    // === Filter and Predicate Tests ===

    #[test]
    fn test_translate_filter_equality() {
        let query = "MATCH (n:Person) WHERE n.name = 'Alix' RETURN n";
        let result = translate(query);
        assert!(result.is_ok());

        let plan = result.unwrap();
        // Navigate to find Filter
        fn find_filter(op: &LogicalOperator) -> Option<&FilterOp> {
            match op {
                LogicalOperator::Filter(f) => Some(f),
                LogicalOperator::Return(r) => find_filter(&r.input),
                _ => None,
            }
        }

        let filter = find_filter(&plan.root).expect("Expected Filter");
        if let LogicalExpression::Binary { op, .. } = &filter.predicate {
            assert_eq!(*op, BinaryOp::Eq);
        }
    }

    #[test]
    fn test_translate_filter_and() {
        let query = "MATCH (n:Person) WHERE n.age > 20 AND n.age < 40 RETURN n";
        let result = translate(query);
        assert!(result.is_ok());

        let plan = result.unwrap();
        fn find_filter(op: &LogicalOperator) -> Option<&FilterOp> {
            match op {
                LogicalOperator::Filter(f) => Some(f),
                LogicalOperator::Return(r) => find_filter(&r.input),
                _ => None,
            }
        }

        let filter = find_filter(&plan.root).expect("Expected Filter");
        if let LogicalExpression::Binary { op, .. } = &filter.predicate {
            assert_eq!(*op, BinaryOp::And);
        }
    }

    #[test]
    fn test_translate_filter_or() {
        let query = "MATCH (n:Person) WHERE n.name = 'Alix' OR n.name = 'Gus' RETURN n";
        let result = translate(query);
        assert!(result.is_ok());

        let plan = result.unwrap();
        fn find_filter(op: &LogicalOperator) -> Option<&FilterOp> {
            match op {
                LogicalOperator::Filter(f) => Some(f),
                LogicalOperator::Return(r) => find_filter(&r.input),
                _ => None,
            }
        }

        let filter = find_filter(&plan.root).expect("Expected Filter");
        if let LogicalExpression::Binary { op, .. } = &filter.predicate {
            assert_eq!(*op, BinaryOp::Or);
        }
    }

    #[test]
    fn test_translate_filter_not() {
        let query = "MATCH (n:Person) WHERE NOT n.active RETURN n";
        let result = translate(query);
        assert!(result.is_ok());

        let plan = result.unwrap();
        fn find_filter(op: &LogicalOperator) -> Option<&FilterOp> {
            match op {
                LogicalOperator::Filter(f) => Some(f),
                LogicalOperator::Return(r) => find_filter(&r.input),
                _ => None,
            }
        }

        let filter = find_filter(&plan.root).expect("Expected Filter");
        if let LogicalExpression::Unary { op, .. } = &filter.predicate {
            assert_eq!(*op, UnaryOp::Not);
        }
    }

    // === Path Pattern / Join Tests ===

    #[test]
    fn test_translate_path_pattern() {
        let query = "MATCH (a:Person)-[:KNOWS]->(b:Person) RETURN a, b";
        let result = translate(query);
        assert!(result.is_ok());

        let plan = result.unwrap();
        // Find Expand operator
        fn find_expand(op: &LogicalOperator) -> Option<&ExpandOp> {
            match op {
                LogicalOperator::Expand(e) => Some(e),
                LogicalOperator::Return(r) => find_expand(&r.input),
                LogicalOperator::Filter(f) => find_expand(&f.input),
                _ => None,
            }
        }

        let expand = find_expand(&plan.root).expect("Expected Expand");
        assert_eq!(expand.direction, ExpandDirection::Outgoing);
        assert_eq!(expand.edge_types, vec!["KNOWS".to_string()]);
    }

    #[test]
    fn test_translate_incoming_path() {
        let query = "MATCH (a:Person)<-[:KNOWS]-(b:Person) RETURN a, b";
        let result = translate(query);
        assert!(result.is_ok());

        let plan = result.unwrap();
        fn find_expand(op: &LogicalOperator) -> Option<&ExpandOp> {
            match op {
                LogicalOperator::Expand(e) => Some(e),
                LogicalOperator::Return(r) => find_expand(&r.input),
                LogicalOperator::Filter(f) => find_expand(&f.input),
                _ => None,
            }
        }

        let expand = find_expand(&plan.root).expect("Expected Expand");
        assert_eq!(expand.direction, ExpandDirection::Incoming);
    }

    #[test]
    fn test_translate_undirected_path() {
        let query = "MATCH (a:Person)-[:KNOWS]-(b:Person) RETURN a, b";
        let result = translate(query);
        assert!(result.is_ok());

        let plan = result.unwrap();
        fn find_expand(op: &LogicalOperator) -> Option<&ExpandOp> {
            match op {
                LogicalOperator::Expand(e) => Some(e),
                LogicalOperator::Return(r) => find_expand(&r.input),
                LogicalOperator::Filter(f) => find_expand(&f.input),
                _ => None,
            }
        }

        let expand = find_expand(&plan.root).expect("Expected Expand");
        assert_eq!(expand.direction, ExpandDirection::Both);
    }

    // === Aggregation Tests ===

    #[test]
    fn test_translate_count_aggregate() {
        let query = "MATCH (n:Person) RETURN COUNT(n)";
        let result = translate(query);
        assert!(result.is_ok());

        let plan = result.unwrap();
        if let LogicalOperator::Aggregate(agg) = &plan.root {
            assert_eq!(agg.aggregates.len(), 1);
            // COUNT(expr) uses CountNonNull to ensure we fetch values for DISTINCT support
            assert_eq!(agg.aggregates[0].function, AggregateFunction::CountNonNull);
        } else {
            panic!("Expected Aggregate operator, got {:?}", plan.root);
        }
    }

    #[test]
    fn test_translate_sum_aggregate() {
        let query = "MATCH (n:Person) RETURN SUM(n.age)";
        let result = translate(query);
        assert!(result.is_ok());

        let plan = result.unwrap();
        if let LogicalOperator::Aggregate(agg) = &plan.root {
            assert_eq!(agg.aggregates.len(), 1);
            assert_eq!(agg.aggregates[0].function, AggregateFunction::Sum);
        } else {
            panic!("Expected Aggregate operator");
        }
    }

    #[test]
    fn test_translate_group_by_aggregate() {
        let query = "MATCH (n:Person) RETURN n.city, COUNT(n)";
        let result = translate(query);
        assert!(result.is_ok());

        let plan = result.unwrap();
        if let LogicalOperator::Aggregate(agg) = &plan.root {
            assert_eq!(agg.group_by.len(), 1); // n.city
            assert_eq!(agg.aggregates.len(), 1); // COUNT(n)
        } else {
            panic!("Expected Aggregate operator");
        }
    }

    // === Ordering and Pagination Tests ===

    #[test]
    fn test_translate_order_by() {
        let query = "MATCH (n:Person) RETURN n ORDER BY n.name";
        let result = translate(query);
        assert!(result.is_ok());

        let plan = result.unwrap();
        // Sort wraps Return so that RETURN aliases are visible to ORDER BY
        if let LogicalOperator::Sort(sort) = &plan.root {
            assert_eq!(sort.keys.len(), 1);
            assert_eq!(sort.keys[0].order, SortOrder::Ascending);
            if let LogicalOperator::Return(_ret) = sort.input.as_ref() {
                // Return is the inner operator, as expected
            } else {
                panic!("Expected Return operator inside Sort");
            }
        } else {
            panic!("Expected Sort operator");
        }
    }

    #[test]
    fn test_translate_limit() {
        let query = "MATCH (n:Person) RETURN n LIMIT 10";
        let result = translate(query);
        assert!(result.is_ok());

        let plan = result.unwrap();
        // Find Limit
        fn find_limit(op: &LogicalOperator) -> Option<&LimitOp> {
            match op {
                LogicalOperator::Limit(l) => Some(l),
                LogicalOperator::Return(r) => find_limit(&r.input),
                LogicalOperator::Sort(s) => find_limit(&s.input),
                _ => None,
            }
        }

        let limit = find_limit(&plan.root).expect("Expected Limit");
        assert_eq!(limit.count, 10);
    }

    #[test]
    fn test_translate_skip() {
        let query = "MATCH (n:Person) RETURN n SKIP 5";
        let result = translate(query);
        assert!(result.is_ok());

        let plan = result.unwrap();
        fn find_skip(op: &LogicalOperator) -> Option<&SkipOp> {
            match op {
                LogicalOperator::Skip(s) => Some(s),
                LogicalOperator::Return(r) => find_skip(&r.input),
                LogicalOperator::Limit(l) => find_skip(&l.input),
                _ => None,
            }
        }

        let skip = find_skip(&plan.root).expect("Expected Skip");
        assert_eq!(skip.count, 5);
    }

    // === Mutation Tests ===

    #[test]
    fn test_translate_insert_node() {
        let query = "INSERT (n:Person {name: 'Alix', age: 30})";
        let result = translate(query);
        assert!(result.is_ok());

        let plan = result.unwrap();
        // Find CreateNode
        fn find_create(op: &LogicalOperator) -> bool {
            match op {
                LogicalOperator::CreateNode(_) => true,
                LogicalOperator::Return(r) => find_create(&r.input),
                _ => false,
            }
        }

        assert!(find_create(&plan.root));
    }

    #[test]
    fn test_translate_delete() {
        let query = "DELETE n";
        let result = translate(query);
        assert!(result.is_ok());

        let plan = result.unwrap();
        if let LogicalOperator::DeleteNode(del) = &plan.root {
            assert_eq!(del.variable, "n");
        } else {
            panic!("Expected DeleteNode operator");
        }
    }

    #[test]
    fn test_translate_set() {
        // SET is not a standalone statement in GQL, test the translator method directly
        let translator = GqlTranslator::new(String::from("\u{1}t\u{1}"));
        let set_stmt = ast::SetStatement {
            assignments: vec![ast::PropertyAssignment {
                variable: "n".to_string(),
                property: "name".to_string(),
                value: ast::Expression::Literal(ast::Literal::String("Gus".to_string())),
            }],
            span: None,
        };

        let result = translator.translate_set(&set_stmt);
        assert!(result.is_ok());

        let plan = result.unwrap();
        if let LogicalOperator::SetProperty(set) = &plan.root {
            assert_eq!(set.variable, "n");
            assert_eq!(set.properties.len(), 1);
            assert_eq!(set.properties[0].0, "name");
        } else {
            panic!("Expected SetProperty operator");
        }
    }

    // === Expression Translation Tests ===

    #[test]
    fn test_translate_literals() {
        let query = "MATCH (n) WHERE n.count = 42 AND n.active = true AND n.rate = 3.14 RETURN n";
        let result = translate(query);
        assert!(result.is_ok());
    }

    #[test]
    fn test_translate_parameter() {
        let query = "MATCH (n:Person) WHERE n.name = $name RETURN n";
        let result = translate(query);
        assert!(result.is_ok());

        let plan = result.unwrap();
        fn find_filter(op: &LogicalOperator) -> Option<&FilterOp> {
            match op {
                LogicalOperator::Filter(f) => Some(f),
                LogicalOperator::Return(r) => find_filter(&r.input),
                _ => None,
            }
        }

        let filter = find_filter(&plan.root).expect("Expected Filter");
        if let LogicalExpression::Binary { right, .. } = &filter.predicate {
            if let LogicalExpression::Parameter(name) = right.as_ref() {
                assert_eq!(name, "name");
            } else {
                panic!("Expected Parameter");
            }
        }
    }

    // === Error Handling Tests ===

    #[test]
    fn test_translate_empty_delete_error() {
        // Create translator directly to test empty delete
        let translator = GqlTranslator::new(String::from("\u{1}t\u{1}"));
        let delete = ast::DeleteStatement {
            targets: vec![],
            detach: false,
            span: None,
        };
        let result = translator.translate_delete(&delete);
        assert!(result.is_err());
    }

    #[test]
    fn test_translate_empty_set_error() {
        let translator = GqlTranslator::new(String::from("\u{1}t\u{1}"));
        let set = ast::SetStatement {
            assignments: vec![],
            span: None,
        };
        let result = translator.translate_set(&set);
        assert!(result.is_err());
    }

    #[test]
    fn test_translate_empty_insert_error() {
        let translator = GqlTranslator::new(String::from("\u{1}t\u{1}"));
        let insert = ast::InsertStatement {
            patterns: vec![],
            span: None,
        };
        let result = translator.translate_insert(&insert);
        assert!(result.is_err());
    }

    // === Helper Function Tests ===

    #[test]
    fn test_is_aggregate_function() {
        assert!(is_aggregate_function("COUNT"));
        assert!(is_aggregate_function("count"));
        assert!(is_aggregate_function("SUM"));
        assert!(is_aggregate_function("AVG"));
        assert!(is_aggregate_function("MIN"));
        assert!(is_aggregate_function("MAX"));
        assert!(is_aggregate_function("COLLECT"));
        assert!(!is_aggregate_function("UPPER"));
        assert!(!is_aggregate_function("RANDOM"));
    }

    #[test]
    fn test_to_aggregate_function() {
        assert_eq!(
            to_aggregate_function("COUNT"),
            Some(AggregateFunction::Count)
        );
        assert_eq!(to_aggregate_function("sum"), Some(AggregateFunction::Sum));
        assert_eq!(to_aggregate_function("Avg"), Some(AggregateFunction::Avg));
        assert_eq!(to_aggregate_function("min"), Some(AggregateFunction::Min));
        assert_eq!(to_aggregate_function("MAX"), Some(AggregateFunction::Max));
        assert_eq!(
            to_aggregate_function("collect"),
            Some(AggregateFunction::Collect)
        );
        assert_eq!(to_aggregate_function("UNKNOWN"), None);
    }

    #[test]
    fn test_contains_aggregate() {
        let count_expr = ast::Expression::FunctionCall {
            name: "COUNT".to_string(),
            args: vec![],
            distinct: false,
        };
        assert!(contains_aggregate(&count_expr));

        let upper_expr = ast::Expression::FunctionCall {
            name: "UPPER".to_string(),
            args: vec![],
            distinct: false,
        };
        assert!(!contains_aggregate(&upper_expr));

        let var_expr = ast::Expression::Variable("n".to_string());
        assert!(!contains_aggregate(&var_expr));
    }

    #[test]
    fn test_binary_op_translation() {
        let translator = GqlTranslator::new(String::from("\u{1}t\u{1}"));

        assert_eq!(
            translator.translate_binary_op(ast::BinaryOp::Eq),
            BinaryOp::Eq
        );
        assert_eq!(
            translator.translate_binary_op(ast::BinaryOp::Ne),
            BinaryOp::Ne
        );
        assert_eq!(
            translator.translate_binary_op(ast::BinaryOp::Lt),
            BinaryOp::Lt
        );
        assert_eq!(
            translator.translate_binary_op(ast::BinaryOp::Le),
            BinaryOp::Le
        );
        assert_eq!(
            translator.translate_binary_op(ast::BinaryOp::Gt),
            BinaryOp::Gt
        );
        assert_eq!(
            translator.translate_binary_op(ast::BinaryOp::Ge),
            BinaryOp::Ge
        );
        assert_eq!(
            translator.translate_binary_op(ast::BinaryOp::And),
            BinaryOp::And
        );
        assert_eq!(
            translator.translate_binary_op(ast::BinaryOp::Or),
            BinaryOp::Or
        );
        assert_eq!(
            translator.translate_binary_op(ast::BinaryOp::Add),
            BinaryOp::Add
        );
        assert_eq!(
            translator.translate_binary_op(ast::BinaryOp::Sub),
            BinaryOp::Sub
        );
        assert_eq!(
            translator.translate_binary_op(ast::BinaryOp::Mul),
            BinaryOp::Mul
        );
        assert_eq!(
            translator.translate_binary_op(ast::BinaryOp::Div),
            BinaryOp::Div
        );
        assert_eq!(
            translator.translate_binary_op(ast::BinaryOp::Mod),
            BinaryOp::Mod
        );
        assert_eq!(
            translator.translate_binary_op(ast::BinaryOp::Like),
            BinaryOp::Like
        );
        assert_eq!(
            translator.translate_binary_op(ast::BinaryOp::In),
            BinaryOp::In
        );
    }

    #[test]
    fn test_unary_op_translation() {
        let translator = GqlTranslator::new(String::from("\u{1}t\u{1}"));

        assert_eq!(
            translator.translate_unary_op(ast::UnaryOp::Not),
            UnaryOp::Not
        );
        assert_eq!(
            translator.translate_unary_op(ast::UnaryOp::Neg),
            UnaryOp::Neg
        );
        assert_eq!(
            translator.translate_unary_op(ast::UnaryOp::IsNull),
            UnaryOp::IsNull
        );
        assert_eq!(
            translator.translate_unary_op(ast::UnaryOp::IsNotNull),
            UnaryOp::IsNotNull
        );
    }

    // === ShortestPath Tests ===

    #[test]
    fn test_translate_shortest_path() {
        let query = "MATCH p = shortestPath((a:Person)-[:KNOWS]->(b:Person)) RETURN p";
        let result = translate(query);
        assert!(
            result.is_ok(),
            "shortestPath should translate: {:?}",
            result.err()
        );
        let plan = result.unwrap();

        fn find_shortest_path(op: &LogicalOperator) -> bool {
            match op {
                LogicalOperator::ShortestPath(_) => true,
                LogicalOperator::Return(r) => find_shortest_path(&r.input),
                _ => false,
            }
        }
        assert!(
            find_shortest_path(&plan.root),
            "Plan should contain ShortestPath operator"
        );
    }

    #[test]
    fn test_translate_all_shortest_paths() {
        let query = "MATCH p = allShortestPaths((a)-[:ROAD]-(b)) RETURN p";
        let result = translate(query);
        assert!(
            result.is_ok(),
            "allShortestPaths should translate: {:?}",
            result.err()
        );
    }

    // === CASE expression ===

    #[test]
    fn test_translate_case_expression() {
        let query = "MATCH (n:Person) RETURN CASE WHEN n.age > 18 THEN 'adult' ELSE 'minor' END AS category";
        let result = translate(query);
        assert!(
            result.is_ok(),
            "CASE expression should translate: {:?}",
            result.err()
        );
    }

    // === UNWIND ===

    #[test]
    fn test_translate_unwind() {
        let query = "UNWIND [1, 2, 3] AS x RETURN x";
        let result = translate(query);
        assert!(
            result.is_ok(),
            "UNWIND should translate: {:?}",
            result.err()
        );
        let plan = result.unwrap();

        fn find_unwind(op: &LogicalOperator) -> bool {
            match op {
                LogicalOperator::Unwind(_) => true,
                LogicalOperator::Return(r) => find_unwind(&r.input),
                _ => false,
            }
        }
        assert!(find_unwind(&plan.root), "Plan should contain Unwind");
    }

    // === MERGE ===

    #[test]
    fn test_translate_merge() {
        let query = "MERGE (n:Person {name: 'Alix'}) RETURN n";
        let result = translate(query);
        assert!(result.is_ok(), "MERGE should translate: {:?}", result.err());
        let plan = result.unwrap();

        fn find_merge(op: &LogicalOperator) -> bool {
            match op {
                LogicalOperator::Merge(_) => true,
                LogicalOperator::Return(r) => find_merge(&r.input),
                _ => false,
            }
        }
        assert!(find_merge(&plan.root), "Plan should contain Merge");
    }

    #[test]
    fn test_translate_merge_with_on_create() {
        let query = "MERGE (n:Person {name: 'Alix'}) ON CREATE SET n.created = true RETURN n";
        let result = translate(query);
        assert!(
            result.is_ok(),
            "MERGE ON CREATE should translate: {:?}",
            result.err()
        );
    }

    // === WITH clause ===

    #[test]
    fn test_translate_with_clause() {
        let query = "MATCH (n:Person) WITH n.name AS name WHERE name = 'Alix' RETURN name";
        let result = translate(query);
        assert!(
            result.is_ok(),
            "WITH clause should translate: {:?}",
            result.err()
        );
    }

    // === Label operations ===

    #[test]
    fn test_translate_add_label() {
        let query = "MATCH (n:Person) SET n:Employee RETURN n";
        let result = translate(query);
        assert!(
            result.is_ok(),
            "SET label should translate: {:?}",
            result.err()
        );
    }

    #[test]
    fn test_translate_remove_label() {
        let query = "MATCH (n:Person) REMOVE n:Employee RETURN n";
        let result = translate(query);
        assert!(
            result.is_ok(),
            "REMOVE label should translate: {:?}",
            result.err()
        );
    }

    #[test]
    fn test_translate_remove_property_compiles_to_real_removal() {
        // Verrou anti-régression : REMOVE n.x doit compiler avec
        // `remove: true`. L'ancienne compilation — un SetPropertyOp ordinaire
        // portant Literal(Null) — écrivait un NULL stocké : la clé survivait
        // dans keys()/properties() et le WAL portait SetNodeProperty{Null}
        // au lieu de RemoveNodeProperty.
        let query = "MATCH (n:Person) REMOVE n.name";
        let plan = translate(query).expect("REMOVE property should translate");

        fn find_set_property(op: &LogicalOperator) -> Option<&SetPropertyOp> {
            match op {
                LogicalOperator::SetProperty(set) => Some(set),
                LogicalOperator::Return(ret) => find_set_property(&ret.input),
                LogicalOperator::Project(p) => find_set_property(&p.input),
                _ => None,
            }
        }
        let set = find_set_property(&plan.root)
            .expect("REMOVE n.name doit produire un SetPropertyOp de retrait");
        assert_eq!(set.properties.len(), 1);
        assert_eq!(set.properties[0].0, "name");
        assert!(
            set.remove,
            "REMOVE doit compiler en retrait réel (remove: true), pas en \
             SET n.name = null"
        );
    }

    #[test]
    fn test_translate_remove_property_ordered_pass_compiles_to_real_removal() {
        // Verrou du croisement C×D : quand SET et REMOVE sont entrelacés, la
        // traduction passe par ordered_clauses (bras ast::QueryClause::Remove),
        // pas par la voie plate. Ce bras doit poser remove: true lui aussi —
        // sinon REMOVE recompile en SET-null stocké sur ce chemin.
        let query = "MATCH (n:Person) SET n.a = 1 REMOVE n.name SET n.b = 2 RETURN n";
        let plan = translate(query).expect("SET/REMOVE/SET entrelacés doivent traduire");

        fn collect_set_property(op: &LogicalOperator, out: &mut Vec<(String, bool)>) {
            if let LogicalOperator::SetProperty(set) = op {
                for (name, _) in &set.properties {
                    out.push((name.clone(), set.remove));
                }
            }
            for child in op.children() {
                collect_set_property(child, out);
            }
        }
        let mut ops = Vec::new();
        collect_set_property(&plan.root, &mut ops);
        assert!(
            ops.iter().any(|(name, remove)| name == "name" && *remove),
            "le bras Remove de la passe ordonnée doit poser remove: true \
             (ops observés : {ops:?})"
        );
        for (name, remove) in &ops {
            if name != "name" {
                assert!(
                    !remove,
                    "SET n.{name} ne doit pas être marqué remove (ops : {ops:?})"
                );
            }
        }
    }

    // === Multiple aggregates ===

    #[test]
    fn test_translate_multiple_aggregates() {
        let query = "MATCH (n:Person) RETURN count(n) AS cnt, sum(n.age) AS total_age, avg(n.age) AS avg_age";
        let result = translate(query);
        assert!(
            result.is_ok(),
            "Multiple aggregates should translate: {:?}",
            result.err()
        );
    }

    #[test]
    fn test_translate_group_by_with_having_like_filter() {
        // Use WHERE after aggregation (emulating HAVING)
        let query = "MATCH (n:Person) RETURN n.city AS city, count(n) AS cnt ORDER BY cnt DESC";
        let result = translate(query);
        assert!(
            result.is_ok(),
            "GROUP BY with ORDER BY should translate: {:?}",
            result.err()
        );
    }

    // === COALESCE + aggregate Tests ===

    #[test]
    fn test_translate_coalesce_wrapping_count() {
        let query =
            "MATCH (n:Person)-[:KNOWS]->(m) RETURN n.name, COALESCE(count(m), 0) AS friend_count";
        let result = translate(query);
        assert!(
            result.is_ok(),
            "COALESCE(count(m), 0) should translate without panic: {:?}",
            result.err()
        );
    }

    #[test]
    fn test_translate_coalesce_wrapping_sum() {
        let query = "MATCH (n:Person) RETURN COALESCE(sum(n.age), 0) AS total";
        let result = translate(query);
        assert!(
            result.is_ok(),
            "COALESCE(sum(n.age), 0) should translate: {:?}",
            result.err()
        );
    }

    #[test]
    fn test_translate_coalesce_without_aggregate() {
        let query = "MATCH (n:Person) RETURN COALESCE(n.name, 'unknown') AS name";
        let result = translate(query);
        assert!(
            result.is_ok(),
            "COALESCE without aggregate should translate: {:?}",
            result.err()
        );
    }

    #[test]
    fn test_translate_nested_coalesce_with_aggregate() {
        let query = "MATCH (n:Person) RETURN COALESCE(COALESCE(count(n), 0), -1) AS cnt";
        let result = translate(query);
        assert!(
            result.is_ok(),
            "Nested COALESCE(COALESCE(count(n), 0), -1) should translate: {:?}",
            result.err()
        );
    }

    // === GqlTranslationResult enum Tests ===

    #[test]
    fn test_translate_full_returns_plan_for_query() {
        let query = "MATCH (n:Person) RETURN n";
        let result = translate_full(query);
        assert!(
            result.is_ok(),
            "translate_full should succeed: {:?}",
            result.err()
        );
        assert!(
            matches!(result.unwrap(), GqlTranslationResult::Plan(_)),
            "translate_full should return Plan for a query"
        );
    }

    #[test]
    fn test_translate_full_returns_session_command() {
        let query = "COMMIT";
        let result = translate_full(query);
        assert!(
            result.is_ok(),
            "translate_full should succeed for COMMIT: {:?}",
            result.err()
        );
        assert!(
            matches!(result.unwrap(), GqlTranslationResult::SessionCommand(_)),
            "translate_full should return SessionCommand for COMMIT"
        );
    }

    // === translate() vs session commands ===

    #[test]
    fn test_translate_returns_ok_for_query() {
        let query = "MATCH (n) RETURN n";
        let result = translate(query);
        assert!(result.is_ok(), "translate should succeed for a query");
    }

    #[test]
    fn test_translate_returns_err_for_session_command() {
        let query = "COMMIT";
        let result = translate(query);
        assert!(
            result.is_err(),
            "translate should return Err for session commands"
        );
    }

    // === Set Operations ===

    #[test]
    fn test_translate_except() {
        let query = "MATCH (a:Person) RETURN a EXCEPT MATCH (b:Employee) RETURN b";
        let result = translate(query);
        assert!(
            result.is_ok(),
            "EXCEPT should translate: {:?}",
            result.err()
        );

        let plan = result.unwrap();
        assert!(
            matches!(plan.root, LogicalOperator::Except(_)),
            "Expected Except operator, got {:?}",
            plan.root
        );
    }

    #[test]
    fn test_translate_intersect() {
        let query = "MATCH (a:Person) RETURN a INTERSECT MATCH (b:Employee) RETURN b";
        let result = translate(query);
        assert!(
            result.is_ok(),
            "INTERSECT should translate: {:?}",
            result.err()
        );

        let plan = result.unwrap();
        assert!(
            matches!(plan.root, LogicalOperator::Intersect(_)),
            "Expected Intersect operator, got {:?}",
            plan.root
        );
    }

    #[test]
    fn test_translate_otherwise() {
        let query = "MATCH (a:Person) RETURN a OTHERWISE MATCH (b:Employee) RETURN b";
        let result = translate(query);
        assert!(
            result.is_ok(),
            "OTHERWISE should translate: {:?}",
            result.err()
        );

        let plan = result.unwrap();
        assert!(
            matches!(plan.root, LogicalOperator::Otherwise(_)),
            "Expected Otherwise operator, got {:?}",
            plan.root
        );
    }

    // === FINISH ===

    #[test]
    fn test_translate_finish() {
        let query = "MATCH (n:Person) FINISH";
        let result = translate(query);
        assert!(
            result.is_ok(),
            "FINISH should translate: {:?}",
            result.err()
        );

        let plan = result.unwrap();
        // FINISH is translated as Limit(0)
        if let LogicalOperator::Limit(limit) = &plan.root {
            assert_eq!(limit.count, 0, "FINISH should produce Limit(0)");
        } else {
            panic!("Expected Limit operator for FINISH, got {:?}", plan.root);
        }
    }

    // === Element WHERE on nodes ===

    #[test]
    fn test_translate_element_where_on_node() {
        let query = "MATCH (n:Person WHERE n.age > 30) RETURN n";
        let result = translate(query);
        assert!(
            result.is_ok(),
            "Element WHERE should translate: {:?}",
            result.err()
        );

        let plan = result.unwrap();
        // Walk the plan to find a Filter with a > predicate
        fn find_gt_filter(op: &LogicalOperator) -> bool {
            match op {
                LogicalOperator::Filter(f) => {
                    if let LogicalExpression::Binary { op, .. } = &f.predicate {
                        *op == BinaryOp::Gt || find_gt_filter(&f.input)
                    } else {
                        find_gt_filter(&f.input)
                    }
                }
                LogicalOperator::Return(r) => find_gt_filter(&r.input),
                _ => false,
            }
        }
        assert!(
            find_gt_filter(&plan.root),
            "Expected a Filter with Gt predicate from element WHERE clause"
        );
    }

    // === NULLIF desugaring ===

    #[test]
    fn test_translate_nullif_desugaring() {
        let query = "MATCH (n:Person) RETURN nullif(n.age, 0) AS age";
        let result = translate(query);
        assert!(
            result.is_ok(),
            "NULLIF should translate: {:?}",
            result.err()
        );

        let plan = result.unwrap();
        // NULLIF(x, y) desugars to CASE WHEN x = y THEN NULL ELSE x END.
        // The Return operator should contain a Case expression.
        fn find_case_in_return(op: &LogicalOperator) -> bool {
            if let LogicalOperator::Return(ret) = op {
                ret.items
                    .iter()
                    .any(|item| matches!(item.expression, LogicalExpression::Case { .. }))
            } else {
                false
            }
        }
        assert!(
            find_case_in_return(&plan.root),
            "Expected NULLIF to desugar into a CASE expression in RETURN"
        );
    }

    // === Nested PatternComprehension Tests ===

    #[test]
    fn test_translate_size_wrapping_pattern_comprehension() {
        let query = "MATCH (n:Person) RETURN size([(n)-[:KNOWS]->(f) | f.name]) AS cnt";
        let result = translate(query);
        assert!(
            result.is_ok(),
            "size([(n)-[:KNOWS]->(f) | f.name]) should translate: {:?}",
            result.err()
        );
        // Verify the PC was rewritten (should have Apply in tree)
        let plan = result.unwrap();
        fn find_apply(op: &LogicalOperator) -> bool {
            match op {
                LogicalOperator::Apply(_) => true,
                LogicalOperator::Return(r) => find_apply(&r.input),
                LogicalOperator::Project(p) => find_apply(&p.input),
                LogicalOperator::Filter(f) => find_apply(&f.input),
                _ => false,
            }
        }
        assert!(
            find_apply(&plan.root),
            "size(PC) should be rewritten with Apply operator"
        );
    }

    #[test]
    fn test_translate_with_size_pattern_comprehension() {
        let query =
            "MATCH (n:Person) WITH n, size([(n)-[:KNOWS]->(f) | 1]) AS deg RETURN n.name, deg";
        let result = translate(query);
        assert!(
            result.is_ok(),
            "WITH size(PC) should translate: {:?}",
            result.err()
        );
    }

    #[test]
    fn test_translate_pattern_comprehension_in_binary_expr() {
        let query = "MATCH (n:Person) RETURN size([(n)-[:KNOWS]->(f) | 1]) > 3 AS popular";
        let result = translate(query);
        assert!(
            result.is_ok(),
            "size(PC) > 3 should translate: {:?}",
            result.err()
        );
    }

    /// (2026-08-31) RÉGRESSION — corrélation inter-MATCH (INCIDENT
    /// triangle-faux). Deux MATCH qui partagent des variables (un triangle :
    /// `MATCH (a)→(b)→(c) MATCH (c)→(a)`) doivent produire un JOIN corrélé,
    /// pas un Cross silencieux qui re-scanne les variables (résultats faux :
    /// 33 triangles devenaient 10 778). Le plan doit contenir un
    /// `Join(Inner)` avec des conditions, jamais un `Join(Cross)` vide.
    #[test]
    fn test_inter_match_correlation_joins_on_shared_vars() {
        let query = "MATCH (a:Person)-[:KNOWS]->(b:Person)-[:KNOWS]->(c:Person) MATCH (c:Person)-[:KNOWS]->(a:Person) RETURN a";
        let plan = translate(query).expect("translate");
        // Le second MATCH repart de `c` (déjà lié) et se FERME sur `a` par une
        // égalité : ni jointure non corrélée, ni nouveau balayage de `c` ou `a`.
        fn has_uncorrelated_join(op: &LogicalOperator) -> bool {
            match op {
                LogicalOperator::Join(j) if j.conditions.is_empty() => true,
                _ => op.children().iter().any(|c| has_uncorrelated_join(c)),
            }
        }
        fn count_scans(op: &LogicalOperator, var: &str) -> usize {
            let here = usize::from(
                matches!(op, LogicalOperator::NodeScan(s) if s.variable == var && s.input.is_none()),
            );
            here + op
                .children()
                .iter()
                .map(|c| count_scans(c, var))
                .sum::<usize>()
        }
        fn has_expand_from(op: &LogicalOperator, var: &str) -> bool {
            match op {
                LogicalOperator::Expand(e) if e.from_variable == var => true,
                _ => op.children().iter().any(|c| has_expand_from(c, var)),
            }
        }
        assert!(!has_uncorrelated_join(&plan.root), "{plan:?}");
        assert_eq!(count_scans(&plan.root, "a"), 1, "{plan:?}");
        assert_eq!(count_scans(&plan.root, "c"), 0, "{plan:?}");
        assert!(has_expand_from(&plan.root, "c"), "{plan:?}");
    }
}
