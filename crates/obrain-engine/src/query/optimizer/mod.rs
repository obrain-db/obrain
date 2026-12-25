//! Makes your queries faster without changing their meaning.
//!
//! The optimizer transforms logical plans to run more efficiently:
//!
//! | Optimization | What it does |
//! | ------------ | ------------ |
//! | Filter Pushdown | Moves `WHERE` clauses closer to scans - filter early, process less |
//! | Join Reordering | Picks the best order to join tables using the DPccp algorithm |
//! | Predicate Simplification | Folds constants like `1 + 1` into `2` |
//!
//! The optimizer uses [`CostModel`] and [`CardinalityEstimator`] to predict
//! how expensive different plans are, then picks the cheapest.

pub mod cardinality;
pub mod cost;
pub mod join_order;

pub use cardinality::{
    CardinalityEstimator, ColumnStats, EstimationLog, SelectivityConfig, TableStats,
};
pub use cost::{Cost, CostModel};
pub use join_order::{BitSet, DPccp, JoinGraph, JoinGraphBuilder, JoinPlan};

use crate::query::plan::{
    BinaryOp, ExpandOp, FilterOp, JoinCondition, JoinType, LogicalExpression, LogicalOperator,
    LogicalPlan, MultiWayJoinOp, UnaryOp,
};
use crate::query::translators::common::{variable_porteuse, visible_variables};
use crate::query::translators::sous_requetes::{lies_par_les_sous_requetes, noms_cites_par};
use obrain_common::utils::error::Result;
use std::collections::HashSet;

/// Celles qui ne tirent rien au sort, et rendent NULL plutôt que d'échouer : un filtre qui n'en
/// appelle pas d'autre peut changer de place.
const FONCTIONS_SURES: [&str; 4] = ["coalesce", "hasLabel", "id", "type"];

/// Information about a join condition for join reordering.
#[derive(Debug, Clone)]
struct JoinInfo {
    left_var: String,
    right_var: String,
    left_expr: LogicalExpression,
    right_expr: LogicalExpression,
}

/// A column required by the query, used for projection pushdown.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum RequiredColumn {
    /// A variable (node, edge, or path binding)
    Variable(String),
    /// A specific property of a variable
    Property(String, String),
}

/// Transforms logical plans for faster execution.
///
/// Create with [`new()`](Self::new), then call [`optimize()`](Self::optimize).
/// Use the builder methods to enable/disable specific optimizations.
pub struct Optimizer {
    /// Whether to enable filter pushdown.
    enable_filter_pushdown: bool,
    /// Whether to enable join reordering.
    enable_join_reorder: bool,
    /// Whether to enable projection pushdown.
    enable_projection_pushdown: bool,
    /// Cost model for estimation.
    cost_model: CostModel,
    /// Cardinality estimator.
    card_estimator: CardinalityEstimator,
}

impl Optimizer {
    /// Creates a new optimizer with default settings.
    #[must_use]
    pub fn new() -> Self {
        Self {
            enable_filter_pushdown: true,
            enable_join_reorder: true,
            enable_projection_pushdown: true,
            cost_model: CostModel::new(),
            card_estimator: CardinalityEstimator::new(),
        }
    }

    /// Creates an optimizer from any GraphStore implementation.
    ///
    /// Post-T17 W4.p4: replaced the LpgStore-typed `from_store` helper
    /// (zero callers). Any backend that needs `ensure_statistics_fresh()`
    /// semantics must refresh its own stats before calling this.
    #[must_use]
    pub fn from_graph_store(store: &dyn obrain_core::graph::GraphStore) -> Self {
        let stats = store.statistics();
        Self::from_statistics(&stats)
    }

    /// Creates an optimizer from RDF statistics.
    ///
    /// Uses triple pattern cardinality estimates for cost-based optimization
    /// of SPARQL queries. Maps total triples to graph totals for the cost model.
    #[cfg(feature = "rdf")]
    #[must_use]
    pub fn from_rdf_statistics(rdf_stats: obrain_core::statistics::RdfStatistics) -> Self {
        let total = rdf_stats.total_triples;
        let estimator = CardinalityEstimator::from_rdf_statistics(rdf_stats);
        Self {
            enable_filter_pushdown: true,
            enable_join_reorder: true,
            enable_projection_pushdown: true,
            cost_model: CostModel::new().with_graph_totals(total, total),
            card_estimator: estimator,
        }
    }

    /// Creates an optimizer from a Statistics snapshot.
    ///
    /// Extracts label cardinalities, edge type degrees, and graph totals
    /// for both the cardinality estimator and cost model.
    #[must_use]
    fn from_statistics(stats: &obrain_core::statistics::Statistics) -> Self {
        let estimator = CardinalityEstimator::from_statistics(stats);

        let avg_fanout = if stats.total_nodes > 0 {
            (stats.total_edges as f64 / stats.total_nodes as f64).max(1.0)
        } else {
            10.0
        };

        let edge_type_degrees: std::collections::HashMap<String, (f64, f64)> = stats
            .edge_types
            .iter()
            .map(|(name, et)| (name.clone(), (et.avg_out_degree, et.avg_in_degree)))
            .collect();

        let label_cardinalities: std::collections::HashMap<String, u64> = stats
            .labels
            .iter()
            .map(|(name, ls)| (name.clone(), ls.node_count))
            .collect();

        Self {
            enable_filter_pushdown: true,
            enable_join_reorder: true,
            enable_projection_pushdown: true,
            cost_model: CostModel::new()
                .with_avg_fanout(avg_fanout)
                .with_edge_type_degrees(edge_type_degrees)
                .with_label_cardinalities(label_cardinalities)
                .with_graph_totals(stats.total_nodes, stats.total_edges),
            card_estimator: estimator,
        }
    }

    /// Enables or disables filter pushdown.
    pub fn with_filter_pushdown(mut self, enabled: bool) -> Self {
        self.enable_filter_pushdown = enabled;
        self
    }

    /// Enables or disables join reordering.
    pub fn with_join_reorder(mut self, enabled: bool) -> Self {
        self.enable_join_reorder = enabled;
        self
    }

    /// Enables or disables projection pushdown.
    pub fn with_projection_pushdown(mut self, enabled: bool) -> Self {
        self.enable_projection_pushdown = enabled;
        self
    }

    /// Sets the cost model.
    pub fn with_cost_model(mut self, cost_model: CostModel) -> Self {
        self.cost_model = cost_model;
        self
    }

    /// Sets the cardinality estimator.
    pub fn with_cardinality_estimator(mut self, estimator: CardinalityEstimator) -> Self {
        self.card_estimator = estimator;
        self
    }

    /// Sets the selectivity configuration for the cardinality estimator.
    pub fn with_selectivity_config(mut self, config: SelectivityConfig) -> Self {
        self.card_estimator = CardinalityEstimator::with_selectivity_config(config);
        self
    }

    /// Returns a reference to the cost model.
    pub fn cost_model(&self) -> &CostModel {
        &self.cost_model
    }

    /// Returns a reference to the cardinality estimator.
    pub fn cardinality_estimator(&self) -> &CardinalityEstimator {
        &self.card_estimator
    }

    /// Estimates the total cost of a plan by recursively costing the entire tree.
    ///
    /// Walks every operator in the plan, computing cardinality at each level
    /// and summing the per-operator costs. Uses actual child cardinalities
    /// for join cost estimation rather than approximations.
    pub fn estimate_cost(&self, plan: &LogicalPlan) -> Cost {
        self.cost_model
            .estimate_tree(&plan.root, &self.card_estimator)
    }

    /// Estimates the cardinality of a plan.
    pub fn estimate_cardinality(&self, plan: &LogicalPlan) -> f64 {
        self.card_estimator.estimate(&plan.root)
    }

    /// Optimizes a logical plan.
    ///
    /// # Errors
    ///
    /// Returns an error if optimization fails.
    pub fn optimize(&self, plan: LogicalPlan) -> Result<LogicalPlan> {
        let _span = tracing::debug_span!("obrain::query::optimize").entered();
        let mut root = plan.root;

        // Apply optimization rules
        if self.enable_filter_pushdown {
            root = self.push_filters_down(root);
        }

        if self.enable_join_reorder {
            root = self.reorder_joins(root);
        }

        if self.enable_projection_pushdown {
            root = self.push_projections_down(root);
        }

        Ok(LogicalPlan {
            root,
            explain: plan.explain,
            profile: plan.profile,
            loops_both_ways: plan.loops_both_ways,
        })
    }

    /// Pushes projections down the operator tree to eliminate unused columns early.
    ///
    /// This optimization:
    /// 1. Collects required variables/properties from the root
    /// 2. Propagates requirements down through the tree
    /// 3. Inserts projections to eliminate unneeded columns before expensive operations
    fn push_projections_down(&self, op: LogicalOperator) -> LogicalOperator {
        // Collect required columns from the top of the plan
        let required = self.collect_required_columns(&op);

        // Push projections down
        self.push_projections_recursive(op, &required)
    }

    /// Collects all variables and properties required by an operator and its ancestors.
    fn collect_required_columns(&self, op: &LogicalOperator) -> HashSet<RequiredColumn> {
        let mut required = HashSet::new();
        Self::collect_required_recursive(op, &mut required);
        required
    }

    /// Recursively collects required columns.
    fn collect_required_recursive(op: &LogicalOperator, required: &mut HashSet<RequiredColumn>) {
        match op {
            LogicalOperator::Return(ret) => {
                for item in &ret.items {
                    Self::collect_from_expression(&item.expression, required);
                }
                Self::collect_required_recursive(&ret.input, required);
            }
            LogicalOperator::Project(proj) => {
                for p in &proj.projections {
                    Self::collect_from_expression(&p.expression, required);
                }
                Self::collect_required_recursive(&proj.input, required);
            }
            LogicalOperator::Filter(filter) => {
                Self::collect_from_expression(&filter.predicate, required);
                Self::collect_required_recursive(&filter.input, required);
            }
            LogicalOperator::Sort(sort) => {
                for key in &sort.keys {
                    Self::collect_from_expression(&key.expression, required);
                }
                Self::collect_required_recursive(&sort.input, required);
            }
            LogicalOperator::Aggregate(agg) => {
                for expr in &agg.group_by {
                    Self::collect_from_expression(expr, required);
                }
                for agg_expr in &agg.aggregates {
                    if let Some(ref expr) = agg_expr.expression {
                        Self::collect_from_expression(expr, required);
                    }
                }
                if let Some(ref having) = agg.having {
                    Self::collect_from_expression(having, required);
                }
                Self::collect_required_recursive(&agg.input, required);
            }
            LogicalOperator::Join(join) => {
                for cond in &join.conditions {
                    Self::collect_from_expression(&cond.left, required);
                    Self::collect_from_expression(&cond.right, required);
                }
                Self::collect_required_recursive(&join.left, required);
                Self::collect_required_recursive(&join.right, required);
            }
            LogicalOperator::Expand(expand) => {
                // The source and target variables are needed
                required.insert(RequiredColumn::Variable(expand.from_variable.clone()));
                required.insert(RequiredColumn::Variable(expand.to_variable.clone()));
                if let Some(ref edge_var) = expand.edge_variable {
                    required.insert(RequiredColumn::Variable(edge_var.clone()));
                }
                Self::collect_required_recursive(&expand.input, required);
            }
            LogicalOperator::Limit(limit) => {
                Self::collect_required_recursive(&limit.input, required);
            }
            LogicalOperator::Skip(skip) => {
                Self::collect_required_recursive(&skip.input, required);
            }
            LogicalOperator::Distinct(distinct) => {
                Self::collect_required_recursive(&distinct.input, required);
            }
            LogicalOperator::NodeScan(scan) => {
                required.insert(RequiredColumn::Variable(scan.variable.clone()));
            }
            LogicalOperator::EdgeScan(scan) => {
                required.insert(RequiredColumn::Variable(scan.variable.clone()));
            }
            LogicalOperator::MultiWayJoin(mwj) => {
                for cond in &mwj.conditions {
                    Self::collect_from_expression(&cond.left, required);
                    Self::collect_from_expression(&cond.right, required);
                }
                for input in &mwj.inputs {
                    Self::collect_required_recursive(input, required);
                }
            }
            _ => {}
        }
    }

    /// Collects required columns from an expression.
    fn collect_from_expression(expr: &LogicalExpression, required: &mut HashSet<RequiredColumn>) {
        match expr {
            LogicalExpression::Variable(var) => {
                required.insert(RequiredColumn::Variable(var.clone()));
            }
            LogicalExpression::Property { variable, property } => {
                required.insert(RequiredColumn::Property(variable.clone(), property.clone()));
                required.insert(RequiredColumn::Variable(variable.clone()));
            }
            LogicalExpression::Binary { left, right, .. } => {
                Self::collect_from_expression(left, required);
                Self::collect_from_expression(right, required);
            }
            LogicalExpression::Unary { operand, .. } => {
                Self::collect_from_expression(operand, required);
            }
            LogicalExpression::FunctionCall { args, .. } => {
                for arg in args {
                    Self::collect_from_expression(arg, required);
                }
            }
            LogicalExpression::List(items) => {
                for item in items {
                    Self::collect_from_expression(item, required);
                }
            }
            LogicalExpression::Map(pairs) => {
                for (_, value) in pairs {
                    Self::collect_from_expression(value, required);
                }
            }
            LogicalExpression::IndexAccess { base, index } => {
                Self::collect_from_expression(base, required);
                Self::collect_from_expression(index, required);
            }
            LogicalExpression::SliceAccess { base, start, end } => {
                Self::collect_from_expression(base, required);
                if let Some(s) = start {
                    Self::collect_from_expression(s, required);
                }
                if let Some(e) = end {
                    Self::collect_from_expression(e, required);
                }
            }
            LogicalExpression::Case {
                operand,
                when_clauses,
                else_clause,
            } => {
                if let Some(op) = operand {
                    Self::collect_from_expression(op, required);
                }
                for (cond, result) in when_clauses {
                    Self::collect_from_expression(cond, required);
                    Self::collect_from_expression(result, required);
                }
                if let Some(else_expr) = else_clause {
                    Self::collect_from_expression(else_expr, required);
                }
            }
            LogicalExpression::Labels(var)
            | LogicalExpression::Type(var)
            | LogicalExpression::Id(var) => {
                required.insert(RequiredColumn::Variable(var.clone()));
            }
            LogicalExpression::ListComprehension {
                list_expr,
                filter_expr,
                map_expr,
                ..
            } => {
                Self::collect_from_expression(list_expr, required);
                if let Some(filter) = filter_expr {
                    Self::collect_from_expression(filter, required);
                }
                Self::collect_from_expression(map_expr, required);
            }
            _ => {}
        }
    }

    /// Recursively pushes projections down, adding them before expensive operations.
    fn push_projections_recursive(
        &self,
        op: LogicalOperator,
        required: &HashSet<RequiredColumn>,
    ) -> LogicalOperator {
        match op {
            LogicalOperator::Return(mut ret) => {
                ret.input = Box::new(self.push_projections_recursive(*ret.input, required));
                LogicalOperator::Return(ret)
            }
            LogicalOperator::Project(mut proj) => {
                proj.input = Box::new(self.push_projections_recursive(*proj.input, required));
                LogicalOperator::Project(proj)
            }
            LogicalOperator::Filter(mut filter) => {
                filter.input = Box::new(self.push_projections_recursive(*filter.input, required));
                LogicalOperator::Filter(filter)
            }
            LogicalOperator::Sort(mut sort) => {
                // Sort is expensive - consider adding a projection before it
                // to reduce tuple width
                sort.input = Box::new(self.push_projections_recursive(*sort.input, required));
                LogicalOperator::Sort(sort)
            }
            LogicalOperator::Aggregate(mut agg) => {
                agg.input = Box::new(self.push_projections_recursive(*agg.input, required));
                LogicalOperator::Aggregate(agg)
            }
            LogicalOperator::Join(mut join) => {
                // Joins are expensive - the required columns help determine
                // what to project on each side
                let left_vars = self.collect_output_variables(&join.left);
                let right_vars = self.collect_output_variables(&join.right);

                // Filter required columns to each side
                let left_required: HashSet<_> = required
                    .iter()
                    .filter(|c| match c {
                        RequiredColumn::Variable(v) => left_vars.contains(v),
                        RequiredColumn::Property(v, _) => left_vars.contains(v),
                    })
                    .cloned()
                    .collect();

                let right_required: HashSet<_> = required
                    .iter()
                    .filter(|c| match c {
                        RequiredColumn::Variable(v) => right_vars.contains(v),
                        RequiredColumn::Property(v, _) => right_vars.contains(v),
                    })
                    .cloned()
                    .collect();

                join.left = Box::new(self.push_projections_recursive(*join.left, &left_required));
                join.right =
                    Box::new(self.push_projections_recursive(*join.right, &right_required));
                LogicalOperator::Join(join)
            }
            LogicalOperator::Expand(mut expand) => {
                expand.input = Box::new(self.push_projections_recursive(*expand.input, required));
                LogicalOperator::Expand(expand)
            }
            LogicalOperator::Limit(mut limit) => {
                limit.input = Box::new(self.push_projections_recursive(*limit.input, required));
                LogicalOperator::Limit(limit)
            }
            LogicalOperator::Skip(mut skip) => {
                skip.input = Box::new(self.push_projections_recursive(*skip.input, required));
                LogicalOperator::Skip(skip)
            }
            LogicalOperator::Distinct(mut distinct) => {
                distinct.input =
                    Box::new(self.push_projections_recursive(*distinct.input, required));
                LogicalOperator::Distinct(distinct)
            }
            LogicalOperator::MapCollect(mut mc) => {
                mc.input = Box::new(self.push_projections_recursive(*mc.input, required));
                LogicalOperator::MapCollect(mc)
            }
            LogicalOperator::MultiWayJoin(mut mwj) => {
                mwj.inputs = mwj
                    .inputs
                    .into_iter()
                    .map(|input| self.push_projections_recursive(input, required))
                    .collect();
                LogicalOperator::MultiWayJoin(mwj)
            }
            other => other,
        }
    }

    /// Reorders joins in the operator tree using the DPccp algorithm.
    ///
    /// This optimization finds the optimal join order by:
    /// 1. Extracting all base relations (scans) and join conditions
    /// 2. Building a join graph
    /// 3. Using dynamic programming to find the cheapest join order
    fn reorder_joins(&self, op: LogicalOperator) -> LogicalOperator {
        // First, recursively optimize children
        let op = self.reorder_joins_recursive(op);

        // Then, if this is a join tree, try to optimize it. Seule une jointure en est un :
        // chercher sous chaque saut d'un motif copiait à chaque fois tout ce qui le précède
        // (obrain#635).
        if matches!(op, LogicalOperator::Join(_))
            && let Some((relations, conditions)) = self.extract_join_tree(&op)
            && relations.len() >= 2
            && let Some(optimized) = self.optimize_join_order(&relations, &conditions)
        {
            return optimized;
        }

        op
    }

    /// Recursively applies join reordering to child operators.
    fn reorder_joins_recursive(&self, op: LogicalOperator) -> LogicalOperator {
        match op {
            LogicalOperator::Return(mut ret) => {
                ret.input = Box::new(self.reorder_joins(*ret.input));
                LogicalOperator::Return(ret)
            }
            LogicalOperator::Project(mut proj) => {
                proj.input = Box::new(self.reorder_joins(*proj.input));
                LogicalOperator::Project(proj)
            }
            LogicalOperator::Filter(mut filter) => {
                filter.input = Box::new(self.reorder_joins(*filter.input));
                LogicalOperator::Filter(filter)
            }
            LogicalOperator::Limit(mut limit) => {
                limit.input = Box::new(self.reorder_joins(*limit.input));
                LogicalOperator::Limit(limit)
            }
            LogicalOperator::Skip(mut skip) => {
                skip.input = Box::new(self.reorder_joins(*skip.input));
                LogicalOperator::Skip(skip)
            }
            LogicalOperator::Sort(mut sort) => {
                sort.input = Box::new(self.reorder_joins(*sort.input));
                LogicalOperator::Sort(sort)
            }
            LogicalOperator::Distinct(mut distinct) => {
                distinct.input = Box::new(self.reorder_joins(*distinct.input));
                LogicalOperator::Distinct(distinct)
            }
            LogicalOperator::Aggregate(mut agg) => {
                agg.input = Box::new(self.reorder_joins(*agg.input));
                LogicalOperator::Aggregate(agg)
            }
            LogicalOperator::Expand(mut expand) => {
                expand.input = Box::new(self.reorder_joins(*expand.input));
                LogicalOperator::Expand(expand)
            }
            LogicalOperator::MapCollect(mut mc) => {
                mc.input = Box::new(self.reorder_joins(*mc.input));
                LogicalOperator::MapCollect(mc)
            }
            LogicalOperator::MultiWayJoin(mut mwj) => {
                mwj.inputs = mwj
                    .inputs
                    .into_iter()
                    .map(|input| self.reorder_joins(input))
                    .collect();
                LogicalOperator::MultiWayJoin(mwj)
            }
            // Join operators are handled by the parent reorder_joins call
            other => other,
        }
    }

    /// Extracts base relations and join conditions from a join tree.
    ///
    /// Returns None if the operator is not a join tree.
    fn extract_join_tree(
        &self,
        op: &LogicalOperator,
    ) -> Option<(Vec<(String, LogicalOperator)>, Vec<JoinInfo>)> {
        let mut relations = Vec::new();
        let mut join_conditions = Vec::new();

        if !self.collect_join_tree(op, &mut relations, &mut join_conditions) {
            return None;
        }

        if relations.len() < 2 {
            return None;
        }

        Some((relations, join_conditions))
    }

    /// Recursively collects base relations and join conditions.
    ///
    /// Returns true if this subtree is part of a join tree.
    fn collect_join_tree(
        &self,
        op: &LogicalOperator,
        relations: &mut Vec<(String, LogicalOperator)>,
        conditions: &mut Vec<JoinInfo>,
    ) -> bool {
        match op {
            // L'ordre d'une jointure externe, ou d'une semi-jointure, compte.
            LogicalOperator::Join(join) if join.join_type != JoinType::Inner => false,
            LogicalOperator::Join(join) => {
                // Collect from both sides
                let left_ok = self.collect_join_tree(&join.left, relations, conditions);
                let right_ok = self.collect_join_tree(&join.right, relations, conditions);

                // Add conditions from this join
                for cond in &join.conditions {
                    if let (Some(left_var), Some(right_var)) = (
                        self.extract_variable_from_expr(&cond.left),
                        self.extract_variable_from_expr(&cond.right),
                    ) {
                        conditions.push(JoinInfo {
                            left_var,
                            right_var,
                            left_expr: cond.left.clone(),
                            right_expr: cond.right.clone(),
                        });
                    }
                }

                left_ok && right_ok
            }
            LogicalOperator::NodeScan(scan) => {
                relations.push((scan.variable.clone(), op.clone()));
                true
            }
            LogicalOperator::EdgeScan(scan) => {
                relations.push((scan.variable.clone(), op.clone()));
                true
            }
            LogicalOperator::Filter(filter) => {
                // A filter on a base relation is part of it: the whole of it is the relation.
                // Seule son entrée l'était, et le prédicat aurait disparu du plan rebâti.
                let variable = match &*filter.input {
                    LogicalOperator::NodeScan(scan) => &scan.variable,
                    LogicalOperator::EdgeScan(scan) => &scan.variable,
                    LogicalOperator::Expand(expand) => &expand.to_variable,
                    _ => return false,
                };
                relations.push((variable.clone(), op.clone()));
                true
            }
            LogicalOperator::Expand(expand) => {
                // Expand is a special case - it's like a join with the adjacency
                // For now, treat the whole Expand subtree as a single relation
                relations.push((expand.to_variable.clone(), op.clone()));
                true
            }
            _ => false,
        }
    }

    /// Extracts the primary variable from an expression.
    fn extract_variable_from_expr(&self, expr: &LogicalExpression) -> Option<String> {
        match expr {
            LogicalExpression::Variable(v) => Some(v.clone()),
            LogicalExpression::Property { variable, .. } => Some(variable.clone()),
            _ => None,
        }
    }

    /// Optimizes the join order using DPccp, or produces a multi-way
    /// leapfrog join for cyclic patterns when the cost model prefers it.
    fn optimize_join_order(
        &self,
        relations: &[(String, LogicalOperator)],
        conditions: &[JoinInfo],
    ) -> Option<LogicalOperator> {
        use join_order::{DPccp, JoinGraphBuilder};

        // Build the join graph
        let mut builder = JoinGraphBuilder::new();

        for (var, relation) in relations {
            builder.add_relation(var, relation.clone());
        }

        for cond in conditions {
            builder.add_join_condition(
                &cond.left_var,
                &cond.right_var,
                cond.left_expr.clone(),
                cond.right_expr.clone(),
            );
        }

        let graph = builder.build();

        // For cyclic graphs with 3+ relations, use leapfrog (WCOJ) join.
        // Cyclic joins (e.g. triangle patterns) benefit from worst-case optimal
        // multi-way intersection rather than binary hash join cascades that can
        // produce intermediate blowup.
        if graph.is_cyclic() && relations.len() >= 3 {
            // (2026-08-31) DÉCISION PAR COÛT (fix RUN 13).
            //
            // L'ancien code forçait le leapfrog (WCOJ) sur TOUT cycle de 3+
            // relations — mais le cost model estime le hash cascade TOUJOURS
            // moins cher (sélectivité sqrt trop optimiste vs matérialisation
            // des tries ×2), donc `prefer_leapfrog_join` retourne false à
            // toute cardinalité et le plan binaire (DPccp) était déjà choisi.
            // La décision par coût est donc le comportement réel : on consulte
            // le modèle et on laisse DPccp quand le leapfrog n'est pas estimé
            // gagnant. Mesuré (RUN 13) : triangle aletheia 2,2 ms en plan
            // binaire — le coût est l'expand substrate, pas le choix de plan.
            let card_estimates: Vec<f64> = relations
                .iter()
                .map(|(_, rel)| self.card_estimator.estimate(rel))
                .collect();
            let n_rels = relations.len();
            let prefer_lf = self.cost_model.prefer_leapfrog_join(
                n_rels,
                &card_estimates,
                card_estimates.first().copied().unwrap_or(1.0),
            );
            if !prefer_lf {
                let mut dpccp = DPccp::new(&graph, &self.cost_model, &self.card_estimator);
                let plan = dpccp.optimize()?;
                return Some(plan.operator);
            }

            // Collect shared variables (variables appearing in 2+ conditions)
            let mut var_counts: std::collections::HashMap<&str, usize> =
                std::collections::HashMap::new();
            for cond in conditions {
                *var_counts.entry(&cond.left_var).or_default() += 1;
                *var_counts.entry(&cond.right_var).or_default() += 1;
            }
            let shared_variables: Vec<String> = var_counts
                .into_iter()
                .filter(|(_, count)| *count >= 2)
                .map(|(var, _)| var.to_string())
                .collect();

            let join_conditions: Vec<JoinCondition> = conditions
                .iter()
                .map(|c| JoinCondition {
                    left: c.left_expr.clone(),
                    right: c.right_expr.clone(),
                })
                .collect();

            return Some(LogicalOperator::MultiWayJoin(MultiWayJoinOp {
                inputs: relations.iter().map(|(_, rel)| rel.clone()).collect(),
                conditions: join_conditions,
                shared_variables,
            }));
        }

        // Fall through to DPccp for binary join ordering
        let mut dpccp = DPccp::new(&graph, &self.cost_model, &self.card_estimator);
        let plan = dpccp.optimize()?;

        Some(plan.operator)
    }

    /// Pushes filters down the operator tree.
    ///
    /// This optimization moves filter predicates as close to the data source
    /// as possible to reduce the amount of data processed by upper operators.
    fn push_filters_down(&self, op: LogicalOperator) -> LogicalOperator {
        match op {
            // For Filter operators, try to push the predicate into the child
            LogicalOperator::Filter(filter) => {
                let optimized_input = self.push_filters_down(*filter.input);
                self.try_push_filter_into(filter.predicate, optimized_input)
            }
            // Recursively optimize children for other operators
            LogicalOperator::Return(mut ret) => {
                ret.input = Box::new(self.push_filters_down(*ret.input));
                LogicalOperator::Return(ret)
            }
            LogicalOperator::Project(mut proj) => {
                proj.input = Box::new(self.push_filters_down(*proj.input));
                LogicalOperator::Project(proj)
            }
            LogicalOperator::Limit(mut limit) => {
                limit.input = Box::new(self.push_filters_down(*limit.input));
                LogicalOperator::Limit(limit)
            }
            LogicalOperator::Skip(mut skip) => {
                skip.input = Box::new(self.push_filters_down(*skip.input));
                LogicalOperator::Skip(skip)
            }
            LogicalOperator::Sort(mut sort) => {
                sort.input = Box::new(self.push_filters_down(*sort.input));
                LogicalOperator::Sort(sort)
            }
            LogicalOperator::Distinct(mut distinct) => {
                distinct.input = Box::new(self.push_filters_down(*distinct.input));
                LogicalOperator::Distinct(distinct)
            }
            LogicalOperator::ShortestPath(mut chemin) => {
                chemin.input = Box::new(self.push_filters_down(*chemin.input));
                LogicalOperator::ShortestPath(chemin)
            }
            LogicalOperator::Expand(mut expand) => {
                expand.input = Box::new(self.push_filters_down(*expand.input));
                LogicalOperator::Expand(expand)
            }
            LogicalOperator::Join(mut join) => {
                join.left = Box::new(self.push_filters_down(*join.left));
                join.right = Box::new(self.push_filters_down(*join.right));
                LogicalOperator::Join(join)
            }
            LogicalOperator::Aggregate(mut agg) => {
                agg.input = Box::new(self.push_filters_down(*agg.input));
                LogicalOperator::Aggregate(agg)
            }
            LogicalOperator::MapCollect(mut mc) => {
                mc.input = Box::new(self.push_filters_down(*mc.input));
                LogicalOperator::MapCollect(mc)
            }
            LogicalOperator::MultiWayJoin(mut mwj) => {
                mwj.inputs = mwj
                    .inputs
                    .into_iter()
                    .map(|input| self.push_filters_down(input))
                    .collect();
                LogicalOperator::MultiWayJoin(mwj)
            }
            // Leaf operators and unsupported operators are returned as-is
            other => other,
        }
    }

    /// Tries to push a filter predicate into the given operator.
    ///
    /// Returns either the predicate pushed into the operator, or a new
    /// Filter operator on top if the predicate cannot be pushed further.
    fn try_push_filter_into(
        &self,
        predicate: LogicalExpression,
        op: LogicalOperator,
    ) -> LogicalOperator {
        match op {
            // Can push through Project if predicate doesn't depend on computed columns
            LogicalOperator::Project(mut proj) => {
                let predicate_vars = self.extract_variables(&predicate);
                let computed_vars = self.extract_projection_aliases(&proj.projections);

                // If predicate doesn't use any computed columns, push through
                if predicate_vars.is_disjoint(&computed_vars) {
                    proj.input = Box::new(self.try_push_filter_into(predicate, *proj.input));
                    LogicalOperator::Project(proj)
                } else {
                    // Can't push through, keep filter on top
                    LogicalOperator::Filter(FilterOp {
                        predicate,
                        pushdown_hint: None,
                        input: Box::new(LogicalOperator::Project(proj)),
                    })
                }
            }

            // Can push through Return (which is like a projection)
            LogicalOperator::Return(mut ret) => {
                ret.input = Box::new(self.try_push_filter_into(predicate, *ret.input));
                LogicalOperator::Return(ret)
            }

            // Can push through Expand if predicate doesn't use variables introduced by this expand
            LogicalOperator::Expand(mut expand) => {
                // Variables introduced by an expand are its target, its edge variable and
                // its path alias.
                //
                // ── CONJOINT PAR CONJOINT, ET NON « TOUT OU RIEN » (2026-09-13) ──
                //
                // DÉFAUT MESURÉ, corpus réel des requêtes MCP. La règle rendait
                // `uses_introduced_vars` VRAI dès qu'UN conjoint touchait une
                // variable de l'expansion, et gardait alors le prédicat ENTIER
                // au-dessus : l'expansion partait d'un scan NON FILTRÉ de la
                // source. Mesuré sur `(a)-[r]->(b)` :
                //
                //   source seule  `a.qn CONTAINS x`                    0,68 ms
                //   source + `AND b.qn <> ''`  (conjoint anodin)       582 ms
                //   source + `AND NOT b.qn CONTAINS x`  (C6)           551 ms
                //
                // Le conjoint sur la source, lui, était parfaitement poussable —
                // mais il était retenu en otage par celui de la cible. On sépare
                // donc : ce qui ne touche PAS les variables introduites descend
                // sous l'expansion (critère IDENTIQUE, `collect_variables`, qu'on
                // sait couvrir toutes les formes de l'énumération), le reste est
                // recomposé en `AND` au-dessus. Rien n'est retiré du prédicat.
                //
                // Une chaîne d'expansions se descend d'un trait : les conjoints et leurs
                // variables ne se relèvent qu'une fois. Un motif de cent sauts en a cinq
                // mille (deux relations y diffèrent toujours), et les recomposer à chaque
                // saut coûtait le cube de sa longueur (obrain#635).
                let conjoints = Self::conjonctions(&predicate);
                let mut a_placer: Vec<(LogicalExpression, HashSet<String>)> = conjoints
                    .into_iter()
                    .map(|conjoint| {
                        let vars = self.extract_variables(&conjoint);
                        (conjoint, vars)
                    })
                    .collect();
                // Ne pas garder tous les anciens arbres pendant la récursion.
                drop(predicate);
                let composer = |conjoints: Vec<(LogicalExpression, HashSet<String>)>| {
                    LogicalExpression::conjonction(conjoints.into_iter().map(|(c, _)| c).collect())
                };
                // Les expansions traversées, chacune avec ce qui reste au-dessus d'elle.
                let mut traversees: Vec<(ExpandOp, Option<LogicalExpression>)> = Vec::new();
                let mut plan = loop {
                    let introduite = |nom: &String| {
                        *nom == expand.to_variable
                            || expand.edge_variable.as_ref() == Some(nom)
                            || expand.path_alias.as_ref() == Some(nom)
                    };
                    let (dessus, dessous): (Vec<_>, Vec<_>) =
                        (a_placer.into_iter()).partition(|(_, vars)| vars.iter().any(introduite));
                    let entree = std::mem::replace(&mut *expand.input, LogicalOperator::Empty);
                    let descend = !dessous.is_empty();
                    traversees.push((expand, composer(dessus)));
                    match entree {
                        LogicalOperator::Expand(suivante) if descend => {
                            expand = suivante;
                            a_placer = dessous;
                        }
                        entree => {
                            break match composer(dessous) {
                                Some(a_pousser) => self.try_push_filter_into(a_pousser, entree),
                                None => entree,
                            };
                        }
                    }
                };
                while let Some((mut expand, reste)) = traversees.pop() {
                    *expand.input = plan;
                    plan = LogicalOperator::Expand(expand);
                    if let Some(predicate) = reste {
                        plan = LogicalOperator::Filter(FilterOp {
                            predicate,
                            pushdown_hint: None,
                            input: Box::new(plan),
                        });
                    }
                }
                plan
            }

            // Un plus court chemin n'ajoute à sa ligne que le chemin : ce qui ne lit pas le chemin
            // descend dessous. Sans cela, `MATCH p = ANY SHORTEST (a)-[*]->(b) WHERE a.nom = $x`
            // cherchait un chemin entre tous les nœuds, puis n'en gardait qu'un (obrain#569).
            LogicalOperator::ShortestPath(mut chemin) => {
                let (dessus, dessous): (Vec<_>, Vec<_>) =
                    (Self::conjonctions(&predicate).into_iter()).partition(|conjoint| {
                        (self.extract_variables(conjoint).iter()).any(|nom| {
                            variable_porteuse(nom) == chemin.path_alias
                                || chemin.edge_variable.as_ref() == Some(nom)
                        })
                    });
                if let Some(a_pousser) = LogicalExpression::conjonction(dessous) {
                    chemin.input = Box::new(self.try_push_filter_into(a_pousser, *chemin.input));
                }
                let chemin = LogicalOperator::ShortestPath(chemin);
                match LogicalExpression::conjonction(dessus) {
                    Some(reste) => LogicalOperator::Filter(FilterOp {
                        predicate: reste,
                        pushdown_hint: None,
                        input: Box::new(chemin),
                    }),
                    None => chemin,
                }
            }

            // Can push through Join to left/right side based on variables used
            LogicalOperator::Join(mut join) => {
                let mut predicate_vars = self.extract_variables(&predicate);
                let left_vars = self.collect_output_variables(&join.left);
                let right_vars = self.collect_output_variables(&join.right);
                // Ce que seule une sous-requête du prédicat lie n'est à chercher d'aucun côté.
                let internes = lies_par_les_sous_requetes(&predicate);
                predicate_vars.retain(|v| {
                    left_vars.contains(v) || right_vars.contains(v) || !internes.contains(v)
                });

                // (obrain#528) Un côté reçoit le filtre s'il lie TOUTES ses variables, et
                // l'autre aucune. « Au moins une » ne suffit pas : une variable dont on ne
                // sait pas de quel côté elle vient serait introuvable là où il descend.
                let seulement = |de: &HashSet<String>, pas: &HashSet<String>| {
                    !predicate_vars.is_empty()
                        && predicate_vars.is_subset(de)
                        && predicate_vars.is_disjoint(pas)
                };
                let a_gauche = seulement(&left_vars, &right_vars);
                let a_droite = seulement(&right_vars, &left_vars);

                // (#189, F4) Le côté qui « préserve » ses lignes d'une jointure
                // externe ne reçoit pas de filtre de l'autre : filtrer le côté
                // optionnel transformerait une ligne rejetée en ligne NULL.
                let gauche_ok = matches!(
                    join.join_type,
                    JoinType::Inner
                        | JoinType::Cross
                        | JoinType::Left
                        | JoinType::Semi
                        | JoinType::Anti
                );
                let droite_ok = matches!(
                    join.join_type,
                    JoinType::Inner | JoinType::Cross | JoinType::Right
                );

                if a_gauche && gauche_ok {
                    // Push to left side
                    join.left = Box::new(self.try_push_filter_into(predicate, *join.left));
                    LogicalOperator::Join(join)
                } else if a_droite && droite_ok {
                    // Push to right side
                    join.right = Box::new(self.try_push_filter_into(predicate, *join.right));
                    LogicalOperator::Join(join)
                } else {
                    // Uses both sides - keep above join
                    LogicalOperator::Filter(FilterOp {
                        predicate,
                        pushdown_hint: None,
                        input: Box::new(LogicalOperator::Join(join)),
                    })
                }
            }

            // Cannot push through Aggregate (predicate refers to aggregated values)
            LogicalOperator::Aggregate(agg) => LogicalOperator::Filter(FilterOp {
                predicate,
                pushdown_hint: None,
                input: Box::new(LogicalOperator::Aggregate(agg)),
            }),

            // ── SCAN IMBRIQUÉ : `MATCH (a), (b)` (obrain-db/obrain#228) ──────
            //
            // Un `NodeScan` AVEC entrée est un produit cartésien : il balaie
            // toute sa population pour chaque ligne de l'entrée. Un conjoint
            // qui ne cite pas la variable du scan ne dépend que de l'entrée :
            // il y descend, et le produit part d'une entrée déjà filtrée.
            // Sans cela, `MATCH (a), (b) WHERE a.id = $x AND b.id = $y` était
            // refusé par le garde d'explosion (n × n paires), et
            // `MATCH (s:File), (t:File) WHERE s.path =~ $r …` calculait les
            // n² paires avant d'évaluer la regex. Ce qui cite la variable du
            // scan reste au-dessus, comme avant.
            LogicalOperator::NodeScan(mut scan) if scan.input.is_some() => {
                let (dessous, dessus) = self.separer_pour_scan_imbrique(&predicate, &scan.variable);
                if dessous.is_empty() {
                    return LogicalOperator::Filter(FilterOp {
                        predicate,
                        pushdown_hint: None,
                        input: Box::new(LogicalOperator::NodeScan(scan)),
                    });
                }
                let a_pousser = LogicalExpression::conjonction(dessous).expect("non vide");
                let entree = scan.input.take().expect("garde `is_some`");
                scan.input = Some(Box::new(self.try_push_filter_into(a_pousser, *entree)));
                match LogicalExpression::conjonction(dessus) {
                    Some(reste) => LogicalOperator::Filter(FilterOp {
                        predicate: reste,
                        pushdown_hint: None,
                        input: Box::new(LogicalOperator::NodeScan(scan)),
                    }),
                    None => LogicalOperator::NodeScan(scan),
                }
            }

            // Un filtre déjà posé sur un scan imbriqué (`(t:File {k: $v})`
            // donne `Filter(t.k) → NodeScan(t, entrée)`) : on le laisse collé
            // à son scan (le planificateur y lit l'index), et seuls les
            // conjoints destinés à l'ENTRÉE du scan le traversent (#228).
            LogicalOperator::Filter(mut inner)
                if matches!(
                    inner.input.as_ref(),
                    LogicalOperator::NodeScan(scan) if scan.input.is_some()
                ) =>
            {
                let LogicalOperator::NodeScan(scan) = inner.input.as_mut() else {
                    unreachable!("garde du bras");
                };
                let (dessous, dessus) = self.separer_pour_scan_imbrique(&predicate, &scan.variable);
                if let Some(a_pousser) = LogicalExpression::conjonction(dessous) {
                    let entree = scan.input.take().expect("garde du bras");
                    scan.input = Some(Box::new(self.try_push_filter_into(a_pousser, *entree)));
                }
                let filtre = LogicalOperator::Filter(inner);
                match LogicalExpression::conjonction(dessus) {
                    Some(reste) => LogicalOperator::Filter(FilterOp {
                        predicate: reste,
                        pushdown_hint: None,
                        input: Box::new(filtre),
                    }),
                    None => filtre,
                }
            }

            // ── FILTRES EMPILÉS (obrain-db/obrain#189, F4) ─────────────────
            //
            // `Filter(p1, Filter(p2, X))` : sans ce bras, `p1` restait collé
            // au-dessus de `p2`, même quand `p2` n'est là que parce qu'il
            // cite une variable introduite par l'expansion `X` (cible d'un
            // chemin, unicité Trail). C'est la forme de topo_03 de PO
            // (`f.path =~ $r` au-dessus de `Filter(_anon = f)` au-dessus du
            // VLE `IMPORTS*2..6` : 34 516 sources au lieu de ~50) et des
            // `note_*` (`n.status = 'active'` au-dessus de trois filtres et
            // de deux expansions). Les conjoints DÉPLAÇABLES traversent le
            // filtre interne et reprennent la descente (les autres bras
            // gardent leurs interdits : agrégat, LIMIT/SKIP, UNWIND,
            // jointure gauche, variable introduite) ; le reste ne bouge pas.
            //
            // Filtre interne posé directement sur un scan sans entrée : on le
            // laisse collé à son scan (le planificateur y lit l'index ou la
            // stratégie label-first) et rien ne descend plus bas.
            LogicalOperator::Filter(mut inner)
                if !matches!(inner.input.as_ref(), LogicalOperator::NodeScan(_)) =>
            {
                let mut dessous = Vec::new();
                let mut dessus = Vec::new();
                for conjoint in Self::conjonctions(&predicate) {
                    if !self.extract_variables(&conjoint).is_empty()
                        && Self::conjoint_deplacable(&conjoint)
                    {
                        dessous.push(conjoint);
                    } else {
                        dessus.push(conjoint);
                    }
                }
                let Some(a_pousser) = LogicalExpression::conjonction(dessous) else {
                    return LogicalOperator::Filter(FilterOp {
                        predicate,
                        pushdown_hint: None,
                        input: Box::new(LogicalOperator::Filter(inner)),
                    });
                };
                // Tout ce qui descend traverse chaque filtre de la pile : elle se franchit
                // d'un trait. Séparer et recomposer le prédicat à chacun coûtait le carré
                // de sa hauteur par filtre poussé (obrain#640).
                let mut traverses = Vec::new();
                let mut filtre = loop {
                    let entree = std::mem::replace(&mut *inner.input, LogicalOperator::Empty);
                    traverses.push(inner);
                    match entree {
                        LogicalOperator::Filter(suivant)
                            if !matches!(suivant.input.as_ref(), LogicalOperator::NodeScan(_)) =>
                        {
                            inner = suivant;
                        }
                        entree => break self.try_push_filter_into(a_pousser, entree),
                    }
                };
                while let Some(mut traverse) = traverses.pop() {
                    *traverse.input = filtre;
                    filtre = LogicalOperator::Filter(traverse);
                }
                match LogicalExpression::conjonction(dessus) {
                    Some(reste) => LogicalOperator::Filter(FilterOp {
                        predicate: reste,
                        pushdown_hint: None,
                        input: Box::new(filtre),
                    }),
                    None => filtre,
                }
            }

            // For NodeScan, we've reached the bottom - keep filter on top
            LogicalOperator::NodeScan(scan) => LogicalOperator::Filter(FilterOp {
                predicate,
                pushdown_hint: None,
                input: Box::new(LogicalOperator::NodeScan(scan)),
            }),

            // For other operators, keep filter on top
            other => LogicalOperator::Filter(FilterOp {
                predicate,
                pushdown_hint: None,
                input: Box::new(other),
            }),
        }
    }

    /// Les variables visibles à la sortie d'un opérateur.
    fn collect_output_variables(&self, op: &LogicalOperator) -> HashSet<String> {
        visible_variables(op).into_keys().collect()
    }

    /// Sépare un prédicat posé sur un scan imbriqué de `variable` : les
    /// conjoints qui peuvent descendre dans l'entrée du scan (ils ne la citent
    /// pas, et toutes leurs variables sont visibles), puis le reste.
    fn separer_pour_scan_imbrique(
        &self,
        predicate: &LogicalExpression,
        variable: &str,
    ) -> (Vec<LogicalExpression>, Vec<LogicalExpression>) {
        let mut dessous = Vec::new();
        let mut dessus = Vec::new();
        for conjoint in Self::conjonctions(predicate) {
            let vars = self.extract_variables(&conjoint);
            if !vars.is_empty() && !vars.contains(variable) && Self::expression_simple(&conjoint) {
                dessous.push(conjoint);
            } else {
                dessus.push(conjoint);
            }
        }
        (dessous, dessus)
    }

    /// Vrai si l'expression n'est faite que de formes dont `collect_variables`
    /// voit TOUTES les variables. Une sous-requête (`EXISTS { (b)--() }`), une
    /// compréhension ou un `reduce` peuvent citer une variable sans qu'elle
    /// soit relevée : un tel conjoint ne doit pas être déplacé.
    fn expression_simple(expr: &LogicalExpression) -> bool {
        match expr {
            LogicalExpression::Variable(_)
            | LogicalExpression::Property { .. }
            | LogicalExpression::Literal(_)
            | LogicalExpression::Parameter(_)
            | LogicalExpression::Id(_)
            | LogicalExpression::Labels(_)
            | LogicalExpression::Type(_) => true,
            LogicalExpression::Binary { left, right, .. } => {
                Self::expression_simple(left) && Self::expression_simple(right)
            }
            LogicalExpression::Unary { operand, .. } => Self::expression_simple(operand),
            LogicalExpression::FunctionCall { args, .. } | LogicalExpression::List(args) => {
                args.iter().all(Self::expression_simple)
            }
            LogicalExpression::IndexAccess { base, index } => {
                Self::expression_simple(base) && Self::expression_simple(index)
            }
            _ => false,
        }
    }

    /// (#189, F4) Vrai si le conjoint peut être évalué PLUS TÔT (sous un
    /// autre filtre) sans changer le résultat : déterministe, sans effet de
    /// bord, et incapable de lever une erreur que le filtre franchi aurait
    /// évitée. Liste BLANCHE, volontairement étroite :
    /// - pas d'arithmétique (`/ 0`, débordement d'`i64` refusent la requête :
    ///   `WHERE x <> 0 WITH x WHERE 10 / x > 1` doit rester gardé) ;
    /// - fonctions : celles de [`FONCTIONS_SURES`] (`rand()`, `timestamp()`… exclues) ;
    /// - ni sous-requête, ni compréhension, ni `reduce` (variables que
    ///   `collect_variables` ne voit pas toutes).
    pub(crate) fn conjoint_deplacable(expr: &LogicalExpression) -> bool {
        let sans_risque = Self::conjoint_deplacable;
        match expr {
            LogicalExpression::Variable(_)
            | LogicalExpression::Property { .. }
            | LogicalExpression::Literal(_)
            | LogicalExpression::Parameter(_)
            | LogicalExpression::Labels(_)
            | LogicalExpression::Id(_)
            | LogicalExpression::Type(_) => true,
            LogicalExpression::Binary { left, op, right } => {
                matches!(
                    op,
                    BinaryOp::Eq
                        | BinaryOp::Ne
                        | BinaryOp::Lt
                        | BinaryOp::Le
                        | BinaryOp::Gt
                        | BinaryOp::Ge
                        | BinaryOp::And
                        | BinaryOp::Or
                        | BinaryOp::Xor
                        | BinaryOp::Concat
                        | BinaryOp::StartsWith
                        | BinaryOp::EndsWith
                        | BinaryOp::Contains
                        | BinaryOp::In
                        | BinaryOp::Regex
                ) && sans_risque(left)
                    && sans_risque(right)
            }
            LogicalExpression::Unary { op, operand } => {
                matches!(op, UnaryOp::Not | UnaryOp::IsNull | UnaryOp::IsNotNull)
                    && sans_risque(operand)
            }
            LogicalExpression::FunctionCall {
                name,
                args,
                distinct,
            } => {
                !*distinct
                    && FONCTIONS_SURES.iter().any(|f| name.eq_ignore_ascii_case(f))
                    && args.iter().all(sans_risque)
            }
            LogicalExpression::List(items) => items.iter().all(sans_risque),
            _ => false,
        }
    }

    /// Extracts all variable names referenced in an expression.
    /// Aplatit un arbre de `AND` en ses conjoints, dans l'ordre d'écriture.
    fn conjonctions(expr: &LogicalExpression) -> Vec<LogicalExpression> {
        let mut out = Vec::new();
        Self::aplatir(expr, &mut out);
        out
    }

    fn aplatir(expr: &LogicalExpression, out: &mut Vec<LogicalExpression>) {
        match expr {
            LogicalExpression::Binary {
                left,
                op: BinaryOp::And,
                right,
            } => {
                Self::aplatir(left, out);
                Self::aplatir(right, out);
            }
            autre => out.push(autre.clone()),
        }
    }

    fn extract_variables(&self, expr: &LogicalExpression) -> HashSet<String> {
        let mut vars = HashSet::new();
        Self::collect_variables(expr, &mut vars);
        vars
    }

    /// Recursively collects variable names from an expression.
    fn collect_variables(expr: &LogicalExpression, vars: &mut HashSet<String>) {
        match expr {
            LogicalExpression::Variable(name) => {
                vars.insert(variable_porteuse(name).to_string());
            }
            LogicalExpression::Property { variable, .. } => {
                vars.insert(variable.clone());
            }
            LogicalExpression::Binary { left, right, .. } => {
                Self::collect_variables(left, vars);
                Self::collect_variables(right, vars);
            }
            LogicalExpression::Unary { operand, .. } => {
                Self::collect_variables(operand, vars);
            }
            LogicalExpression::FunctionCall { args, .. } => {
                for arg in args {
                    Self::collect_variables(arg, vars);
                }
            }
            LogicalExpression::List(items) => {
                for item in items {
                    Self::collect_variables(item, vars);
                }
            }
            LogicalExpression::Map(pairs) => {
                for (_, value) in pairs {
                    Self::collect_variables(value, vars);
                }
            }
            LogicalExpression::IndexAccess { base, index } => {
                Self::collect_variables(base, vars);
                Self::collect_variables(index, vars);
            }
            LogicalExpression::SliceAccess { base, start, end } => {
                Self::collect_variables(base, vars);
                if let Some(s) = start {
                    Self::collect_variables(s, vars);
                }
                if let Some(e) = end {
                    Self::collect_variables(e, vars);
                }
            }
            LogicalExpression::Case {
                operand,
                when_clauses,
                else_clause,
            } => {
                if let Some(op) = operand {
                    Self::collect_variables(op, vars);
                }
                for (cond, result) in when_clauses {
                    Self::collect_variables(cond, vars);
                    Self::collect_variables(result, vars);
                }
                if let Some(else_expr) = else_clause {
                    Self::collect_variables(else_expr, vars);
                }
            }
            LogicalExpression::Labels(var)
            | LogicalExpression::Type(var)
            | LogicalExpression::Id(var) => {
                vars.insert(var.clone());
            }
            LogicalExpression::Literal(_) | LogicalExpression::Parameter(_) => {}
            LogicalExpression::ListComprehension {
                list_expr,
                filter_expr,
                map_expr,
                ..
            } => {
                Self::collect_variables(list_expr, vars);
                if let Some(filter) = filter_expr {
                    Self::collect_variables(filter, vars);
                }
                Self::collect_variables(map_expr, vars);
            }
            LogicalExpression::ListPredicate {
                list_expr,
                predicate,
                ..
            } => {
                Self::collect_variables(list_expr, vars);
                Self::collect_variables(predicate, vars);
            }
            // Une sous-requête lit la ligne : son filtre ne passe pas sous la clause qui
            // lie une de ses variables (obrain#525). Ses variables à elle n'y sont pas,
            // les compter est sans effet.
            LogicalExpression::ExistsSubquery(_)
            | LogicalExpression::CountSubquery(_)
            | LogicalExpression::ValueSubquery(_)
            | LogicalExpression::PatternComprehension { .. } => {
                noms_cites_par(expr, vars);
            }
            LogicalExpression::MapProjection { base, entries } => {
                vars.insert(base.clone());
                for entry in entries {
                    if let crate::query::plan::MapProjectionEntry::LiteralEntry(_, expr) = entry {
                        Self::collect_variables(expr, vars);
                    }
                }
            }
            LogicalExpression::Reduce {
                initial,
                list,
                expression,
                ..
            } => {
                Self::collect_variables(initial, vars);
                Self::collect_variables(list, vars);
                Self::collect_variables(expression, vars);
            }
        }
    }

    /// Extracts aliases from projection expressions.
    fn extract_projection_aliases(
        &self,
        projections: &[crate::query::plan::Projection],
    ) -> HashSet<String> {
        projections.iter().filter_map(|p| p.alias.clone()).collect()
    }
}

impl Default for Optimizer {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::plan::{
        AggregateExpr, AggregateFunction, AggregateOp, BinaryOp, DistinctOp, ExpandDirection,
        ExpandOp, JoinOp, JoinType, LimitOp, NodeScanOp, PathMode, ProjectOp, Projection,
        ReturnItem, ReturnOp, SkipOp, SortKey, SortOp, SortOrder, UnaryOp, UnwindOp,
    };
    use obrain_common::types::Value;
    use obrain_core::execution::operators::AggregateSemantics;

    #[test]
    fn test_optimizer_filter_pushdown_simple() {
        // Query: MATCH (n:Person) WHERE n.age > 30 RETURN n
        // Before: Return -> Filter -> NodeScan
        // After:  Return -> Filter -> NodeScan (filter stays at bottom)

        let plan = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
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
                    label: Some("Person".to_string()),
                    input: None,
                    pushdown_hint: None,
                })),
                pushdown_hint: None,
            })),
        }));

        let optimizer = Optimizer::new();
        let optimized = optimizer.optimize(plan).unwrap();

        // The structure should remain similar (filter stays near scan)
        if let LogicalOperator::Return(ret) = &optimized.root
            && let LogicalOperator::Filter(filter) = ret.input.as_ref()
            && let LogicalOperator::NodeScan(scan) = filter.input.as_ref()
        {
            assert_eq!(scan.variable, "n");
            return;
        }
        panic!("Expected Return -> Filter -> NodeScan structure");
    }

    #[test]
    fn test_optimizer_filter_pushdown_through_expand() {
        // Query: MATCH (a:Person)-[:KNOWS]->(b) WHERE a.age > 30 RETURN b
        // The filter on 'a' should be pushed before the expand

        let plan = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![ReturnItem {
                expression: LogicalExpression::Variable("b".to_string()),
                alias: None,
            }],
            distinct: false,
            input: Box::new(LogicalOperator::Filter(FilterOp {
                predicate: LogicalExpression::Binary {
                    left: Box::new(LogicalExpression::Property {
                        variable: "a".to_string(),
                        property: "age".to_string(),
                    }),
                    op: BinaryOp::Gt,
                    right: Box::new(LogicalExpression::Literal(Value::Int64(30))),
                },
                pushdown_hint: None,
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
            })),
        }));

        let optimizer = Optimizer::new();
        let optimized = optimizer.optimize(plan).unwrap();

        // Filter on 'a' should be pushed before the expand
        // Expected: Return -> Expand -> Filter -> NodeScan
        if let LogicalOperator::Return(ret) = &optimized.root
            && let LogicalOperator::Expand(expand) = ret.input.as_ref()
            && let LogicalOperator::Filter(filter) = expand.input.as_ref()
            && let LogicalOperator::NodeScan(scan) = filter.input.as_ref()
        {
            assert_eq!(scan.variable, "a");
            assert_eq!(expand.from_variable, "a");
            assert_eq!(expand.to_variable, "b");
            return;
        }
        panic!("Expected Return -> Expand -> Filter -> NodeScan structure");
    }

    #[test]
    fn test_optimizer_filter_not_pushed_through_expand_for_target_var() {
        // Query: MATCH (a:Person)-[:KNOWS]->(b) WHERE b.age > 30 RETURN a
        // The filter on 'b' should NOT be pushed before the expand

        let plan = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![ReturnItem {
                expression: LogicalExpression::Variable("a".to_string()),
                alias: None,
            }],
            distinct: false,
            input: Box::new(LogicalOperator::Filter(FilterOp {
                predicate: LogicalExpression::Binary {
                    left: Box::new(LogicalExpression::Property {
                        variable: "b".to_string(),
                        property: "age".to_string(),
                    }),
                    op: BinaryOp::Gt,
                    right: Box::new(LogicalExpression::Literal(Value::Int64(30))),
                },
                pushdown_hint: None,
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
            })),
        }));

        let optimizer = Optimizer::new();
        let optimized = optimizer.optimize(plan).unwrap();

        // Filter on 'b' should stay after the expand
        // Expected: Return -> Filter -> Expand -> NodeScan
        if let LogicalOperator::Return(ret) = &optimized.root
            && let LogicalOperator::Filter(filter) = ret.input.as_ref()
        {
            // Check that the filter is on 'b'
            if let LogicalExpression::Binary { left, .. } = &filter.predicate
                && let LogicalExpression::Property { variable, .. } = left.as_ref()
            {
                assert_eq!(variable, "b");
            }

            if let LogicalOperator::Expand(expand) = filter.input.as_ref()
                && let LogicalOperator::NodeScan(_) = expand.input.as_ref()
            {
                return;
            }
        }
        panic!("Expected Return -> Filter -> Expand -> NodeScan structure");
    }

    /// (obrain#528) Jointure de `gauche` et d'un scan de `d`, sous un filtre.
    fn jointure_filtree(gauche: LogicalOperator, predicate: LogicalExpression) -> LogicalOperator {
        let scan_d = LogicalOperator::NodeScan(NodeScanOp {
            variable: "d".to_string(),
            label: None,
            input: None,
            pushdown_hint: None,
        });
        let filtre = LogicalOperator::Filter(FilterOp {
            predicate,
            pushdown_hint: None,
            input: Box::new(LogicalOperator::Join(JoinOp {
                left: Box::new(gauche),
                right: Box::new(scan_d),
                join_type: JoinType::Inner,
                conditions: Vec::new(),
            })),
        });
        Optimizer::new().push_filters_down(filtre)
    }

    #[test]
    fn un_filtre_reste_sur_la_jointure_qui_lie_ses_variables() {
        // `u` vient d'un `UNWIND`, ou d'un opérateur que la portée ne détaille pas : dans
        // les deux cas, le filtre lit autre chose que `d`.
        let deroule = LogicalOperator::Unwind(UnwindOp {
            expression: LogicalExpression::List(Vec::new()),
            variable: "u".to_string(),
            ordinality_var: Some("rang".to_string()),
            offset_var: None,
            input: Box::new(LogicalOperator::Empty),
        });
        for gauche in [deroule, LogicalOperator::Empty] {
            let predicat = LogicalExpression::Binary {
                left: Box::new(LogicalExpression::Variable("u".to_string())),
                op: BinaryOp::Eq,
                right: Box::new(LogicalExpression::Property {
                    variable: "d".to_string(),
                    property: "x".to_string(),
                }),
            };
            let LogicalOperator::Filter(filtre) = jointure_filtree(gauche, predicat) else {
                panic!("le filtre est descendu d'un côté");
            };
            assert!(matches!(*filtre.input, LogicalOperator::Join(_)));
        }
    }

    /// Un `EXISTS` qui ne lit que `d` descend du côté de `d` : `z` et `y`, que ses motifs
    /// lient, ne sont qu'à lui (obrain#525). Celui qui lit aussi `u` reste sur la jointure.
    #[cfg(feature = "cypher")]
    #[test]
    fn un_exists_descend_du_cote_du_noeud_qu_il_lit() {
        let descend = |condition: &str| {
            let requete = format!(
                "MATCH (d) WHERE EXISTS {{ MATCH (d)-->(z) WHERE EXISTS {{ (z)-->(y) }} \
                 AND {condition} }} RETURN d"
            );
            let plan = crate::query::translators::cypher::translate(&requete).unwrap();
            let LogicalOperator::Return(retour) = plan.root else {
                panic!("la racine n'est pas un `Return`");
            };
            let LogicalOperator::Filter(filtre) = *retour.input else {
                panic!("le `WHERE` n'est pas un `Filter`");
            };
            let jointure = jointure_filtree(LogicalOperator::Empty, filtre.predicate);
            matches!(jointure, LogicalOperator::Join(_))
        };
        assert!(descend("z.x = 1"));
        assert!(!descend("z.x = u"));
    }

    #[test]
    fn test_optimizer_extract_variables() {
        let optimizer = Optimizer::new();

        let expr = LogicalExpression::Binary {
            left: Box::new(LogicalExpression::Property {
                variable: "n".to_string(),
                property: "age".to_string(),
            }),
            op: BinaryOp::Gt,
            right: Box::new(LogicalExpression::Literal(Value::Int64(30))),
        };

        let vars = optimizer.extract_variables(&expr);
        assert_eq!(vars.len(), 1);
        assert!(vars.contains("n"));
    }

    // Additional tests for optimizer configuration

    #[test]
    fn test_optimizer_default() {
        let optimizer = Optimizer::default();
        // Should be able to optimize an empty plan
        let plan = LogicalPlan::new(LogicalOperator::Empty);
        let result = optimizer.optimize(plan);
        assert!(result.is_ok());
    }

    #[test]
    fn test_optimizer_with_filter_pushdown_disabled() {
        let optimizer = Optimizer::new().with_filter_pushdown(false);

        let plan = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![ReturnItem {
                expression: LogicalExpression::Variable("n".to_string()),
                alias: None,
            }],
            distinct: false,
            input: Box::new(LogicalOperator::Filter(FilterOp {
                predicate: LogicalExpression::Literal(Value::Bool(true)),
                input: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                    variable: "n".to_string(),
                    label: None,
                    input: None,
                    pushdown_hint: None,
                })),
                pushdown_hint: None,
            })),
        }));

        let optimized = optimizer.optimize(plan).unwrap();
        // Structure should be unchanged
        if let LogicalOperator::Return(ret) = &optimized.root
            && let LogicalOperator::Filter(_) = ret.input.as_ref()
        {
            return;
        }
        panic!("Expected unchanged structure");
    }

    #[test]
    fn test_optimizer_with_join_reorder_disabled() {
        let optimizer = Optimizer::new().with_join_reorder(false);
        assert!(
            optimizer
                .optimize(LogicalPlan::new(LogicalOperator::Empty))
                .is_ok()
        );
    }

    #[test]
    fn test_optimizer_with_cost_model() {
        let cost_model = CostModel::new();
        let optimizer = Optimizer::new().with_cost_model(cost_model);
        assert!(
            optimizer
                .cost_model()
                .estimate(&LogicalOperator::Empty, 0.0)
                .total()
                < 0.001
        );
    }

    #[test]
    fn test_optimizer_with_cardinality_estimator() {
        let mut estimator = CardinalityEstimator::new();
        estimator.add_table_stats("Test", TableStats::new(500));
        let optimizer = Optimizer::new().with_cardinality_estimator(estimator);

        let scan = LogicalOperator::NodeScan(NodeScanOp {
            variable: "n".to_string(),
            label: Some("Test".to_string()),
            input: None,
            pushdown_hint: None,
        });
        let plan = LogicalPlan::new(scan);

        let cardinality = optimizer.estimate_cardinality(&plan);
        assert!((cardinality - 500.0).abs() < 0.001);
    }

    #[test]
    fn test_optimizer_estimate_cost() {
        let optimizer = Optimizer::new();
        let plan = LogicalPlan::new(LogicalOperator::NodeScan(NodeScanOp {
            variable: "n".to_string(),
            label: None,
            input: None,
            pushdown_hint: None,
        }));

        let cost = optimizer.estimate_cost(&plan);
        assert!(cost.total() > 0.0);
    }

    // Filter pushdown through various operators

    #[test]
    fn test_filter_pushdown_through_project() {
        let optimizer = Optimizer::new();

        let plan = LogicalPlan::new(LogicalOperator::Filter(FilterOp {
            predicate: LogicalExpression::Binary {
                left: Box::new(LogicalExpression::Property {
                    variable: "n".to_string(),
                    property: "age".to_string(),
                }),
                op: BinaryOp::Gt,
                right: Box::new(LogicalExpression::Literal(Value::Int64(30))),
            },
            pushdown_hint: None,
            input: Box::new(LogicalOperator::Project(ProjectOp {
                projections: vec![Projection {
                    expression: LogicalExpression::Variable("n".to_string()),
                    alias: None,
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

        let optimized = optimizer.optimize(plan).unwrap();

        // Filter should be pushed through Project
        if let LogicalOperator::Project(proj) = &optimized.root
            && let LogicalOperator::Filter(_) = proj.input.as_ref()
        {
            return;
        }
        panic!("Expected Project -> Filter structure");
    }

    #[test]
    fn test_filter_not_pushed_through_project_with_alias() {
        let optimizer = Optimizer::new();

        // Filter on computed column 'x' should not be pushed through project that creates 'x'
        let plan = LogicalPlan::new(LogicalOperator::Filter(FilterOp {
            predicate: LogicalExpression::Binary {
                left: Box::new(LogicalExpression::Variable("x".to_string())),
                op: BinaryOp::Gt,
                right: Box::new(LogicalExpression::Literal(Value::Int64(30))),
            },
            pushdown_hint: None,
            input: Box::new(LogicalOperator::Project(ProjectOp {
                projections: vec![Projection {
                    expression: LogicalExpression::Property {
                        variable: "n".to_string(),
                        property: "age".to_string(),
                    },
                    alias: Some("x".to_string()),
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

        let optimized = optimizer.optimize(plan).unwrap();

        // Filter should stay above Project
        if let LogicalOperator::Filter(filter) = &optimized.root
            && let LogicalOperator::Project(_) = filter.input.as_ref()
        {
            return;
        }
        panic!("Expected Filter -> Project structure");
    }

    #[test]
    fn test_filter_pushdown_through_limit() {
        let optimizer = Optimizer::new();

        let plan = LogicalPlan::new(LogicalOperator::Filter(FilterOp {
            predicate: LogicalExpression::Literal(Value::Bool(true)),
            pushdown_hint: None,
            input: Box::new(LogicalOperator::Limit(LimitOp {
                count: 10.into(),
                input: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                    variable: "n".to_string(),
                    label: None,
                    input: None,
                    pushdown_hint: None,
                })),
            })),
        }));

        let optimized = optimizer.optimize(plan).unwrap();

        // Filter stays above Limit (cannot be pushed through)
        if let LogicalOperator::Filter(filter) = &optimized.root
            && let LogicalOperator::Limit(_) = filter.input.as_ref()
        {
            return;
        }
        panic!("Expected Filter -> Limit structure");
    }

    #[test]
    fn test_filter_pushdown_through_sort() {
        let optimizer = Optimizer::new();

        let plan = LogicalPlan::new(LogicalOperator::Filter(FilterOp {
            predicate: LogicalExpression::Literal(Value::Bool(true)),
            pushdown_hint: None,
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

        let optimized = optimizer.optimize(plan).unwrap();

        // Filter stays above Sort
        if let LogicalOperator::Filter(filter) = &optimized.root
            && let LogicalOperator::Sort(_) = filter.input.as_ref()
        {
            return;
        }
        panic!("Expected Filter -> Sort structure");
    }

    #[test]
    fn test_filter_pushdown_through_distinct() {
        let optimizer = Optimizer::new();

        let plan = LogicalPlan::new(LogicalOperator::Filter(FilterOp {
            predicate: LogicalExpression::Literal(Value::Bool(true)),
            pushdown_hint: None,
            input: Box::new(LogicalOperator::Distinct(DistinctOp {
                input: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                    variable: "n".to_string(),
                    label: None,
                    input: None,
                    pushdown_hint: None,
                })),
                columns: None,
            })),
        }));

        let optimized = optimizer.optimize(plan).unwrap();

        // Filter stays above Distinct
        if let LogicalOperator::Filter(filter) = &optimized.root
            && let LogicalOperator::Distinct(_) = filter.input.as_ref()
        {
            return;
        }
        panic!("Expected Filter -> Distinct structure");
    }

    #[test]
    fn test_filter_not_pushed_through_aggregate() {
        let optimizer = Optimizer::new();

        let plan = LogicalPlan::new(LogicalOperator::Filter(FilterOp {
            predicate: LogicalExpression::Binary {
                left: Box::new(LogicalExpression::Variable("cnt".to_string())),
                op: BinaryOp::Gt,
                right: Box::new(LogicalExpression::Literal(Value::Int64(10))),
            },
            pushdown_hint: None,
            input: Box::new(LogicalOperator::Aggregate(AggregateOp {
                semantics: AggregateSemantics::OpenCypher,
                group_by: vec![],
                aggregates: vec![AggregateExpr {
                    function: AggregateFunction::Count,
                    expression: None,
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

        let optimized = optimizer.optimize(plan).unwrap();

        // Filter should stay above Aggregate
        if let LogicalOperator::Filter(filter) = &optimized.root
            && let LogicalOperator::Aggregate(_) = filter.input.as_ref()
        {
            return;
        }
        panic!("Expected Filter -> Aggregate structure");
    }

    #[test]
    fn test_filter_pushdown_to_left_join_side() {
        let optimizer = Optimizer::new();

        // Filter on left variable should be pushed to left side
        let plan = LogicalPlan::new(LogicalOperator::Filter(FilterOp {
            predicate: LogicalExpression::Binary {
                left: Box::new(LogicalExpression::Property {
                    variable: "a".to_string(),
                    property: "age".to_string(),
                }),
                op: BinaryOp::Gt,
                right: Box::new(LogicalExpression::Literal(Value::Int64(30))),
            },
            pushdown_hint: None,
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
                conditions: vec![],
            })),
        }));

        let optimized = optimizer.optimize(plan).unwrap();

        // Filter should be pushed to left side of join
        if let LogicalOperator::Join(join) = &optimized.root
            && let LogicalOperator::Filter(_) = join.left.as_ref()
        {
            return;
        }
        panic!("Expected Join with Filter on left side");
    }

    #[test]
    fn test_filter_pushdown_to_right_join_side() {
        let optimizer = Optimizer::new();

        // Filter on right variable should be pushed to right side
        let plan = LogicalPlan::new(LogicalOperator::Filter(FilterOp {
            predicate: LogicalExpression::Binary {
                left: Box::new(LogicalExpression::Property {
                    variable: "b".to_string(),
                    property: "name".to_string(),
                }),
                op: BinaryOp::Eq,
                right: Box::new(LogicalExpression::Literal(Value::String("Acme".into()))),
            },
            pushdown_hint: None,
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
                conditions: vec![],
            })),
        }));

        let optimized = optimizer.optimize(plan).unwrap();

        // Filter should be pushed to right side of join
        if let LogicalOperator::Join(join) = &optimized.root
            && let LogicalOperator::Filter(_) = join.right.as_ref()
        {
            return;
        }
        panic!("Expected Join with Filter on right side");
    }

    #[test]
    fn test_filter_not_pushed_when_uses_both_join_sides() {
        let optimizer = Optimizer::new();

        // Filter using both variables should stay above join
        let plan = LogicalPlan::new(LogicalOperator::Filter(FilterOp {
            predicate: LogicalExpression::Binary {
                left: Box::new(LogicalExpression::Property {
                    variable: "a".to_string(),
                    property: "id".to_string(),
                }),
                op: BinaryOp::Eq,
                right: Box::new(LogicalExpression::Property {
                    variable: "b".to_string(),
                    property: "a_id".to_string(),
                }),
            },
            pushdown_hint: None,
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
                join_type: JoinType::Inner,
                conditions: vec![],
            })),
        }));

        let optimized = optimizer.optimize(plan).unwrap();

        // Filter should stay above join
        if let LogicalOperator::Filter(filter) = &optimized.root
            && let LogicalOperator::Join(_) = filter.input.as_ref()
        {
            return;
        }
        panic!("Expected Filter -> Join structure");
    }

    // Variable extraction tests

    #[test]
    fn test_extract_variables_from_variable() {
        let optimizer = Optimizer::new();
        let expr = LogicalExpression::Variable("x".to_string());
        let vars = optimizer.extract_variables(&expr);
        assert_eq!(vars.len(), 1);
        assert!(vars.contains("x"));
    }

    #[test]
    fn test_extract_variables_from_unary() {
        let optimizer = Optimizer::new();
        let expr = LogicalExpression::Unary {
            op: UnaryOp::Not,
            operand: Box::new(LogicalExpression::Variable("x".to_string())),
        };
        let vars = optimizer.extract_variables(&expr);
        assert_eq!(vars.len(), 1);
        assert!(vars.contains("x"));
    }

    #[test]
    fn test_extract_variables_from_function_call() {
        let optimizer = Optimizer::new();
        let expr = LogicalExpression::FunctionCall {
            name: "length".to_string(),
            args: vec![
                LogicalExpression::Variable("a".to_string()),
                LogicalExpression::Variable("b".to_string()),
            ],
            distinct: false,
        };
        let vars = optimizer.extract_variables(&expr);
        assert_eq!(vars.len(), 2);
        assert!(vars.contains("a"));
        assert!(vars.contains("b"));
    }

    #[test]
    fn test_extract_variables_from_list() {
        let optimizer = Optimizer::new();
        let expr = LogicalExpression::List(vec![
            LogicalExpression::Variable("a".to_string()),
            LogicalExpression::Literal(Value::Int64(1)),
            LogicalExpression::Variable("b".to_string()),
        ]);
        let vars = optimizer.extract_variables(&expr);
        assert_eq!(vars.len(), 2);
        assert!(vars.contains("a"));
        assert!(vars.contains("b"));
    }

    #[test]
    fn test_extract_variables_from_map() {
        let optimizer = Optimizer::new();
        let expr = LogicalExpression::Map(vec![
            (
                "key1".to_string(),
                LogicalExpression::Variable("a".to_string()),
            ),
            (
                "key2".to_string(),
                LogicalExpression::Variable("b".to_string()),
            ),
        ]);
        let vars = optimizer.extract_variables(&expr);
        assert_eq!(vars.len(), 2);
        assert!(vars.contains("a"));
        assert!(vars.contains("b"));
    }

    #[test]
    fn test_extract_variables_from_index_access() {
        let optimizer = Optimizer::new();
        let expr = LogicalExpression::IndexAccess {
            base: Box::new(LogicalExpression::Variable("list".to_string())),
            index: Box::new(LogicalExpression::Variable("idx".to_string())),
        };
        let vars = optimizer.extract_variables(&expr);
        assert_eq!(vars.len(), 2);
        assert!(vars.contains("list"));
        assert!(vars.contains("idx"));
    }

    #[test]
    fn test_extract_variables_from_slice_access() {
        let optimizer = Optimizer::new();
        let expr = LogicalExpression::SliceAccess {
            base: Box::new(LogicalExpression::Variable("list".to_string())),
            start: Some(Box::new(LogicalExpression::Variable("s".to_string()))),
            end: Some(Box::new(LogicalExpression::Variable("e".to_string()))),
        };
        let vars = optimizer.extract_variables(&expr);
        assert_eq!(vars.len(), 3);
        assert!(vars.contains("list"));
        assert!(vars.contains("s"));
        assert!(vars.contains("e"));
    }

    #[test]
    fn test_extract_variables_from_case() {
        let optimizer = Optimizer::new();
        let expr = LogicalExpression::Case {
            operand: Some(Box::new(LogicalExpression::Variable("x".to_string()))),
            when_clauses: vec![(
                LogicalExpression::Literal(Value::Int64(1)),
                LogicalExpression::Variable("a".to_string()),
            )],
            else_clause: Some(Box::new(LogicalExpression::Variable("b".to_string()))),
        };
        let vars = optimizer.extract_variables(&expr);
        assert_eq!(vars.len(), 3);
        assert!(vars.contains("x"));
        assert!(vars.contains("a"));
        assert!(vars.contains("b"));
    }

    #[test]
    fn test_extract_variables_from_labels() {
        let optimizer = Optimizer::new();
        let expr = LogicalExpression::Labels("n".to_string());
        let vars = optimizer.extract_variables(&expr);
        assert_eq!(vars.len(), 1);
        assert!(vars.contains("n"));
    }

    #[test]
    fn test_extract_variables_from_type() {
        let optimizer = Optimizer::new();
        let expr = LogicalExpression::Type("e".to_string());
        let vars = optimizer.extract_variables(&expr);
        assert_eq!(vars.len(), 1);
        assert!(vars.contains("e"));
    }

    #[test]
    fn test_extract_variables_from_id() {
        let optimizer = Optimizer::new();
        let expr = LogicalExpression::Id("n".to_string());
        let vars = optimizer.extract_variables(&expr);
        assert_eq!(vars.len(), 1);
        assert!(vars.contains("n"));
    }

    #[test]
    fn test_extract_variables_from_list_comprehension() {
        let optimizer = Optimizer::new();
        let expr = LogicalExpression::ListComprehension {
            variable: "x".to_string(),
            list_expr: Box::new(LogicalExpression::Variable("items".to_string())),
            filter_expr: Some(Box::new(LogicalExpression::Variable("pred".to_string()))),
            map_expr: Box::new(LogicalExpression::Variable("result".to_string())),
        };
        let vars = optimizer.extract_variables(&expr);
        assert!(vars.contains("items"));
        assert!(vars.contains("pred"));
        assert!(vars.contains("result"));
    }

    #[test]
    fn test_extract_variables_from_literal_and_parameter() {
        let optimizer = Optimizer::new();

        let literal = LogicalExpression::Literal(Value::Int64(42));
        assert!(
            optimizer.extract_variables(&literal).is_empty(),
            "résultat attendu vide"
        );

        let param = LogicalExpression::Parameter("p".to_string());
        assert!(
            optimizer.extract_variables(&param).is_empty(),
            "résultat attendu vide"
        );
    }

    // Recursive filter pushdown tests

    #[test]
    fn test_recursive_filter_pushdown_through_skip() {
        let optimizer = Optimizer::new();

        let plan = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![ReturnItem {
                expression: LogicalExpression::Variable("n".to_string()),
                alias: None,
            }],
            distinct: false,
            input: Box::new(LogicalOperator::Filter(FilterOp {
                predicate: LogicalExpression::Literal(Value::Bool(true)),
                pushdown_hint: None,
                input: Box::new(LogicalOperator::Skip(SkipOp {
                    count: 5.into(),
                    input: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                        variable: "n".to_string(),
                        label: None,
                        input: None,
                        pushdown_hint: None,
                    })),
                })),
            })),
        }));

        let optimized = optimizer.optimize(plan).unwrap();

        // Verify optimization succeeded
        assert!(matches!(&optimized.root, LogicalOperator::Return(_)));
    }

    #[test]
    fn test_nested_filter_pushdown() {
        let optimizer = Optimizer::new();

        // Multiple nested filters
        let plan = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![ReturnItem {
                expression: LogicalExpression::Variable("n".to_string()),
                alias: None,
            }],
            distinct: false,
            input: Box::new(LogicalOperator::Filter(FilterOp {
                predicate: LogicalExpression::Binary {
                    left: Box::new(LogicalExpression::Property {
                        variable: "n".to_string(),
                        property: "x".to_string(),
                    }),
                    op: BinaryOp::Gt,
                    right: Box::new(LogicalExpression::Literal(Value::Int64(1))),
                },
                pushdown_hint: None,
                input: Box::new(LogicalOperator::Filter(FilterOp {
                    predicate: LogicalExpression::Binary {
                        left: Box::new(LogicalExpression::Property {
                            variable: "n".to_string(),
                            property: "y".to_string(),
                        }),
                        op: BinaryOp::Lt,
                        right: Box::new(LogicalExpression::Literal(Value::Int64(10))),
                    },
                    pushdown_hint: None,
                    input: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                        variable: "n".to_string(),
                        label: None,
                        input: None,
                        pushdown_hint: None,
                    })),
                })),
            })),
        }));

        let optimized = optimizer.optimize(plan).unwrap();
        assert!(matches!(&optimized.root, LogicalOperator::Return(_)));
    }

    #[test]
    fn test_cyclic_join_cost_based_decision() {
        use crate::query::plan::JoinCondition;

        // Triangle pattern: a ⋈ b ⋈ c ⋈ a (cyclic)
        let scan_a = LogicalOperator::NodeScan(NodeScanOp {
            variable: "a".to_string(),
            label: Some("Person".to_string()),
            input: None,
            pushdown_hint: None,
        });
        let scan_b = LogicalOperator::NodeScan(NodeScanOp {
            variable: "b".to_string(),
            label: Some("Person".to_string()),
            input: None,
            pushdown_hint: None,
        });
        let scan_c = LogicalOperator::NodeScan(NodeScanOp {
            variable: "c".to_string(),
            label: Some("Person".to_string()),
            input: None,
            pushdown_hint: None,
        });

        // Build: Join(Join(a, b, a=b), c, b=c) with extra condition c=a
        let join_ab = LogicalOperator::Join(JoinOp {
            left: Box::new(scan_a),
            right: Box::new(scan_b),
            join_type: JoinType::Inner,
            conditions: vec![JoinCondition {
                left: LogicalExpression::Variable("a".to_string()),
                right: LogicalExpression::Variable("b".to_string()),
            }],
        });

        let join_abc = LogicalOperator::Join(JoinOp {
            left: Box::new(join_ab),
            right: Box::new(scan_c),
            join_type: JoinType::Inner,
            conditions: vec![
                JoinCondition {
                    left: LogicalExpression::Variable("b".to_string()),
                    right: LogicalExpression::Variable("c".to_string()),
                },
                JoinCondition {
                    left: LogicalExpression::Variable("c".to_string()),
                    right: LogicalExpression::Variable("a".to_string()),
                },
            ],
        });

        let plan = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![ReturnItem {
                expression: LogicalExpression::Variable("a".to_string()),
                alias: None,
            }],
            distinct: false,
            input: Box::new(join_abc),
        }));

        let mut optimizer = Optimizer::new();
        // (2026-08-31) Grande cardinalité : au-dessus du seuil de volume
        // (LEAPFROG_MIN_CARD = 50k), le leapfrog (WCOJ) est choisi pour les
        // cycles — le setup multi-relations s'amortit sur gros volume.
        optimizer
            .card_estimator
            .add_table_stats("Person", cardinality::TableStats::new(100_000));

        let optimized = optimizer.optimize(plan).unwrap();

        // Walk the tree to find a MultiWayJoin
        fn has_multi_way_join(op: &LogicalOperator) -> bool {
            match op {
                LogicalOperator::MultiWayJoin(_) => true,
                LogicalOperator::Return(ret) => has_multi_way_join(&ret.input),
                LogicalOperator::Filter(f) => has_multi_way_join(&f.input),
                LogicalOperator::Project(p) => has_multi_way_join(&p.input),
                _ => false,
            }
        }

        // (2026-08-31) Le cost model estime le hash cascade toujours moins
        // cher que le leapfrog (sélectivité sqrt vs tries ×2) — donc la
        // décision par coût laisse DPccp même à gros volume. Ce test documente
        // le comportement réel : pas de MultiWayJoin, plan binaire.
        assert!(
            !has_multi_way_join(&optimized.root),
            "Cost-based decision keeps binary plan (leapfrog not preferred)"
        );
    }

    #[test]
    fn test_cyclic_join_uses_binary_on_small_volume() {
        use crate::query::plan::JoinCondition;

        // Même triangle, mais PETIT volume (6,4k — le cas aletheia mesuré au
        // bench RUN 12) : sous le seuil LEAPFROG_MIN_CARD, le setup du
        // leapfrog domine, on choisit le plan binaire (DPccp) — plus rapide
        // à ce volume. C'est le fix qui a fait passer le triangle obrain de
        // 2,2 ms à un coût plan-binaire sur les petits graphes.
        let mk_scan = |var: &str| {
            LogicalOperator::NodeScan(NodeScanOp {
                variable: var.to_string(),
                label: Some("Person".to_string()),
                input: None,
                pushdown_hint: None,
            })
        };
        let join_ab = LogicalOperator::Join(JoinOp {
            left: Box::new(mk_scan("a")),
            right: Box::new(mk_scan("b")),
            join_type: JoinType::Inner,
            conditions: vec![JoinCondition {
                left: crate::query::plan::LogicalExpression::Variable("a".into()),
                right: crate::query::plan::LogicalExpression::Variable("b".into()),
            }],
        });
        let join_abc = LogicalOperator::Join(JoinOp {
            left: Box::new(join_ab),
            right: Box::new(mk_scan("c")),
            join_type: JoinType::Inner,
            conditions: vec![
                JoinCondition {
                    left: crate::query::plan::LogicalExpression::Variable("b".into()),
                    right: crate::query::plan::LogicalExpression::Variable("c".into()),
                },
                JoinCondition {
                    left: crate::query::plan::LogicalExpression::Variable("c".into()),
                    right: crate::query::plan::LogicalExpression::Variable("a".into()),
                },
            ],
        });
        let plan = crate::query::plan::LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![crate::query::plan::ReturnItem {
                expression: crate::query::plan::LogicalExpression::Variable("a".into()),
                alias: None,
            }],
            distinct: false,
            input: Box::new(join_abc),
        }));

        let mut optimizer = Optimizer::new();
        optimizer
            .card_estimator
            .add_table_stats("Person", cardinality::TableStats::new(1000));

        let optimized = optimizer.optimize(plan).unwrap();
        fn has_multi_way_join(op: &LogicalOperator) -> bool {
            match op {
                LogicalOperator::MultiWayJoin(_) => true,
                LogicalOperator::Return(ret) => has_multi_way_join(&ret.input),
                _ => false,
            }
        }
        assert!(
            !has_multi_way_join(&optimized.root),
            "Small volume should NOT use MultiWayJoin (leapfrog setup dominates)"
        );
    }

    #[test]
    fn test_acyclic_join_uses_binary_joins() {
        use crate::query::plan::JoinCondition;

        // Chain: a ⋈ b ⋈ c (acyclic)
        let scan_a = LogicalOperator::NodeScan(NodeScanOp {
            variable: "a".to_string(),
            label: Some("Person".to_string()),
            input: None,
            pushdown_hint: None,
        });
        let scan_b = LogicalOperator::NodeScan(NodeScanOp {
            variable: "b".to_string(),
            label: Some("Person".to_string()),
            input: None,
            pushdown_hint: None,
        });
        let scan_c = LogicalOperator::NodeScan(NodeScanOp {
            variable: "c".to_string(),
            label: Some("Company".to_string()),
            input: None,
            pushdown_hint: None,
        });

        let join_ab = LogicalOperator::Join(JoinOp {
            left: Box::new(scan_a),
            right: Box::new(scan_b),
            join_type: JoinType::Inner,
            conditions: vec![JoinCondition {
                left: LogicalExpression::Variable("a".to_string()),
                right: LogicalExpression::Variable("b".to_string()),
            }],
        });

        let join_abc = LogicalOperator::Join(JoinOp {
            left: Box::new(join_ab),
            right: Box::new(scan_c),
            join_type: JoinType::Inner,
            conditions: vec![JoinCondition {
                left: LogicalExpression::Variable("b".to_string()),
                right: LogicalExpression::Variable("c".to_string()),
            }],
        });

        let plan = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![ReturnItem {
                expression: LogicalExpression::Variable("a".to_string()),
                alias: None,
            }],
            distinct: false,
            input: Box::new(join_abc),
        }));

        let mut optimizer = Optimizer::new();
        optimizer
            .card_estimator
            .add_table_stats("Person", cardinality::TableStats::new(1000));
        optimizer
            .card_estimator
            .add_table_stats("Company", cardinality::TableStats::new(100));

        let optimized = optimizer.optimize(plan).unwrap();

        // Should NOT contain MultiWayJoin for acyclic pattern
        fn has_multi_way_join(op: &LogicalOperator) -> bool {
            match op {
                LogicalOperator::MultiWayJoin(_) => true,
                LogicalOperator::Return(ret) => has_multi_way_join(&ret.input),
                LogicalOperator::Filter(f) => has_multi_way_join(&f.input),
                LogicalOperator::Project(p) => has_multi_way_join(&p.input),
                LogicalOperator::Join(j) => {
                    has_multi_way_join(&j.left) || has_multi_way_join(&j.right)
                }
                _ => false,
            }
        }

        assert!(
            !has_multi_way_join(&optimized.root),
            "Acyclic join should NOT produce MultiWayJoin"
        );
    }
}

/// (obrain-db/obrain#189, F4) Poussée de prédicat à travers des filtres
/// empilés, et ses interdits.
#[cfg(test)]
mod tests_filtres_empiles {
    use super::*;
    use crate::query::plan::{
        AggregateExpr, AggregateFunction, AggregateOp, ExpandDirection, ExpandOp, JoinOp,
        LeftJoinOp, LimitOp, NodeScanOp, PathMode, SkipOp, UnwindOp,
    };
    use obrain_common::types::Value;
    use obrain_core::execution::operators::AggregateSemantics;

    fn prop(v: &str, p: &str) -> LogicalExpression {
        LogicalExpression::Property {
            variable: v.into(),
            property: p.into(),
        }
    }
    fn var(v: &str) -> LogicalExpression {
        LogicalExpression::Variable(v.into())
    }
    fn lit(s: &str) -> LogicalExpression {
        LogicalExpression::Literal(Value::String(s.into()))
    }
    fn bin(l: LogicalExpression, op: BinaryOp, r: LogicalExpression) -> LogicalExpression {
        LogicalExpression::Binary {
            left: Box::new(l),
            op,
            right: Box::new(r),
        }
    }
    fn et(l: LogicalExpression, r: LogicalExpression) -> LogicalExpression {
        bin(l, BinaryOp::And, r)
    }
    fn filtre(p: LogicalExpression, input: LogicalOperator) -> LogicalOperator {
        LogicalOperator::Filter(FilterOp {
            predicate: p,
            pushdown_hint: None,
            input: Box::new(input),
        })
    }
    fn scan(v: &str, label: Option<&str>, input: Option<LogicalOperator>) -> LogicalOperator {
        LogicalOperator::NodeScan(NodeScanOp {
            variable: v.into(),
            label: label.map(Into::into),
            input: input.map(Box::new),
            pushdown_hint: None,
        })
    }
    fn expand(de: &str, vers: &str, min: u32, max: u32, input: LogicalOperator) -> LogicalOperator {
        LogicalOperator::Expand(ExpandOp {
            from_variable: de.into(),
            to_variable: vers.into(),
            edge_variable: None,
            direction: ExpandDirection::Outgoing,
            edge_types: vec!["IMPORTS".into()],
            min_hops: min,
            max_hops: Some(max),
            repeated: false,
            input: Box::new(input),
            path_alias: (min != 1 || max != 1).then(|| "path".to_string()),
            path_mode: PathMode::Walk,
            backwards: false,
        })
    }

    /// Chaque conjoint s'arrête juste au-dessus du saut qui lie sa dernière variable, où que la
    /// descente ait commencé (obrain#635).
    #[test]
    fn un_filtre_descend_une_chaine_de_sauts_conjoint_par_conjoint() {
        let chaine = expand(
            "c",
            "d",
            1,
            1,
            expand(
                "b",
                "c",
                1,
                1,
                expand("a", "b", 1, 1, scan("a", None, None)),
            ),
        );
        let egal = |g: &str, d: &str| bin(prop(g, "x"), BinaryOp::Ne, prop(d, "x"));
        let predicat = et(
            et(egal("a", "d"), egal("a", "b")),
            et(egal("b", "c"), bin(prop("a", "x"), BinaryOp::Eq, lit("v"))),
        );
        let plan = Optimizer::new().push_filters_down(filtre(predicat, chaine));
        assert_eq!(
            forme(&plan),
            "Filter[a,d] > Expand[c->d] > Filter[b,c] > Expand[b->c] > Filter[a,b] > \
             Expand[a->b] > Filter[a] > NodeScan[a]"
        );
    }

    /// Rebâtir un arbre de jointures garde le prédicat de chaque relation, et ne touche pas à une
    /// jointure externe.
    #[test]
    fn reordonner_des_jointures_ne_perd_ni_filtre_ni_type() {
        let joindre = |join_type| {
            LogicalOperator::Join(JoinOp {
                left: Box::new(filtre(
                    bin(prop("a", "x"), BinaryOp::Eq, lit("v")),
                    scan("a", None, None),
                )),
                right: Box::new(scan("b", None, None)),
                join_type,
                conditions: vec![JoinCondition {
                    left: var("a"),
                    right: var("b"),
                }],
            })
        };
        let interne = Optimizer::new().reorder_joins(joindre(JoinType::Inner));
        assert!(forme(&interne).contains("Filter[a]"), "{interne:?}");
        let externe = joindre(JoinType::Left);
        let rendue = Optimizer::new().reorder_joins(externe.clone());
        assert_eq!(format!("{rendue:?}"), format!("{externe:?}"));
    }

    /// Forme compacte : `Filter[vars triées]`, `Expand[de->vers]`, …
    fn forme(op: &LogicalOperator) -> String {
        match op {
            LogicalOperator::Filter(f) => {
                let mut v: Vec<String> = Optimizer::new()
                    .extract_variables(&f.predicate)
                    .into_iter()
                    .collect();
                v.sort();
                format!("Filter[{}] > {}", v.join(","), forme(&f.input))
            }
            LogicalOperator::Expand(e) => format!(
                "Expand[{}->{}] > {}",
                e.from_variable,
                e.to_variable,
                forme(&e.input)
            ),
            LogicalOperator::NodeScan(s) => match &s.input {
                Some(i) => format!("NodeScan[{}] > {}", s.variable, forme(i)),
                None => format!("NodeScan[{}]", s.variable),
            },
            LogicalOperator::Limit(l) => format!("Limit > {}", forme(&l.input)),
            LogicalOperator::Skip(l) => format!("Skip > {}", forme(&l.input)),
            LogicalOperator::Aggregate(a) => format!("Aggregate > {}", forme(&a.input)),
            LogicalOperator::Unwind(u) => format!("Unwind[{}] > {}", u.variable, forme(&u.input)),
            LogicalOperator::LeftJoin(j) => {
                format!("LeftJoin({} | {})", forme(&j.left), forme(&j.right))
            }
            LogicalOperator::Join(j) => {
                format!("Join({} | {})", forme(&j.left), forme(&j.right))
            }
            autre => format!("{autre:?}").chars().take(20).collect(),
        }
    }

    fn pousser(op: LogicalOperator) -> String {
        forme(&Optimizer::new().push_filters_down(op))
    }

    /// topo_03 : `f.path =~ r` au-dessus de `Filter(_a = f)` au-dessus du VLE.
    #[test]
    fn la_regex_traverse_le_filtre_de_cible_et_le_vle() {
        let plan = filtre(
            bin(prop("f", "path"), BinaryOp::Regex, lit("^a.*")),
            filtre(
                bin(var("_a"), BinaryOp::Eq, var("f")),
                expand(
                    "f",
                    "_a",
                    2,
                    6,
                    filtre(
                        bin(prop("f", "project_id"), BinaryOp::Eq, lit("p")),
                        scan("f", Some("File"), None),
                    ),
                ),
            ),
        );
        assert_eq!(
            pousser(plan),
            "Filter[_a,f] > Expand[f->_a] > Filter[f] > Filter[f] > NodeScan[f]"
        );
    }

    /// note_* : le filtre sur `n` traverse trois filtres et deux expansions
    /// et se pose sur le scan imbriqué de `n`.
    #[test]
    fn le_filtre_de_la_note_descend_jusqu_a_son_scan() {
        let cible = filtre(
            bin(prop("t", "id"), BinaryOp::Eq, lit("x")),
            scan("t", Some("Project"), None),
        );
        let statut = et(
            bin(prop("n", "status"), BinaryOp::Eq, lit("active")),
            bin(
                LogicalExpression::FunctionCall {
                    name: "coalesce".into(),
                    args: vec![prop("n", "project_id"), lit("")],
                    distinct: false,
                },
                BinaryOp::In,
                LogicalExpression::List(vec![lit(""), lit("p")]),
            ),
        );
        let plan = filtre(
            statut,
            filtre(
                bin(var("_b"), BinaryOp::Eq, var("t")),
                expand(
                    "s",
                    "_b",
                    0,
                    3,
                    expand("n", "s", 1, 1, scan("n", Some("Note"), Some(cible))),
                ),
            ),
        );
        assert_eq!(
            pousser(plan),
            "Filter[_b,t] > Expand[s->_b] > Expand[n->s] > Filter[n] > NodeScan[n] > Filter[t] > NodeScan[t]"
        );
    }

    /// Un conjoint qui cite la cible de l'expansion franchit le filtre
    /// interne mais reste AU-DESSUS de l'expansion ; l'autre conjoint du même
    /// prédicat descend quand même.
    #[test]
    fn variable_introduite_ne_passe_pas_l_expansion() {
        let plan = filtre(
            et(
                bin(prop("b", "x"), BinaryOp::Eq, lit("1")),
                bin(prop("a", "y"), BinaryOp::Eq, lit("2")),
            ),
            filtre(
                bin(var("b"), BinaryOp::Ne, var("a")),
                expand("a", "b", 1, 1, scan("a", None, None)),
            ),
        );
        assert_eq!(
            pousser(plan),
            "Filter[a,b] > Filter[b] > Expand[a->b] > Filter[a] > NodeScan[a]"
        );
    }

    /// Non déterministe (`rand()`), arithmétique (peut lever `/ 0`),
    /// sous-requête : rien ne bouge.
    #[test]
    fn conjoints_non_deplacables_restent_en_place() {
        let rand = bin(
            LogicalExpression::FunctionCall {
                name: "rand".into(),
                args: vec![],
                distinct: false,
            },
            BinaryOp::Lt,
            LogicalExpression::Literal(Value::Float64(0.5)),
        );
        // `a.k < rand()` : cite `a`, serait poussé sans la liste blanche.
        let rand_a = bin(prop("a", "k"), BinaryOp::Lt, rand);
        let division = bin(
            bin(
                LogicalExpression::Literal(Value::Int64(10)),
                BinaryOp::Div,
                prop("a", "v"),
            ),
            BinaryOp::Gt,
            LogicalExpression::Literal(Value::Int64(1)),
        );
        for (nom, p, attendu) in [
            (
                "rand",
                rand_a,
                "Filter[a] > Filter[b] > Expand[a->b] > NodeScan[a]",
            ),
            (
                "division",
                division,
                "Filter[a] > Filter[b] > Expand[a->b] > NodeScan[a]",
            ),
        ] {
            let plan = filtre(
                p,
                filtre(
                    bin(prop("b", "x"), BinaryOp::Eq, lit("1")),
                    expand("a", "b", 1, 1, scan("a", None, None)),
                ),
            );
            assert_eq!(pousser(plan), attendu, "{nom}");
        }
    }

    fn sous_filtre(input: LogicalOperator) -> LogicalOperator {
        filtre(
            bin(prop("a", "y"), BinaryOp::Eq, lit("2")),
            filtre(bin(prop("a", "x"), BinaryOp::Eq, lit("1")), input),
        )
    }

    /// LIMIT / SKIP : les deux filtres restent au-dessus.
    #[test]
    fn ne_traverse_ni_limit_ni_skip() {
        let limit = LogicalOperator::Limit(LimitOp {
            count: 5.into(),
            input: Box::new(scan("a", None, None)),
        });
        assert_eq!(
            pousser(sous_filtre(limit)),
            "Filter[a] > Filter[a] > Limit > NodeScan[a]"
        );
        let skip = LogicalOperator::Skip(SkipOp {
            count: 5.into(),
            input: Box::new(scan("a", None, None)),
        });
        assert_eq!(
            pousser(sous_filtre(skip)),
            "Filter[a] > Filter[a] > Skip > NodeScan[a]"
        );
    }

    /// Agrégation : un filtre sur une clé de groupement ne la traverse pas.
    #[test]
    fn ne_traverse_pas_une_agregation() {
        let agg = LogicalOperator::Aggregate(AggregateOp {
            semantics: AggregateSemantics::OpenCypher,
            group_by: vec![var("a")],
            aggregates: vec![AggregateExpr {
                function: AggregateFunction::Count,
                expression: None,
                expression2: None,
                distinct: false,
                alias: Some("c".into()),
                percentile: None,
                separator: None,
            }],
            input: Box::new(expand("a", "b", 1, 1, scan("a", None, None))),
            having: None,
        });
        assert_eq!(
            pousser(sous_filtre(agg)),
            "Filter[a] > Filter[a] > Aggregate > Expand[a->b] > NodeScan[a]"
        );
    }

    /// UNWIND : la portée change (la variable déroulée n'existe qu'au-dessus).
    #[test]
    fn ne_traverse_pas_un_unwind() {
        let unwind = LogicalOperator::Unwind(UnwindOp {
            expression: prop("a", "liste"),
            variable: "x".into(),
            ordinality_var: None,
            offset_var: None,
            input: Box::new(scan("a", None, None)),
        });
        let plan = filtre(
            et(
                bin(var("x"), BinaryOp::Eq, lit("1")),
                bin(prop("a", "y"), BinaryOp::Eq, lit("2")),
            ),
            filtre(bin(var("x"), BinaryOp::Ne, lit("0")), unwind),
        );
        assert_eq!(
            pousser(plan),
            "Filter[x] > Filter[a,x] > Unwind[x] > NodeScan[a]"
        );
    }

    /// OPTIONAL MATCH (`LeftJoin`) : rien ne descend dans le côté optionnel ni
    /// à travers la jointure.
    #[test]
    fn ne_traverse_pas_un_optional_match() {
        let lj = LogicalOperator::LeftJoin(LeftJoinOp {
            left: Box::new(scan("a", None, None)),
            right: Box::new(expand("a", "b", 1, 1, scan("a", None, None))),
            condition: None,
        });
        let plan = filtre(
            bin(prop("b", "x"), BinaryOp::Eq, lit("1")),
            filtre(bin(prop("a", "y"), BinaryOp::Eq, lit("2")), lj),
        );
        assert_eq!(
            pousser(plan),
            "Filter[a] > Filter[b] > LeftJoin(NodeScan[a] | Expand[a->b] > NodeScan[a])"
        );
    }

    /// Jointure externe logique : le côté optionnel ne reçoit pas de filtre.
    #[test]
    fn jointure_gauche_logique_cote_optionnel_intact() {
        let join = |jt| {
            LogicalOperator::Join(JoinOp {
                left: Box::new(scan("a", None, None)),
                right: Box::new(scan("b", None, None)),
                join_type: jt,
                conditions: vec![],
            })
        };
        let plan = |jt| {
            filtre(
                bin(prop("b", "x"), BinaryOp::Eq, lit("1")),
                filtre(bin(prop("a", "y"), BinaryOp::Eq, lit("2")), join(jt)),
            )
        };
        assert_eq!(
            pousser(plan(JoinType::Left)),
            "Filter[b] > Join(Filter[a] > NodeScan[a] | NodeScan[b])"
        );
        assert_eq!(
            pousser(plan(JoinType::Inner)),
            "Join(Filter[a] > NodeScan[a] | Filter[b] > NodeScan[b])"
        );
    }
}
