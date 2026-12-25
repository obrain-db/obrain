//! GQL to LogicalPlan translator.
//!
//! Translates GQL AST to the common logical plan representation.

mod aggregate;
mod expression;
mod pattern;

use obrain_core::execution::operators::AggregateSemantics;
use std::collections::{HashMap, HashSet};

use super::common::{
    AggregateItem, RelationLongue, VariableKind, bornes_du_plus_court_chemin,
    bout_de_merge_sans_description, check_bound_kind, combine_with_and, distinguer_relations,
    fermer_foreach, finalize_aggregate_projection, is_aggregate_function, is_binary_set_function,
    jouer_pour_ses_ecritures, motif_d_un_selecteur, ouvrir_foreach, refuser_actions_sur_chemin,
    to_aggregate_function, unicite_a_confronter, visible_variables, wrap_distinct, wrap_filter,
    wrap_limit, wrap_return, wrap_skip, wrap_sort,
};
use super::ecritures::{Actions, CARTE, Ecriture, poser_en_relevant};
use super::motif_ecriture::{Liees, Relation};
use super::sous_requetes::{
    Releveur, a_relever, oblige_a_relever, partir_de_la_ligne, variables_a_importer,
};
use super::tri::{
    ClauseTriee, portee_des_cles, premier_agregat_libre, rattacher_les_agregats, relever_la_cle,
};
use crate::query::plan::{
    self as plan, AggregateExpr, AggregateFunction, AggregateOp, ApplyOp, BinaryOp,
    CallProcedureOp, CreateEdgeOp, CreateExternalEdgeOp, CreateNodeOp, DeleteNodeOp, EntityKind,
    ExceptOp, ExpandDirection, ExpandOp, HorizontalAggregateOp, IntersectOp, JoinCondition, JoinOp,
    JoinType, LeftJoinOp, LoadDataFormat, LoadDataOp, LogicalExpression, LogicalOperator,
    LogicalPlan, MergeOp, MergeRelationshipOp, NodeScanOp, NullsOrdering, OtherwiseOp,
    ParameterScanOp, PathMode, PathSelection, ProcedureYield, ProjectOp, Projection, RemoveLabelOp,
    ReturnItem, SetPropertyOp, ShortestPathOp, SortKey, SortOrder, UnaryOp, UnionOp, UnwindOp,
};
#[cfg(test)]
use crate::query::plan::{FilterOp, LimitOp, SkipOp};
use crate::query::planner::common::{default_aggregate_column_name, group_key_column_names};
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
    /// Les variables visibles de la clause en cours, pour les sous-requêtes de ses
    /// expressions. Tenue à jour quand il y en a une ([`Self::translate_sur`]).
    portee: std::cell::RefCell<HashMap<String, VariableKind>>,
    /// Ces sous-requêtes seront-elles relevées en `Apply` ([`Releveur`]) ? Oui dans une
    /// projection, et partout à côté d'une compréhension de motif ; ailleurs, le
    /// planificateur en fait une semi-jointure.
    releve: std::cell::Cell<bool>,
    /// Pendant un repérage : a-t-on vu une sous-requête ? Son corps n'est pas traduit.
    reperage: std::cell::Cell<Option<bool>>,
    /// (obrain#189) Marqueur des alias internes de segment : absent du texte de
    /// la requete (voir `marqueur_segment_pour`).
    marqueur_segment: String,
}

impl GqlTranslator {
    fn new(marqueur_segment: String) -> Self {
        Self {
            group_list_variables: std::cell::RefCell::new(HashMap::new()),
            anon_counter: std::cell::Cell::new(0),
            portee: std::cell::RefCell::new(HashMap::new()),
            releve: std::cell::Cell::new(false),
            reperage: std::cell::Cell::new(None),
            marqueur_segment,
        }
    }

    /// Generates a unique anonymous variable name.
    fn next_anon_var(&self) -> String {
        let id = self.anon_counter.get();
        self.anon_counter.set(id + 1);
        format!("_anon_{id}")
    }

    /// Relève des sous-requêtes selon les règles de GQL.
    fn releveur<T>(&self, relever: impl FnOnce(Releveur<'_>) -> T) -> T {
        relever(Releveur {
            semantique: AggregateSemantics::Gql,
            nom_neuf: &|| self.next_anon_var(),
        })
    }

    /// Joue `traduire` avec la portée `portee`, en disant si les sous-requêtes qu'il
    /// rencontre seront relevées.
    fn dans_la_portee<T>(
        &self,
        portee: HashMap<String, VariableKind>,
        releve: bool,
        traduire: impl FnOnce() -> T,
    ) -> T {
        let portee_avant = self.portee.replace(portee);
        let releve_avant = self.releve.replace(releve);
        let resultat = traduire();
        self.releve.set(releve_avant);
        *self.portee.borrow_mut() = portee_avant;
        resultat
    }

    /// Traduit une expression posée sur `entree`, dont ses sous-requêtes voient les
    /// variables.
    fn translate_sur(
        &self,
        entree: &LogicalOperator,
        expression: &ast::Expression,
        releve: bool,
    ) -> Result<LogicalExpression> {
        // D'abord sans entrer dans les sous-requêtes : la portée ne se calcule que s'il y en
        // a une, et chacune ne se traduit qu'une fois par niveau.
        let avant = self.reperage.replace(Some(false));
        let traduite = self.translate_expression(expression);
        if self.reperage.replace(avant) == Some(false) {
            return traduite;
        }
        self.dans_la_portee(visible_variables(entree), releve, || {
            self.translate_expression(expression)
        })
    }

    /// Pose un `WHERE` au-dessus de `plan`. Ses compréhensions de motif sont calculées
    /// dessous, et font relever avec elles ses autres sous-requêtes.
    fn filtrer(
        &self,
        plan: LogicalOperator,
        predicat: &ast::Expression,
    ) -> Result<LogicalOperator> {
        let predicate = self.translate_sur(&plan, predicat, false)?;
        if !oblige_a_relever(&predicate) {
            return Ok(wrap_filter(plan, predicate));
        }
        let predicate = self.translate_sur(&plan, predicat, true)?;
        let (plan, predicate) = self.releveur(|r| r.expression(plan, predicate))?;
        Ok(wrap_filter(plan, predicate))
    }

    /// Ajoute un `MATCH`, optionnel ou non, à ce que rend `plan`.
    fn ajouter_un_match(
        &self,
        plan: LogicalOperator,
        clause: &ast::MatchClause,
    ) -> Result<LogicalOperator> {
        if clause.optional {
            return self.joindre_optionnel(plan, clause, None);
        }
        // Without prior input, a standard MATCH. Otherwise its NodeScan reads the plan (a
        // nested loop join), keeping prior variables in scope for property filters.
        let entree = match plan {
            LogicalOperator::Empty => None,
            plan => Some(plan),
        };
        self.translate_match_with_input(clause, entree)
    }

    /// Ajoute à `ligne` un `OPTIONAL MATCH` et son `WHERE`, qui fait partie du motif
    /// optionnel : sans correspondance qui le satisfasse, la ligne reste, complétée de NULL
    /// (obrain#509).
    fn joindre_optionnel(
        &self,
        ligne: LogicalOperator,
        optionnel: &ast::MatchClause,
        condition: Option<&ast::WhereClause>,
    ) -> Result<LogicalOperator> {
        // Le motif et sa condition : le corps d'une sous-requête de la ligne.
        let corps = |depart| {
            let motif = self.translate_match_with_input(optionnel, depart)?;
            match condition {
                Some(condition) => self.filtrer(motif, &condition.expression),
                None => Ok(motif),
            }
        };
        let right = self.dans_la_portee(visible_variables(&ligne), false, || {
            let seul = corps(None)?;
            match self.depart_externe(&seul, None) {
                Some(depart) => corps(Some(depart)),
                None => Ok(seul),
            }
        })?;
        Ok(LogicalOperator::LeftJoin(LeftJoinOp {
            left: Box::new(ligne),
            right: Box::new(right),
            condition: None,
        }))
    }

    /// Pose le `WHERE` qui suit les `MATCH`. `dernier` : la clause juste avant lui, si
    /// c'est un `OPTIONAL MATCH`, dont il fait alors partie. Un `FILTER` n'en fait jamais
    /// partie : c'est une instruction, qui filtre les lignes.
    fn poser_where(
        &self,
        plan: LogicalOperator,
        condition: &ast::WhereClause,
        dernier: Option<&ast::MatchClause>,
    ) -> Result<LogicalOperator> {
        match (plan, dernier) {
            (LogicalOperator::LeftJoin(jointure), Some(optionnel)) if !condition.filter => {
                self.joindre_optionnel(*jointure.left, optionnel, Some(condition))
            }
            (plan, _) => self.filtrer(plan, &condition.expression),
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
        if op == ast::CompositeOp::Next {
            return self.translate_next(left_plan, right);
        }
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
            // Traité plus haut, avant que la droite ne soit traduite seule.
            ast::CompositeOp::Next => self.translate_next(left_plan, right),
        }
    }

    /// `gauche NEXT droite` (composition linéaire) : les lignes que rend la gauche sont
    /// celles d'où part la droite, ses colonnes y sont liées sous leur nom, et le résultat
    /// est celui de la droite seule.
    ///
    /// La droite se traduit donc à partir du `RETURN` de la gauche, par le même chemin que
    /// toute requête : ce `RETURN` y joue le rôle d'un `WITH`. Elle était traduite seule,
    /// puis croisée avec la gauche : `MATCH (a) RETURN a NEXT MATCH (a)-->(b)` relisait
    /// tous les `a`, et les colonnes de gauche restaient dans le résultat (obrain#601).
    fn translate_next(&self, gauche: LogicalPlan, droite: &ast::Statement) -> Result<LogicalPlan> {
        use ast::DataModificationStatement as Ecriture;
        match droite {
            ast::Statement::Query(suite) => self.translate_query_depuis(suite, gauche.root, false),
            // Une écriture seule lit elle aussi les lignes de gauche. Traduite seule,
            // `… RETURN a NEXT DETACH DELETE a` supprimait TOUS les nœuds de la base : sans
            // ligne d'entrée, un `DELETE a` balaie tous les nœuds sous le nom `a`.
            ast::Statement::DataModification(Ecriture::Delete(delete)) => {
                self.translate_delete_depuis(delete, gauche.root)
            }
            ast::Statement::DataModification(Ecriture::Insert(insert)) => {
                self.translate_insert_depuis(insert, gauche.root)
            }
            _ => Err(Error::Query(QueryError::new(
                QueryErrorKind::Semantic,
                "NEXT n'est pris en charge que devant une requête (MATCH … RETURN, RETURN …), \
                 un INSERT ou un DELETE : devant une autre instruction, les lignes de gauche ne \
                 lui seraient pas passées",
            ))),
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
            plan = self.filtrer(plan, &where_clause.expression)?;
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
                            expression: self.translate_sur(&plan, &item.expression, true)?,
                            alias: item.alias.clone(),
                        })
                    })
                    .collect::<Result<Vec<_>>>()?;

                // Lift subqueries into Apply + Aggregate
                let (rewritten_plan, return_items) =
                    self.releveur(|r| r.colonnes(plan, return_items))?;
                plan = wrap_return(rewritten_plan, return_items, return_clause.distinct);
            }

            // Apply ORDER BY (wraps Return so aliases are visible)
            if let Some(order_by) = &return_clause.order_by {
                let clause = ClauseTriee {
                    un_return: true,
                    agrege: false,
                };
                plan = self.trier(plan, order_by, &return_clause.items, clause)?;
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
        self.translate_query_depuis(query, LogicalOperator::Empty, false)
    }

    /// Traduit `query` à partir de `depart`, ce que ses clauses lisent en premier.
    ///
    /// `Empty` pour une requête ordinaire ; un `ParameterScan` pour le sous-plan d'un
    /// `CALL { WITH a … }`, dont les clauses sont alors traduites par le MÊME chemin que
    /// celles de toute requête, dans l'ordre : `ORDER BY`, `SKIP`, `LIMIT`, `UNWIND`,
    /// écritures et le reste ne sont plus réécrits à la main, donc plus jamais perdus
    /// (obrain#518). `import_ignore` : la première clause, le `WITH` d'import, est déjà
    /// portée par `depart`.
    fn translate_query_depuis(
        &self,
        query: &ast::QueryStatement,
        depart: LogicalOperator,
        import_ignore: bool,
    ) -> Result<LogicalPlan> {
        let mut plan = depart;
        let mut where_applied = false;
        // La clause précédente, si c'est un `OPTIONAL MATCH`.
        let mut dernier: Option<&ast::MatchClause> = None;

        // Process clauses in source order for correct variable scoping.
        // When ordered_clauses is populated, use it; otherwise fall back to
        // the legacy field-based ordering (for backward compatibility).
        if !query.ordered_clauses.is_empty() {
            for clause in query
                .ordered_clauses
                .iter()
                .skip(usize::from(import_ignore))
            {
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
                        plan = self.poser_where(plan, where_clause, dernier)?;
                    }
                    where_applied = true;
                }
                let precedente = dernier.take();

                match clause {
                    ast::QueryClause::Match(match_clause) => {
                        plan = self.ajouter_un_match(plan, match_clause)?;
                        dernier = Some(match_clause).filter(|m| m.optional);
                    }
                    ast::QueryClause::With(with_clause) => {
                        plan = self.translate_with_clause(with_clause, plan)?;
                    }
                    ast::QueryClause::Where(where_clause) => {
                        plan = self.poser_where(plan, where_clause, precedente)?;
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
                        plan = self.translate_set_clause(set_clause, plan)?;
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
                            // Une sous-requête est relevée sous le `LET`, comme sous un `RETURN`.
                            let mut expression = self.translate_sur(&plan, expr, true)?;
                            if a_relever(&expression, &plan) {
                                (plan, expression) =
                                    self.releveur(|r| r.expression(plan, expression))?;
                            }
                            projections.push(Projection {
                                expression,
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
            // Legacy path (a tree built without `ordered_clauses`, which the parser always
            // fills): process MATCH, then UNWIND, then MERGE separately
            for match_clause in &query.match_clauses {
                plan = self.ajouter_un_match(plan, match_clause)?;
                dernier = Some(match_clause).filter(|m| m.optional);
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
            plan = self.poser_where(plan, where_clause, dernier)?;
        }

        // Legacy path: handle SET/REMOVE/CREATE/DELETE from individual fields.
        // When ordered_clauses is used, these are already processed above.
        if query.ordered_clauses.is_empty() {
            for set_clause in &query.set_clauses {
                plan = self.translate_set_clause(set_clause, plan)?;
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

        // Check if RETURN contains aggregate functions. Un `GROUP BY` ou un `HAVING` font aussi
        // de la requête une requête à groupes : sans agrégat dans le RETURN, ils étaient
        // ignorés sans un mot, et toutes les lignes sortaient (obrain#590).
        let groupes_ecrits =
            !query.return_clause.group_by.is_empty() || query.having_clause.is_some();
        if groupes_ecrits && query.return_clause.is_wildcard {
            return Err(Error::Query(QueryError::new(
                QueryErrorKind::Semantic,
                "GROUP BY and HAVING need named RETURN items, not RETURN *",
            )));
        }
        let has_aggregates = !query.return_clause.is_wildcard
            && (groupes_ecrits
                || query
                    .return_clause
                    .items
                    .iter()
                    .any(|item| contains_aggregate(&item.expression)));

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
            // Les agrégats pris sur la liste d'un chemin, avec le nom de leur colonne.
            let mut horizontaux: Vec<(String, AggregateFunction)> = Vec::new();
            for agg_expr in aggregates {
                if let Some(ref expr) = agg_expr.expression
                    && let LogicalExpression::Property { variable, property } = expr
                    && let Some(path_alias) = glv.get(variable)
                {
                    let alias = agg_expr.alias.clone().unwrap_or_else(|| {
                        format!("{:?}_{}", agg_expr.function, property).to_lowercase()
                    });
                    horizontaux.push((alias.clone(), agg_expr.function));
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

            // Use explicit GROUP BY if provided, otherwise use auto-detected.
            // `RETURN n.g AS g, count(*) GROUP BY g`, la forme de la norme : `g` est le nom que
            // le RETURN donne, pas une variable de l'entrée. Il rendait « Undefined variable 'g' »
            // (obrain#589). Une variable de l'entrée qui porte ce nom garde la priorité.
            let group_by = if query.return_clause.group_by.is_empty() {
                auto_group_by
            } else {
                let visibles = visible_variables(&plan);
                query
                    .return_clause
                    .group_by
                    .iter()
                    .map(|e| {
                        let nommee = match e {
                            ast::Expression::Variable(nom) if !visibles.contains_key(nom) => {
                                (query.return_clause.items.iter()).find(|item| {
                                    item.alias.as_ref() == Some(nom)
                                        && !contains_aggregate(&item.expression)
                                })
                            }
                            _ => None,
                        };
                        self.translate_expression(nommee.map_or(e, |item| &item.expression))
                    })
                    .collect::<Result<Vec<_>>>()?
            };

            // Translate HAVING clause if present. La condition se joue sur les colonnes de
            // l'agrégat, lues par leur nom. Un agrégat qu'elle écrit (`HAVING count(p) > 100`)
            // est donc calculé avec ceux du RETURN, sous un nom à lui ; une clé du groupe se lit
            // dans sa colonne, qu'elle soit écrite par son expression (`p.dept`) ou par le nom
            // que le RETURN lui donne. Seul le nom d'un agrégat du RETURN passait : le reste
            // rendait « fonction inconnue : count » ou, pour une clé, aucune ligne (obrain#590).
            // Un agrégat pris sur la liste d'un chemin se lit ligne par ligne. À côté d'une clé
            // de groupe ou d'un autre agrégat, sa colonne ne traversait pas l'opérateur
            // d'agrégat : `RETURN sum(e.w), count(*)` ne rendait que le compte, sans erreur, et
            // `RETURN c.id, sum(e.w)` une erreur interne. Ce que la requête doit alors valoir
            // (une somme par chemin, ou par groupe) n'est pas décidé : elle est refusée en le
            // disant (obrain#589).
            let seuls = regular_aggregates.is_empty() && group_by.is_empty();
            if !horizontaux.is_empty() && !seuls {
                return Err(agregat_de_chemin_mal_place());
            }
            let visibles = regular_aggregates.len();
            // Après l'agrégat, une clé du groupe se lit dans sa colonne. `cles` donne, pour
            // chaque écriture d'une clé (son expression, ou le nom que le RETURN lui donne), le
            // nom de cette colonne. Il sert à la condition d'un `HAVING` et aux items du RETURN
            // qui enveloppent un agrégat (`CASE WHEN n.g = 'a' THEN 0 ELSE count(*) END`).
            let enveloppe = |e: &ast::Expression| {
                contains_aggregate(e)
                    && !matches!(e, ast::Expression::FunctionCall { name, .. } if is_aggregate_function(name))
            };
            let mut cles: Vec<(LogicalExpression, String)> = Vec::new();
            if query.having_clause.is_some()
                || (query.return_clause.items.iter()).any(|item| enveloppe(&item.expression))
            {
                let noms = group_key_column_names(&group_by);
                cles = group_by.iter().cloned().zip(noms.iter().cloned()).collect();
                for item in &query.return_clause.items {
                    let Some(alias) = &item.alias else { continue };
                    if contains_aggregate(&item.expression) {
                        continue;
                    }
                    let ecrite = self.translate_expression(&item.expression)?;
                    if let Some(rang) = group_by.iter().position(|c| c.s_ecrit_comme(&ecrite)) {
                        cles.push((
                            LogicalExpression::Variable(alias.clone()),
                            noms[rang].clone(),
                        ));
                    }
                }
            }
            let having = match &query.having_clause {
                Some(clause) => {
                    let mut condition = if contains_aggregate(&clause.expression) {
                        let mut du_having = Vec::new();
                        let condition = self.extract_wrapped_aggregates_into(
                            &clause.expression,
                            "_having",
                            &mut du_having,
                        )?;
                        regular_aggregates.append(&mut du_having);
                        condition
                    } else {
                        self.translate_expression(&clause.expression)?
                    };
                    lire_les_cles_du_groupe(&mut condition, &cles);
                    Some(condition)
                }
                None => None,
            };
            // Les agrégats du `HAVING` ne sont pas rendus. Sans projection d'après-agrégat
            // (`RETURN count(p) HAVING count(p) > 5`), celle-ci rend les seuls agrégats écrits.
            let post_return = match post_return {
                // `RETURN sum(e.w)` sur une relation de longueur variable : l'agrégat se lit
                // sur chaque ligne, dans la liste du chemin, et aucun opérateur d'agrégat ne
                // referme les colonnes. Sans projection, la requête rendait aussi les colonnes
                // de l'entrée et celles, internes, du chemin (obrain#589).
                None if regular_aggregates.is_empty()
                    && group_by.is_empty()
                    && !horizontaux.is_empty() =>
                {
                    Some(
                        (horizontaux.iter())
                            .map(|(colonne, fonction)| ReturnItem {
                                expression: LogicalExpression::Variable(colonne.clone()),
                                alias: Some(default_aggregate_column_name(*fonction)),
                            })
                            .collect(),
                    )
                }
                None if regular_aggregates.len() > visibles => Some(
                    regular_aggregates[..visibles]
                        .iter_mut()
                        .enumerate()
                        .map(|(rang, agregat)| {
                            let visible = (agregat.alias.clone())
                                .unwrap_or_else(|| default_aggregate_column_name(agregat.function));
                            let colonne = agregat
                                .alias
                                .get_or_insert_with(|| format!("_agg_direct_{rang}"))
                                .clone();
                            ReturnItem {
                                expression: LogicalExpression::Variable(colonne),
                                alias: Some(visible),
                            }
                        })
                        .collect(),
                ),
                autre => autre,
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

            if let Some(mut return_items) = post_return {
                for item in &mut return_items {
                    lire_les_cles_du_groupe(&mut item.expression, &cles);
                }
                plan = wrap_return(agg_op, return_items, query.return_clause.distinct);
            } else {
                plan = agg_op;
            }
        } else {
            // Apply RETURN first (closest to input), then Sort wraps it.
            // This ensures RETURN aliases are visible to ORDER BY in the binder.
            let return_items = if query.return_clause.is_wildcard {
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
                            expression: self.translate_sur(&plan, &item.expression, true)?,
                            alias: item.alias.clone(),
                        })
                    })
                    .collect::<Result<Vec<_>>>()?
            };

            // Lift subqueries into Apply + Aggregate
            let (rewritten_plan, return_items) =
                self.releveur(|r| r.colonnes(plan, return_items))?;
            plan = wrap_return(rewritten_plan, return_items, query.return_clause.distinct);
        }

        // ORDER BY wraps the RETURN, whose aliases it can name.
        if let Some(order_by) = &query.return_clause.order_by {
            let clause = ClauseTriee {
                un_return: true,
                agrege: has_aggregates,
            };
            plan = self.trier(plan, order_by, &query.return_clause.items, clause)?;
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
                        let genre = if donne_une_liste(edge) {
                            VariableKind::EdgeList
                        } else {
                            VariableKind::Edge
                        };
                        kinds.insert(v.clone(), genre);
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
        // Une valeur qui vient de la ligne (`{x: c.x}`) n'est pas une clé d'index, et le
        // motif traduit seul ne la connaîtrait pas : il ne trouvait rien (obrain#525).
        let vient_de_la_ligne = |valeur: &ast::Expression| {
            let mut noms = HashSet::new();
            Self::variables_referencees(valeur, &mut noms).is_none()
                || noms.iter().any(|nom| bound.contains_key(nom))
        };
        let noeuds = || std::iter::once(&path.source).chain(path.edges.iter().map(|e| &e.target));
        let lit_la_ligne = noeuds()
            .flat_map(|noeud| &noeud.properties)
            .chain(path.edges.iter().flat_map(|edge| &edge.properties))
            .map(|(_, valeur)| valeur)
            .chain(noeuds().filter_map(|noeud| noeud.where_clause.as_ref()))
            .chain(
                path.edges
                    .iter()
                    .filter_map(|edge| edge.where_clause.as_ref()),
            )
            .any(vient_de_la_ligne);
        shares_a_node
            && !lit_la_ligne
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

    /// Pose sur `plan`, la clause `clause` qui rend `items`, le tri de son `ORDER BY`.
    fn trier(
        &self,
        mut plan: LogicalOperator,
        order_by: &ast::OrderByClause,
        items: &[ast::ReturnItem],
        clause: ClauseTriee,
    ) -> Result<LogicalOperator> {
        let portee = portee_des_cles(&plan);
        let keys = self.dans_la_portee(portee, true, || {
            (order_by.items.iter())
                .map(|item| {
                    Ok(SortKey {
                        expression: self.translate_cle_de_tri(
                            &item.expression,
                            items,
                            clause,
                            &mut plan,
                        )?,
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
                .collect::<Result<Vec<_>>>()
        })?;
        Ok(wrap_sort(plan, keys))
    }

    /// Traduit une clé du tri de `plan`. Ses agrégats se calculent avec ceux de la clause
    /// triée, ses sous-requêtes sous elle.
    fn translate_cle_de_tri(
        &self,
        cle: &ast::Expression,
        items: &[ast::ReturnItem],
        clause: ClauseTriee,
        plan: &mut LogicalOperator,
    ) -> Result<LogicalExpression> {
        let mut agregats = Vec::new();
        let mut expression = if contains_aggregate(cle) {
            // Déjà rendue sous un alias. Un agrégat de chemin (`sum(e.w)` sur `[e*1..3]`)
            // n'est pas dans l'`Aggregate` : cette lecture est la seule.
            let texte = format!("{cle:?}");
            let rendue = (items.iter())
                .filter_map(|item| Some((item.alias.as_ref()?, &item.expression)))
                .find(|(_, expression)| format!("{expression:?}") == texte);
            if let Some((alias, _)) = rendue {
                return Ok(LogicalExpression::Variable(alias.clone()));
            }
            let alias = format!("_agg_{}", premier_agregat_libre(plan));
            self.extract_wrapped_aggregates_into(cle, &alias, &mut agregats)?
        } else {
            self.translate_expression(cle)?
        };
        rattacher_les_agregats(plan, agregats, &mut expression, clause)?;
        self.releveur(|r| relever_la_cle(&r, plan, expression))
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

        if has_aggregates {
            let (aggregates, group_by, post_return) =
                self.extract_aggregates_and_groups(&with_clause.items, false)?;
            // `WITH c, sum(e.w) AS poids` sur `-[e:T*1..2]->` : `e` est la liste des relations
            // du chemin, et l'agrégat ordinaire d'un `WITH` rendait NULL, sans erreur
            // (obrain#589).
            let glv = self.group_list_variables.borrow();
            if aggregates.iter().any(|agregat| {
                matches!(&agregat.expression, Some(LogicalExpression::Property { variable, .. })
                    if glv.contains_key(variable))
            }) {
                return Err(agregat_de_chemin_mal_place());
            }
            drop(glv);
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
                        expression: self.translate_sur(&plan, &item.expression, true)?,
                        alias: item.alias.clone(),
                    })
                })
                .collect::<Result<_>>()?;

            // Lift subqueries inside WITH projections
            if (projections.iter()).any(|p| a_relever(&p.expression, &plan)) {
                let items: Vec<ReturnItem> = projections
                    .into_iter()
                    .map(|p| ReturnItem {
                        expression: p.expression,
                        alias: p.alias,
                    })
                    .collect();
                let (rewritten_plan, rewritten_items) =
                    self.releveur(|r| r.colonnes(plan, items))?;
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
        if let Some(order_by) = &with_clause.order_by {
            let clause = ClauseTriee {
                un_return: false,
                agrege: has_aggregates,
            };
            plan = self.trier(plan, order_by, &with_clause.items, clause)?;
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
            plan = self.filtrer(plan, &where_clause.expression)?;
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
        let mut path_mode = (match_clause.path_mode).map_or(PathMode::Trail, mode_de_parcours);

        // Match mode overrides path mode: DIFFERENT EDGES = Trail, REPEATABLE ELEMENTS = Walk
        if let Some(mode) = &match_clause.match_mode {
            match mode {
                ast::MatchMode::DifferentEdges => path_mode = PathMode::Trail,
                ast::MatchMode::RepeatableElements => path_mode = PathMode::Walk,
            }
        }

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
            let path_mode = (aliased_pattern.path_mode).map_or(path_mode, mode_de_parcours);
            let choix = choix_des_chemins(aliased_pattern, path_mode);
            let chainable = shared.is_empty()
                || if choix.is_some() {
                    Self::partage_ses_seuls_bouts(&aliased_pattern.pattern, &shared)
                } else {
                    Self::can_anchor(&aliased_pattern.pattern, &bound)
                };
            let pattern_input = if chainable { plan.take() } else { None };

            let pattern_plan = match choix {
                Some((tous, selection)) => self.translate_shortest_path(
                    &aliased_pattern.pattern,
                    aliased_pattern.alias.as_deref(),
                    tous,
                    selection,
                    pattern_input,
                )?,
                None => self.translate_pattern_with_alias(
                    &aliased_pattern.pattern,
                    pattern_input,
                    aliased_pattern.alias.as_deref(),
                    path_mode,
                )?,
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

        let plan =
            plan.map(|plan| distinguer_relations(plan, &relations, &longues, &nom_de_relation));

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

    /// Pose les écritures d'une clause `SET` sur `plan`, dans l'ordre du texte.
    fn translate_set_clause(
        &self,
        set_clause: &ast::SetClause,
        plan: LogicalOperator,
    ) -> Result<LogicalOperator> {
        // Comme [`Self::translate_sur`] : la portée ne se calcule que pour une sous-requête.
        let avant = self.reperage.replace(Some(false));
        let sans_portee = self.ecritures(Some(set_clause));
        let ecritures = if self.reperage.replace(avant) == Some(false) {
            sans_portee?
        } else {
            self.dans_la_portee(visible_variables(&plan), true, || {
                self.ecritures(Some(set_clause))
            })?
        };
        self.releveur(|r| poser_en_relevant(&r, plan, ecritures))
    }

    /// Les écritures d'une clause `SET`, dans l'ordre. Rien sans elle : `MERGE` n'a pas
    /// toujours ses deux actions.
    fn ecritures(&self, set_clause: Option<&ast::SetClause>) -> Result<Vec<Ecriture>> {
        let propriete = |variable: &str, cle: &str, valeur: &ast::Expression, remplace: bool| {
            Ok(Ecriture::Propriete {
                variable: variable.to_string(),
                cle: cle.to_string(),
                valeur: self.translate_expression(valeur)?,
                remplace,
                // Le planificateur le voit au genre de la variable.
                arete: false,
            })
        };
        let elements = set_clause.map_or(&[][..], |set| &set.items);
        (elements.iter())
            .map(|element| match element {
                ast::SetItem::Property(a) => propriete(&a.variable, &a.property, &a.value, false),
                ast::SetItem::Map(a) => propriete(&a.variable, CARTE, &a.map_expr, a.replace),
                ast::SetItem::Labels(ajout) => Ok(Ecriture::Etiquettes {
                    variable: ajout.variable.clone(),
                    etiquettes: ajout.labels.clone(),
                }),
            })
            .collect()
    }

    /// Translates `FOREACH (var IN list | clauses)`: an unwound list and its
    /// mutation pipeline, run once per input row, which comes out unchanged
    /// (see [`fermer_foreach`]).
    fn translate_foreach_gql(
        &self,
        foreach: &ast::ForEachClause,
        input: LogicalOperator,
    ) -> Result<LogicalOperator> {
        let list_expr = self.translate_expression(&foreach.list)?;

        // Unwind the list into individual rows
        let mut plan = LogicalOperator::Unwind(UnwindOp {
            input: Box::new(ouvrir_foreach(&input)),
            expression: list_expr,
            variable: foreach.variable.clone(),
            ordinality_var: None,
            offset_var: None,
        });

        // Chain the inner mutation clauses (reuse ordered-clause translation)
        for clause in &foreach.clauses {
            match clause {
                ast::QueryClause::Create(create_clause) => {
                    plan = self.translate_create_patterns(&create_clause.patterns, plan)?;
                }
                ast::QueryClause::Set(set_clause) => {
                    plan = self.translate_set_clause(set_clause, plan)?;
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

        Ok(fermer_foreach(input, plan))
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

        // Un `WITH` d'import est la PREMIÈRE clause du sous-plan : `CALL { WITH a … }`.
        // Un `WITH` plus loin (`CALL { MATCH … WITH n … }`) projette, il n'importe rien.
        let import = match subquery.ordered_clauses.first() {
            Some(ast::QueryClause::With(with)) if has_outer => Some(with),
            _ => None,
        };

        let (inner_plan, shared_variables) = if let Some(with) = import {
            let shared_variables = Self::variables_importees(with)?;
            let depart = LogicalOperator::ParameterScan(ParameterScanOp {
                columns: shared_variables.clone(),
            });
            // Le reste du sous-plan : le traducteur de toute requête, à partir des
            // colonnes importées.
            let plan = self.translate_query_depuis(subquery, depart, true)?.root;
            (plan, shared_variables)
        } else {
            // Pas de `WITH` d'import : le sous-plan se traduit seul.
            (self.translate_query(subquery)?.root, Vec::new())
        };

        // Sans `RETURN`, le corps n'est joué que pour ses écritures, et la ligne externe
        // ressort telle quelle, une fois.
        let retour = &subquery.return_clause;
        let inner_plan = if retour.items.is_empty() && !retour.is_wildcard {
            jouer_pour_ses_ecritures(inner_plan)
        } else {
            inner_plan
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

    /// Les variables que le `WITH` d'import d'un `CALL { … }` fait entrer dans le
    /// sous-plan : `WITH *`, ou une liste de variables nues.
    ///
    /// Un import ne renomme rien (`WITH a AS x`), ne calcule rien (`WITH a.k AS x`) et ne
    /// filtre ni ne trie : le sous-plan lit les colonnes de l'extérieur sous leur nom.
    /// Toute autre forme serait ignorée en silence, donc elle est refusée, avant tout
    /// effet.
    fn variables_importees(with: &ast::WithClause) -> Result<Vec<String>> {
        let refus = |raison: String| {
            Err(Error::Query(QueryError::new(
                QueryErrorKind::Semantic,
                format!(
                    "le WITH d'import d'un CALL {{ … }} n'importe que des variables \
                     nues : {raison}"
                ),
            )))
        };
        if with.distinct {
            return refus("DISTINCT n'est pas admis dans l'import".into());
        }
        if with.order_by.is_some() || with.skip.is_some() || with.limit.is_some() {
            return refus("ORDER BY, SKIP et LIMIT ne sont pas admis dans l'import".into());
        }
        if with.where_clause.is_some() {
            return refus("WHERE n'est pas admis dans l'import ; le placer après".into());
        }
        if !with.let_bindings.is_empty() {
            return refus("LET n'est pas admis dans l'import".into());
        }
        if with.is_wildcard {
            if !with.items.is_empty() {
                return refus("`*` ne se combine à aucune autre variable".into());
            }
            return Ok(vec!["*".to_string()]);
        }
        let mut variables = Vec::with_capacity(with.items.len());
        for item in &with.items {
            match (&item.expression, item.alias.as_deref()) {
                (ast::Expression::Variable(nom), alias) if alias.is_none_or(|a| a == nom) => {
                    variables.push(nom.clone());
                }
                (ast::Expression::Variable(nom), Some(alias)) => {
                    return refus(format!(
                        "« {nom} AS {alias} » renomme ; importer « {nom} » puis le \
                         renommer dans le sous-plan"
                    ));
                }
                (autre, _) => {
                    return refus(format!(
                        "{autre:?} est une expression ; l'importer par sa variable, puis \
                         la calculer dans le sous-plan"
                    ));
                }
            }
        }
        if variables.is_empty() {
            return refus("aucune variable importée".into());
        }
        Ok(variables)
    }

    /// Nomme les relations à un saut anonymes d'une clause MATCH et renvoie,
    /// avec les motifs réécrits, les variables de relation à différencier.
    /// Les motifs `shortestPath`, les quantifiés et les relations de longueur
    /// variable ne sont pas concernés. Une variable répétée désigne la même
    /// relation (jointure) : elle n'est comparée à aucune autre.
    fn unicite_des_relations_gql(
        &self,
        patterns: &[ast::AliasedPattern],
    ) -> (Vec<ast::AliasedPattern>, Vec<String>, Vec<RelationLongue>) {
        let mut reecrits = patterns.to_vec();
        let (mut simples, mut longues) = (Vec::new(), Vec::<RelationLongue>::new());
        for aliased in &mut reecrits {
            if aliased.path_function.is_some() {
                continue;
            }
            if let ast::Pattern::Path(path) = &mut aliased.pattern {
                for edge in &mut path.edges {
                    if edge.questioned {
                        continue;
                    }
                    if edge.variable.is_none() {
                        edge.variable = Some(nom_de_relation());
                    }
                    let Some(v) = edge.variable.clone() else {
                        continue;
                    };
                    if !donne_une_liste(edge) {
                        if !simples.contains(&v) {
                            simples.push(v);
                        }
                    } else if longues.iter().all(|longue| longue.nom != v) {
                        let types = edge.types.clone();
                        longues.push(RelationLongue { nom: v, types });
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

    /// Traduit un motif dont on ne garde que certains chemins : `shortestPath`, ou un préfixe.
    /// `tous` et `selection` disent lesquels ([`choix_des_chemins`]).
    fn translate_shortest_path(
        &self,
        pattern: &ast::Pattern,
        alias: Option<&str>,
        tous: bool,
        selection: PathSelection,
        input: Option<LogicalOperator>,
    ) -> Result<LogicalOperator> {
        let ast::Pattern::Path(path) = pattern else {
            // Un nœud seul, un motif entre parenthèses ou une alternative.
            return Err(Error::Query(QueryError::new(
                QueryErrorKind::Semantic,
                "shortestPath requires a simple path pattern, and so do ANY and SHORTEST",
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
        let relations = path.edges.len();
        let (min_hops, max_hops) = if selection.cycles {
            motif_d_un_selecteur(relations, conditionnee)?;
            (min_hops, max_hops)
        } else {
            bornes_du_plus_court_chemin(relations, conditionnee, min_hops, max_hops)?
        };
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
            path_alias: alias.map_or_else(|| self.next_anon_var(), ToString::to_string),
            edge_variable: edge.variable.clone(),
            all_paths: tous,
            selection,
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
                let effective_mode = inner_path_mode.map_or(path_mode, mode_de_parcours);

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

    /// Un `DELETE` qui est l'instruction entière : refusé, comme en Cypher. Sa cible n'est liée
    /// à rien. Il était traduit par un balayage de TOUS les nœuds, posé sous le nom de la
    /// première cible : `DETACH DELETE a` vidait la base (obrain#602).
    fn translate_delete(&self, delete: &ast::DeleteStatement) -> Result<LogicalPlan> {
        Self::une_cible_au_moins(delete)?;
        Err(Error::Query(QueryError::new(
            QueryErrorKind::Semantic,
            "Standalone DELETE requires a preceding MATCH clause. Use: MATCH (n) WHERE ... DELETE n",
        )))
    }

    /// `DELETE` lisant les lignes de `entree` : celles de la gauche d'un `NEXT`.
    fn translate_delete_depuis(
        &self,
        delete: &ast::DeleteStatement,
        entree: LogicalOperator,
    ) -> Result<LogicalPlan> {
        Self::une_cible_au_moins(delete)?;
        let plan = self.translate_delete_targets(&delete.targets, delete.detach, entree)?;
        Ok(LogicalPlan::new(plan))
    }

    fn une_cible_au_moins(delete: &ast::DeleteStatement) -> Result<()> {
        if delete.targets.is_empty() {
            return Err(Error::Query(QueryError::new(
                QueryErrorKind::Semantic,
                "DELETE requires at least one target",
            )));
        }
        Ok(())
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

    /// Un `SET` qui est l'instruction entière : refusé, pour la même raison que le `DELETE`
    /// seul. L'analyseur ne produit pas cette instruction ; le plan qu'elle recevait posait
    /// la propriété sur TOUS les nœuds de la base.
    fn translate_set(&self, set: &ast::SetStatement) -> Result<LogicalPlan> {
        if set.assignments.is_empty() {
            return Err(Error::Query(QueryError::new(
                QueryErrorKind::Semantic,
                "SET requires at least one assignment",
            )));
        }
        Err(Error::Query(QueryError::new(
            QueryErrorKind::Semantic,
            "Standalone SET requires a preceding MATCH clause. Use: MATCH (n) WHERE ... SET n.prop = value",
        )))
    }

    fn translate_insert(&self, insert: &ast::InsertStatement) -> Result<LogicalPlan> {
        self.translate_insert_depuis(insert, LogicalOperator::Empty)
    }

    /// `INSERT` seul (`entree` vide), ou une fois par ligne de `entree` (après `NEXT`).
    fn translate_insert_depuis(
        &self,
        insert: &ast::InsertStatement,
        entree: LogicalOperator,
    ) -> Result<LogicalPlan> {
        if insert.patterns.is_empty() {
            return Err(Error::Query(QueryError::new(
                QueryErrorKind::Semantic,
                "Empty INSERT statement",
            )));
        }

        let (plan, last_variable) = self.ecrire_les_motifs(&insert.patterns, entree)?;
        let ret = wrap_return(
            plan,
            vec![ReturnItem {
                expression: LogicalExpression::Variable(last_variable),
                alias: None,
            }],
            false,
        );

        Ok(LogicalPlan::new(ret))
    }

    /// Traduit le corps d'un `EXISTS { … }` ou d'un `COUNT { … }` : seul, ou à partir de la
    /// ligne externe s'il en lit une variable que son motif ne lie pas (obrain#525).
    fn translate_subquery_to_operator(
        &self,
        query: &ast::QueryStatement,
    ) -> Result<LogicalOperator> {
        let seul = self.translate_corps(query, None)?;
        match self.depart_externe(&seul, None) {
            Some(depart) => self.translate_corps(query, Some(depart)),
            None => Ok(seul),
        }
    }

    /// Les `MATCH` et le `WHERE` du corps d'une sous-requête, à partir de `depart`.
    fn translate_corps(
        &self,
        query: &ast::QueryStatement,
        depart: Option<LogicalOperator>,
    ) -> Result<LogicalOperator> {
        let mut plan = depart.unwrap_or(LogicalOperator::Empty);
        for clause in &query.match_clauses {
            plan = self.ajouter_un_match(plan, clause)?;
        }
        match &query.where_clause {
            Some(where_clause) => {
                let dernier = query.match_clauses.last().filter(|m| m.optional);
                self.poser_where(plan, where_clause, dernier)
            }
            None => Ok(plan),
        }
    }

    /// D'où part la sous-requête dont `corps` est le plan traduit seul : des variables
    /// qu'elle importe de la ligne externe, ou de rien. `resultat` : ce qu'elle calcule en
    /// plus de son plan. Voir [`variables_a_importer`].
    fn depart_externe(
        &self,
        corps: &LogicalOperator,
        resultat: Option<&LogicalExpression>,
    ) -> Option<LogicalOperator> {
        let portee = self.portee.borrow();
        let importees = variables_a_importer(corps, resultat, &portee, self.releve.get())?;
        Some(partir_de_la_ligne(importees, &portee))
    }

    /// Le plan et la projection d'une compréhension de motif, à partir de `depart`.
    fn translate_comprehension(
        &self,
        pattern: &ast::Pattern,
        where_clause: Option<&ast::Expression>,
        projection: &ast::Expression,
        depart: Option<LogicalOperator>,
    ) -> Result<(LogicalOperator, LogicalExpression)> {
        // C'est un `MATCH` : ses relations sont distinctes. Ancré, avec `depart`, sur toutes
        // les variables qu'il partage avec la ligne externe.
        let clause = ast::MatchClause {
            optional: false,
            path_mode: None,
            search_prefix: None,
            match_mode: None,
            patterns: vec![ast::AliasedPattern {
                alias: None,
                path_function: None,
                search_prefix: None,
                path_mode: None,
                keep: None,
                pattern: pattern.clone(),
            }],
            span: None,
        };
        let motif = self.translate_match_with_input(&clause, depart)?;
        // La condition et la projection voient le motif, et la ligne externe.
        let mut portee = self.portee.borrow().clone();
        portee.extend(visible_variables(&motif));
        let (condition, projection) = self.dans_la_portee(portee, false, || {
            let condition = where_clause
                .map(|w| self.translate_expression(w))
                .transpose()?;
            Ok::<_, Error>((condition, self.translate_expression(projection)?))
        })?;
        let plan = match condition {
            Some(condition) => wrap_filter(motif, condition),
            None => motif,
        };
        Ok((plan, projection))
    }

    /// `VALUE { MATCH … RETURN count(*) }` compte les lignes du motif, comme `COUNT { … }`, qui
    /// sait lire un degré. `count(x)` aussi, si le motif lie `x` : elle n'est alors jamais NULL.
    fn est_un_compte(query: &ast::QueryStatement) -> bool {
        let retour = &query.return_clause;
        let [colonne] = &retour.items[..] else {
            return false;
        };
        let ast::Expression::FunctionCall {
            name,
            args,
            distinct: false,
        } = &colonne.expression
        else {
            return false;
        };
        let motifs: Vec<&ast::Pattern> = (query.match_clauses.iter())
            .flat_map(|clause| clause.patterns.iter().map(|motif| &motif.pattern))
            .collect();
        let lie = |nom| {
            (motifs.iter())
                .filter(|m| matches!(m, ast::Pattern::Node(_) | ast::Pattern::Path(_)))
                .any(|motif| Self::pattern_variables(motif).contains(nom))
        };
        name.eq_ignore_ascii_case("count")
            && match &args[..] {
                [] => true,
                [ast::Expression::Variable(nom)] => lie(nom),
                _ => false,
            }
            && (query.ordered_clauses.iter())
                .all(|clause| matches!(clause, ast::QueryClause::Match(m) if !m.optional))
            && query.having_clause.is_none()
            && retour.skip.is_none()
            && retour.limit.is_none()
    }

    /// Le corps d'un `VALUE { … }`, une requête qui rend une colonne : seul, ou à partir de la
    /// ligne externe s'il en lit une variable.
    fn translate_valeur(&self, query: &ast::QueryStatement) -> Result<LogicalOperator> {
        let mut query = query.clone();
        if let Some(colonne) = query.return_clause.items.first_mut() {
            colonne.alias.get_or_insert_with(|| self.next_anon_var());
        }
        let seul = self.translate_query(&query)?.root;
        match self.depart_externe(&seul, None) {
            Some(depart) => Ok(self.translate_query_depuis(&query, depart, false)?.root),
            None => Ok(seul),
        }
    }
}

/// Les chemins qu'un motif garde, s'il ne les garde pas tous : tous ceux des longueurs gardées
/// ou non, et la sélection.
///
/// `ANY` et `ANY k` laissent le choix des chemins : ce sont les plus courts.
fn choix_des_chemins(
    motif: &ast::AliasedPattern,
    path_mode: PathMode,
) -> Option<(bool, PathSelection)> {
    use ast::PathSearchPrefix as Prefixe;
    if let Some(fonction) = motif.path_function {
        let tous = fonction == ast::PathFunction::AllShortestPaths;
        return Some((tous, PathSelection::default()));
    }
    let (tous, count) = match motif.search_prefix.as_ref()? {
        Prefixe::All => return None,
        Prefixe::Any | Prefixe::AnyShortest => (false, 1),
        Prefixe::AllShortest => (true, 1),
        Prefixe::AnyK(k) | Prefixe::ShortestK(k) => (false, *k),
        Prefixe::ShortestKGroups(k) => (true, *k),
    };
    let selection = PathSelection {
        count,
        path_mode,
        cycles: true,
    };
    Some((tous, selection))
}

fn mode_de_parcours(mode: ast::PathMode) -> PathMode {
    match mode {
        ast::PathMode::Walk => PathMode::Walk,
        ast::PathMode::Trail => PathMode::Trail,
        ast::PathMode::Simple => PathMode::Simple,
        ast::PathMode::Acyclic => PathMode::Acyclic,
    }
}

/// La variable de `edge` est-elle la liste des relations d'un chemin ? `-[e*1..1]->` n'en a qu'une,
/// et `e` la désigne.
fn donne_une_liste(edge: &ast::EdgePattern) -> bool {
    let ecrite = edge.min_hops.is_some() || edge.max_hops.is_some();
    ecrite && (edge.min_hops.unwrap_or(1), edge.max_hops) != (1, Some(1))
}

/// Nom interne d'une relation anonyme, ou d'une arête d'une relation de longueur variable.
fn nom_de_relation() -> String {
    format!("_arete_{}", rand_id())
}

/// Generate a simple random-ish ID for anonymous variables.
fn rand_id() -> u32 {
    use std::sync::atomic::{AtomicU32, Ordering};
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    COUNTER.fetch_add(1, Ordering::Relaxed)
}

use aggregate::contains_aggregate;

/// Un agrégat pris sur la liste d'un chemin se lit chemin par chemin, et seulement quand il
/// est seul dans un RETURN. Ailleurs, il ne rendait pas ce qu'on attend, sans le dire.
fn agregat_de_chemin_mal_place() -> Error {
    Error::Query(QueryError::new(
        QueryErrorKind::Semantic,
        "An aggregate over a variable-length relationship is read path by path: it can only be \
         written alone, in RETURN. Next to a group key or another aggregate, or in WITH, write \
         reduce(total = 0, x IN e | total + x.w) instead",
    ))
}

/// Dans la condition d'un `HAVING`, une clé du groupe se lit dans sa colonne : `cles` donne,
/// pour chaque écriture de la clé (son expression, ou le nom que le RETURN lui donne), le nom
/// de cette colonne.
fn lire_les_cles_du_groupe(e: &mut LogicalExpression, cles: &[(LogicalExpression, String)]) {
    if let Some((_, colonne)) = cles.iter().find(|(cle, _)| cle.s_ecrit_comme(e)) {
        *e = LogicalExpression::Variable(colonne.clone());
        return;
    }
    for partie in e.sur_la_ligne_mut() {
        lire_les_cles_du_groupe(partie, cles);
    }
}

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

        // The grouping key may be a node: only a Return turns its identifier into one (#543).
        let plan = result.unwrap();
        if let LogicalOperator::Return(ret) = &plan.root
            && let LogicalOperator::Aggregate(agg) = ret.input.as_ref()
        {
            assert_eq!(ret.items.len(), 2);
            assert_eq!(agg.group_by.len(), 1); // n.city
            assert_eq!(agg.aggregates.len(), 1); // COUNT(n)
        } else {
            panic!("Expected a Return over an Aggregate, got {:?}", plan.root);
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
        // Seul, il est refusé : `n` n'est lié à rien (obrain#602).
        for query in [
            "DELETE n",
            "DETACH DELETE n",
            "NODETACH DELETE n",
            "DELETE n, m",
        ] {
            let erreur = translate(query).expect_err(query).to_string();
            assert!(
                erreur.contains("Standalone DELETE requires a preceding MATCH"),
                "{query} : {erreur}"
            );
        }
        // Après un MATCH, il supprime ce que le MATCH a lié.
        let plan = translate("MATCH (n:A) DELETE n").unwrap();
        fn suppression(op: &LogicalOperator) -> Option<&DeleteNodeOp> {
            match op {
                LogicalOperator::DeleteNode(del) => Some(del),
                LogicalOperator::Return(retour) => suppression(&retour.input),
                _ => None,
            }
        }
        let del = suppression(&plan.root).expect("un DeleteNode");
        assert_eq!(del.variable, "n");
        assert!(matches!(
            &*del.input,
            LogicalOperator::NodeScan(scan) if scan.label.as_deref() == Some("A")
        ));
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

        // Seul, il est refusé : le plan qu'il recevait écrivait sur tous les nœuds.
        let erreur = translator.translate_set(&set_stmt).expect_err("SET seul");
        assert!(
            (erreur.to_string()).contains("Standalone SET requires a preceding MATCH"),
            "{erreur}"
        );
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
