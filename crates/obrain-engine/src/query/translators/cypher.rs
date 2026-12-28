//! Cypher AST to Logical Plan translator.
//!
//! Translates parsed Cypher queries into the common logical plan representation
//! that can be optimized and executed.

use super::common::{
    AggregateItem, RelationLongue, VariableKind, bornes_du_plus_court_chemin,
    bout_de_merge_sans_description, check_bound_kind, cles_du_groupe, collect_expression_variables,
    combine_with_and, distinguer_relations, expression_kind, fermer_foreach,
    finalize_aggregate_projection, is_aggregate_function, jouer_pour_ses_ecritures, ouvrir_foreach,
    refuser_actions_sur_chemin, rester_dans_le_groupe, to_aggregate_function, unicite_a_confronter,
    visible_variables, wrap_distinct, wrap_filter, wrap_limit, wrap_return, wrap_skip, wrap_sort,
};
use super::ecritures::{Actions, CARTE, Ecriture, poser_en_relevant};
use super::motif_ecriture::{Liees, Relation};
use super::sous_requetes::{
    Releveur, a_relever, a_relever_pour_ecrire, noms_cites_par, oblige_a_relever,
    partir_de_la_ligne, variables_a_importer,
};
use super::tri::{
    ClauseTriee, portee_des_cles, premier_agregat_libre, rattacher_les_agregats, relever_la_cle,
};
use crate::query::plan::{
    AggregateExpr, AggregateFunction, AggregateOp, ApplyOp, BinaryOp, CallProcedureOp, CountExpr,
    CreateEdgeOp, CreateNodeOp, DeleteNodeOp, ExpandDirection, ExpandOp, JoinCondition, JoinOp,
    JoinType, LeftJoinOp, ListPredicateKind, LoadDataFormat, LoadDataOp, LogicalExpression,
    LogicalOperator, LogicalPlan, MapProjectionEntry, MergeOp, MergeRelationshipOp, NodeScanOp,
    ParameterScanOp, PathMode, ProcedureYield, ProjectOp, Projection, RemoveLabelOp, ReturnItem,
    SetPropertyOp, ShortestPathOp, SortKey, SortOrder, UnaryOp, UnionOp, UnwindOp,
};
use obrain_adapters::query::cypher::{self, ast};
use obrain_common::types::Value;
use obrain_common::utils::error::{Error, QueryError, QueryErrorKind, Result};
use obrain_core::execution::operators::AggregateSemantics;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};

/// Result of translating a Cypher query: either a plan or a schema DDL command.
pub enum CypherTranslationResult {
    /// Regular query or mutation, produces a logical plan.
    Plan(LogicalPlan),
    /// Schema DDL (CREATE/DROP INDEX, CREATE/DROP CONSTRAINT).
    SchemaCommand(obrain_adapters::query::gql::ast::SchemaStatement),
    /// SHOW INDEXES introspection.
    ShowIndexes,
    /// SHOW CONSTRAINTS introspection.
    ShowConstraints,
    /// SHOW CURRENT GRAPH TYPE introspection.
    ShowCurrentGraphType,
}

/// Translates a Cypher query string to a logical plan.
pub fn translate(query: &str) -> Result<LogicalPlan> {
    match translate_full(query)? {
        CypherTranslationResult::Plan(plan) => Ok(plan),
        _ => Err(Error::Query(QueryError::new(
            QueryErrorKind::Semantic,
            "Schema commands cannot be translated to a logical plan",
        ))),
    }
}

/// Translates a Cypher query, returning either a plan or a schema command.
pub fn translate_full(query: &str) -> Result<CypherTranslationResult> {
    let statement = cypher::parse(query)?;
    let marqueur = crate::query::plan::marqueur_segment_pour(query);
    let translator = CypherTranslator::new(marqueur);
    translator.translate_statement_full(&statement)
}

/// Cypher AST to logical plan translator.
struct CypherTranslator {
    /// Variables bound to edges (from MATCH relationship patterns or MERGE relationships).
    /// Used to set `is_edge: true` on `SetPropertyOp` when the SET target is an edge variable.
    edge_variables: RefCell<HashSet<String>>,
    /// La clause qui vient de se traduire, si c'était un `OPTIONAL MATCH` : un `WHERE` qui
    /// la suit fait partie de son motif.
    dernier_optionnel: RefCell<Option<ast::MatchClause>>,
    /// Counter for generating unique anonymous variable names.
    anon_counter: Cell<u32>,
    /// Le dernier `RETURN` ou `WITH` traduit : un `ORDER BY` qui suit le trie.
    clause_triee: Cell<ClauseTriee>,
    /// Genre des variables visibles de la clause en cours de traduction.
    ///
    /// Sert à typer `<expression>.<propriété>` quand la base est un élément
    /// de liste (`rels[0].k`, `startNode(rels[0]).id`) : nœuds et arêtes y
    /// voyagent comme leur identifiant, et les deux séries se recoupent
    /// (obrain-db/obrain#229).
    scope_kinds: RefCell<HashMap<String, VariableKind>>,
    /// Les sous-requêtes de l'expression en cours seront-elles relevées en `Apply`
    /// ([`Releveur`]) ? Oui dans une projection, et partout à côté d'une
    /// compréhension de motif ; ailleurs, le planificateur en fait une semi-jointure.
    releve: Cell<bool>,
    /// (obrain#189) Marqueur des alias internes de segment : absent du texte de
    /// la requete (voir `marqueur_segment_pour`).
    marqueur_segment: String,
}

/// Le chemin d'un fichier écrit comme une adresse `file:` : `file:///tmp/f.csv` désigne
/// `/tmp/f.csv`. C'est la seule forme que Neo4j accepte pour `LOAD CSV` ; elle était prise
/// pour un nom de fichier (obrain#587). Un chemin nu reste tel quel. Les `%20` ne sont pas
/// décodés.
fn chemin_local(adresse: &str) -> &str {
    let Some(reste) = adresse.strip_prefix("file:") else {
        return adresse;
    };
    // `file:///chemin`, `file://localhost/chemin` : l'autorité, vide ou locale, tombe.
    // `file:/chemin` n'en a pas. Un autre hôte ne désigne pas un fichier d'ici : l'adresse
    // reste entière, et l'ouverture échoue en la nommant.
    let chemin = match reste.strip_prefix("//") {
        Some(apres) if apres.starts_with('/') => apres,
        Some(apres) => match apres.strip_prefix("localhost") {
            Some(chemin) if chemin.starts_with('/') => chemin,
            _ => return adresse,
        },
        None => reste,
    };
    // `file:///C:/dossier` : `/C:/dossier` n'est pas un chemin de Windows, `C:/dossier` si.
    match chemin.as_bytes() {
        [b'/', lettre, b':', ..] if lettre.is_ascii_alphabetic() => &chemin[1..],
        _ => chemin,
    }
}

/// La ligne à laquelle s'ajoute l'`OPTIONAL MATCH` que `plan` vient de poser.
fn ligne_d_un_optionnel(plan: LogicalOperator) -> LogicalOperator {
    match plan {
        LogicalOperator::LeftJoin(jointure) => *jointure.left,
        // Un plus court chemin entre deux nœuds de la ligne.
        LogicalOperator::Apply(recherche) => *recherche.input,
        autre => autre,
    }
}

impl CypherTranslator {
    fn new(marqueur_segment: String) -> Self {
        Self {
            edge_variables: RefCell::new(HashSet::new()),
            dernier_optionnel: RefCell::new(None),
            anon_counter: Cell::new(0),
            clause_triee: Cell::new(ClauseTriee::default()),
            scope_kinds: RefCell::new(HashMap::new()),
            releve: Cell::new(false),
            marqueur_segment,
        }
    }

    /// Genre d'élément (nœud ou arête) prouvé pour la base d'un
    /// `<expression>.<propriété>`, `None` s'il n'est pas prouvé.
    fn element_hint(&self, base: &LogicalExpression) -> Option<&'static str> {
        let kind = match base {
            // `startNode(r)` / `endNode(r)` rendent un nœud, quel que soit r.
            LogicalExpression::FunctionCall { name, args, .. }
                if args.len() == 1
                    && matches!(name.to_ascii_lowercase().as_str(), "startnode" | "endnode") =>
            {
                VariableKind::Node
            }
            _ => expression_kind(base, &self.scope_kinds.borrow()),
        };
        match kind {
            VariableKind::Node => Some("node"),
            VariableKind::Edge => Some("edge"),
            _ => None,
        }
    }

    /// Étiquette la liste parcourue par une compréhension ou un prédicat de
    /// liste avec le genre de ses éléments quand il est prouvé.
    ///
    /// Les éléments d'une liste de nœuds ou d'arêtes voyagent comme leur
    /// identifiant entier, et les deux séries se recoupent : l'évaluateur ne
    /// peut pas deviner. Il lit le genre sur la forme de la liste source
    /// (`nodes(p)`, `relationships(p)`), ce qui ne couvre ni `WITH nodes(p) AS
    /// ns`, ni `collect(t)`, ni une liste filtrée (obrain-db/obrain#229,
    /// réouverture). Le traducteur, lui, connaît le genre (`VariableKind`) :
    /// il le pose par une enveloppe identité que l'évaluateur reconnaît.
    fn etiquette_genre_liste(&self, liste: LogicalExpression) -> LogicalExpression {
        let portee = self.scope_kinds.borrow();
        let genre = match &liste {
            // Le genre global des listes littérales est scalaire, mais dans
            // [x IN [n, m] WHERE x:A | ...] chaque élément peut être prouvé.
            LogicalExpression::List(elements)
                if !elements.is_empty()
                    && elements
                        .iter()
                        .all(|e| expression_kind(e, &portee) == VariableKind::Node) =>
            {
                VariableKind::NodeList
            }
            _ => expression_kind(&liste, &portee),
        };
        let nom = match genre {
            VariableKind::NodeList => "__genre_noeuds",
            VariableKind::EdgeList => "__genre_aretes",
            _ => return liste,
        };
        LogicalExpression::FunctionCall {
            name: nom.into(),
            args: vec![liste],
            distinct: false,
        }
    }

    /// Generates a unique anonymous variable name.
    fn next_anon_var(&self) -> String {
        let id = self.anon_counter.get();
        self.anon_counter.set(id + 1);
        format!("_anon_{id}")
    }

    /// Records a variable as an edge variable.
    fn register_edge_variable(&self, variable: &str) {
        self.edge_variables
            .borrow_mut()
            .insert(variable.to_string());
    }

    /// Returns true if the variable was bound to an edge.
    fn is_edge_variable(&self, variable: &str) -> bool {
        self.edge_variables.borrow().contains(variable)
    }

    fn translate_statement(&self, stmt: &ast::Statement) -> Result<LogicalPlan> {
        match stmt {
            ast::Statement::Query(query) => self.translate_query(query),
            ast::Statement::Create(create) => self.translate_create_statement(create),
            ast::Statement::Merge(merge) => self.translate_merge_statement(merge),
            ast::Statement::Delete(_) => Err(Error::Query(QueryError::new(
                QueryErrorKind::Semantic,
                "Standalone DELETE requires a preceding MATCH clause. Use: MATCH (n) WHERE ... DELETE n",
            ))),
            ast::Statement::Set(_) => Err(Error::Query(QueryError::new(
                QueryErrorKind::Semantic,
                "Standalone SET requires a preceding MATCH clause. Use: MATCH (n) WHERE ... SET n.prop = value",
            ))),
            ast::Statement::Remove(_) => Err(Error::Query(QueryError::new(
                QueryErrorKind::Semantic,
                "Standalone REMOVE requires a preceding MATCH clause. Use: MATCH (n) WHERE ... REMOVE n.prop",
            ))),
            ast::Statement::Union { queries, all } => {
                let inputs: Vec<LogicalOperator> = queries
                    .iter()
                    .map(|q| {
                        let plan = self.translate_query(q)?;
                        Ok(plan.root)
                    })
                    .collect::<Result<Vec<_>>>()?;

                let union_op = LogicalOperator::Union(UnionOp { inputs });

                // UNION (not ALL) removes duplicates
                let root = if *all {
                    union_op
                } else {
                    wrap_distinct(union_op)
                };

                Ok(LogicalPlan::new(root))
            }
            ast::Statement::Explain(inner) => {
                let mut plan = self.translate_statement(inner)?;
                plan.explain = true;
                Ok(plan)
            }
            ast::Statement::Profile(inner) => {
                let mut plan = self.translate_statement(inner)?;
                plan.profile = true;
                Ok(plan)
            }
            ast::Statement::Schema(_)
            | ast::Statement::ShowIndexes
            | ast::Statement::ShowConstraints
            | ast::Statement::ShowCurrentGraphType => Err(Error::Query(QueryError::new(
                QueryErrorKind::Semantic,
                "Schema commands should be routed through translate_statement_full",
            ))),
        }
    }

    fn translate_statement_full(&self, stmt: &ast::Statement) -> Result<CypherTranslationResult> {
        match stmt {
            ast::Statement::Schema(schema) => {
                Ok(CypherTranslationResult::SchemaCommand(schema.clone()))
            }
            ast::Statement::ShowIndexes => Ok(CypherTranslationResult::ShowIndexes),
            ast::Statement::ShowConstraints => Ok(CypherTranslationResult::ShowConstraints),
            ast::Statement::ShowCurrentGraphType => {
                Ok(CypherTranslationResult::ShowCurrentGraphType)
            }
            other => {
                let plan = self.translate_statement(other)?;
                Ok(CypherTranslationResult::Plan(plan))
            }
        }
    }

    fn translate_query(&self, query: &ast::Query) -> Result<LogicalPlan> {
        let mut plan: Option<LogicalOperator> = None;

        for clause in &query.clauses {
            plan = Some(self.translate_clause(clause, plan)?);
        }

        let root = plan.ok_or_else(|| {
            Error::Query(QueryError::new(QueryErrorKind::Semantic, "Empty query"))
        })?;
        Ok(LogicalPlan::new(root))
    }

    /// Variables nommées par une expression Cypher. `None` si l'expression
    /// contient une forme que cette fonction ne sait pas parcourir : l'appelant
    /// garde alors le comportement historique (aucun réordonnancement).
    fn variables_referencees(expr: &ast::Expression, out: &mut HashSet<String>) -> Option<()> {
        match expr {
            ast::Expression::Literal(_) | ast::Expression::Parameter(_) => Some(()),
            ast::Expression::Variable(v) => {
                out.insert(v.clone());
                Some(())
            }
            ast::Expression::PropertyAccess { base, .. } => Self::variables_referencees(base, out),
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

    fn translate_clause(
        &self,
        clause: &ast::Clause,
        input: Option<LogicalOperator>,
    ) -> Result<LogicalOperator> {
        // La portée de la clause est ce que son entrée laisse visible ; celle
        // d'avant est rendue au retour (sous-requêtes imbriquées).
        let portee = input.as_ref().map(visible_variables).unwrap_or_default();
        let avant = self.scope_kinds.replace(portee);
        let plan = match (clause, self.dernier_optionnel.take()) {
            (ast::Clause::Where(condition), Some(optionnel)) => self.translate_optional_match(
                &optionnel,
                Some(condition),
                input.map(ligne_d_un_optionnel),
            ),
            _ => self.translate_clause_in_scope(clause, input),
        };
        *self.scope_kinds.borrow_mut() = avant;
        self.dernier_optionnel.replace(match clause {
            ast::Clause::OptionalMatch(optionnel) => Some(optionnel.clone()),
            _ => None,
        });
        plan
    }

    fn translate_clause_in_scope(
        &self,
        clause: &ast::Clause,
        input: Option<LogicalOperator>,
    ) -> Result<LogicalOperator> {
        match clause {
            ast::Clause::Match(match_clause) => self.translate_match(match_clause, input),
            ast::Clause::OptionalMatch(match_clause) => {
                self.translate_optional_match(match_clause, None, input)
            }
            ast::Clause::Where(where_clause) => self.translate_where(where_clause, input),
            ast::Clause::With(with_clause) => self.translate_with(with_clause, input),
            ast::Clause::Return(return_clause) => self.translate_return(return_clause, input),
            ast::Clause::Unwind(unwind_clause) => self.translate_unwind(unwind_clause, input),
            ast::Clause::OrderBy(order_by) => self.translate_order_by(order_by, input),
            ast::Clause::Skip(expr) => self.translate_skip(expr, input),
            ast::Clause::Limit(expr) => self.translate_limit(expr, input),
            ast::Clause::Create(create_clause) => {
                self.translate_create_clause(create_clause, input)
            }
            ast::Clause::Merge(merge_clause) => self.translate_merge(merge_clause, input),
            ast::Clause::Delete(delete_clause) => self.translate_delete(delete_clause, input),
            ast::Clause::Set(set_clause) => self.translate_set(set_clause, input),
            ast::Clause::Remove(remove_clause) => self.translate_remove(remove_clause, input),
            ast::Clause::Call(call) => self.translate_call_clause(call, input),
            ast::Clause::CallSubquery(inner_query) => {
                self.translate_call_subquery(inner_query, input)
            }
            ast::Clause::CallSubqueryUnion { branches, all } => {
                self.translate_call_subquery_union(branches, *all, input)
            }
            ast::Clause::CallScopedSubquery {
                scope,
                branches,
                all,
            } => self.translate_call_a_portee(scope, branches, *all, input),
            ast::Clause::ForEach(foreach) => self.translate_foreach(foreach, input),
            ast::Clause::LoadCsv(load_csv) => Ok(self.translate_load_csv(load_csv, input)),
        }
    }

    /// `LOAD CSV … AS ligne`. Après une clause, chaque ligne d'avant est croisée avec chaque
    /// ligne du fichier : l'entrée était abandonnée, et `UNWIND … AS i LOAD CSV … RETURN i`
    /// ne connaissait plus `i` (obrain#587).
    fn translate_load_csv(
        &self,
        load_csv: &ast::LoadCsvClause,
        input: Option<LogicalOperator>,
    ) -> LogicalOperator {
        let fichier = LogicalOperator::LoadData(LoadDataOp {
            format: LoadDataFormat::Csv,
            with_headers: load_csv.with_headers,
            path: chemin_local(&load_csv.path).to_string(),
            variable: load_csv.variable.clone(),
            field_terminator: load_csv.field_terminator,
        });
        match input {
            Some(entree) if !matches!(entree, LogicalOperator::Empty) => {
                LogicalOperator::Join(JoinOp {
                    left: Box::new(entree),
                    right: Box::new(fichier),
                    join_type: JoinType::Cross,
                    conditions: Vec::new(),
                })
            }
            _ => fichier,
        }
    }

    /// `CALL procédure(…) YIELD …`. Après une clause, la procédure est jouée pour chaque ligne
    /// d'avant, qui garde ses variables : l'entrée était abandonnée, et
    /// `MATCH (a) CALL db.labels() YIELD label RETURN a.id, label` ne connaissait plus `a`
    /// (obrain#587). C'est le plan que GQL bâtit déjà pour la même requête.
    fn translate_call_clause(
        &self,
        call: &ast::CallClause,
        input: Option<LogicalOperator>,
    ) -> Result<LogicalOperator> {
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

        let appel = LogicalOperator::CallProcedure(CallProcedureOp {
            name: call.procedure_name.clone(),
            arguments,
            yield_items,
        });
        Ok(match input {
            Some(entree) if !matches!(entree, LogicalOperator::Empty) => {
                LogicalOperator::Apply(ApplyOp {
                    input: Box::new(entree),
                    subplan: Box::new(appel),
                    shared_variables: Vec::new(),
                    optional: false,
                })
            }
            _ => appel,
        })
    }

    /// Translates `CALL { subquery }` to an Apply operator.
    ///
    /// When the inner subquery starts with `WITH <vars>` and there is an outer
    /// input, the WITH items are treated as variable imports from the outer scope.
    /// The imported variable names are recorded in `ApplyOp.shared_variables` so
    /// the planner can wire them through `ParameterState`.
    fn translate_call_subquery(
        &self,
        inner: &ast::Query,
        input: Option<LogicalOperator>,
    ) -> Result<LogicalOperator> {
        let (shared_variables, inner_plan) =
            self.translate_subquery_branch(inner, input.is_some())?;
        Self::appliquer_sous_requete(shared_variables, inner_plan, Self::rend(inner), input)
    }

    /// Le corps d'un `CALL { … }` rend-il des lignes ? Sans `RETURN`, il n'est joué que pour
    /// ses écritures, et la ligne externe ressort telle quelle, une fois.
    fn rend(corps: &ast::Query) -> bool {
        (corps.clauses.iter()).any(|clause| matches!(clause, ast::Clause::Return(_)))
    }

    /// `CALL { ... UNION [ALL] ... }` : chaque branche est traduite comme un
    /// sous-plan à part (son `WITH` d'import compris), l'union est posée dans le
    /// sous-plan de l'`Apply`, donc évaluée pour chaque ligne externe. `UNION`
    /// simple déduplique à l'intérieur de cette évaluation, comme au niveau
    /// supérieur. Toutes les branches doivent importer les mêmes variables : le
    /// moteur ne porte qu'un seul état de paramètres par `Apply`.
    fn translate_call_subquery_union(
        &self,
        branches: &[ast::Query],
        all: bool,
        input: Option<LogicalOperator>,
    ) -> Result<LogicalOperator> {
        let has_input = input.is_some();
        let rend = branches.iter().any(Self::rend);
        if rend && !branches.iter().all(Self::rend) {
            return Err(Error::Query(QueryError::new(
                QueryErrorKind::Semantic,
                "les branches d'un UNION dans CALL doivent toutes avoir un RETURN, ou aucune",
            )));
        }
        let mut shared_variables: Option<Vec<String>> = None;
        let mut plans = Vec::with_capacity(branches.len());
        for branche in branches {
            let (variables, plan) = self.translate_subquery_branch(branche, has_input)?;
            match &shared_variables {
                None => shared_variables = Some(variables),
                Some(premieres) if *premieres != variables => {
                    return Err(Error::Query(QueryError::new(
                        QueryErrorKind::Semantic,
                        "les branches d'un UNION dans CALL doivent importer les mêmes variables",
                    )));
                }
                Some(_) => {}
            }
            plans.push(plan);
        }
        let union = LogicalOperator::Union(UnionOp { inputs: plans });
        let subplan = if all { union } else { wrap_distinct(union) };
        Self::appliquer_sous_requete(shared_variables.unwrap_or_default(), subplan, rend, input)
    }

    /// `CALL (a, b) { … }` : ce que le corps lit de la ligne externe est écrit devant lui
    /// (obrain#588). C'est `CALL { WITH a, b … }`, à une différence près : `a` et `b` restent
    /// lisibles dans tout le corps, après ses `WITH` aussi.
    fn translate_call_a_portee(
        &self,
        portee: &ast::CallScope,
        branches: &[ast::Query],
        all: bool,
        input: Option<LogicalOperator>,
    ) -> Result<LogicalOperator> {
        let visibles = input.as_ref().map(visible_variables).unwrap_or_default();
        let importees: Vec<String> = match portee {
            ast::CallScope::All => {
                let mut noms: Vec<String> = (visibles.into_keys())
                    .filter(|nom| !nom.starts_with('_'))
                    .collect();
                noms.sort_unstable();
                noms
            }
            ast::CallScope::Variables(noms) => {
                if let Some(inconnue) = noms.iter().find(|nom| !visibles.contains_key(*nom)) {
                    return Err(Error::Query(QueryError::new(
                        QueryErrorKind::Semantic,
                        format!("Undefined variable '{inconnue}' in the scope of CALL"),
                    )));
                }
                noms.clone()
            }
        };
        let reprise = |nom: &String| ast::ProjectionItem {
            expression: ast::Expression::Variable(nom.clone()),
            alias: None,
            span: None,
        };
        let ecrit = |item: &ast::ProjectionItem, nom: &String| match (&item.alias, &item.expression)
        {
            (Some(alias), _) => alias == nom,
            (None, ast::Expression::Variable(variable)) => variable == nom,
            _ => false,
        };
        let branches: Vec<ast::Query> = (branches.iter())
            .map(|branche| {
                let mut branche = branche.clone();
                for clause in &mut branche.clauses {
                    // Un `WITH` qui agrège rend une ligne même sans entrée : reprendre une
                    // variable en ferait une clé de groupe, et cette ligne disparaîtrait.
                    if let ast::Clause::With(with) = clause
                        && !with.is_wildcard
                        && !(with.items.iter()).any(|item| contains_aggregate(&item.expression))
                    {
                        let manquantes: Vec<ast::ProjectionItem> = (importees.iter())
                            .filter(|nom| !with.items.iter().any(|item| ecrit(item, nom)))
                            .map(reprise)
                            .collect();
                        with.items.extend(manquantes);
                    }
                }
                // L'import, tel que le lit [`Self::translate_subquery_branch`]. Sans aucune
                // variable, il dit que le `WITH` qui suit n'en est pas un.
                let import = ast::WithClause {
                    distinct: false,
                    items: importees.iter().map(reprise).collect(),
                    is_wildcard: false,
                    where_clause: None,
                    span: None,
                };
                // Sans clause avant lui, le corps n'a pas de ligne externe à importer.
                if input.is_some() {
                    branche.clauses.insert(0, ast::Clause::With(import));
                }
                branche
            })
            .collect();
        match &branches[..] {
            [seule] => self.translate_call_subquery(seule, input),
            _ => self.translate_call_subquery_union(&branches, all, input),
        }
    }

    /// Traduit une branche de sous-requête. Un `WITH` d'import en tête (avec
    /// une liaison, sur une entrée externe) est remplacé par un `ParameterScan`.
    /// Renvoie les variables importées et le sous-plan.
    fn translate_subquery_branch(
        &self,
        inner: &ast::Query,
        has_input: bool,
    ) -> Result<(Vec<String>, LogicalOperator)> {
        // Detect importing WITH: if the first clause is WITH and we have outer input,
        // extract the imported variable names and start the inner plan from a
        // ParameterScan instead of Empty.
        let mut shared_variables = Vec::new();
        let mut inner_plan: Option<LogicalOperator> = None;
        let mut clauses_iter = inner.clauses.iter();

        if has_input && let Some(ast::Clause::With(with_clause)) = inner.clauses.first() {
            shared_variables = self.variables_importees(with_clause)?;
            if with_clause.items.is_empty() && !with_clause.is_wildcard {
                // `CALL () { … }` : rien n'est importé.
                clauses_iter.next();
            } else if !shared_variables.is_empty() {
                // Skip the importing WITH and start from a ParameterScan
                clauses_iter.next();
                inner_plan = Some(LogicalOperator::ParameterScan(ParameterScanOp {
                    columns: shared_variables.clone(),
                }));
            }
        }

        // Translate the remaining inner subquery clauses
        for clause in clauses_iter {
            inner_plan = Some(self.translate_clause(clause, inner_plan)?);
        }
        let inner_plan = inner_plan.ok_or_else(|| {
            Error::Query(QueryError::new(
                QueryErrorKind::Semantic,
                "CALL subquery requires at least one clause",
            ))
        })?;
        Ok((shared_variables, inner_plan))
    }

    /// Les variables que le `WITH` qui ouvre un `CALL { … }` importe de la ligne externe :
    /// toutes (`*`), celles qu'il nomme, ou aucune s'il n'en lit pas (`WITH 1 AS x`).
    ///
    /// Un import ne renomme rien et ne calcule rien. À côté d'une variable importée,
    /// `a.k AS k` était laissé de côté sans erreur : il est refusé, comme en GQL.
    fn variables_importees(&self, with: &ast::WithClause) -> Result<Vec<String>> {
        if with.is_wildcard {
            return Ok(vec!["*".to_string()]);
        }
        let mut importees = Vec::new();
        let mut lues = HashSet::new();
        for item in &with.items {
            match (&item.expression, item.alias.as_deref()) {
                (ast::Expression::Variable(nom), alias) if alias.is_none_or(|a| a == nom) => {
                    importees.push(nom.clone());
                }
                (expression, _) => {
                    collect_expression_variables(
                        &self.translate_expression(expression)?,
                        &mut lues,
                    );
                }
            }
        }
        if lues.is_empty() && (importees.is_empty() || importees.len() == with.items.len()) {
            return Ok(importees);
        }
        Err(Error::Query(QueryError::new(
            QueryErrorKind::Semantic,
            "le WITH qui ouvre un CALL { … } n'importe que des variables, sans les renommer ni \
             calculer : le reste va dans un second WITH",
        )))
    }

    /// Lie le sous-plan à la ligne externe par un `Apply` corrélé, ou le renvoie tel quel sans
    /// entrée externe. `rend` : ses lignes sortent avec la ligne externe ([`Self::rend`]).
    fn appliquer_sous_requete(
        shared_variables: Vec<String>,
        inner_plan: LogicalOperator,
        rend: bool,
        input: Option<LogicalOperator>,
    ) -> Result<LogicalOperator> {
        let inner_plan = if rend {
            inner_plan
        } else {
            jouer_pour_ses_ecritures(inner_plan)
        };
        match input {
            Some(outer) => Ok(LogicalOperator::Apply(ApplyOp {
                input: Box::new(outer),
                subplan: Box::new(inner_plan),
                shared_variables,
                optional: false,
            })),
            None => Ok(inner_plan),
        }
    }

    /// Translates `FOREACH (var IN list | clauses)`: an unwound list and its
    /// mutation pipeline, run once per input row, which comes out unchanged
    /// (see [`fermer_foreach`]).
    fn translate_foreach(
        &self,
        foreach: &ast::ForEachClause,
        input: Option<LogicalOperator>,
    ) -> Result<LogicalOperator> {
        // For standalone FOREACH (no preceding clause), use Empty as a single-row source.
        let input = input.unwrap_or(LogicalOperator::Empty);

        let list_expr = self.translate_expression(&foreach.list)?;

        // Unwind the list into individual rows
        let mut corps = LogicalOperator::Unwind(UnwindOp {
            input: Box::new(ouvrir_foreach(&input)),
            expression: list_expr,
            variable: foreach.variable.clone(),
            ordinality_var: None,
            offset_var: None,
        });

        // Chain the inner mutation clauses
        for clause in &foreach.clauses {
            corps = self.translate_clause(clause, Some(corps))?;
        }

        Ok(fermer_foreach(input, corps))
    }

    /// Extracts all named variables from a Cypher AST pattern.
    fn pattern_variables(pattern: &ast::Pattern) -> HashSet<String> {
        let mut vars = HashSet::new();
        match pattern {
            ast::Pattern::Node(node) => {
                if let Some(v) = &node.variable {
                    vars.insert(v.clone());
                }
            }
            ast::Pattern::Path(path) => {
                if let Some(v) = &path.start.variable {
                    vars.insert(v.clone());
                }
                for rel in &path.chain {
                    if let Some(v) = &rel.variable {
                        vars.insert(v.clone());
                    }
                    if let Some(v) = &rel.target.variable {
                        vars.insert(v.clone());
                    }
                }
            }
            ast::Pattern::NamedPath { name, pattern, .. } => {
                vars.insert(name.clone());
                vars.extend(Self::pattern_variables(pattern));
            }
        }
        vars
    }

    /// Translates comma-separated patterns, creating proper joins for shared
    /// variables instead of cross products.
    ///
    /// The first pattern receives `input` (to chain with prior clauses like
    /// UNWIND). Subsequent patterns that share variables with earlier patterns
    /// are translated independently and joined via `JoinOp` with equality
    /// conditions on the shared variables.
    ///
    /// The variables `input` already binds count as bound too: a pattern that
    /// comes back on one of them anywhere but at its start is joined on it,
    /// exactly like a later comma pattern (see `visible_variables`).
    /// Unicité des relations DANS une même clause MATCH (isomorphisme de
    /// relations, openCypher / Neo4j) : deux relations à un saut d'un même
    /// motif désignent toujours deux relations distinctes.
    /// `(a)-[r1:R]->(b)<-[r2:R]-(a)` ne rend donc rien sur `a -R-> b` seul.
    /// Deux clauses MATCH distinctes, elles, peuvent réemprunter la même
    /// relation : seules les relations introduites par CETTE clause sont
    /// comparées (`bound` vient des clauses précédentes et n'est pas touché).
    ///
    /// Une relation anonyme n'a pas de colonne d'arête ; on lui donne un nom
    /// interne pour la comparer. Les variables répétées dans la clause
    /// désignent la MÊME relation (jointure), elles ne sont pas comparées
    /// entre elles. Retourne les motifs réécrits et les paires à différencier.
    fn unicite_des_relations(
        patterns: &[ast::Pattern],
        nommer: &dyn Fn() -> String,
    ) -> (Vec<ast::Pattern>, Vec<String>, Vec<RelationLongue>) {
        fn nommer_chaine(
            pattern: &mut ast::Pattern,
            nommer: &dyn Fn() -> String,
            simples: &mut Vec<String>,
            longues: &mut Vec<RelationLongue>,
        ) {
            match pattern {
                ast::Pattern::Path(path) => {
                    for rel in &mut path.chain {
                        if rel.variable.is_none() {
                            // Anonyme, `-[*1..1]->` ne dit rien de plus que `-->`.
                            rel.length = rel.length.take().filter(|l| !une_seule_relation(l));
                            rel.variable = Some(nommer());
                        }
                        let Some(v) = rel.variable.clone() else {
                            continue;
                        };
                        if !donne_une_liste(rel) {
                            if !simples.contains(&v) {
                                simples.push(v);
                            }
                        } else if longues.iter().all(|longue| longue.nom != v) {
                            let types = rel.types.clone();
                            longues.push(RelationLongue { nom: v, types });
                        }
                    }
                }
                ast::Pattern::NamedPath {
                    path_function: None,
                    pattern,
                    ..
                } => nommer_chaine(pattern, nommer, simples, longues),
                // shortestPath / allShortestPaths : pas de relations à différencier ici.
                _ => {}
            }
        }

        let mut reecrits = patterns.to_vec();
        let (mut simples, mut longues) = (Vec::new(), Vec::new());
        for pattern in &mut reecrits {
            nommer_chaine(pattern, nommer, &mut simples, &mut longues);
        }
        if !unicite_a_confronter(&simples, &longues) {
            // Aucune paire à confronter : voir `unicite_a_confronter`.
            return (patterns.to_vec(), Vec::new(), Vec::new());
        }
        (reecrits, simples, longues)
    }

    fn translate_comma_patterns(
        &self,
        patterns: &[ast::Pattern],
        input: Option<LogicalOperator>,
    ) -> Result<LogicalOperator> {
        if patterns.is_empty() {
            return Err(Error::Query(QueryError::new(
                QueryErrorKind::Semantic,
                "Empty MATCH pattern",
            )));
        }

        // Relations à un saut de CETTE clause : nommées si anonymes, puis
        // différenciées deux à deux (voir `unicite_des_relations`).
        let (reecrits, relations, longues) =
            Self::unicite_des_relations(patterns, &|| self.next_anon_var());
        let patterns: &[ast::Pattern] = &reecrits;
        for relation in (relations.iter()).chain(longues.iter().map(|longue| &longue.nom)) {
            self.register_edge_variable(relation);
        }

        let pattern_vars: Vec<HashSet<String>> =
            patterns.iter().map(Self::pattern_variables).collect();

        // Ce que les clauses précédentes ont déjà lié. Le premier motif était
        // traduit sans regarder `input`. Un motif qui REVIENT sur une variable
        // liée ailleurs qu'à son départ — `MATCH (c)-[:T]->(f)
        // MATCH (c2)-[:T]->(f)` — produisait alors un `Expand` vers `f` sans
        // contrainte : une seconde colonne `f`, et le produit de toutes les
        // arêtes par toutes les arêtes au lieu des seuls commits de CE fichier
        // (résultat faux, sans erreur).
        let mut bound = input.as_ref().map(visible_variables).unwrap_or_default();

        // Chaque motif : chaîné à ce qui précède s'il peut s'y ANCRER (il
        // repart d'une variable liée ou s'y ferme : le coût est celui du
        // voisinage des lignes déjà là, pas celui d'un balayage) ; sinon,
        // traduit seul et joint sur les variables partagées (variable d'arête
        // déjà liée, variable liée qui n'est pas un nœud au départ, chemin
        // nommé ou de longueur variable, ou un nœud à propriétés en ligne qui
        // vaut mieux par son index). Sans variable partagée : chaîné, produit.
        let mut plan: Option<LogicalOperator> = input;
        for (index, pattern) in patterns.iter().enumerate() {
            // Le chemin d'un seul nœud lie deux variables de genres différents.
            if let ast::Pattern::NamedPath {
                name,
                pattern,
                path_function: None,
            } = pattern
                && let ast::Pattern::Node(node) = pattern.as_ref()
                && (bound.contains_key(name) || node.variable.as_ref() == Some(name))
            {
                return Err(Error::Query(QueryError::new(
                    QueryErrorKind::Semantic,
                    format!("Path variable '{name}' is already bound"),
                )));
            }
            // Une variable déjà liée à une valeur qui n'est PAS un nœud (ou une
            // arête) ne peut pas l'être dans le motif : erreur de type, comme
            // sous Neo4j — au lieu de joindre l'entier 1 au nœud n° 1.
            for (variable, kind) in Self::pattern_variable_kinds(pattern) {
                if kind != VariableKind::Other {
                    check_bound_kind(&variable, kind, &bound)?;
                }
            }
            let shared = Self::sorted_shared(&pattern_vars[index], &bound);
            plan = Some(match plan.take() {
                Some(left) if !shared.is_empty() && !Self::can_anchor(pattern, &bound) => {
                    let right = self.translate_pattern(pattern, None)?;
                    Self::join_on_shared(left, right, &shared)
                }
                left => self.translate_pattern(pattern, left)?,
            });
            bound.extend(Self::pattern_variable_kinds(pattern));
        }

        Ok(distinguer_relations(
            plan.expect("au moins un motif"),
            &relations,
            &longues,
            &|| self.next_anon_var(),
        ))
    }

    /// Variables d'un motif, avec ce qu'elles désignent une fois le motif
    /// traduit : un nœud, une arête (un saut), ou autre chose (liste d'arêtes
    /// d'une relation de longueur variable, chemin nommé).
    fn pattern_variable_kinds(pattern: &ast::Pattern) -> HashMap<String, VariableKind> {
        let mut kinds = HashMap::new();
        match pattern {
            ast::Pattern::Node(node) => {
                if let Some(v) = &node.variable {
                    kinds.insert(v.clone(), VariableKind::Node);
                }
            }
            ast::Pattern::Path(path) => {
                if let Some(v) = &path.start.variable {
                    kinds.insert(v.clone(), VariableKind::Node);
                }
                for rel in &path.chain {
                    if let Some(v) = &rel.variable {
                        let kind = if donne_une_liste(rel) {
                            VariableKind::EdgeList
                        } else {
                            VariableKind::Edge
                        };
                        kinds.insert(v.clone(), kind);
                    }
                    if let Some(v) = &rel.target.variable {
                        kinds.insert(v.clone(), VariableKind::Node);
                    }
                }
            }
            ast::Pattern::NamedPath { name, pattern, .. } => {
                kinds.extend(Self::pattern_variable_kinds(pattern));
                kinds.insert(name.clone(), VariableKind::Other);
            }
        }
        kinds
    }

    /// Variables communes à un motif et à ce qui est déjà lié, triées (le plan
    /// ne dépend pas de l'ordre d'itération d'un `HashSet`).
    fn sorted_shared(
        pattern_vars: &HashSet<String>,
        bound: &HashMap<String, VariableKind>,
    ) -> Vec<String> {
        let mut shared: Vec<String> = pattern_vars
            .iter()
            .filter(|v| bound.contains_key(*v))
            .cloned()
            .collect();
        shared.sort_unstable();
        shared
    }

    /// Jointure interne de deux plans sur l'égalité de leurs variables communes.
    fn join_on_shared(
        left: LogicalOperator,
        right: LogicalOperator,
        shared: &[String],
    ) -> LogicalOperator {
        let conditions = shared
            .iter()
            .map(|var| JoinCondition {
                left: LogicalExpression::Variable(var.clone()),
                right: LogicalExpression::Variable(var.clone()),
            })
            .collect();
        LogicalOperator::Join(JoinOp {
            left: Box::new(left),
            right: Box::new(right),
            join_type: JoinType::Inner,
            conditions,
        })
    }

    /// Vrai si le motif peut être chaîné à un plan qui lie `bound_vars` sans
    /// rien perdre : toute variable liée qu'il reprend est un NŒUD, et le motif
    /// peut repartir de l'un d'eux.
    fn can_anchor(pattern: &ast::Pattern, bound: &HashMap<String, VariableKind>) -> bool {
        let kind = |node: &ast::NodePattern| node.variable.as_ref().and_then(|v| bound.get(v));
        // Un départ déjà lié repart de sa colonne : le `NodeScan` du départ la
        // réutilise et re-déclare la variable nœud pour le lieur, quel que soit
        // son genre connu (nœud, ou inconnu : élément d'`UNWIND`, paramètre
        // d'un `CALL` — un `CALL { WITH f MATCH (f)<-… }` doit rester une
        // expansion, pas un balayage). Une valeur prouvée non-nœud est refusée
        // plus tôt (`check_bound_kind`). Une cible déjà liée est une fermeture
        // (filtre d'égalité) : son type n'importe pas.
        let start_ok = |node: &ast::NodePattern| {
            kind(node).is_none_or(|k| matches!(k, VariableKind::Node | VariableKind::Other))
        };
        match pattern {
            ast::Pattern::Node(node) => start_ok(node),
            ast::Pattern::Path(path) => {
                start_ok(&path.start)
                    && path
                        .chain
                        .iter()
                        .all(|rel| rel.variable.as_ref().is_none_or(|v| !bound.contains_key(v)))
                    && !Self::prefers_index_join(path, bound)
            }
            ast::Pattern::NamedPath { name, pattern, .. } => {
                !bound.contains_key(name)
                    && match pattern.as_ref() {
                        ast::Pattern::Node(node) => start_ok(node),
                        ast::Pattern::Path(path) => {
                            start_ok(&path.start)
                                && path.chain.iter().all(|rel| {
                                    rel.variable.as_ref().is_none_or(|v| !bound.contains_key(v))
                                })
                        }
                        _ => false,
                    }
            }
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
        let shares_a_node = path
            .chain
            .iter()
            .map(|rel| &rel.target)
            .chain(std::iter::once(&path.start))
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
        let lit_la_ligne = (path.start.properties.iter())
            .chain(path.chain.iter().flat_map(|rel| &rel.target.properties))
            .chain(path.chain.iter().flat_map(|rel| &rel.properties))
            .map(|(_, valeur)| valeur)
            .chain(
                path.chain
                    .iter()
                    .filter_map(|rel| rel.where_clause.as_ref()),
            )
            .any(vient_de_la_ligne);
        shares_a_node
            && !lit_la_ligne
            && (unbound_with_properties(&path.start)
                || path
                    .chain
                    .iter()
                    .any(|rel| unbound_with_properties(&rel.target)))
    }

    /// Rang du nœud du chemin d'où repartir : le premier nœud dont la variable
    /// est déjà liée À UN NŒUD (0 = le départ, `i` = la cible de `chain[i - 1]`).
    ///
    /// Repartir d'un nœud qui n'est pas le départ parcourt à REBOURS les
    /// relations qui le précèdent : impossible pour une relation de longueur
    /// variable ou un chemin nommé (`forward_only`), dont l'ordre compte.
    fn anchor_index(
        path: &ast::PathPattern,
        bound: &HashMap<String, VariableKind>,
        forward_only: bool,
    ) -> Option<usize> {
        let est_noeud_lie = |node: &ast::NodePattern| {
            node.variable
                .as_ref()
                .is_some_and(|v| bound.get(v) == Some(&VariableKind::Node))
        };
        if est_noeud_lie(&path.start) {
            return Some(0);
        }
        if forward_only {
            return None;
        }
        let rang = path
            .chain
            .iter()
            .position(|rel| est_noeud_lie(&rel.target))?;
        path.chain[..=rang]
            .iter()
            .all(|rel| rel.length.is_none())
            .then_some(rang + 1)
    }

    /// Traduit le premier nœud d'un motif chaîné à `input`.
    ///
    /// Si `input` lie déjà sa variable, le planificateur ne rejoue pas son
    /// `NodeScan` : le label que ce scan portait ne serait pas vérifié
    /// (`MATCH (f:File) … MATCH (f:Commit)<-…` rendait des lignes). Il l'est
    /// ici, par un filtre sur la variable liée.
    fn translate_first_node(
        &self,
        node: &ast::NodePattern,
        input: Option<LogicalOperator>,
    ) -> Result<LogicalOperator> {
        let rebound_label = match (&node.variable, node.labels.first(), &input) {
            (Some(variable), Some(label), Some(input))
                if visible_variables(input).contains_key(variable) =>
            {
                Some((variable.clone(), label.clone()))
            }
            _ => None,
        };
        let plan = self.translate_node_pattern(node, input)?;
        Ok(match rebound_label {
            Some((variable, label)) => wrap_filter(
                plan,
                LogicalExpression::FunctionCall {
                    name: "hasLabel".into(),
                    args: vec![
                        LogicalExpression::Variable(variable),
                        LogicalExpression::Literal(Value::from(label)),
                    ],
                    distinct: false,
                },
            ),
            None => plan,
        })
    }

    /// Les disjonctions et négations se testent sur le nœud, qu'il vienne
    /// d'un balayage, d'un saut ou d'une variable déjà liée.
    fn filtrer_etiquettes(
        &self,
        node: &ast::NodePattern,
        variable: &str,
        plan: LogicalOperator,
    ) -> Result<LogicalOperator> {
        let Some(labels) = &node.label_expression else {
            return Ok(plan);
        };
        let predicate = labels.predicate(&ast::Expression::Variable(variable.to_string()));
        Ok(wrap_filter(plan, self.translate_expression(&predicate)?))
    }

    /// Contraintes qu'un motif de nœud écrit (labels, propriétés), posées en
    /// filtres sur une variable qui existe déjà dans `plan`.
    fn filter_node_constraints(
        &self,
        node: &ast::NodePattern,
        variable: &str,
        mut plan: LogicalOperator,
    ) -> Result<LogicalOperator> {
        plan = self.filtrer_etiquettes(node, variable, plan)?;
        for label in &node.labels {
            plan = wrap_filter(
                plan,
                LogicalExpression::FunctionCall {
                    name: "hasLabel".into(),
                    args: vec![
                        LogicalExpression::Variable(variable.to_string()),
                        LogicalExpression::Literal(Value::from(label.clone())),
                    ],
                    distinct: false,
                },
            );
        }
        if !node.properties.is_empty() {
            let predicate = self.build_property_predicate(variable, &node.properties)?;
            plan = wrap_filter(plan, predicate);
        }
        Ok(plan)
    }

    fn translate_match(
        &self,
        match_clause: &ast::MatchClause,
        input: Option<LogicalOperator>,
    ) -> Result<LogicalOperator> {
        self.translate_comma_patterns(&match_clause.patterns, input)
    }

    /// Un `OPTIONAL MATCH` et son `WHERE`, qui fait partie du motif optionnel : sans
    /// correspondance qui le satisfasse, la ligne reste, complétée de NULL (obrain#509).
    fn translate_optional_match(
        &self,
        match_clause: &ast::MatchClause,
        condition: Option<&ast::WhereClause>,
        input: Option<LogicalOperator>,
    ) -> Result<LogicalOperator> {
        // OPTIONAL MATCH uses LEFT JOIN semantics. En tête de requête, la clause
        // a une ligne d'entrée implicite (une ligne vide), comme Neo4j : sans
        // correspondance elle rend une ligne à NULL (obrain#179).
        let input = input.unwrap_or(LogicalOperator::Empty);

        // `OPTIONAL MATCH shortestPath((f)-[..]-(co))` dont les DEUX extrémités
        // sont déjà liées : une recherche par ligne de gauche, pas un produit
        // `NodeScan(f) x NodeScan(co)` apparié après coup (obrain#228).
        if condition.is_none()
            && let Some(correle) = Self::optional_shortest_path_correle(match_clause, &input)
        {
            return Ok(correle);
        }

        // Le motif et sa condition : le corps d'une sous-requête de la ligne.
        let corps = ast::Query {
            clauses: std::iter::once(ast::Clause::Match(match_clause.clone()))
                .chain(condition.cloned().map(ast::Clause::Where))
                .collect(),
            span: None,
        };
        let avant = self.scope_kinds.replace(visible_variables(&input));
        let right = self.translate_sous_requete(&corps);
        *self.scope_kinds.borrow_mut() = avant;

        Ok(LogicalOperator::LeftJoin(LeftJoinOp {
            left: Box::new(input),
            right: Box::new(right?),
            condition: None,
        }))
    }

    /// Corrèle un `OPTIONAL MATCH` d'un `shortestPath` / `allShortestPaths`
    /// dont les deux extrémités sont déjà liées à gauche : `Apply` optionnel
    /// qui importe ces deux variables, dont le sous-plan est la recherche sur
    /// un `ParameterScan`. Le sous-plan ne rend que le chemin et les colonnes
    /// qui le portent (les extrémités restent celles de gauche) ; sans
    /// chemin, l'`Apply` optionnel rend NULL.
    ///
    /// `None` pour tout autre motif (extrémité non liée, étiquette ou
    /// propriétés en ligne, plusieurs motifs, plusieurs relations) : l'appelant
    /// garde alors la jointure externe.
    fn optional_shortest_path_correle(
        match_clause: &ast::MatchClause,
        input: &LogicalOperator,
    ) -> Option<LogicalOperator> {
        let [
            ast::Pattern::NamedPath {
                name,
                path_function: Some(func),
                pattern,
            },
        ] = match_clause.patterns.as_slice()
        else {
            return None;
        };
        let ast::Pattern::Path(path) = pattern.as_ref() else {
            return None;
        };
        let [rel] = path.chain.as_slice() else {
            return None;
        };
        let nu = |n: &ast::NodePattern| {
            n.labels.is_empty() && n.label_expression.is_none() && n.properties.is_empty()
        };
        if !nu(&path.start) || !nu(&rel.target) {
            return None;
        }
        let (source_var, target_var) = (path.start.variable.clone()?, rel.target.variable.clone()?);
        let visibles = visible_variables(input);
        let lie = |v: &String| visibles.get(v) == Some(&VariableKind::Node);
        if source_var == target_var || !lie(&source_var) || !lie(&target_var) {
            return None;
        }
        let direction = match rel.direction {
            ast::Direction::Outgoing => ExpandDirection::Outgoing,
            ast::Direction::Incoming => ExpandDirection::Incoming,
            ast::Direction::Undirected => ExpandDirection::Both,
        };
        let (min_hops, max_hops) = Self::bornes_du_plus_court_chemin(path).ok()?;
        let recherche = LogicalOperator::ShortestPath(ShortestPathOp {
            input: Box::new(LogicalOperator::ParameterScan(ParameterScanOp {
                columns: vec![source_var.clone(), target_var.clone()],
            })),
            source_var: source_var.clone(),
            target_var: target_var.clone(),
            edge_types: rel.types.clone(),
            direction,
            path_alias: name.clone(),
            edge_variable: rel.variable.clone(),
            all_paths: matches!(func, ast::PathFunction::AllShortestPaths),
            selection: Default::default(),
            min_hops,
            max_hops,
        });
        let du_chemin = [
            format!("_path_length_{name}"),
            format!("_path_nodes_{name}"),
            format!("_path_edges_{name}"),
            name.clone(),
        ];
        let du_chemin = du_chemin.into_iter().chain(rel.variable.clone());
        let sous_plan = LogicalOperator::Project(ProjectOp {
            projections: du_chemin
                .map(|colonne| Projection {
                    expression: LogicalExpression::Variable(colonne.clone()),
                    alias: Some(colonne),
                })
                .collect(),
            input: Box::new(recherche),
            pass_through_input: false,
        });
        let apply = LogicalOperator::Apply(ApplyOp {
            input: Box::new(input.clone()),
            subplan: Box::new(sous_plan),
            shared_variables: vec![source_var, target_var],
            optional: true,
        });
        Some(apply)
    }

    /// Les bornes d'un motif `shortestPath`, ou l'erreur qui dit ce qu'il ne suit pas.
    fn bornes_du_plus_court_chemin(path: &ast::PathPattern) -> Result<(u32, Option<u32>)> {
        let (min_hops, max_hops) = match path.chain.first().and_then(|rel| rel.length.as_ref()) {
            Some(bornes) => (bornes.min.unwrap_or(1), bornes.max),
            None => (1, Some(1)),
        };
        let conditionnee = path.chain.iter().any(|rel| !rel.properties.is_empty());
        bornes_du_plus_court_chemin(path.chain.len(), conditionnee, min_hops, max_hops)
    }

    fn translate_pattern(
        &self,
        pattern: &ast::Pattern,
        input: Option<LogicalOperator>,
    ) -> Result<LogicalOperator> {
        match pattern {
            ast::Pattern::Node(node_pattern) => self.translate_first_node(node_pattern, input),
            ast::Pattern::Path(path_pattern) => self.translate_path_pattern(path_pattern, input),
            ast::Pattern::NamedPath {
                name,
                path_function,
                pattern,
            } => {
                // Check if this is a path function (shortestPath/allShortestPaths)
                if let Some(func) = path_function {
                    self.translate_shortest_path(name, *func, pattern, input)
                } else {
                    // Pass the path alias through to the inner pattern
                    self.translate_pattern_with_alias(pattern, input, Some(name.clone()))
                }
            }
        }
    }

    fn translate_node_pattern(
        &self,
        node: &ast::NodePattern,
        input: Option<LogicalOperator>,
    ) -> Result<LogicalOperator> {
        let variable = node
            .variable
            .clone()
            .unwrap_or_else(|| self.next_anon_var());
        let label = node.labels.first().cloned();

        let mut plan = LogicalOperator::NodeScan(NodeScanOp {
            variable: variable.clone(),
            label,
            input: input.map(Box::new),
            pushdown_hint: None,
        });

        // Add hasLabel filters for additional labels (AND semantics).
        // First label is used in NodeScan for scan-time filtering; remaining
        // labels are checked via post-scan Filter.
        if node.labels.len() > 1 {
            let mut combined: Option<LogicalExpression> = None;
            for extra_label in &node.labels[1..] {
                let check = LogicalExpression::FunctionCall {
                    name: "hasLabel".into(),
                    args: vec![
                        LogicalExpression::Variable(variable.clone()),
                        LogicalExpression::Literal(Value::String(extra_label.clone().into())),
                    ],
                    distinct: false,
                };
                combined = Some(match combined {
                    None => check,
                    Some(prev) => LogicalExpression::Binary {
                        left: Box::new(prev),
                        op: crate::query::plan::BinaryOp::And,
                        right: Box::new(check),
                    },
                });
            }
            if let Some(predicate) = combined {
                plan = wrap_filter(plan, predicate);
            }
        }

        plan = self.filtrer_etiquettes(node, &variable, plan)?;

        // Add filter for inline properties (e.g., {city: 'NYC'})
        if !node.properties.is_empty() {
            let predicate = self.build_property_predicate(&variable, &node.properties)?;
            plan = wrap_filter(plan, predicate);
        }

        Ok(plan)
    }

    /// Builds a predicate expression for property filters like {name: 'Alix', city: 'NYC'}.
    fn build_property_predicate(
        &self,
        variable: &str,
        properties: &[(String, ast::Expression)],
    ) -> Result<LogicalExpression> {
        let predicates = properties
            .iter()
            .map(|(prop_name, prop_value)| {
                let left = LogicalExpression::Property {
                    variable: variable.to_string(),
                    property: prop_name.clone(),
                };
                let right = self.translate_expression(prop_value)?;
                Ok(LogicalExpression::Binary {
                    left: Box::new(left),
                    op: BinaryOp::Eq,
                    right: Box::new(right),
                })
            })
            .collect::<Result<Vec<_>>>()?;

        combine_with_and(predicates)
    }

    fn translate_path_pattern(
        &self,
        path: &ast::PathPattern,
        input: Option<LogicalOperator>,
    ) -> Result<LogicalOperator> {
        self.translate_path_pattern_with_alias(path, input, None)
    }

    /// Traduit un chemin `(n0)-[r1]-(n1)…-[rk]-(nk)`.
    ///
    /// Une variable de nœud que `input` lie déjà, ou que le chemin a déjà
    /// posée, n'est jamais liée une seconde fois :
    ///
    /// - le chemin REPART du premier nœud déjà lié (`anchor_index`) : les
    ///   relations qui le suivent sont parcourues dans leur sens, celles qui le
    ///   précèdent à rebours. `MATCH (c2)-[:T]->(f)` avec `f` lié est une
    ///   expansion depuis `f`, pas un balayage de `c2` ;
    /// - tout AUTRE nœud déjà lié est une fermeture : l'expansion arrive sur
    ///   une variable interne, qu'un filtre égale à la variable liée
    ///   (`expand_relationship`). C'est aussi ce qui ferme un cycle
    ///   `(a)-->(b)-->(a)`.
    fn translate_path_pattern_with_alias(
        &self,
        path: &ast::PathPattern,
        input: Option<LogicalOperator>,
        path_alias: Option<String>,
    ) -> Result<LogicalOperator> {
        let mut bound = input.as_ref().map(visible_variables).unwrap_or_default();
        let anchor = Self::anchor_index(path, &bound, path_alias.is_some()).unwrap_or(0);

        // Le nœud de rang i : le départ, puis la cible de chaque relation.
        let node_at = |rang: usize| -> &ast::NodePattern {
            if rang == 0 {
                &path.start
            } else {
                &path.chain[rang - 1].target
            }
        };

        // Nœud d'ancrage. Au rang 0, c'est le `NodeScan` habituel (le
        // planificateur réutilise la variable si `input` la lie déjà — auquel
        // cas ses labels, que le scan ne rejoue pas, sont vérifiés ici).
        // Ailleurs, la variable existe déjà : seules ses contraintes s'ajoutent.
        let mut plan = if anchor == 0 {
            self.translate_first_node(&path.start, input)?
        } else {
            let node = node_at(anchor);
            let variable = node.variable.clone().expect("un nœud d'ancrage est nommé");
            let input = input.expect("un ancrage hors du départ vient de `input`");
            self.filter_node_constraints(node, &variable, input)?
        };
        let anchor_variable = Self::get_last_variable_or(&plan, node_at(anchor));
        bound.insert(anchor_variable.clone(), VariableKind::Node);

        // En avant depuis l'ancre.
        // (obrain#189) Un motif nomme compose a un alias PAR SEGMENT : `p` + marqueur + `i`
        // pour chaque relation sauf la derniere, qui porte `p`. Le planificateur
        // enchaine le chemin de chaque segment sur le precedent (voir
        // marqueur de la requete) ; avec un alias commun, chaque expansion ecrasait
        // les colonnes de la precedente et `p` ne gardait que le dernier saut.
        let dernier_rang = path.chain.len().saturating_sub(1);
        let mut current = anchor_variable.clone();
        for (rang, rel) in path.chain.iter().enumerate().skip(anchor) {
            let alias_segment = path_alias.as_ref().map(|alias| {
                if rang == dernier_rang {
                    alias.clone()
                } else {
                    crate::query::plan::alias_segment(alias, rang, &self.marqueur_segment)
                }
            });
            let (next_plan, next) = self.expand_relationship(
                rel,
                &rel.target,
                false,
                current,
                plan,
                alias_segment,
                &mut bound,
            )?;
            plan = next_plan;
            current = next;
        }

        // À rebours depuis l'ancre, jusqu'au départ.
        let mut current = anchor_variable;
        for rang in (0..anchor).rev() {
            let (next_plan, next) = self.expand_relationship(
                &path.chain[rang],
                node_at(rang),
                true,
                current,
                plan,
                None,
                &mut bound,
            )?;
            plan = next_plan;
            current = next;
        }

        Ok(plan)
    }

    /// Variable du nœud d'ancrage : celle qu'il nomme, sinon celle que la
    /// traduction du nœud vient de générer.
    fn get_last_variable_or(plan: &LogicalOperator, node: &ast::NodePattern) -> String {
        node.variable.clone().unwrap_or_else(|| {
            Self::get_last_variable(plan).expect("un motif de nœud finit par son NodeScan")
        })
    }

    /// Translates a pattern with an optional path alias.
    fn translate_pattern_with_alias(
        &self,
        pattern: &ast::Pattern,
        input: Option<LogicalOperator>,
        path_alias: Option<String>,
    ) -> Result<LogicalOperator> {
        match pattern {
            ast::Pattern::Node(node) => {
                let Some(alias) = path_alias else {
                    return self.translate_first_node(node, input);
                };
                // p = (a) équivaut à p = (a)-[*0..0]->() (#588). La borne
                // haute nulle dispense de lire les voisins et le même opérateur
                // fournit p, sa longueur et ses deux listes, comme pour tout chemin.
                let chemin = ast::PathPattern {
                    start: node.clone(),
                    chain: vec![ast::RelationshipPattern {
                        variable: None,
                        types: Vec::new(),
                        direction: ast::Direction::Outgoing,
                        length: Some(ast::LengthRange {
                            min: Some(0),
                            max: Some(0),
                        }),
                        properties: Vec::new(),
                        where_clause: None,
                        target: ast::NodePattern {
                            variable: Some(format!("_{}cible_{alias}", self.marqueur_segment)),
                            ..Default::default()
                        },
                        span: None,
                    }],
                    span: node.span,
                };
                self.translate_path_pattern_with_alias(&chemin, input, Some(alias))
            }
            ast::Pattern::Path(path_pattern) => {
                self.translate_path_pattern_with_alias(path_pattern, input, path_alias)
            }
            ast::Pattern::NamedPath {
                name,
                path_function,
                pattern: inner,
            } => {
                // Use the outer path alias if none was passed, otherwise use the inner one
                let alias = path_alias.or_else(|| Some(name.clone()));
                if let Some(func) = path_function {
                    self.translate_shortest_path(name, *func, inner, input)
                } else {
                    self.translate_pattern_with_alias(inner, input, alias)
                }
            }
        }
    }

    fn translate_shortest_path(
        &self,
        path_alias: &str,
        path_function: ast::PathFunction,
        pattern: &ast::Pattern,
        input: Option<LogicalOperator>,
    ) -> Result<LogicalOperator> {
        // Extract the path pattern from the inner pattern
        let path = match pattern {
            ast::Pattern::Path(p) => p,
            ast::Pattern::Node(_) => {
                return Err(Error::Query(QueryError::new(
                    QueryErrorKind::Semantic,
                    "shortestPath requires a path pattern, not a node",
                )));
            }
            ast::Pattern::NamedPath { pattern: inner, .. } => {
                // Recursively get the path pattern
                if let ast::Pattern::Path(p) = inner.as_ref() {
                    p
                } else {
                    return Err(Error::Query(QueryError::new(
                        QueryErrorKind::Semantic,
                        "shortestPath requires a path pattern",
                    )));
                }
            }
        };

        let (min_hops, max_hops) = Self::bornes_du_plus_court_chemin(path)?;
        let rel = &path.chain[0];

        // Les deux bouts : un nœud déjà lié est réutilisé, ses étiquettes et ses propriétés
        // sont vérifiées.
        let source = self.translate_first_node(&path.start, input)?;
        let source_var = Self::get_last_variable_or(&source, &path.start);
        let bouts = self.translate_first_node(&rel.target, Some(source))?;
        let target_var = Self::get_last_variable_or(&bouts, &rel.target);

        Ok(LogicalOperator::ShortestPath(ShortestPathOp {
            input: Box::new(bouts),
            source_var,
            target_var,
            edge_types: rel.types.clone(),
            direction: match rel.direction {
                ast::Direction::Outgoing => ExpandDirection::Outgoing,
                ast::Direction::Incoming => ExpandDirection::Incoming,
                ast::Direction::Undirected => ExpandDirection::Both,
            },
            path_alias: path_alias.to_string(),
            edge_variable: rel.variable.clone(),
            all_paths: matches!(path_function, ast::PathFunction::AllShortestPaths),
            selection: Default::default(),
            min_hops,
            max_hops,
        }))
    }

    /// Parcourt une relation depuis `from_variable` jusqu'au nœud `to`.
    ///
    /// `reversed` : la relation est parcourue de sa cible vers sa source (le
    /// chemin repart d'un nœud lié qui n'est pas son départ) ; sa direction
    /// est alors inversée, ses contraintes sont les mêmes.
    ///
    /// Si la variable de `to` est déjà liée (`bound`), l'expansion arrive sur
    /// une variable interne et un filtre l'égale à la variable liée : la
    /// relation est VÉRIFIÉE entre deux nœuds connus, elle n'en lie pas un
    /// nouveau du même nom.
    ///
    /// Rend le plan et le nom de la variable du nœud d'arrivée.
    #[allow(clippy::too_many_arguments)]
    fn expand_relationship(
        &self,
        rel: &ast::RelationshipPattern,
        to: &ast::NodePattern,
        reversed: bool,
        from_variable: String,
        input: LogicalOperator,
        path_alias: Option<String>,
        bound: &mut HashMap<String, VariableKind>,
    ) -> Result<(LogicalOperator, String)> {
        let (min_hops, max_hops) = if let Some(range) = &rel.length {
            (range.min.unwrap_or(1), range.max)
        } else {
            (1, Some(1))
        };
        let single_hop = min_hops == 1 && max_hops == Some(1);
        if !single_hop && !rel.properties.is_empty() {
            // Les propriétés en ligne d'une relation de longueur variable portent
            // sur CHAQUE relation du chemin ; elles n'étaient pas filtrées du tout
            // (le motif rendait des chemins qui ne les respectent pas). Refusées
            // franchement tant qu'un filtre sur la liste des relations n'existe pas.
            return Err(Error::Query(QueryError::new(
                QueryErrorKind::Semantic,
                "les propriétés en ligne d'une relation de longueur variable ne sont pas \
                 prises en charge (elles ne seraient pas filtrées) : utiliser \
                 `WHERE all(r IN <relation> WHERE r.<propriété> = …)`",
            )));
        }

        // Une relation anonyme qui porte des propriétés a besoin d'une variable
        // pour qu'on puisse les filtrer.
        let edge_variable = rel
            .variable
            .clone()
            .or_else(|| (single_hop && !rel.properties.is_empty()).then(|| self.next_anon_var()));
        if let Some(ref ev) = edge_variable {
            self.register_edge_variable(ev);
        }

        // Fermeture : la cible est déjà liée.
        let closes_on = to
            .variable
            .as_ref()
            .filter(|v| bound.contains_key(*v))
            .cloned();
        let to_variable = match (&closes_on, &to.variable) {
            (Some(_), _) | (None, None) => self.next_anon_var(),
            (None, Some(variable)) => variable.clone(),
        };

        let direction = match (rel.direction, reversed) {
            (ast::Direction::Outgoing, false) | (ast::Direction::Incoming, true) => {
                ExpandDirection::Outgoing
            }
            (ast::Direction::Incoming, false) | (ast::Direction::Outgoing, true) => {
                ExpandDirection::Incoming
            }
            (ast::Direction::Undirected, _) => ExpandDirection::Both,
        };

        let mut result = LogicalOperator::Expand(ExpandOp {
            from_variable,
            to_variable: to_variable.clone(),
            edge_variable: edge_variable.clone(),
            direction,
            edge_types: rel.types.clone(),
            min_hops,
            max_hops,
            repeated: rel.variable.is_some() && donne_une_liste(rel),
            input: Box::new(input),
            path_alias,
            // Isomorphisme de relations (obrain#182) : dans un chemin de
            // longueur variable, une relation ne sert qu'une fois (Neo4j). Un
            // saut simple reste en Walk : une seule arête, c'est équivalent, et
            // les raccourcis du planificateur (comptages, pushdown) l'exigent.
            path_mode: if rel.length.is_some() {
                PathMode::Trail
            } else {
                PathMode::Walk
            },
            backwards: false,
        });

        if let Some(bound_variable) = &closes_on {
            result = wrap_filter(
                result,
                LogicalExpression::Binary {
                    left: Box::new(LogicalExpression::Variable(to_variable.clone())),
                    op: BinaryOp::Eq,
                    right: Box::new(LogicalExpression::Variable(bound_variable.clone())),
                },
            );
        }

        // Contraintes du nœud d'arrivée : TOUS ses labels et ses propriétés
        // en ligne (seul le premier label était vérifié, les propriétés
        // jamais : `(a)-[:T]->(f:File {path: 'x'})` rendait tous les fichiers).
        result = self.filter_node_constraints(to, &to_variable, result)?;

        // Propriétés en ligne de la relation (`-[:T {w: 1}]->`), jamais
        // vérifiées jusqu'ici.
        if single_hop
            && !rel.properties.is_empty()
            && let Some(ev) = &edge_variable
        {
            let predicate = self.build_property_predicate(ev, &rel.properties)?;
            result = wrap_filter(result, predicate);
        }

        // Apply inline WHERE clause from relationship pattern: -[r WHERE expr]->
        if let Some(where_expr) = &rel.where_clause {
            let predicate = self.translate_expression(where_expr)?;
            result = wrap_filter(result, predicate);
        }

        let arrival = closes_on.unwrap_or(to_variable);
        bound.insert(arrival.clone(), VariableKind::Node);
        Ok((result, arrival))
    }

    fn translate_where(
        &self,
        where_clause: &ast::WhereClause,
        input: Option<LogicalOperator>,
    ) -> Result<LogicalOperator> {
        let input = input.ok_or_else(|| {
            Error::Query(QueryError::new(
                QueryErrorKind::Semantic,
                "WHERE requires input",
            ))
        })?;

        self.filtrer(input, &where_clause.predicate)
    }

    /// Pose un `WHERE` au-dessus de `input`. Ses compréhensions de motif sont calculées
    /// dessous.
    fn filtrer(
        &self,
        input: LogicalOperator,
        predicat: &ast::Expression,
    ) -> Result<LogicalOperator> {
        let predicate = self.translate_predicat(predicat)?;
        let (input, predicate) = if oblige_a_relever(&predicate) {
            self.releveur(|r| r.expression(input, predicate))?
        } else {
            (input, predicate)
        };
        Ok(wrap_filter(input, predicate))
    }

    /// Relève des sous-requêtes selon les règles de Cypher.
    fn releveur<T>(&self, relever: impl FnOnce(Releveur<'_>) -> T) -> T {
        relever(Releveur {
            semantique: AggregateSemantics::OpenCypher,
            nom_neuf: &|| self.next_anon_var(),
        })
    }

    fn translate_with(
        &self,
        with_clause: &ast::WithClause,
        input: Option<LogicalOperator>,
    ) -> Result<LogicalOperator> {
        // WITH can work with or without prior input (e.g., standalone WITH [1,2,3] AS nums)
        // If there's no input, use Empty which produces a single row for projection evaluation
        let mut input = input.unwrap_or(LogicalOperator::Empty);

        // `WITH *, expr AS alias` : on explicite `*` en variables de la portee
        // (tri stable, sans variables internes) suivies des items, puis on
        // traite le `WITH` comme un `WITH` explicite.
        if with_clause.is_wildcard && !with_clause.items.is_empty() {
            let mut noms: Vec<String> = visible_variables(&input)
                .into_keys()
                .filter(|n| !n.starts_with('_'))
                .filter(|n| {
                    !with_clause
                        .items
                        .iter()
                        .any(|i| i.alias.as_deref() == Some(n.as_str()))
                })
                .collect();
            noms.sort();
            let mut items: Vec<ast::ProjectionItem> = noms
                .into_iter()
                .map(|n| ast::ProjectionItem {
                    expression: ast::Expression::Variable(n),
                    alias: None,
                    span: None,
                })
                .collect();
            items.extend(with_clause.items.iter().cloned());
            let explicite = ast::WithClause {
                is_wildcard: false,
                items,
                ..with_clause.clone()
            };
            return self.translate_with(&explicite, Some(input));
        }

        // WITH *: skip projection, all variables pass through unchanged
        if with_clause.is_wildcard {
            self.clause_triee.set(ClauseTriee::default());
            let mut plan = input;

            if let Some(where_clause) = &with_clause.where_clause {
                plan = self.filtrer(plan, &where_clause.predicate)?;
            }

            if with_clause.distinct {
                plan = wrap_distinct(plan);
            }

            return Ok(plan);
        }

        // Check if WITH contains aggregate functions (e.g. WITH collect(n) AS people)
        let has_aggregates = with_clause
            .items
            .iter()
            .any(|item| contains_aggregate(&item.expression));
        self.clause_triee.set(ClauseTriee {
            un_return: false,
            agrege: has_aggregates,
        });

        let mut plan = if has_aggregates {
            let (aggregates, group_by, mut post_return) = self
                .extract_aggregates_and_groups_from_items(&mut input, &with_clause.items, false)?;

            let agg_op = LogicalOperator::Aggregate(AggregateOp {
                semantics: AggregateSemantics::OpenCypher,
                group_by,
                aggregates,
                input: Box::new(input),
                having: None,
            });
            let agg_op = self.releveur(|r| r.sur_le_groupe(agg_op, post_return.as_mut()))?;

            if let Some(return_items) = post_return {
                let projections = return_items
                    .into_iter()
                    .map(|item| Projection {
                        expression: item.expression,
                        alias: item.alias,
                    })
                    .collect();
                LogicalOperator::Project(ProjectOp {
                    projections,
                    input: Box::new(agg_op),
                    pass_through_input: false,
                })
            } else {
                agg_op
            }
        } else {
            let projections: Vec<Projection> = with_clause
                .items
                .iter()
                .map(|item| {
                    Ok(Projection {
                        expression: self.translate_projection(&item.expression)?,
                        alias: item.alias.clone(),
                    })
                })
                .collect::<Result<_>>()?;

            // Lift subqueries into Apply + Aggregate
            let (input, projections) =
                if (projections.iter()).any(|p| a_relever(&p.expression, &input)) {
                    let items: Vec<ReturnItem> = projections
                        .into_iter()
                        .map(|p| ReturnItem {
                            expression: p.expression,
                            alias: p.alias,
                        })
                        .collect();
                    let (rewritten_input, rewritten_items) =
                        self.releveur(|r| r.colonnes(input, items))?;
                    let projections = rewritten_items
                        .into_iter()
                        .map(|item| Projection {
                            expression: item.expression,
                            alias: item.alias,
                        })
                        .collect();
                    (rewritten_input, projections)
                } else {
                    (input, projections)
                };

            LogicalOperator::Project(ProjectOp {
                projections,
                input: Box::new(input),
                pass_through_input: false,
            })
        };

        if let Some(where_clause) = &with_clause.where_clause {
            // Le `WHERE` d'un `WITH` voit les colonnes du `WITH`.
            *self.scope_kinds.borrow_mut() = visible_variables(&plan);
            plan = self.filtrer(plan, &where_clause.predicate)?;
        }

        if with_clause.distinct {
            plan = wrap_distinct(plan);
        }

        // Un `WITH` ferme la portée : seules ses colonnes de sortie restent des
        // arêtes. `edge_variables` est consulté par nom (`SET x.p = …` écrit sur
        // une arête si `x` en est une) : sans cette remise à jour, `x` lié à une
        // arête avant le `WITH` puis réemployé comme NŒUD après lui écrivait sur
        // l'arête n° 1.
        let aretes = visible_variables(&plan)
            .into_iter()
            .filter_map(|(nom, genre)| (genre == VariableKind::Edge).then_some(nom))
            .collect();
        *self.edge_variables.borrow_mut() = aretes;

        Ok(plan)
    }

    fn translate_unwind(
        &self,
        unwind_clause: &ast::UnwindClause,
        input: Option<LogicalOperator>,
    ) -> Result<LogicalOperator> {
        // UNWIND can work with or without prior input
        // If there's no input, create an implicit single row (Empty with one result)
        let input = input.unwrap_or(LogicalOperator::Empty);

        // Comme dans WITH, calculer les sous-requêtes sur la ligne courante
        // avant de dérouler la liste. Une compréhension de motif ne peut pas
        // être évaluée directement par l'opérateur UNWIND (#588).
        let expression = self.translate_projection(&unwind_clause.expression)?;
        let (input, expression) = if a_relever(&expression, &input) {
            self.releveur(|r| r.expression(input, expression))?
        } else {
            (input, expression)
        };

        Ok(LogicalOperator::Unwind(UnwindOp {
            expression,
            variable: unwind_clause.variable.clone(),
            ordinality_var: None,
            offset_var: None,
            input: Box::new(input),
        }))
    }

    /// CREATE et MERGE ont besoin d'une liste précise d'étiquettes à écrire.
    fn verifier_etiquettes_ecrites(node: &ast::NodePattern) -> Result<()> {
        if node.label_expression.is_some() {
            return Err(Error::Query(QueryError::new(
                QueryErrorKind::Semantic,
                "CREATE and MERGE require a conjunction of node labels",
            )));
        }
        Ok(())
    }

    fn translate_merge_statement(&self, merge: &ast::MergeClause) -> Result<LogicalPlan> {
        let op = self.translate_merge(merge, None)?;
        Ok(LogicalPlan::new(op))
    }

    fn translate_merge(
        &self,
        merge_clause: &ast::MergeClause,
        input: Option<LogicalOperator>,
    ) -> Result<LogicalOperator> {
        let input = input.unwrap_or(LogicalOperator::Empty);
        let pattern = &merge_clause.pattern;

        // Check if this is a relationship (path) pattern
        let path = match pattern {
            ast::Pattern::Path(path) if !path.chain.is_empty() => Some(path),
            ast::Pattern::NamedPath { pattern: inner, .. } => match inner.as_ref() {
                ast::Pattern::Path(path) if !path.chain.is_empty() => Some(path),
                _ => None,
            },
            _ => None,
        };

        if let Some(path) = path {
            return self.translate_merge_relationship(path, merge_clause, input);
        }

        // Node-only MERGE
        let node = match pattern {
            ast::Pattern::Node(n) => n,
            ast::Pattern::Path(path) => &path.start,
            ast::Pattern::NamedPath { pattern: inner, .. } => match inner.as_ref() {
                ast::Pattern::Node(n) => n,
                ast::Pattern::Path(path) => &path.start,
                _ => {
                    return Err(Error::Query(QueryError::new(
                        QueryErrorKind::Semantic,
                        "MERGE NamedPath must contain a node or path",
                    )));
                }
            },
        };

        Self::verifier_etiquettes_ecrites(node)?;
        let variable = node
            .variable
            .clone()
            .unwrap_or_else(|| format!("_merge_{}", 0));
        if node.variable.is_some() && (!node.labels.is_empty() || !node.properties.is_empty()) {
            Liees::a_l_entree("MERGE", &input).lier_un_noeud(&variable)?;
        }
        let labels: Vec<String> = node.labels.clone();

        let actions = self.actions(&variable, merge_clause)?;
        let created_flag = actions.suite.temoin(|| self.next_anon_var());
        let fusion = LogicalOperator::Merge(MergeOp {
            variable,
            labels,
            match_properties: self.translate_properties(&node.properties)?,
            on_create: actions.on_create,
            on_match: actions.on_match,
            created_flag: created_flag.clone(),
            input: Box::new(input),
        });
        Ok(actions.suite.poser(fusion, created_flag))
    }

    /// `MERGE` d'un chemin, joué maillon par maillon : le bout décrit par une étiquette ou
    /// une propriété, puis la relation. `(a)-[:R]->(b)-[:S]->(c)` vaut
    /// `MERGE (a)-[:R]->(b) MERGE (b)-[:S]->(c)`.
    fn translate_merge_relationship(
        &self,
        path: &ast::PathPattern,
        merge_clause: &ast::MergeClause,
        input: LogicalOperator,
    ) -> Result<LogicalOperator> {
        let avec_actions = merge_clause.on_create.is_some() || merge_clause.on_match.is_some();
        refuser_actions_sur_chemin(path.chain.len(), avec_actions)?;

        let mut liees = Liees::a_l_entree("MERGE", &input);
        let (mut depart, mut plan) =
            self.merge_path_end(&path.start, "source", input, &mut liees)?;
        for rel in &path.chain {
            liees.lier_une_relation(&Relation {
                variable: rel.variable.as_ref(),
                types: &rel.types,
                repetee: rel.length.is_some(),
                filtree: rel.where_clause.is_some(),
            })?;
            let (arrivee, entree) = self.merge_path_end(&rel.target, "target", plan, &mut liees)?;

            let variable = rel.variable.clone().unwrap_or_else(|| self.next_anon_var());
            self.register_edge_variable(&variable);
            let edge_type = rel.types.first().cloned().ok_or_else(|| {
                Error::Query(QueryError::new(
                    QueryErrorKind::Semantic,
                    "MERGE relationship pattern requires a relationship type",
                ))
            })?;
            let (source_variable, target_variable) = match rel.direction {
                ast::Direction::Incoming => (arrivee.clone(), depart),
                ast::Direction::Outgoing | ast::Direction::Undirected => (depart, arrivee.clone()),
            };

            let actions = self.actions(&variable, merge_clause)?;
            let created_flag = actions.suite.temoin(|| self.next_anon_var());
            let fusion = LogicalOperator::MergeRelationship(MergeRelationshipOp {
                variable,
                source_variable,
                target_variable,
                undirected: rel.direction == ast::Direction::Undirected,
                edge_type,
                match_properties: self.translate_properties(&rel.properties)?,
                on_create: actions.on_create,
                on_match: actions.on_match,
                created_flag: created_flag.clone(),
                input: Box::new(entree),
            });
            plan = actions.suite.poser(fusion, created_flag);
            depart = arrivee;
        }
        Ok(plan)
    }

    /// Un bout d'un chemin de `MERGE` : sa variable, et le plan qui le trouve ou le crée
    /// quand le motif le décrit. Sans étiquette ni propriété, il doit déjà être lié.
    fn merge_path_end(
        &self,
        bout: &ast::NodePattern,
        role: &str,
        input: LogicalOperator,
        liees: &mut Liees,
    ) -> Result<(String, LogicalOperator)> {
        Self::verifier_etiquettes_ecrites(bout)?;
        let decrit = !bout.labels.is_empty() || !bout.properties.is_empty();
        let variable = match &bout.variable {
            Some(variable) => variable.clone(),
            None if decrit => self.next_anon_var(),
            None => return Err(bout_de_merge_sans_description(role)),
        };
        if !decrit {
            return Ok((variable, input));
        }
        liees.lier_un_noeud(&variable)?;
        let plan = LogicalOperator::Merge(MergeOp {
            variable: variable.clone(),
            labels: bout.labels.clone(),
            match_properties: self.translate_properties(&bout.properties)?,
            on_create: Vec::new(),
            on_match: Vec::new(),
            created_flag: None,
            input: Box::new(input),
        });
        Ok((variable, plan))
    }

    /// Traduit la carte de propriétés d'un motif (`{clé: expression}`).
    fn translate_properties(
        &self,
        proprietes: &[(String, ast::Expression)],
    ) -> Result<Vec<(String, LogicalExpression)>> {
        (proprietes.iter())
            .map(|(cle, valeur)| Ok((cle.clone(), self.translate_expression(valeur)?)))
            .collect()
    }

    /// Répartit `ON CREATE SET` et `ON MATCH SET` entre l'opérateur et ce qui le suit.
    fn actions(&self, variable: &str, merge_clause: &ast::MergeClause) -> Result<Actions> {
        Ok(Actions::repartir(
            variable,
            self.ecritures(merge_clause.on_create.as_ref())?,
            self.ecritures(merge_clause.on_match.as_ref())?,
        ))
    }

    fn translate_return(
        &self,
        return_clause: &ast::ReturnClause,
        input: Option<LogicalOperator>,
    ) -> Result<LogicalOperator> {
        // Standalone RETURN (e.g. RETURN 2 * 3) uses Empty as a single-row source
        let mut input = input.unwrap_or(LogicalOperator::Empty);

        // Check if RETURN contains aggregate functions
        let has_aggregates = match &return_clause.items {
            ast::ReturnItems::All => false,
            ast::ReturnItems::Explicit(items) => items
                .iter()
                .any(|item| contains_aggregate(&item.expression)),
        };
        self.clause_triee.set(ClauseTriee {
            un_return: true,
            agrege: has_aggregates,
        });

        if has_aggregates {
            // Extract aggregates and group-by expressions.
            // When a return item wraps an aggregate in a binary/unary expression
            // (e.g. `count(n) > 0 AS exists`), we decompose it into:
            //   1. An aggregate (`count(n)` with synthetic alias)
            //   2. A post-aggregate projection (`_agg_0 > 0 AS exists`)
            let items = match &return_clause.items {
                ast::ReturnItems::All => {
                    return Err(Error::Query(QueryError::new(
                        QueryErrorKind::Semantic,
                        "Cannot use RETURN * with aggregates",
                    )));
                }
                ast::ReturnItems::Explicit(items) => items,
            };
            let (aggregates, group_by, mut post_return) =
                self.extract_aggregates_and_groups_from_items(&mut input, items, true)?;

            let agg_op = LogicalOperator::Aggregate(AggregateOp {
                semantics: AggregateSemantics::OpenCypher,
                group_by,
                aggregates,
                input: Box::new(input),
                having: None,
            });
            let agg_op = self.releveur(|r| r.sur_le_groupe(agg_op, post_return.as_mut()))?;

            if let Some(return_items) = post_return {
                Ok(wrap_return(agg_op, return_items, return_clause.distinct))
            } else {
                Ok(agg_op)
            }
        } else {
            // Normal return without aggregates
            let items = match &return_clause.items {
                ast::ReturnItems::All => {
                    vec![ReturnItem {
                        expression: LogicalExpression::Variable("*".into()),
                        alias: None,
                    }]
                }
                ast::ReturnItems::Explicit(items) => items
                    .iter()
                    .map(|item| {
                        Ok(ReturnItem {
                            expression: self.translate_projection(&item.expression)?,
                            alias: item.alias.clone(),
                        })
                    })
                    .collect::<Result<_>>()?,
            };

            // Lift subqueries into Apply + Aggregate
            let (input, items) = self.releveur(|r| r.colonnes(input, items))?;
            Ok(wrap_return(input, items, return_clause.distinct))
        }
    }

    /// Extracts aggregate and group-by expressions from RETURN items.
    ///
    /// Returns `(aggregates, group_by, post_return)` where `post_return` is
    /// `Some(...)` when any return item wraps an aggregate in a binary/unary
    /// expression (e.g. `count(n) > 0 AS exists`). In that case a post-aggregate
    /// `ReturnOp` must be chained to evaluate the outer expression.
    fn extract_aggregates_and_groups_from_items(
        &self,
        input: &mut LogicalOperator,
        items: &[ast::ProjectionItem],
        pour_un_return: bool,
    ) -> Result<(
        Vec<AggregateExpr>,
        Vec<LogicalExpression>,
        Option<Vec<ReturnItem>>,
    )> {
        let mut aggregates = Vec::new();
        let mut group_by = Vec::new();
        let mut post_items = Vec::new();
        let mut agg_counter: u32 = 0;

        for item in items {
            if let Some(agg_expr) = self.try_extract_aggregate(&item.expression, &item.alias)? {
                // Direct aggregate (e.g. `count(n) AS cnt`)
                post_items.push(AggregateItem::Direct {
                    position: aggregates.len(),
                    alias: item.alias.clone(),
                });
                aggregates.push(agg_expr);
                agg_counter += 1;
            } else if contains_aggregate(&item.expression) {
                // Agrégat(s) enveloppé(s) : `count(n) > 0`, `collect(a) + collect(b)`,
                // `[x IN collect(..) + collect(..) WHERE ..]`. On hisse d'abord CHAQUE
                // agrégat vers une variable `_agg_N`, puis on traduit l'expression
                // réécrite. N'en extraire qu'un laissait les autres dans l'arbre, où
                // l'évaluateur les prenait pour des fonctions scalaires et répondait
                // « fonction inconnue : collect » (obrain#195, famille 1).
                let mut hoisted: Vec<AggregateExpr> = Vec::new();
                let rewritten =
                    self.hoist_aggregates(&item.expression, &mut agg_counter, &mut hoisted)?;
                aggregates.extend(hoisted);
                let substitute = self.translate_expression(&rewritten)?;
                post_items.push(AggregateItem::Wrapped(ReturnItem {
                    expression: substitute,
                    alias: item.alias.clone(),
                }));
            } else {
                // Non-aggregate expression: group-by key. The post-projection
                // references the Aggregate's output column (the Aggregate
                // already evaluated the expression), never re-evaluates it.
                post_items.push(AggregateItem::GroupKey {
                    position: group_by.len(),
                    alias: item.alias.clone(),
                });
                group_by.push(self.translate_expression(&item.expression)?);
            }
        }

        self.releveur(|r| r.sous_l_agregat(input, &mut group_by, &mut aggregates))?;

        // La règle qui décide de la projection d'après-agrégat (alias, clés
        // calculées homonymes, agrégats sans alias) vaut pour `WITH` comme pour
        // `RETURN`, en Cypher comme en GQL : elle est dans `common`, pas ici.
        let mut post_return =
            finalize_aggregate_projection(&mut aggregates, &group_by, post_items, pour_un_return);
        if let Some(items) = &mut post_return {
            let cles = cles_du_groupe(&group_by);
            rester_dans_le_groupe(items, &group_by, &cles, &aggregates)?;
        }
        Ok((aggregates, group_by, post_return))
    }

    /// Hisse **chaque** agrégat contenu dans `expr` vers une variable `_agg_N`,
    /// rend l'expression réécrite — donc traduisible normalement — et empile les
    /// agrégats extraits dans `found`.
    ///
    /// Remplace l'ancien `extract_wrapped_aggregate`, qui n'en extrayait qu'un
    /// seul : sur `collect(a) + collect(b)` le côté gauche restait dans l'arbre et
    /// atteignait l'évaluateur d'expressions, qui répondait « fonction inconnue :
    /// collect » (obrain#195, famille 1). Il n'avait non plus aucun bras pour la
    /// compréhension de liste, qui tombait sur « Unsupported expression wrapping an
    /// aggregate ». En travaillant sur l'AST plutôt que sur le plan logique, cette
    /// passe couvre d'un coup toutes les formes d'imbrication.
    fn hoist_aggregates(
        &self,
        expr: &ast::Expression,
        agg_counter: &mut u32,
        found: &mut Vec<AggregateExpr>,
    ) -> Result<ast::Expression> {
        // L'agrégat lui-même : extrait, remplacé par son alias synthétique.
        if let ast::Expression::FunctionCall { name, .. } = expr
            && is_aggregate_function(name)
        {
            let alias = format!("_agg_{}", *agg_counter);
            *agg_counter += 1;
            let agg = self
                .try_extract_aggregate(expr, &Some(alias.clone()))?
                .ok_or_else(|| {
                    Error::Query(QueryError::new(
                        QueryErrorKind::Semantic,
                        format!("agrégat reconnu mais non extrait : {name}"),
                    ))
                })?;
            found.push(agg);
            return Ok(ast::Expression::Variable(alias));
        }

        // Sinon : recopier le nud en hissant ses sous-expressions.
        let mut out = expr.clone();
        match &mut out {
            ast::Expression::PropertyAccess { base, .. } => {
                let h = self.hoist_aggregates(base, agg_counter, found)?;
                **base = h;
            }
            ast::Expression::IndexAccess { base, index } => {
                let hb = self.hoist_aggregates(base, agg_counter, found)?;
                **base = hb;
                let hi = self.hoist_aggregates(index, agg_counter, found)?;
                **index = hi;
            }
            ast::Expression::SliceAccess { base, start, end } => {
                let hb = self.hoist_aggregates(base, agg_counter, found)?;
                **base = hb;
                if let Some(s) = start {
                    let hs = self.hoist_aggregates(s, agg_counter, found)?;
                    **s = hs;
                }
                if let Some(e) = end {
                    let he = self.hoist_aggregates(e, agg_counter, found)?;
                    **e = he;
                }
            }
            ast::Expression::Binary { left, right, .. } => {
                let hl = self.hoist_aggregates(left, agg_counter, found)?;
                **left = hl;
                let hr = self.hoist_aggregates(right, agg_counter, found)?;
                **right = hr;
            }
            ast::Expression::Unary { operand, .. } => {
                let h = self.hoist_aggregates(operand, agg_counter, found)?;
                **operand = h;
            }
            ast::Expression::FunctionCall { args, .. } => {
                for arg in args.iter_mut() {
                    let h = self.hoist_aggregates(arg, agg_counter, found)?;
                    *arg = h;
                }
            }
            ast::Expression::List(items) => {
                for it in items.iter_mut() {
                    let h = self.hoist_aggregates(it, agg_counter, found)?;
                    *it = h;
                }
            }
            ast::Expression::Map(entries) => {
                for (_, v) in entries.iter_mut() {
                    let h = self.hoist_aggregates(v, agg_counter, found)?;
                    *v = h;
                }
            }
            ast::Expression::ListComprehension {
                list,
                filter,
                projection,
                ..
            } => {
                let hl = self.hoist_aggregates(list, agg_counter, found)?;
                **list = hl;
                if let Some(f) = filter {
                    let hf = self.hoist_aggregates(f, agg_counter, found)?;
                    **f = hf;
                }
                if let Some(p) = projection {
                    let hp = self.hoist_aggregates(p, agg_counter, found)?;
                    **p = hp;
                }
            }
            ast::Expression::PatternComprehension {
                where_clause,
                projection,
                ..
            } => {
                if let Some(w) = where_clause {
                    let hw = self.hoist_aggregates(w, agg_counter, found)?;
                    **w = hw;
                }
                let hp = self.hoist_aggregates(projection, agg_counter, found)?;
                **projection = hp;
            }
            ast::Expression::Case {
                input,
                whens,
                else_clause,
            } => {
                if let Some(i) = input {
                    let hi = self.hoist_aggregates(i, agg_counter, found)?;
                    **i = hi;
                }
                for (cond, then) in whens.iter_mut() {
                    let hc = self.hoist_aggregates(cond, agg_counter, found)?;
                    *cond = hc;
                    let ht = self.hoist_aggregates(then, agg_counter, found)?;
                    *then = ht;
                }
                if let Some(e) = else_clause {
                    let he = self.hoist_aggregates(e, agg_counter, found)?;
                    **e = he;
                }
            }
            ast::Expression::ListPredicate {
                list, predicate, ..
            } => {
                let hl = self.hoist_aggregates(list, agg_counter, found)?;
                **list = hl;
                let hp = self.hoist_aggregates(predicate, agg_counter, found)?;
                **predicate = hp;
            }
            ast::Expression::Reduce {
                initial,
                list,
                expression,
                ..
            } => {
                for partie in [initial, list, expression] {
                    let h = self.hoist_aggregates(partie, agg_counter, found)?;
                    **partie = h;
                }
            }
            ast::Expression::MapProjection { entries, .. } => {
                for entree in entries {
                    if let ast::MapProjectionEntry::LiteralEntry(_, valeur) = entree {
                        *valeur = self.hoist_aggregates(valeur, agg_counter, found)?;
                    }
                }
            }
            // Littéraux, variables, paramètres et sous-requêtes ne portent pas d'agrégat
            // hissable ici.
            _ => {}
        }
        Ok(out)
    }

    /// Tries to extract an aggregate expression from an AST expression.
    fn try_extract_aggregate(
        &self,
        expr: &ast::Expression,
        alias: &Option<String>,
    ) -> Result<Option<AggregateExpr>> {
        match expr {
            ast::Expression::FunctionCall {
                name,
                args,
                distinct,
            } => {
                if let Some(function) = to_aggregate_function(name) {
                    // count(*) is represented as FunctionCall with Variable("*") arg
                    let is_count_star = function == AggregateFunction::Count
                        && args.len() == 1
                        && matches!(&args[0], ast::Expression::Variable(v) if v == "*");
                    let expression = if args.is_empty() || is_count_star {
                        None
                    } else {
                        Some(self.translate_expression(&args[0])?)
                    };
                    // Extract percentile parameter for percentile functions
                    let percentile = if matches!(
                        function,
                        AggregateFunction::PercentileDisc | AggregateFunction::PercentileCont
                    ) && args.len() >= 2
                    {
                        // Second argument is the percentile value
                        if let ast::Expression::Literal(ast::Literal::Float(p)) = &args[1] {
                            Some((*p).clamp(0.0, 1.0))
                        } else if let ast::Expression::Literal(ast::Literal::Integer(p)) = &args[1]
                        {
                            Some((*p as f64).clamp(0.0, 1.0))
                        } else {
                            Some(0.5) // Default to median
                        }
                    } else {
                        None
                    };

                    // COUNT(expr) uses CountNonNull to skip NULLs;
                    // COUNT(*) uses Count to count all rows.
                    let function = if function == AggregateFunction::Count
                        && !is_count_star
                        && expression.is_some()
                    {
                        AggregateFunction::CountNonNull
                    } else {
                        function
                    };

                    Ok(Some(AggregateExpr {
                        function,
                        expression,
                        expression2: None,
                        distinct: *distinct,
                        alias: alias.clone(),
                        percentile,
                        separator: None,
                    }))
                } else {
                    Ok(None)
                }
            }
            _ => Ok(None),
        }
    }

    fn translate_order_by(
        &self,
        order_by: &ast::OrderByClause,
        input: Option<LogicalOperator>,
    ) -> Result<LogicalOperator> {
        let mut plan = input.ok_or_else(|| {
            Error::Query(QueryError::new(
                QueryErrorKind::Semantic,
                "ORDER BY requires input",
            ))
        })?;
        // `WITH … WHERE … ORDER BY …` : un filtre garde l'ordre, le tri se pose sous lui.
        if let LogicalOperator::Filter(filtre) = &mut plan {
            let dessous = std::mem::replace(filtre.input.as_mut(), LogicalOperator::Empty);
            *filtre.input = self.translate_order_by(order_by, Some(dessous))?;
            return Ok(plan);
        }
        let avant = self.scope_kinds.replace(portee_des_cles(&plan));
        let keys: Result<Vec<SortKey>> = (order_by.items.iter())
            .map(|item| {
                Ok(SortKey {
                    expression: self.translate_cle_de_tri(&item.expression, &mut plan)?,
                    order: match item.direction {
                        ast::SortDirection::Asc => SortOrder::Ascending,
                        ast::SortDirection::Desc => SortOrder::Descending,
                    },
                    nulls: None,
                })
            })
            .collect();
        *self.scope_kinds.borrow_mut() = avant;
        Ok(wrap_sort(plan, keys?))
    }

    /// Traduit une clé du tri de `plan`. Ses agrégats se calculent avec ceux de la clause
    /// triée, ses sous-requêtes sous elle.
    fn translate_cle_de_tri(
        &self,
        cle: &ast::Expression,
        plan: &mut LogicalOperator,
    ) -> Result<LogicalExpression> {
        let mut agregats = Vec::new();
        let mut expression = if contains_aggregate(cle) {
            let mut compteur = premier_agregat_libre(plan);
            let sans_agregat = self.hoist_aggregates(cle, &mut compteur, &mut agregats)?;
            self.translate_projection(&sans_agregat)?
        } else {
            self.translate_projection(cle)?
        };
        rattacher_les_agregats(plan, agregats, &mut expression, self.clause_triee.get())?;
        self.releveur(|r| relever_la_cle(&r, plan, expression))
    }

    fn translate_skip(
        &self,
        expr: &ast::Expression,
        input: Option<LogicalOperator>,
    ) -> Result<LogicalOperator> {
        let input = input.ok_or_else(|| {
            Error::Query(QueryError::new(
                QueryErrorKind::Semantic,
                "SKIP requires input",
            ))
        })?;
        let count = self.eval_as_count_expr(expr)?;

        Ok(wrap_skip(input, count))
    }

    fn translate_limit(
        &self,
        expr: &ast::Expression,
        input: Option<LogicalOperator>,
    ) -> Result<LogicalOperator> {
        let input = input.ok_or_else(|| {
            Error::Query(QueryError::new(
                QueryErrorKind::Semantic,
                "LIMIT requires input",
            ))
        })?;
        let count = self.eval_as_count_expr(expr)?;

        Ok(wrap_limit(input, count))
    }

    fn translate_create_clause(
        &self,
        create_clause: &ast::CreateClause,
        input: Option<LogicalOperator>,
    ) -> Result<LogicalOperator> {
        let mut plan = input.unwrap_or(LogicalOperator::Empty);
        let mut liees = Liees::a_l_entree("CREATE", &plan);

        // Un motif de mille nœuds aux propriétés littérales n'est ni copié ni relu.
        let mut patterns = std::borrow::Cow::Borrowed(&create_clause.patterns);
        if patterns.iter().any(peut_lire_une_sous_requete) {
            self.calculer_avant_de_creer(patterns.to_mut(), &mut plan, &liees)?;
        }
        for pattern in patterns.iter() {
            self.translate_create_pattern(pattern, &mut plan, &mut liees)?;
        }

        if matches!(plan, LogicalOperator::Empty) {
            return Err(Error::Query(QueryError::new(
                QueryErrorKind::Semantic,
                "Empty CREATE pattern",
            )));
        }
        Ok(plan)
    }

    /// Calcule sous le `CREATE` les propriétés qui lisent une sous-requête : chacune devient
    /// une colonne de `plan`, que le motif lit à la place (obrain#588). Toutes le sont avant
    /// que rien ne soit créé : aucune ne voit ce que la clause écrit.
    fn calculer_avant_de_creer(
        &self,
        patterns: &mut [ast::Pattern],
        plan: &mut LogicalOperator,
        liees: &Liees,
    ) -> Result<()> {
        fn valeurs<'a>(
            pattern: &'a mut ast::Pattern,
            creees: &mut HashSet<String>,
            lues: &mut Vec<&'a mut ast::Expression>,
        ) {
            match pattern {
                ast::Pattern::Node(node) => {
                    creees.extend(node.variable.clone());
                    lues.extend(node.properties.iter_mut().map(|(_, valeur)| valeur));
                }
                ast::Pattern::NamedPath { pattern, .. } => valeurs(pattern, creees, lues),
                ast::Pattern::Path(chemin) => {
                    creees.extend(chemin.start.variable.clone());
                    lues.extend(chemin.start.properties.iter_mut().map(|(_, valeur)| valeur));
                    for rel in &mut chemin.chain {
                        creees.extend(rel.variable.clone());
                        creees.extend(rel.target.variable.clone());
                        lues.extend(rel.properties.iter_mut().map(|(_, valeur)| valeur));
                        lues.extend(rel.target.properties.iter_mut().map(|(_, valeur)| valeur));
                    }
                }
            }
        }
        let mut creees = HashSet::new();
        let mut lues = Vec::new();
        for pattern in patterns {
            valeurs(pattern, &mut creees, &mut lues);
        }
        let avant = visible_variables(plan);
        creees.retain(|nom| !avant.contains_key(nom));
        for lue in lues {
            let expression = self.en_relevant(true, || self.translate_expression(lue))?;
            if !a_relever_pour_ecrire(&expression, plan) {
                continue;
            }
            let mut citees = HashSet::new();
            noms_cites_par(&expression, &mut citees);
            if let Some(nom) = citees.intersection(&creees).min() {
                return liees.refuser(&format!(
                    "cannot read '{nom}' in a subquery while creating it. Use SET afterwards"
                ));
            }
            let entree = std::mem::replace(plan, LogicalOperator::Empty);
            let (entree, expression) = self.releveur(|r| r.expression(entree, expression))?;
            let colonne = self.next_anon_var();
            *plan = LogicalOperator::Project(ProjectOp {
                projections: vec![Projection {
                    expression,
                    alias: Some(colonne.clone()),
                }],
                input: Box::new(entree),
                pass_through_input: true,
            });
            *lue = ast::Expression::Variable(colonne);
        }
        Ok(())
    }

    /// La variable de l'entité en cours n'est pas encore liée quand on calcule
    /// ses propriétés. Les motifs précédents restent lisibles (#549), et une
    /// variable locale de compréhension de liste peut porter le même nom.
    fn proprietes_de_creation(
        &self,
        variable: Option<&str>,
        proprietes: &[(String, ast::Expression)],
        liees: &Liees,
    ) -> Result<Vec<(String, LogicalExpression)>> {
        let mut valeurs = self.translate_properties(proprietes)?;
        if let Some(nom) = variable {
            for (cle, valeur) in &mut valeurs {
                let mut se_lit = false;
                valeur.pour_chaque_nom(&mut |lu| se_lit |= lu == nom);
                if se_lit {
                    return liees.refuser(&format!(
                        "cannot read '{nom}' while creating it. Use SET to assign '{nom}.{cle}' afterwards"
                    ));
                }
            }
        }
        Ok(valeurs)
    }

    /// Ajoute à `plan` l'écriture d'un motif de `CREATE`.
    fn translate_create_pattern(
        &self,
        pattern: &ast::Pattern,
        plan: &mut LogicalOperator,
        liees: &mut Liees,
    ) -> Result<()> {
        let path = match pattern {
            ast::Pattern::Node(node) => {
                self.create_path_node(node, true, plan, liees)?;
                return Ok(());
            }
            ast::Pattern::NamedPath { pattern, .. } => {
                return self.translate_create_pattern(pattern, plan, liees);
            }
            ast::Pattern::Path(path) => path,
        };

        let mut depart = self.create_path_node(&path.start, path.chain.is_empty(), plan, liees)?;
        for rel in &path.chain {
            liees.lier_une_relation(&Relation {
                variable: rel.variable.as_ref(),
                types: &rel.types,
                repetee: rel.length.is_some(),
                filtree: rel.where_clause.is_some(),
            })?;
            let Some(edge_type) = rel.types.first().filter(|t| !t.is_empty()) else {
                return liees.refuser("requires a relationship type");
            };
            let arrivee = self.create_path_node(&rel.target, false, plan, liees)?;

            // Sens de l'arête : `(a)<-[:R]-(b)` crée b -> a. Sans ce choix,
            // la flèche gauche était ignorée et l'arête allait toujours de la
            // gauche vers la droite (obrain : bug d'écriture, direction inversée).
            let (from_variable, to_variable) = match rel.direction {
                ast::Direction::Incoming => (arrivee.clone(), depart),
                ast::Direction::Outgoing | ast::Direction::Undirected => (depart, arrivee.clone()),
            };
            let entree = std::mem::replace(plan, LogicalOperator::Empty);
            *plan = LogicalOperator::CreateEdge(CreateEdgeOp {
                variable: rel.variable.clone(),
                from_variable,
                to_variable,
                edge_type: edge_type.clone(),
                properties: self.proprietes_de_creation(
                    rel.variable.as_deref(),
                    &rel.properties,
                    liees,
                )?,
                input: Box::new(entree),
            });
            depart = arrivee;
        }
        Ok(())
    }

    /// Un nœud d'un motif de `CREATE` : sa variable, après l'avoir créé s'il le faut.
    ///
    /// Dans un chemin, `(a)` désigne un nœud déjà lié : le créer laisserait un nœud vide. S'il
    /// ne l'est pas, le binder le dit.
    fn create_path_node(
        &self,
        node: &ast::NodePattern,
        seul: bool,
        plan: &mut LogicalOperator,
        liees: &mut Liees,
    ) -> Result<String> {
        Self::verifier_etiquettes_ecrites(node)?;
        let decrit = !node.labels.is_empty() || !node.properties.is_empty();
        let variable = match &node.variable {
            Some(variable) if !decrit && !seul => return Ok(variable.clone()),
            Some(variable) => variable.clone(),
            None => self.next_anon_var(),
        };
        liees.lier_un_noeud(&variable)?;

        let entree = std::mem::replace(plan, LogicalOperator::Empty);
        *plan = LogicalOperator::CreateNode(CreateNodeOp {
            variable: variable.clone(),
            labels: node.labels.clone(),
            properties: self.proprietes_de_creation(
                node.variable.as_deref(),
                &node.properties,
                liees,
            )?,
            input: (!matches!(entree, LogicalOperator::Empty)).then(|| Box::new(entree)),
        });
        Ok(variable)
    }

    fn translate_create_statement(&self, create: &ast::CreateClause) -> Result<LogicalPlan> {
        Ok(LogicalPlan::new(
            self.translate_create_clause(create, None)?,
        ))
    }

    fn translate_delete(
        &self,
        delete_clause: &ast::DeleteClause,
        input: Option<LogicalOperator>,
    ) -> Result<LogicalOperator> {
        let input = input.ok_or_else(|| {
            Error::Query(QueryError::new(
                QueryErrorKind::Semantic,
                "DELETE requires input",
            ))
        })?;

        let mut plan = input;

        // Delete each expression (typically variables)
        for expr in &delete_clause.expressions {
            if let ast::Expression::Variable(var) = expr {
                // Check if it's a node or edge - for simplicity, try node first
                plan = LogicalOperator::DeleteNode(DeleteNodeOp {
                    variable: var.clone(),
                    detach: delete_clause.detach,
                    input: Box::new(plan),
                });
            } else {
                return Err(Error::Query(QueryError::new(
                    QueryErrorKind::Semantic,
                    "DELETE only supports variable expressions",
                )));
            }
        }

        Ok(plan)
    }

    fn translate_set(
        &self,
        set_clause: &ast::SetClause,
        input: Option<LogicalOperator>,
    ) -> Result<LogicalOperator> {
        let input = input.ok_or_else(|| {
            Error::Query(QueryError::new(
                QueryErrorKind::Semantic,
                "SET requires input",
            ))
        })?;

        let ecritures = self.en_relevant(true, || self.ecritures(Some(set_clause)))?;
        self.releveur(|r| poser_en_relevant(&r, input, ecritures))
    }

    /// Les écritures d'une clause `SET`, dans l'ordre. Rien sans elle : `MERGE` n'a pas
    /// toujours ses deux actions.
    fn ecritures(&self, set_clause: Option<&ast::SetClause>) -> Result<Vec<Ecriture>> {
        let carte = |variable: &String, valeur: &ast::Expression, remplace: bool| {
            Ok(Ecriture::Propriete {
                variable: variable.clone(),
                cle: CARTE.to_string(),
                valeur: self.translate_expression(valeur)?,
                remplace,
                arete: self.is_edge_variable(variable),
            })
        };
        let elements = set_clause.map_or(&[][..], |set| &set.items);
        (elements.iter())
            .map(|item| match item {
                // SET n.prop = value
                ast::SetItem::Property {
                    variable,
                    property,
                    value,
                } => Ok(Ecriture::Propriete {
                    variable: variable.clone(),
                    cle: property.clone(),
                    valeur: self.translate_expression(value)?,
                    remplace: false,
                    arete: self.is_edge_variable(variable),
                }),
                // SET n = {...} or SET n = m
                ast::SetItem::AllProperties {
                    variable,
                    properties,
                } => carte(variable, properties, true),
                // SET n += {...}
                ast::SetItem::MergeProperties {
                    variable,
                    properties,
                } => carte(variable, properties, false),
                // SET n:Label1:Label2 adds labels to the node
                ast::SetItem::Labels { variable, labels } => Ok(Ecriture::Etiquettes {
                    variable: variable.clone(),
                    etiquettes: labels.clone(),
                }),
            })
            .collect()
    }

    fn translate_remove(
        &self,
        remove_clause: &ast::RemoveClause,
        input: Option<LogicalOperator>,
    ) -> Result<LogicalOperator> {
        let input = input.ok_or_else(|| {
            Error::Query(QueryError::new(
                QueryErrorKind::Semantic,
                "REMOVE requires input",
            ))
        })?;

        let mut plan = input;

        for item in &remove_clause.items {
            match item {
                ast::RemoveItem::Property { variable, property } => {
                    // REMOVE n.prop really removes the key (remove: true) —
                    // a tombstone plus a RemoveNodeProperty WAL record, not a
                    // stored NULL. The Null literal is only a name carrier.
                    plan = LogicalOperator::SetProperty(SetPropertyOp {
                        variable: variable.clone(),
                        properties: vec![(
                            property.clone(),
                            LogicalExpression::Literal(Value::Null),
                        )],
                        replace: false,
                        is_edge: self.is_edge_variable(variable),
                        remove: true,
                        input: Box::new(plan),
                    });
                }
                ast::RemoveItem::Labels { variable, labels } => {
                    // REMOVE n:Label removes labels from the node
                    plan = LogicalOperator::RemoveLabel(RemoveLabelOp {
                        variable: variable.clone(),
                        labels: labels.clone(),
                        input: Box::new(plan),
                    });
                }
            }
        }

        Ok(plan)
    }

    fn translate_expression(&self, expr: &ast::Expression) -> Result<LogicalExpression> {
        self.translate_expression_raw(expr)
            .map(|e| self.with_element_hint(e))
    }

    /// `__component(base, 'prop')` dont la base est prouvée nœud ou arête
    /// reçoit ce genre en troisième argument : sans lui, un identifiant commun
    /// à un nœud et à une arête est ambigu à l'évaluation (obrain-db/obrain#229).
    fn with_element_hint(&self, expr: LogicalExpression) -> LogicalExpression {
        match expr {
            LogicalExpression::FunctionCall {
                name,
                mut args,
                distinct,
            } if name == "__component" && args.len() == 2 => {
                if let Some(genre) = self.element_hint(&args[0]) {
                    args.push(LogicalExpression::Literal(Value::String(genre.into())));
                }
                LogicalExpression::FunctionCall {
                    name,
                    args,
                    distinct,
                }
            }
            autre => autre,
        }
    }

    fn translate_expression_raw(&self, expr: &ast::Expression) -> Result<LogicalExpression> {
        match expr {
            // `exists((n)-[:R]->())` : la forme fonction du prédicat de motif,
            // dont l'argument est déjà un `EXISTS { … }`.
            ast::Expression::FunctionCall { name, args, .. }
                if name.eq_ignore_ascii_case("exists")
                    && args.len() == 1
                    && matches!(args[0], ast::Expression::Exists(_)) =>
            {
                self.translate_expression(&args[0])
            }
            ast::Expression::Literal(lit) => self.translate_literal(lit),
            ast::Expression::Variable(name) => Ok(LogicalExpression::Variable(name.clone())),
            ast::Expression::Parameter(name) => Ok(LogicalExpression::Parameter(name.clone())),
            ast::Expression::PropertyAccess { base, property } => {
                if let ast::Expression::Variable(var) = base.as_ref() {
                    Ok(LogicalExpression::Property {
                        variable: var.clone(),
                        property: property.clone(),
                    })
                } else {
                    // `<expression>.<propriété>` : composant d'une durée
                    // (`duration.between(a, b).days`), clé d'une map. L'évaluateur
                    // résout la propriété selon le type de la valeur. Quand la
                    // base est prouvée nœud ou arête (`rels[0]`, `startNode(r)`),
                    // un troisième argument le dit (`with_element_hint`).
                    Ok(LogicalExpression::FunctionCall {
                        name: "__component".into(),
                        args: vec![
                            self.translate_expression(base)?,
                            LogicalExpression::Literal(Value::String(property.clone().into())),
                        ],
                        distinct: false,
                    })
                }
            }
            ast::Expression::IndexAccess { base, index } => {
                let base_expr = self.translate_expression(base)?;
                let index_expr = self.translate_expression(index)?;
                Ok(LogicalExpression::IndexAccess {
                    base: Box::new(base_expr),
                    index: Box::new(index_expr),
                })
            }
            ast::Expression::SliceAccess { base, start, end } => {
                let base_expr = self.translate_expression(base)?;
                let start_expr = start
                    .as_ref()
                    .map(|s| self.translate_expression(s))
                    .transpose()?
                    .map(Box::new);
                let end_expr = end
                    .as_ref()
                    .map(|e| self.translate_expression(e))
                    .transpose()?
                    .map(Box::new);
                Ok(LogicalExpression::SliceAccess {
                    base: Box::new(base_expr),
                    start: start_expr,
                    end: end_expr,
                })
            }
            ast::Expression::Binary { left, op, right } => {
                let left_expr = self.translate_expression(left)?;
                let mut right_expr = self.translate_expression(right)?;
                let binary_op = self.translate_binary_op(*op)?;

                // Cypher : `s =~ r` vrai si r couvre TOUTE la chaîne (Neo4j,
                // `String.matches`). L'opérateur partagé cherche une
                // occurrence (sémantique du `regex()` de Gremlin) : on ancre
                // le motif ici. `'f100' =~ 'f1[0-9]'` rendait vrai (#228,
                // `topo_04`).
                if *op == ast::BinaryOp::RegexMatch {
                    let texte = |t: &str| LogicalExpression::Literal(Value::String(t.into()));
                    right_expr = match right_expr {
                        LogicalExpression::Literal(Value::String(motif)) => {
                            texte(&format!("^(?:{motif})$"))
                        }
                        autre => LogicalExpression::Binary {
                            left: Box::new(LogicalExpression::Binary {
                                left: Box::new(texte("^(?:")),
                                op: BinaryOp::Concat,
                                right: Box::new(autre),
                            }),
                            op: BinaryOp::Concat,
                            right: Box::new(texte(")$")),
                        },
                    };
                }

                Ok(LogicalExpression::Binary {
                    left: Box::new(left_expr),
                    op: binary_op,
                    right: Box::new(right_expr),
                })
            }
            ast::Expression::Unary { op, operand } => {
                let operand_expr = self.translate_expression(operand)?;
                // Unary positive is identity: just return the operand
                if *op == ast::UnaryOp::Pos {
                    return Ok(operand_expr);
                }
                let unary_op = self.translate_unary_op(*op)?;

                Ok(LogicalExpression::Unary {
                    op: unary_op,
                    operand: Box::new(operand_expr),
                })
            }
            ast::Expression::FunctionCall { name, args, .. } => {
                // Special handling for length() on path variables
                // When length(p) is called where p is a path alias, we convert it
                // to a variable reference to the path length column
                if name.to_lowercase() == "length"
                    && args.len() == 1
                    && let ast::Expression::Variable(var_name) = &args[0]
                {
                    // Check if this looks like a path variable
                    // Path lengths are stored in columns named _path_length_{alias}
                    return Ok(LogicalExpression::Variable(format!(
                        "_path_length_{}",
                        var_name
                    )));
                }

                let translated_args: Vec<LogicalExpression> = args
                    .iter()
                    .map(|a| self.translate_expression(a))
                    .collect::<Result<_>>()?;

                Ok(LogicalExpression::FunctionCall {
                    name: name.clone(),
                    args: translated_args,
                    distinct: false,
                })
            }
            ast::Expression::List(items) => {
                let translated: Vec<LogicalExpression> = items
                    .iter()
                    .map(|i| self.translate_expression(i))
                    .collect::<Result<_>>()?;

                Ok(LogicalExpression::List(translated))
            }
            ast::Expression::Map(pairs) => {
                let translated: Vec<(String, LogicalExpression)> = pairs
                    .iter()
                    .map(|(k, v)| Ok((k.clone(), self.translate_expression(v)?)))
                    .collect::<Result<_>>()?;
                Ok(LogicalExpression::Map(translated))
            }
            ast::Expression::Case {
                input,
                whens,
                else_clause,
            } => {
                let translated_operand = if let Some(op) = input {
                    Some(Box::new(self.translate_expression(op)?))
                } else {
                    None
                };

                let translated_when: Vec<(LogicalExpression, LogicalExpression)> = whens
                    .iter()
                    .map(|(when, then)| {
                        Ok((
                            self.translate_expression(when)?,
                            self.translate_expression(then)?,
                        ))
                    })
                    .collect::<Result<_>>()?;

                let translated_else = if let Some(el) = else_clause {
                    Some(Box::new(self.translate_expression(el)?))
                } else {
                    None
                };

                Ok(LogicalExpression::Case {
                    operand: translated_operand,
                    when_clauses: translated_when,
                    else_clause: translated_else,
                })
            }
            ast::Expression::ListComprehension {
                variable,
                list,
                filter,
                projection,
            } => {
                let list_expr = self.etiquette_genre_liste(self.translate_expression(list)?);
                let filter_expr = filter
                    .as_ref()
                    .map(|f| self.translate_expression(f))
                    .transpose()?
                    .map(Box::new);
                // If no projection, use the variable itself as the map expression
                let map_expr = if let Some(proj) = projection {
                    self.translate_expression(proj)?
                } else {
                    LogicalExpression::Variable(variable.clone())
                };

                Ok(LogicalExpression::ListComprehension {
                    variable: variable.clone(),
                    list_expr: Box::new(list_expr),
                    filter_expr,
                    map_expr: Box::new(map_expr),
                })
            }
            ast::Expression::ListPredicate {
                kind,
                variable,
                list,
                predicate,
            } => {
                let ir_kind = match kind {
                    ast::ListPredicateKind::All => ListPredicateKind::All,
                    ast::ListPredicateKind::Any => ListPredicateKind::Any,
                    ast::ListPredicateKind::None => ListPredicateKind::None,
                    ast::ListPredicateKind::Single => ListPredicateKind::Single,
                };
                Ok(LogicalExpression::ListPredicate {
                    kind: ir_kind,
                    variable: variable.clone(),
                    list_expr: Box::new(
                        self.etiquette_genre_liste(self.translate_expression(list)?),
                    ),
                    predicate: Box::new(self.translate_expression(predicate)?),
                })
            }
            ast::Expression::PatternComprehension {
                pattern,
                where_clause,
                projection,
            } => {
                let (seul, projete) = self.translate_comprehension(
                    pattern,
                    where_clause.as_deref(),
                    projection,
                    None,
                )?;
                // Toujours relevée : à côté d'elle, le planificateur n'a pas de
                // semi-jointure.
                let depart = self.en_relevant(true, || self.depart_externe(&seul, Some(&projete)));
                let (subplan, projete) = match depart {
                    Some(depart) => self.translate_comprehension(
                        pattern,
                        where_clause.as_deref(),
                        projection,
                        Some(depart),
                    )?,
                    None => (seul, projete),
                };
                Ok(LogicalExpression::PatternComprehension {
                    subplan: Box::new(subplan),
                    projection: Box::new(projete),
                })
            }
            ast::Expression::MapProjection { base, entries } => {
                let ir_entries = entries
                    .iter()
                    .map(|entry| match entry {
                        ast::MapProjectionEntry::PropertySelector(name) => {
                            Ok(MapProjectionEntry::PropertySelector(name.clone()))
                        }
                        ast::MapProjectionEntry::LiteralEntry(key, expr) => {
                            let translated = self.translate_expression(expr)?;
                            Ok(MapProjectionEntry::LiteralEntry(key.clone(), translated))
                        }
                        ast::MapProjectionEntry::AllProperties => {
                            Ok(MapProjectionEntry::AllProperties)
                        }
                    })
                    .collect::<Result<Vec<_>>>()?;
                Ok(LogicalExpression::MapProjection {
                    base: base.clone(),
                    entries: ir_entries,
                })
            }
            ast::Expression::Reduce {
                accumulator,
                initial,
                variable,
                list,
                expression,
            } => Ok(LogicalExpression::Reduce {
                accumulator: accumulator.clone(),
                initial: Box::new(self.translate_expression(initial)?),
                variable: variable.clone(),
                list: Box::new(self.etiquette_genre_liste(self.translate_expression(list)?)),
                expression: Box::new(self.translate_expression(expression)?),
            }),
            ast::Expression::Exists(inner_query) => {
                let inner_plan = self.translate_sous_requete(inner_query)?;
                Ok(LogicalExpression::ExistsSubquery(Box::new(inner_plan)))
            }
            ast::Expression::CollectSubquery(corps) => self.translate_collect(corps),
            ast::Expression::CountSubquery(inner_query) => {
                let inner_plan = self.translate_sous_requete(inner_query)?;
                Ok(LogicalExpression::CountSubquery(Box::new(inner_plan)))
            }
        }
    }

    /// Traduit le corps d'un `EXISTS { … }`, d'un `COUNT { … }` ou d'un `OPTIONAL MATCH` :
    /// seul, ou à partir de la ligne externe s'il en lit une variable que son motif ne lie
    /// pas (obrain#525).
    fn translate_sous_requete(&self, query: &ast::Query) -> Result<LogicalOperator> {
        let seul = self.translate_corps(query, None)?;
        match self.depart_externe(&seul, None) {
            Some(depart) => self.translate_corps(query, Some(depart)),
            None => Ok(seul),
        }
    }

    /// Les clauses du corps d'une sous-requête, à partir de `depart`.
    fn translate_corps(
        &self,
        query: &ast::Query,
        depart: Option<LogicalOperator>,
    ) -> Result<LogicalOperator> {
        let mut plan = depart;
        for clause in &query.clauses {
            match clause {
                ast::Clause::Match(_) | ast::Clause::Where(_) => {
                    // Une sous-requête emboîtée se trouve dans un `WHERE`.
                    plan = Some(
                        self.en_relevant(false, || self.translate_clause(clause, plan.take()))?,
                    );
                }
                _ => {
                    return Err(Error::Query(QueryError::new(
                        QueryErrorKind::Semantic,
                        "EXISTS subquery only supports MATCH and WHERE clauses",
                    )));
                }
            }
        }

        plan.ok_or_else(|| {
            Error::Query(QueryError::new(
                QueryErrorKind::Semantic,
                "EXISTS subquery requires at least one MATCH clause",
            ))
        })
    }

    /// `COLLECT { MATCH … RETURN x }` : la liste de sa seule colonne, dans l'ordre de ses
    /// lignes, NULL compris. C'est ce que rend une compréhension de motif, dont le motif
    /// serait une requête entière (obrain#588).
    fn translate_collect(&self, corps: &ast::Query) -> Result<LogicalExpression> {
        let refuser = |raison: &str| {
            Err(Error::Query(QueryError::new(
                QueryErrorKind::Semantic,
                raison,
            )))
        };
        let mut corps = corps.clone();
        let Some(retour) = (corps.clauses.iter()).position(|c| matches!(c, ast::Clause::Return(_)))
        else {
            return refuser("COLLECT { … } demande un RETURN");
        };
        let tri = |c: &ast::Clause| {
            matches!(
                c,
                ast::Clause::OrderBy(_) | ast::Clause::Skip(_) | ast::Clause::Limit(_)
            )
        };
        if !corps.clauses[retour + 1..].iter().all(tri) {
            return refuser("COLLECT { … } finit par son RETURN");
        }
        let ecrit = |c: &ast::Clause| {
            matches!(
                c,
                ast::Clause::Create(_)
                    | ast::Clause::Merge(_)
                    | ast::Clause::Delete(_)
                    | ast::Clause::Set(_)
                    | ast::Clause::Remove(_)
                    | ast::Clause::ForEach(_)
            )
        };
        if corps.clauses.iter().any(ecrit) {
            return refuser(
                "COLLECT { … } n'écrit rien : CREATE, MERGE, SET, REMOVE et DELETE y sont refusés",
            );
        }
        let colonne = match &mut corps.clauses[retour] {
            ast::Clause::Return(ast::ReturnClause {
                items: ast::ReturnItems::Explicit(colonnes),
                ..
            }) if colonnes.len() == 1 => {
                let colonne = &mut colonnes[0];
                match (&colonne.alias, &colonne.expression) {
                    (Some(alias), _) => alias.clone(),
                    (None, ast::Expression::Variable(nom)) => nom.clone(),
                    // Le tri qui suit peut répéter l'expression : il la retrouve sous son nom.
                    (None, _) => {
                        let nom = self.next_anon_var();
                        colonne.alias = Some(nom.clone());
                        nom
                    }
                }
            }
            _ => return refuser("COLLECT { … } rend une seule colonne : RETURN x"),
        };

        // Les clauses du corps ont leur propre état de tri et d'`OPTIONAL MATCH`.
        let triee = self.clause_triee.take();
        let traduire = |depart: Option<LogicalOperator>| -> Result<LogicalOperator> {
            let mut plan = depart;
            for clause in &corps.clauses {
                plan =
                    Some(self.en_relevant(false, || self.translate_clause(clause, plan.take()))?);
            }
            Ok(plan.unwrap_or(LogicalOperator::Empty))
        };
        let plan = traduire(None).and_then(|seul| {
            match self.en_relevant(true, || self.depart_externe(&seul, None)) {
                Some(depart) => traduire(Some(depart)),
                None => Ok(seul),
            }
        });
        self.clause_triee.set(triee);
        Ok(LogicalExpression::PatternComprehension {
            subplan: Box::new(plan?),
            projection: Box::new(LogicalExpression::Variable(colonne)),
        })
    }

    /// Le plan et la projection d'une compréhension de motif, à partir de `depart`.
    fn translate_comprehension(
        &self,
        pattern: &ast::Pattern,
        where_clause: Option<&ast::Expression>,
        projection: &ast::Expression,
        depart: Option<LogicalOperator>,
    ) -> Result<(LogicalOperator, LogicalExpression)> {
        let motif = match depart {
            Some(depart) => {
                self.translate_comma_patterns(std::slice::from_ref(pattern), Some(depart))?
            }
            // (#355) Motif lié dehors par un nœud qui n'est pas le premier : le chemin
            // repart de ce nœud, posé en entrée (un `NodeScan` que le [`Releveur`]
            // remplacera par le `ParameterScan` de l'ancre).
            None => {
                let nommer = || self.next_anon_var();
                let (motifs, simples, longues) =
                    Self::unicite_des_relations(std::slice::from_ref(pattern), &nommer);
                for relation in simples
                    .iter()
                    .chain(longues.iter().map(|longue| &longue.nom))
                {
                    self.register_edge_variable(relation);
                }
                let entree = self.entree_ancre_comprehension(pattern);
                let seul = self.translate_pattern(&motifs[0], entree)?;
                distinguer_relations(seul, &simples, &longues, &nommer)
            }
        };
        // La condition et la projection voient le motif, et la ligne externe.
        let mut portee = self.scope_kinds.borrow().clone();
        portee.extend(visible_variables(&motif));
        let avant = self.scope_kinds.replace(portee);
        let traduites = self.en_relevant(false, || {
            let condition = where_clause
                .map(|w| self.translate_expression(w))
                .transpose()?;
            Ok::<_, Error>((condition, self.translate_expression(projection)?))
        });
        *self.scope_kinds.borrow_mut() = avant;
        let (condition, projection) = traduites?;
        let plan = match condition {
            Some(condition) => wrap_filter(motif, condition),
            None => motif,
        };
        Ok((plan, projection))
    }

    /// D'où part la sous-requête dont `corps` est le plan traduit seul : des variables
    /// qu'elle importe de la ligne externe, ou de rien. `resultat` : ce qu'elle calcule en
    /// plus de son plan. Voir [`variables_a_importer`].
    fn depart_externe(
        &self,
        corps: &LogicalOperator,
        resultat: Option<&LogicalExpression>,
    ) -> Option<LogicalOperator> {
        let portee = self.scope_kinds.borrow();
        let importees = variables_a_importer(corps, resultat, &portee, self.releve.get())?;
        Some(partir_de_la_ligne(importees, &portee))
    }

    /// Traduit un élément de `RETURN`, de `WITH` ou la liste d'un `UNWIND`.
    fn translate_projection(&self, expression: &ast::Expression) -> Result<LogicalExpression> {
        self.en_relevant(true, || self.translate_expression(expression))
    }

    /// Traduit le prédicat d'un `WHERE`. Une compréhension de motif fait relever avec elle
    /// toutes les sous-requêtes du prédicat.
    fn translate_predicat(&self, predicat: &ast::Expression) -> Result<LogicalExpression> {
        let traduit = self.en_relevant(false, || self.translate_expression(predicat))?;
        if oblige_a_relever(&traduit) {
            return self.translate_projection(predicat);
        }
        Ok(traduit)
    }

    /// Joue `traduire` en disant si les sous-requêtes qu'il rencontre seront relevées.
    fn en_relevant<T>(&self, releve: bool, traduire: impl FnOnce() -> T) -> T {
        let avant = self.releve.replace(releve);
        let resultat = traduire();
        self.releve.set(avant);
        resultat
    }

    fn translate_literal(&self, lit: &ast::Literal) -> Result<LogicalExpression> {
        let value = match lit {
            ast::Literal::Null => Value::Null,
            ast::Literal::Bool(b) => Value::Bool(*b),
            ast::Literal::Integer(i) => Value::Int64(*i),
            ast::Literal::Float(f) => Value::Float64(*f),
            ast::Literal::String(s) => Value::from(s.as_str()),
        };
        Ok(LogicalExpression::Literal(value))
    }

    fn translate_binary_op(&self, op: ast::BinaryOp) -> Result<BinaryOp> {
        Ok(match op {
            ast::BinaryOp::Eq => BinaryOp::Eq,
            ast::BinaryOp::Ne => BinaryOp::Ne,
            ast::BinaryOp::Lt => BinaryOp::Lt,
            ast::BinaryOp::Le => BinaryOp::Le,
            ast::BinaryOp::Gt => BinaryOp::Gt,
            ast::BinaryOp::Ge => BinaryOp::Ge,
            ast::BinaryOp::And => BinaryOp::And,
            ast::BinaryOp::Or => BinaryOp::Or,
            ast::BinaryOp::Xor => BinaryOp::Xor,
            ast::BinaryOp::Add => BinaryOp::Add,
            ast::BinaryOp::Sub => BinaryOp::Sub,
            ast::BinaryOp::Mul => BinaryOp::Mul,
            ast::BinaryOp::Div => BinaryOp::Div,
            ast::BinaryOp::Mod => BinaryOp::Mod,
            ast::BinaryOp::Pow => BinaryOp::Pow,
            ast::BinaryOp::Concat => BinaryOp::Concat,
            ast::BinaryOp::StartsWith => BinaryOp::StartsWith,
            ast::BinaryOp::EndsWith => BinaryOp::EndsWith,
            ast::BinaryOp::Contains => BinaryOp::Contains,
            ast::BinaryOp::RegexMatch => BinaryOp::Regex,
            ast::BinaryOp::In => BinaryOp::In,
        })
    }

    fn translate_unary_op(&self, op: ast::UnaryOp) -> Result<UnaryOp> {
        Ok(match op {
            ast::UnaryOp::Not => UnaryOp::Not,
            ast::UnaryOp::Neg => UnaryOp::Neg,
            ast::UnaryOp::Pos => {
                return Err(Error::Query(QueryError::new(
                    QueryErrorKind::Semantic,
                    "Unary positive not yet supported",
                )));
            }
            ast::UnaryOp::IsNull => UnaryOp::IsNull,
            ast::UnaryOp::IsNotNull => UnaryOp::IsNotNull,
        })
    }

    fn eval_as_count_expr(&self, expr: &ast::Expression) -> Result<CountExpr> {
        match expr {
            ast::Expression::Literal(ast::Literal::Integer(i)) => {
                if *i >= 0 {
                    Ok(CountExpr::Literal(*i as usize))
                } else {
                    Err(Error::Query(QueryError::new(
                        QueryErrorKind::Semantic,
                        "Expected non-negative integer for SKIP/LIMIT",
                    )))
                }
            }
            ast::Expression::Parameter(name) => Ok(CountExpr::Parameter(name.clone())),
            _ => Err(Error::Query(QueryError::new(
                QueryErrorKind::Semantic,
                "Expected integer literal or parameter for SKIP/LIMIT",
            ))),
        }
    }

    fn get_last_variable(plan: &LogicalOperator) -> Result<String> {
        match plan {
            LogicalOperator::NodeScan(scan) => Ok(scan.variable.clone()),
            LogicalOperator::Expand(expand) => Ok(expand.to_variable.clone()),
            LogicalOperator::Filter(filter) => Self::get_last_variable(&filter.input),
            LogicalOperator::Project(project) => Self::get_last_variable(&project.input),
            _ => Err(Error::Query(QueryError::new(
                QueryErrorKind::Semantic,
                "Cannot get variable from operator",
            ))),
        }
    }

    // ========================================================================
    // Pattern comprehension rewrite helpers
    // ========================================================================

    /// Entrée d'ancrage d'un motif de compréhension dont le premier nœud est
    /// libre mais dont UN SEUL autre nœud est un nœud lié dehors (#355) : un
    /// `NodeScan` nu sur ce nœud. Le traducteur de chemin repart alors de lui
    /// (en avant et à rebours), comme pour un `MATCH`. `None` : motif à
    /// traduire sans entrée (premier nœud lié ou aucun nœud lié, cas inchangés).
    ///
    /// Avec plusieurs nœuds liés dehors (#368), le motif part de la ligne externe
    /// ([`Self::depart_externe`]).
    fn entree_ancre_comprehension(&self, pattern: &ast::Pattern) -> Option<LogicalOperator> {
        let ast::Pattern::Path(path) = pattern else {
            return None;
        };
        let portee = self.scope_kinds.borrow();
        let lies: Vec<&String> = std::iter::once(&path.start)
            .chain(path.chain.iter().map(|rel| &rel.target))
            .filter_map(|node| node.variable.as_ref())
            .filter(|v| portee.contains_key(*v))
            .collect();
        let [ancre] = lies.as_slice() else {
            return None;
        };
        if path.start.variable.as_ref() == Some(*ancre) {
            return None;
        }
        // Repartir du milieu exige un nœud ET des relations à un saut avant lui.
        Self::anchor_index(path, &portee, false)?;
        Some(LogicalOperator::NodeScan(NodeScanOp {
            variable: (*ancre).clone(),
            label: None,
            input: None,
            pushdown_hint: None,
        }))
    }
}

/// `*1` ou `*1..1` : un chemin d'une seule relation.
fn une_seule_relation(longueur: &ast::LengthRange) -> bool {
    longueur.min.unwrap_or(1) == 1 && longueur.max == Some(1)
}

/// La variable de `rel` est la liste des relations d'un chemin dès qu'une longueur est écrite,
/// même `*1..1`. Ses propriétés et son `WHERE` filtrent une relation : une seule reste alors
/// elle-même.
fn donne_une_liste(rel: &ast::RelationshipPattern) -> bool {
    let filtree = !rel.properties.is_empty() || rel.where_clause.is_some();
    (rel.length.as_ref()).is_some_and(|l| !(filtree && une_seule_relation(l)))
}

/// Checks if an AST expression contains an aggregate function call.
fn contains_aggregate(expr: &ast::Expression) -> bool {
    match expr {
        ast::Expression::FunctionCall { name, args, .. } => {
            is_aggregate_function(name) || args.iter().any(contains_aggregate)
        }
        ast::Expression::Binary { left, right, .. } => {
            contains_aggregate(left) || contains_aggregate(right)
        }
        ast::Expression::Unary { operand, .. } => contains_aggregate(operand),
        ast::Expression::Case {
            input,
            whens,
            else_clause,
        } => {
            input.as_deref().is_some_and(contains_aggregate)
                || whens
                    .iter()
                    .any(|(w, t)| contains_aggregate(w) || contains_aggregate(t))
                || else_clause.as_deref().is_some_and(contains_aggregate)
        }
        ast::Expression::List(items) => items.iter().any(contains_aggregate),
        // La LISTE parcourue porte l'expression : `[x IN collect(a) + collect(b)
        // WHERE ..]`. L'oublier faisait déclarer « pas d'agrégat » une projection
        // qui en contenait deux ; le hissage n'était alors jamais déclenché et
        // l'agrégat atteignait l'évaluateur, d'où « fonction inconnue : collect »
        // (obrain#195, famille 1).
        ast::Expression::ListComprehension {
            list,
            filter,
            projection,
            ..
        } => {
            contains_aggregate(list)
                || filter.as_deref().is_some_and(contains_aggregate)
                || projection.as_deref().is_some_and(contains_aggregate)
        }
        ast::Expression::ListPredicate {
            list, predicate, ..
        } => contains_aggregate(list) || contains_aggregate(predicate),
        ast::Expression::Map(entries) => entries.iter().any(|(_, v)| contains_aggregate(v)),
        ast::Expression::PropertyAccess { base, .. } => contains_aggregate(base),
        ast::Expression::IndexAccess { base, index } => {
            contains_aggregate(base) || contains_aggregate(index)
        }
        ast::Expression::SliceAccess { base, start, end } => {
            contains_aggregate(base)
                || start.as_deref().is_some_and(contains_aggregate)
                || end.as_deref().is_some_and(contains_aggregate)
        }
        ast::Expression::PatternComprehension {
            where_clause,
            projection,
            ..
        } => {
            where_clause.as_deref().is_some_and(contains_aggregate)
                || contains_aggregate(projection)
        }
        ast::Expression::Reduce {
            initial,
            list,
            expression,
            ..
        } => [initial, list, expression]
            .iter()
            .any(|e| contains_aggregate(e)),
        ast::Expression::MapProjection { entries, .. } => entries.iter().any(|entree| {
            matches!(entree, ast::MapProjectionEntry::LiteralEntry(_, valeur)
                if contains_aggregate(valeur))
        }),
        _ => false,
    }
}

/// Une propriété de ce motif peut-elle contenir une sous-requête ? Une valeur littérale, un
/// paramètre, une variable et une propriété n'en contiennent pas ; pour le reste, il faut la
/// traduire.
fn peut_lire_une_sous_requete(pattern: &ast::Pattern) -> bool {
    fn valeur(e: &ast::Expression) -> bool {
        match e {
            ast::Expression::Literal(_)
            | ast::Expression::Parameter(_)
            | ast::Expression::Variable(_) => false,
            ast::Expression::PropertyAccess { base, .. } => valeur(base),
            ast::Expression::List(elements) => elements.iter().any(valeur),
            ast::Expression::Map(entrees) => entrees.iter().any(|(_, e)| valeur(e)),
            _ => true,
        }
    }
    let lues = |proprietes: &[(String, ast::Expression)]| proprietes.iter().any(|(_, e)| valeur(e));
    match pattern {
        ast::Pattern::Node(node) => lues(&node.properties),
        ast::Pattern::NamedPath { pattern, .. } => peut_lire_une_sous_requete(pattern),
        ast::Pattern::Path(chemin) => {
            lues(&chemin.start.properties)
                || (chemin.chain.iter())
                    .any(|rel| lues(&rel.properties) || lues(&rel.target.properties))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::plan::{FilterOp, LimitOp, SkipOp, SortOp};

    // === Basic MATCH Tests ===

    /// `file:` devant un chemin : l'autorité vide ou locale tombe, le chemin reste (obrain#587).
    #[test]
    fn une_adresse_file_rend_son_chemin() {
        for (adresse, chemin) in [
            ("/tmp/f.csv", "/tmp/f.csv"),
            ("f.csv", "f.csv"),
            ("file:///tmp/f.csv", "/tmp/f.csv"),
            ("file:/tmp/f.csv", "/tmp/f.csv"),
            ("file://localhost/tmp/f.csv", "/tmp/f.csv"),
            ("file:///C:/donnees/f.csv", "C:/donnees/f.csv"),
            ("file:f.csv", "f.csv"),
            // Un autre hôte que celui-ci : l'adresse reste entière.
            ("file://ailleurs/tmp/f.csv", "file://ailleurs/tmp/f.csv"),
            ("file://localhost.test/f.csv", "file://localhost.test/f.csv"),
            ("file://f.csv", "file://f.csv"),
            // Ce qui n'est pas une adresse `file:` n'est pas touché.
            ("https://exemple.test/f.csv", "https://exemple.test/f.csv"),
            ("fichier:///tmp/f.csv", "fichier:///tmp/f.csv"),
            ("", ""),
        ] {
            assert_eq!(chemin_local(adresse), chemin, "{adresse}");
        }
    }

    #[test]
    fn test_translate_simple_match() {
        let plan = translate("MATCH (n:Person) RETURN n").unwrap();

        if let LogicalOperator::Return(ret) = &plan.root {
            assert_eq!(ret.items.len(), 1);
            if let LogicalOperator::NodeScan(scan) = ret.input.as_ref() {
                assert_eq!(scan.variable, "n");
                assert_eq!(scan.label, Some("Person".into()));
            } else {
                panic!("Expected NodeScan");
            }
        } else {
            panic!("Expected Return");
        }
    }

    #[test]
    fn test_translate_match_with_where() {
        let plan = translate("MATCH (n:Person) WHERE n.age > 30 RETURN n").unwrap();

        if let LogicalOperator::Return(ret) = &plan.root {
            if let LogicalOperator::Filter(filter) = ret.input.as_ref() {
                if let LogicalExpression::Binary { op, .. } = &filter.predicate {
                    assert_eq!(*op, BinaryOp::Gt);
                }
            } else {
                panic!("Expected Filter");
            }
        } else {
            panic!("Expected Return");
        }
    }

    #[test]
    fn test_translate_match_return_distinct() {
        let plan = translate("MATCH (n:Person) RETURN DISTINCT n.name").unwrap();

        if let LogicalOperator::Return(ret) = &plan.root {
            assert!(ret.distinct);
        } else {
            panic!("Expected Return");
        }
    }

    #[test]
    fn test_translate_match_return_all() {
        let plan = translate("MATCH (n:Person) RETURN *").unwrap();

        if let LogicalOperator::Return(ret) = &plan.root {
            assert_eq!(ret.items.len(), 1);
            if let LogicalExpression::Variable(v) = &ret.items[0].expression {
                assert_eq!(v, "*");
            }
        } else {
            panic!("Expected Return");
        }
    }

    // === Path Pattern Tests ===

    #[test]
    fn test_translate_outgoing_relationship() {
        let plan = translate("MATCH (a:Person)-[:KNOWS]->(b:Person) RETURN a, b").unwrap();

        // Find the Expand operator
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
    fn test_translate_incoming_relationship() {
        let plan = translate("MATCH (a:Person)<-[:KNOWS]-(b:Person) RETURN a, b").unwrap();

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
    fn test_translate_variable_length_path() {
        let plan = translate("MATCH (a:Person)-[:KNOWS*1..3]->(b:Person) RETURN a, b").unwrap();

        fn find_expand(op: &LogicalOperator) -> Option<&ExpandOp> {
            match op {
                LogicalOperator::Expand(e) => Some(e),
                LogicalOperator::Return(r) => find_expand(&r.input),
                LogicalOperator::Filter(f) => find_expand(&f.input),
                _ => None,
            }
        }

        let expand = find_expand(&plan.root).expect("Expected Expand");
        assert_eq!(expand.min_hops, 1);
        assert_eq!(expand.max_hops, Some(3));
    }

    // === Mutation Tests ===

    #[test]
    fn test_translate_create_node() {
        let plan = translate("CREATE (n:Person {name: 'Alix'})").unwrap();

        if let LogicalOperator::CreateNode(create) = &plan.root {
            assert_eq!(create.variable, "n");
            assert_eq!(create.labels, vec!["Person".to_string()]);
            assert_eq!(create.properties.len(), 1);
            assert_eq!(create.properties[0].0, "name");
        } else {
            panic!("Expected CreateNode, got {:?}", plan.root);
        }
    }

    #[test]
    fn test_translate_create_path() {
        let plan = translate("CREATE (a:Person)-[:KNOWS]->(b:Person)").unwrap();

        // Should have CreateEdge at root
        if let LogicalOperator::CreateEdge(edge) = &plan.root {
            assert_eq!(edge.edge_type, "KNOWS");
            // Input should be CreateNode for b
            if let LogicalOperator::CreateNode(node_b) = edge.input.as_ref() {
                assert_eq!(node_b.variable, "b");
            }
        } else {
            panic!("Expected CreateEdge, got {:?}", plan.root);
        }
    }

    #[test]
    fn test_translate_delete_node() {
        let plan = translate("MATCH (n:Person) DELETE n").unwrap();

        if let LogicalOperator::DeleteNode(delete) = &plan.root {
            assert_eq!(delete.variable, "n");
            if let LogicalOperator::NodeScan(scan) = delete.input.as_ref() {
                assert_eq!(scan.variable, "n");
                assert_eq!(scan.label, Some("Person".into()));
            } else {
                panic!("Expected NodeScan input");
            }
        } else {
            panic!("Expected DeleteNode, got {:?}", plan.root);
        }
    }

    #[test]
    fn test_translate_set_property() {
        let plan = translate("MATCH (n:Person) SET n.name = 'Gus' RETURN n").unwrap();

        if let LogicalOperator::Return(ret) = &plan.root {
            if let LogicalOperator::SetProperty(set) = ret.input.as_ref() {
                assert_eq!(set.variable, "n");
                assert_eq!(set.properties.len(), 1);
                assert_eq!(set.properties[0].0, "name");
                assert!(!set.replace);
            } else {
                panic!("Expected SetProperty");
            }
        } else {
            panic!("Expected Return, got {:?}", plan.root);
        }
    }

    #[test]
    fn test_translate_set_multiple_properties() {
        let plan = translate("MATCH (n:Person) SET n.name = 'Alix', n.age = 30 RETURN n").unwrap();

        if let LogicalOperator::Return(ret) = &plan.root {
            // SET creates chained SetProperty operators
            if let LogicalOperator::SetProperty(set2) = ret.input.as_ref() {
                if let LogicalOperator::SetProperty(set1) = set2.input.as_ref() {
                    // Properties are set in order
                    assert_eq!(set1.properties[0].0, "name");
                    assert_eq!(set2.properties[0].0, "age");
                } else {
                    panic!("Expected nested SetProperty");
                }
            } else {
                panic!("Expected SetProperty");
            }
        } else {
            panic!("Expected Return");
        }
    }

    #[test]
    fn test_translate_remove_property() {
        let plan = translate("MATCH (n:Person) REMOVE n.name RETURN n").unwrap();

        if let LogicalOperator::Return(ret) = &plan.root {
            if let LogicalOperator::SetProperty(set) = ret.input.as_ref() {
                // REMOVE property compiles to a real removal (remove: true),
                // NOT to SET property = null — a stored NULL keeps the key.
                assert_eq!(set.variable, "n");
                assert_eq!(set.properties.len(), 1);
                assert_eq!(set.properties[0].0, "name");
                assert!(
                    set.remove,
                    "REMOVE must compile with remove: true — compiling it as a \
                     plain SET-to-null writes a stored NULL and keeps the key"
                );
            } else {
                panic!("Expected SetProperty");
            }
        } else {
            panic!("Expected Return, got {:?}", plan.root);
        }
    }

    #[test]
    fn test_translate_remove_label() {
        let plan = translate("MATCH (n:Person:Admin) REMOVE n:Admin RETURN n").unwrap();

        if let LogicalOperator::Return(ret) = &plan.root {
            if let LogicalOperator::RemoveLabel(remove) = ret.input.as_ref() {
                assert_eq!(remove.variable, "n");
                assert_eq!(remove.labels, vec!["Admin".to_string()]);
            } else {
                panic!("Expected RemoveLabel");
            }
        } else {
            panic!("Expected Return, got {:?}", plan.root);
        }
    }

    // === WITH, UNWIND, ORDER BY, SKIP, LIMIT Tests ===

    #[test]
    fn test_translate_with_clause() {
        let plan = translate("MATCH (n:Person) WITH n.name AS name RETURN name").unwrap();

        // Find Project operator
        fn find_project(op: &LogicalOperator) -> Option<&ProjectOp> {
            match op {
                LogicalOperator::Project(p) => Some(p),
                LogicalOperator::Return(r) => find_project(&r.input),
                LogicalOperator::Filter(f) => find_project(&f.input),
                _ => None,
            }
        }

        let project = find_project(&plan.root).expect("Expected Project");
        assert_eq!(project.projections.len(), 1);
        assert_eq!(project.projections[0].alias.as_deref(), Some("name"));
    }

    #[test]
    fn test_translate_with_distinct() {
        let plan = translate("MATCH (n:Person) WITH DISTINCT n.city AS city RETURN city").unwrap();

        // Find Distinct operator
        fn find_distinct(op: &LogicalOperator) -> bool {
            match op {
                LogicalOperator::Distinct(_) => true,
                LogicalOperator::Return(r) => find_distinct(&r.input),
                LogicalOperator::Project(p) => find_distinct(&p.input),
                LogicalOperator::Filter(f) => find_distinct(&f.input),
                _ => false,
            }
        }

        assert!(find_distinct(&plan.root));
    }

    #[test]
    fn test_translate_unwind() {
        let plan = translate("UNWIND [1, 2, 3] AS x RETURN x").unwrap();

        // Find Unwind operator
        fn find_unwind(op: &LogicalOperator) -> Option<&UnwindOp> {
            match op {
                LogicalOperator::Unwind(u) => Some(u),
                LogicalOperator::Return(r) => find_unwind(&r.input),
                _ => None,
            }
        }

        let unwind = find_unwind(&plan.root).expect("Expected Unwind");
        assert_eq!(unwind.variable, "x");
    }

    #[test]
    fn test_translate_order_by() {
        let plan = translate("MATCH (n:Person) RETURN n ORDER BY n.name").unwrap();

        fn find_sort(op: &LogicalOperator) -> Option<&SortOp> {
            match op {
                LogicalOperator::Sort(s) => Some(s),
                LogicalOperator::Return(r) => find_sort(&r.input),
                _ => None,
            }
        }

        let sort = find_sort(&plan.root).expect("Expected Sort");
        assert_eq!(sort.keys.len(), 1);
        assert_eq!(sort.keys[0].order, SortOrder::Ascending);
    }

    #[test]
    fn test_translate_order_by_desc() {
        let plan = translate("MATCH (n:Person) RETURN n ORDER BY n.age DESC").unwrap();

        fn find_sort(op: &LogicalOperator) -> Option<&SortOp> {
            match op {
                LogicalOperator::Sort(s) => Some(s),
                LogicalOperator::Return(r) => find_sort(&r.input),
                _ => None,
            }
        }

        let sort = find_sort(&plan.root).expect("Expected Sort");
        assert_eq!(sort.keys[0].order, SortOrder::Descending);
    }

    #[test]
    fn test_translate_limit() {
        let plan = translate("MATCH (n:Person) RETURN n LIMIT 10").unwrap();

        fn find_limit(op: &LogicalOperator) -> Option<&LimitOp> {
            match op {
                LogicalOperator::Limit(l) => Some(l),
                LogicalOperator::Return(r) => find_limit(&r.input),
                _ => None,
            }
        }

        let limit = find_limit(&plan.root).expect("Expected Limit");
        assert_eq!(limit.count, 10);
    }

    #[test]
    fn test_translate_skip() {
        let plan = translate("MATCH (n:Person) RETURN n SKIP 5").unwrap();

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

    // === MERGE Tests ===

    #[test]
    fn test_translate_merge() {
        let plan = translate("MERGE (n:Person {name: 'Alix'})").unwrap();

        if let LogicalOperator::Merge(merge) = &plan.root {
            assert_eq!(merge.variable, "n");
            assert_eq!(merge.labels, vec!["Person".to_string()]);
            assert_eq!(merge.match_properties.len(), 1);
            assert_eq!(merge.match_properties[0].0, "name");
        } else {
            panic!("Expected Merge, got {:?}", plan.root);
        }
    }

    #[test]
    fn test_translate_merge_on_create() {
        let plan =
            translate("MERGE (n:Person {name: 'Alix'}) ON CREATE SET n.created = true").unwrap();

        if let LogicalOperator::Merge(merge) = &plan.root {
            assert_eq!(merge.on_create.len(), 1);
            assert_eq!(merge.on_create[0].0, "created");
        } else {
            panic!("Expected Merge, got {:?}", plan.root);
        }
    }

    // === Expression Tests ===

    #[test]
    fn test_translate_list_expression() {
        // Cypher requires MATCH before RETURN, so use UNWIND to test list
        let plan = translate("UNWIND [1, 2, 3] AS x RETURN x").unwrap();

        fn find_unwind(op: &LogicalOperator) -> Option<&UnwindOp> {
            match op {
                LogicalOperator::Unwind(u) => Some(u),
                LogicalOperator::Return(r) => find_unwind(&r.input),
                _ => None,
            }
        }

        let unwind = find_unwind(&plan.root).expect("Expected Unwind");
        if let LogicalExpression::List(items) = &unwind.expression {
            assert_eq!(items.len(), 3);
        } else {
            panic!("Expected List expression");
        }
    }

    #[test]
    fn test_translate_map_expression() {
        // Test map in CREATE with properties
        let plan = translate("CREATE (n:Person {name: 'Alix', age: 30})").unwrap();

        if let LogicalOperator::CreateNode(create) = &plan.root {
            assert_eq!(create.properties.len(), 2);
        } else {
            panic!("Expected CreateNode");
        }
    }

    #[test]
    fn test_translate_function_call() {
        // Use toUpper which is a simple function
        let plan = translate("MATCH (n:Person) RETURN toUpper(n.name)").unwrap();

        if let LogicalOperator::Return(ret) = &plan.root {
            if let LogicalExpression::FunctionCall { name, args, .. } = &ret.items[0].expression {
                assert_eq!(name.to_lowercase(), "toupper");
                assert_eq!(args.len(), 1);
            } else {
                panic!("Expected FunctionCall, got {:?}", ret.items[0].expression);
            }
        } else {
            panic!("Expected Return");
        }
    }

    #[test]
    fn test_translate_case_expression() {
        let plan =
            translate("MATCH (n:Person) RETURN CASE WHEN n.age > 18 THEN 'adult' ELSE 'minor' END")
                .unwrap();

        if let LogicalOperator::Return(ret) = &plan.root {
            if let LogicalExpression::Case {
                when_clauses,
                else_clause,
                ..
            } = &ret.items[0].expression
            {
                assert_eq!(when_clauses.len(), 1);
                assert!(else_clause.is_some());
            } else {
                panic!("Expected Case expression");
            }
        } else {
            panic!("Expected Return");
        }
    }

    #[test]
    fn test_translate_parameter() {
        let plan = translate("MATCH (n:Person) WHERE n.name = $name RETURN n").unwrap();

        fn find_filter(op: &LogicalOperator) -> Option<&FilterOp> {
            match op {
                LogicalOperator::Filter(f) => Some(f),
                LogicalOperator::Return(r) => find_filter(&r.input),
                _ => None,
            }
        }

        let filter = find_filter(&plan.root).expect("Expected Filter");
        if let LogicalExpression::Binary { right, .. } = &filter.predicate {
            if let LogicalExpression::Parameter(p) = right.as_ref() {
                assert_eq!(p, "name");
            } else {
                panic!("Expected Parameter");
            }
        }
    }

    // === Error Handling Tests ===

    #[test]
    fn test_translate_binary_op_all() {
        let translator = CypherTranslator::new(String::from("\u{1}t\u{1}"));

        // Test all supported binary ops
        assert_eq!(
            translator.translate_binary_op(ast::BinaryOp::Eq).unwrap(),
            BinaryOp::Eq
        );
        assert_eq!(
            translator.translate_binary_op(ast::BinaryOp::Ne).unwrap(),
            BinaryOp::Ne
        );
        assert_eq!(
            translator.translate_binary_op(ast::BinaryOp::Lt).unwrap(),
            BinaryOp::Lt
        );
        assert_eq!(
            translator.translate_binary_op(ast::BinaryOp::Le).unwrap(),
            BinaryOp::Le
        );
        assert_eq!(
            translator.translate_binary_op(ast::BinaryOp::Gt).unwrap(),
            BinaryOp::Gt
        );
        assert_eq!(
            translator.translate_binary_op(ast::BinaryOp::Ge).unwrap(),
            BinaryOp::Ge
        );
        assert_eq!(
            translator.translate_binary_op(ast::BinaryOp::And).unwrap(),
            BinaryOp::And
        );
        assert_eq!(
            translator.translate_binary_op(ast::BinaryOp::Or).unwrap(),
            BinaryOp::Or
        );
        assert_eq!(
            translator.translate_binary_op(ast::BinaryOp::Xor).unwrap(),
            BinaryOp::Xor
        );
        assert_eq!(
            translator.translate_binary_op(ast::BinaryOp::Add).unwrap(),
            BinaryOp::Add
        );
        assert_eq!(
            translator.translate_binary_op(ast::BinaryOp::Sub).unwrap(),
            BinaryOp::Sub
        );
        assert_eq!(
            translator.translate_binary_op(ast::BinaryOp::Mul).unwrap(),
            BinaryOp::Mul
        );
        assert_eq!(
            translator.translate_binary_op(ast::BinaryOp::Div).unwrap(),
            BinaryOp::Div
        );
        assert_eq!(
            translator.translate_binary_op(ast::BinaryOp::Mod).unwrap(),
            BinaryOp::Mod
        );
    }

    #[test]
    fn test_translate_unary_op_all() {
        let translator = CypherTranslator::new(String::from("\u{1}t\u{1}"));

        assert_eq!(
            translator.translate_unary_op(ast::UnaryOp::Not).unwrap(),
            UnaryOp::Not
        );
        assert_eq!(
            translator.translate_unary_op(ast::UnaryOp::Neg).unwrap(),
            UnaryOp::Neg
        );
        assert_eq!(
            translator.translate_unary_op(ast::UnaryOp::IsNull).unwrap(),
            UnaryOp::IsNull
        );
        assert_eq!(
            translator
                .translate_unary_op(ast::UnaryOp::IsNotNull)
                .unwrap(),
            UnaryOp::IsNotNull
        );
    }

    #[test]
    fn test_translate_literal_types() {
        let translator = CypherTranslator::new(String::from("\u{1}t\u{1}"));

        // Test all literal types
        let null_lit = translator.translate_literal(&ast::Literal::Null).unwrap();
        assert!(matches!(null_lit, LogicalExpression::Literal(Value::Null)));

        let bool_lit = translator
            .translate_literal(&ast::Literal::Bool(true))
            .unwrap();
        assert!(matches!(
            bool_lit,
            LogicalExpression::Literal(Value::Bool(true))
        ));

        let int_lit = translator
            .translate_literal(&ast::Literal::Integer(42))
            .unwrap();
        assert!(matches!(
            int_lit,
            LogicalExpression::Literal(Value::Int64(42))
        ));

        let float_lit = translator
            .translate_literal(&ast::Literal::Float(std::f64::consts::PI))
            .unwrap();
        if let LogicalExpression::Literal(Value::Float64(f)) = float_lit {
            assert!((f - std::f64::consts::PI).abs() < 0.001);
        } else {
            panic!("Expected Float64");
        }
    }

    #[test]
    fn test_translate_multiple_match_clauses() {
        // Two independent MATCH clauses should produce a valid plan
        let plan = translate(
            "MATCH (a:Person) WHERE a.name = 'Alix' MATCH (b:Person) WHERE b.name = 'Gus' RETURN a.name, b.name",
        )
        .unwrap();

        // The plan should have a Return at the root
        assert!(matches!(&plan.root, LogicalOperator::Return(_)));
    }

    #[test]
    fn test_translate_merge_with_relationship() {
        // MERGE with a relationship pattern should produce MergeRelationship operator
        let plan =
            translate("MATCH (a {id: 'x'}), (b {id: 'y'}) MERGE (a)-[r:KNOWS]->(b) RETURN r")
                .unwrap();

        // The plan root should be a Return
        if let LogicalOperator::Return(ret) = &plan.root {
            // The input to Return should be MergeRelationship
            assert!(
                matches!(ret.input.as_ref(), LogicalOperator::MergeRelationship(_)),
                "Expected MergeRelationship, got: {:?}",
                std::mem::discriminant(ret.input.as_ref())
            );
        } else {
            panic!("Expected Return at root");
        }
    }

    #[test]
    fn test_translate_set_edge_property_is_edge_true() {
        // SET on an edge variable from MATCH should produce is_edge: true
        let plan = translate("MATCH (a)-[r:KNOWS]->(b) SET r.weight = 1.0 RETURN r").unwrap();

        // Walk the plan tree to find SetProperty
        fn find_set_property(op: &LogicalOperator) -> Option<&SetPropertyOp> {
            match op {
                LogicalOperator::SetProperty(set_op) => Some(set_op),
                LogicalOperator::Return(ret) => find_set_property(&ret.input),
                _ => None,
            }
        }

        let set_op = find_set_property(&plan.root).expect("Expected SetProperty in plan");
        assert!(
            set_op.is_edge,
            "SET on edge variable 'r' should have is_edge: true"
        );
        assert_eq!(set_op.variable, "r");
    }

    #[test]
    fn test_translate_set_node_property_is_edge_false() {
        // SET on a node variable should produce is_edge: false
        let plan = translate("MATCH (n:Person) SET n.age = 30 RETURN n").unwrap();

        fn find_set_property(op: &LogicalOperator) -> Option<&SetPropertyOp> {
            match op {
                LogicalOperator::SetProperty(set_op) => Some(set_op),
                LogicalOperator::Return(ret) => find_set_property(&ret.input),
                _ => None,
            }
        }

        let set_op = find_set_property(&plan.root).expect("Expected SetProperty in plan");
        assert!(
            !set_op.is_edge,
            "SET on node variable 'n' should have is_edge: false"
        );
        assert_eq!(set_op.variable, "n");
    }

    #[test]
    fn test_translate_set_edge_after_merge_relationship() {
        // SET on edge variable from MERGE should also have is_edge: true
        let plan = translate(
            "MATCH (a {id: 'x'}), (b {id: 'y'}) MERGE (a)-[r:KNOWS]->(b) SET r.since = '2024' RETURN r",
        )
        .unwrap();

        fn find_set_property(op: &LogicalOperator) -> Option<&SetPropertyOp> {
            match op {
                LogicalOperator::SetProperty(set_op) => Some(set_op),
                LogicalOperator::Return(ret) => find_set_property(&ret.input),
                _ => None,
            }
        }

        let set_op = find_set_property(&plan.root).expect("Expected SetProperty in plan");
        assert!(
            set_op.is_edge,
            "SET on MERGE edge variable 'r' should have is_edge: true"
        );
        assert_eq!(set_op.variable, "r");
    }

    #[test]
    fn test_translate_aggregate_count() {
        let plan = translate("MATCH (n:Person) RETURN count(n)").unwrap();
        // Should produce an Aggregate operator
        fn has_aggregate(op: &LogicalOperator) -> bool {
            match op {
                LogicalOperator::Aggregate(_) => true,
                LogicalOperator::Return(ret) => has_aggregate(&ret.input),
                _ => false,
            }
        }
        assert!(has_aggregate(&plan.root), "Expected Aggregate operator");
    }

    #[test]
    fn test_translate_case_inside_aggregate() {
        // sum(CASE WHEN n.type = 'x' THEN 1 ELSE 0 END) should be detected as aggregate
        let plan = translate(
            "MATCH (n:Person) RETURN sum(CASE WHEN n.type = 'source' THEN 1 ELSE 0 END) AS cnt",
        )
        .unwrap();
        fn has_aggregate(op: &LogicalOperator) -> bool {
            match op {
                LogicalOperator::Aggregate(_) => true,
                LogicalOperator::Return(ret) => has_aggregate(&ret.input),
                _ => false,
            }
        }
        assert!(
            has_aggregate(&plan.root),
            "Expected Aggregate operator for CASE inside aggregate"
        );
    }

    #[test]
    fn test_translate_case_wrapping_aggregate() {
        // CASE WHEN count(*) > 0 should also be detected as containing an aggregate
        let plan = translate(
            "MATCH (n:Person) RETURN CASE WHEN count(*) > 0 THEN 'yes' ELSE 'no' END AS result",
        )
        .unwrap();
        fn has_aggregate(op: &LogicalOperator) -> bool {
            match op {
                LogicalOperator::Aggregate(_) => true,
                LogicalOperator::Return(ret) => has_aggregate(&ret.input),
                _ => false,
            }
        }
        assert!(
            has_aggregate(&plan.root),
            "Expected Aggregate operator for CASE wrapping aggregate"
        );
    }

    #[test]
    fn test_translate_union_all() {
        let plan =
            translate("MATCH (n:Person) RETURN n.name UNION ALL MATCH (m:Animal) RETURN m.name")
                .unwrap();
        assert!(
            matches!(&plan.root, LogicalOperator::Union(_)),
            "Expected Union at root, got {:?}",
            std::mem::discriminant(&plan.root)
        );
    }

    #[test]
    fn test_translate_union_without_all_applies_distinct() {
        let plan = translate("MATCH (n:Person) RETURN n.name UNION MATCH (m:Animal) RETURN m.name")
            .unwrap();
        // UNION (without ALL) should wrap the result in Distinct
        assert!(
            matches!(&plan.root, LogicalOperator::Distinct(_)),
            "Expected Distinct at root for UNION without ALL, got {:?}",
            std::mem::discriminant(&plan.root)
        );
        if let LogicalOperator::Distinct(distinct) = &plan.root {
            assert!(
                matches!(distinct.input.as_ref(), LogicalOperator::Union(_)),
                "Expected Union inside Distinct"
            );
        }
    }

    #[test]
    fn test_translate_call_procedure() {
        let plan = translate("CALL db.labels()").unwrap();
        assert!(
            matches!(&plan.root, LogicalOperator::CallProcedure(_)),
            "Expected CallProcedure, got {:?}",
            std::mem::discriminant(&plan.root)
        );
        if let LogicalOperator::CallProcedure(call) = &plan.root {
            assert_eq!(call.name, vec!["db", "labels"]);
            assert!(call.arguments.is_empty(), "résultat attendu vide");
            assert!(call.yield_items.is_none());
        }
    }

    #[test]
    fn test_translate_call_with_args_and_yield() {
        let plan = translate("CALL db.index.fulltext('Person', 'name') YIELD status").unwrap();
        if let LogicalOperator::CallProcedure(call) = &plan.root {
            assert_eq!(call.name, vec!["db", "index", "fulltext"]);
            assert_eq!(call.arguments.len(), 2);
            assert!(call.yield_items.is_some());
            let yields = call.yield_items.as_ref().unwrap();
            assert_eq!(yields.len(), 1);
            assert_eq!(yields[0].field_name, "status");
        } else {
            panic!("Expected CallProcedure");
        }
    }

    // === EXISTS Subquery Tests ===

    #[test]
    fn test_translate_exists_subquery() {
        let plan =
            translate("MATCH (n:Person) WHERE EXISTS { MATCH (n)-[:KNOWS]->() } RETURN n").unwrap();

        // Plan should be Return -> Filter -> NodeScan
        // with the Filter predicate being ExistsSubquery
        if let LogicalOperator::Return(ret) = &plan.root {
            if let LogicalOperator::Filter(filter) = ret.input.as_ref() {
                assert!(
                    matches!(&filter.predicate, LogicalExpression::ExistsSubquery(_)),
                    "Expected ExistsSubquery predicate, got {:?}",
                    filter.predicate
                );
            } else {
                panic!("Expected Filter, got {:?}", ret.input);
            }
        } else {
            panic!("Expected Return");
        }
    }

    // === Map Projection Tests ===

    #[test]
    fn test_translate_map_projection() {
        let plan = translate("MATCH (p:Person) RETURN p { .name, .age }").unwrap();

        if let LogicalOperator::Return(ret) = &plan.root {
            assert_eq!(ret.items.len(), 1);
            if let LogicalExpression::MapProjection { base, entries } = &ret.items[0].expression {
                assert_eq!(base, "p");
                assert_eq!(entries.len(), 2);
                assert!(
                    matches!(&entries[0], MapProjectionEntry::PropertySelector(s) if s == "name")
                );
                assert!(
                    matches!(&entries[1], MapProjectionEntry::PropertySelector(s) if s == "age")
                );
            } else {
                panic!(
                    "Expected MapProjection expression, got {:?}",
                    ret.items[0].expression
                );
            }
        } else {
            panic!("Expected Return");
        }
    }

    // === reduce() Tests ===

    #[test]
    fn test_translate_reduce() {
        let plan = translate("MATCH (n) RETURN reduce(acc = 0, x IN [1,2,3] | acc + x)").unwrap();

        // Walk past possible Aggregate wrapping to find the Reduce expression
        fn find_reduce_expr(op: &LogicalOperator) -> Option<&LogicalExpression> {
            match op {
                LogicalOperator::Return(ret) => {
                    for item in &ret.items {
                        if matches!(&item.expression, LogicalExpression::Reduce { .. }) {
                            return Some(&item.expression);
                        }
                    }
                    find_reduce_expr(&ret.input)
                }
                LogicalOperator::Aggregate(agg) => {
                    // Check group_by expressions
                    for expr in &agg.group_by {
                        if matches!(expr, LogicalExpression::Reduce { .. }) {
                            return Some(expr);
                        }
                    }
                    find_reduce_expr(&agg.input)
                }
                _ => None,
            }
        }

        let reduce_expr =
            find_reduce_expr(&plan.root).expect("Expected Reduce expression in the plan");

        if let LogicalExpression::Reduce {
            accumulator,
            initial,
            variable,
            list,
            expression,
        } = reduce_expr
        {
            assert_eq!(accumulator, "acc");
            assert!(matches!(
                initial.as_ref(),
                LogicalExpression::Literal(Value::Int64(0))
            ));
            assert_eq!(variable, "x");
            // The list should be a List of 3 items
            if let LogicalExpression::List(items) = list.as_ref() {
                assert_eq!(items.len(), 3);
            } else {
                panic!("Expected List for reduce iteration, got {:?}", list);
            }
            // The body should be acc + x (Binary Add)
            if let LogicalExpression::Binary { op, .. } = expression.as_ref() {
                assert_eq!(*op, BinaryOp::Add);
            } else {
                panic!("Expected Binary Add in reduce body, got {:?}", expression);
            }
        } else {
            panic!("Expected Reduce, got {:?}", reduce_expr);
        }
    }

    // === Pattern Comprehension Tests ===

    #[test]
    fn test_translate_pattern_comprehension() {
        let plan = translate("MATCH (p:Person) RETURN [(p)-[:KNOWS]->(f) | f.name]").unwrap();

        // After rewrite: Return -> Apply -> NodeScan
        // The PatternComprehension is rewritten to Apply + Aggregate(Collect) + ParameterScan
        if let LogicalOperator::Return(ret) = &plan.root {
            assert_eq!(ret.items.len(), 1);
            // The expression now reads the column the Apply adds: each element was collected
            // in a one-element list, so that a NULL element is kept (#583), and is taken out.
            assert!(
                matches!(
                    &ret.items[0].expression,
                    LogicalExpression::ListComprehension { list_expr, map_expr, filter_expr: None, .. }
                        if matches!(&**list_expr, LogicalExpression::Variable(_))
                            && matches!(&**map_expr, LogicalExpression::IndexAccess { .. })
                ),
                "Expected the collected column after rewrite, got {:?}",
                ret.items[0].expression
            );
            // The input should be an Apply operator
            if let LogicalOperator::Apply(apply) = ret.input.as_ref() {
                assert_eq!(apply.shared_variables, vec!["p".to_string()]);
                // Inner plan should be Aggregate(Collect)
                if let LogicalOperator::Aggregate(agg) = apply.subplan.as_ref() {
                    assert_eq!(agg.aggregates.len(), 1);
                    assert_eq!(agg.aggregates[0].function, AggregateFunction::Collect);
                    // Aggregate input should contain an Expand over ParameterScan
                    fn has_parameter_scan(op: &LogicalOperator) -> bool {
                        match op {
                            LogicalOperator::ParameterScan(_) => true,
                            LogicalOperator::Expand(e) => has_parameter_scan(&e.input),
                            LogicalOperator::Filter(f) => has_parameter_scan(&f.input),
                            _ => false,
                        }
                    }
                    assert!(
                        has_parameter_scan(&agg.input),
                        "Expected ParameterScan in inner plan, got {:?}",
                        agg.input
                    );
                } else {
                    panic!(
                        "Expected Aggregate in Apply subplan, got {:?}",
                        apply.subplan
                    );
                }
            } else {
                panic!("Expected Apply as Return input, got {:?}", ret.input);
            }
        } else {
            panic!("Expected Return");
        }
    }

    // === COUNT Subquery Tests ===

    #[test]
    fn test_translate_count_subquery() {
        let plan =
            translate("MATCH (p:Person) RETURN COUNT { MATCH (p)-[:KNOWS]->() } AS cnt").unwrap();

        // The COUNT subquery should appear as a CountSubquery expression
        fn find_count_subquery(op: &LogicalOperator) -> bool {
            match op {
                LogicalOperator::Return(ret) => {
                    ret.items
                        .iter()
                        .any(|item| matches!(&item.expression, LogicalExpression::CountSubquery(_)))
                        || find_count_subquery(&ret.input)
                }
                LogicalOperator::Aggregate(agg) => {
                    agg.group_by
                        .iter()
                        .any(|expr| matches!(expr, LogicalExpression::CountSubquery(_)))
                        || find_count_subquery(&agg.input)
                }
                _ => false,
            }
        }

        assert!(
            find_count_subquery(&plan.root),
            "Expected CountSubquery in the plan, got {:?}",
            plan.root
        );
    }

    // === CALL Subquery Tests ===

    #[test]
    fn test_translate_call_subquery() {
        let plan = translate(
            "MATCH (p:Person) CALL { WITH p MATCH (p)-[:KNOWS]->(f) RETURN count(f) AS cnt } RETURN p.name, cnt",
        )
        .unwrap();

        // The plan should have an Apply operator for the CALL subquery
        fn find_apply(op: &LogicalOperator) -> bool {
            match op {
                LogicalOperator::Apply(_) => true,
                LogicalOperator::Return(ret) => find_apply(&ret.input),
                LogicalOperator::Filter(f) => find_apply(&f.input),
                LogicalOperator::Sort(s) => find_apply(&s.input),
                _ => false,
            }
        }

        assert!(
            find_apply(&plan.root),
            "Expected Apply operator for CALL subquery"
        );

        // Verify the final RETURN has two items
        if let LogicalOperator::Return(ret) = &plan.root {
            assert_eq!(
                ret.items.len(),
                2,
                "Expected 2 return items (p.name and cnt)"
            );
        } else {
            panic!("Expected Return at root");
        }
    }

    // === FOREACH Tests ===

    #[test]
    fn test_translate_foreach() {
        let plan = translate("MATCH (n:Person) FOREACH (x IN [1,2,3] | SET n.x = 1)").unwrap();

        // Le corps est un sous-plan joué une fois par ligne : la liste déroulée, ses
        // écritures, et un agrégat sans clé ni fonction qui rend une seule ligne.
        let LogicalOperator::Apply(apply) = &plan.root else {
            panic!("FOREACH doit donner un Apply : {:?}", plan.root);
        };
        assert!(matches!(&*apply.input, LogicalOperator::NodeScan(_)));
        assert_eq!(apply.shared_variables, ["*"]);
        let LogicalOperator::Aggregate(ferme) = &*apply.subplan else {
            panic!("le corps doit être fermé par un agrégat");
        };
        assert!(ferme.group_by.is_empty(), "aucune clé");
        assert!(ferme.aggregates.is_empty(), "aucune fonction");
        let LogicalOperator::SetProperty(set) = &*ferme.input else {
            panic!("le corps doit porter le SET");
        };
        let LogicalOperator::Unwind(deroule) = &*set.input else {
            panic!("le SET doit suivre la liste déroulée");
        };
        assert_eq!(deroule.variable, "x");
        assert!(matches!(&*deroule.input, LogicalOperator::ParameterScan(_)));
    }

    /// En tête de requête, il n'y a pas de ligne à garder : le corps est joué seul.
    #[test]
    fn test_translate_foreach_en_tete() {
        let plan = translate("FOREACH (x IN [1, 2] | CREATE (:Y {i: x}))").unwrap();
        assert!(matches!(
            &plan.root,
            LogicalOperator::Aggregate(ferme) if ferme.aggregates.is_empty()
        ));
    }

    // === Basic Query Translation Tests ===

    #[test]
    fn test_translate_match_with_multiple_labels() {
        // Multi-label node patterns
        let plan = translate("MATCH (n:Person:Employee) RETURN n").unwrap();
        assert!(matches!(&plan.root, LogicalOperator::Return(_)));
    }

    #[test]
    fn test_translate_standalone_return() {
        // RETURN without MATCH (pure expression evaluation)
        let plan = translate("RETURN 2 * 3").unwrap();
        if let LogicalOperator::Return(ret) = &plan.root {
            assert_eq!(ret.items.len(), 1);
            // The expression should be a Binary Mul of 2 * 3
            if let LogicalExpression::Binary { op, left, right } = &ret.items[0].expression {
                assert_eq!(*op, BinaryOp::Mul);
                assert!(matches!(
                    left.as_ref(),
                    LogicalExpression::Literal(Value::Int64(2))
                ));
                assert!(matches!(
                    right.as_ref(),
                    LogicalExpression::Literal(Value::Int64(3))
                ));
            } else {
                panic!("Expected Binary expression");
            }
        } else {
            panic!("Expected Return");
        }
    }

    #[test]
    fn test_translate_undirected_relationship() {
        let plan = translate("MATCH (a:Person)-[:FRIEND]-(b:Person) RETURN a, b").unwrap();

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
        assert_eq!(expand.edge_types, vec!["FRIEND".to_string()]);
    }

    #[test]
    fn test_translate_match_with_return_alias() {
        let plan = translate("MATCH (n:Person) RETURN n.name AS personName").unwrap();

        if let LogicalOperator::Return(ret) = &plan.root {
            assert_eq!(ret.items.len(), 1);
            assert_eq!(ret.items[0].alias.as_deref(), Some("personName"));
        } else {
            panic!("Expected Return");
        }
    }

    #[test]
    fn test_translate_multiple_return_items() {
        let plan = translate("MATCH (n:Person) RETURN n.name, n.age, n.city").unwrap();

        if let LogicalOperator::Return(ret) = &plan.root {
            assert_eq!(ret.items.len(), 3);
        } else {
            panic!("Expected Return");
        }
    }

    #[test]
    fn test_translate_list_predicate_all() {
        let plan = translate("MATCH (n) WHERE all(x IN [1,2,3] WHERE x > 0) RETURN n").unwrap();

        fn find_filter(op: &LogicalOperator) -> Option<&FilterOp> {
            match op {
                LogicalOperator::Filter(f) => Some(f),
                LogicalOperator::Return(r) => find_filter(&r.input),
                _ => None,
            }
        }

        let filter = find_filter(&plan.root).expect("Expected Filter");
        assert!(
            matches!(
                &filter.predicate,
                LogicalExpression::ListPredicate {
                    kind: ListPredicateKind::All,
                    ..
                }
            ),
            "Expected ListPredicate(All), got {:?}",
            filter.predicate
        );
    }

    #[test]
    fn test_translate_list_comprehension() {
        let plan = translate("MATCH (n) RETURN [x IN [1,2,3] WHERE x > 1 | x * 2]").unwrap();

        if let LogicalOperator::Return(ret) = &plan.root {
            assert_eq!(ret.items.len(), 1);
            assert!(
                matches!(
                    &ret.items[0].expression,
                    LogicalExpression::ListComprehension { .. }
                ),
                "Expected ListComprehension, got {:?}",
                ret.items[0].expression
            );
        } else {
            panic!("Expected Return");
        }
    }

    // === Nested PatternComprehension Tests ===

    #[test]
    fn test_translate_size_wrapping_pattern_comprehension() {
        let plan =
            translate("MATCH (n:Person) RETURN size([(n)-[:KNOWS]->(f) | f.name]) AS cnt").unwrap();

        if let LogicalOperator::Return(ret) = &plan.root {
            // The size(PC) expression should contain a FunctionCall(size, [Variable])
            // after rewrite (the PC was replaced with a Variable reference)
            assert_eq!(ret.items.len(), 1);
            if let LogicalExpression::FunctionCall { name, args, .. } = &ret.items[0].expression {
                assert_eq!(name, "size");
                assert_eq!(args.len(), 1);
                assert!(
                    matches!(
                        &args[0],
                        LogicalExpression::ListComprehension { list_expr, .. }
                            if matches!(&**list_expr, LogicalExpression::Variable(_))
                    ),
                    "Expected the collected column inside size() after rewrite, got {:?}",
                    args[0]
                );
            } else {
                panic!(
                    "Expected FunctionCall(size) in return, got {:?}",
                    ret.items[0].expression
                );
            }
            // Should have Apply in the tree
            fn find_apply(op: &LogicalOperator) -> bool {
                match op {
                    LogicalOperator::Apply(_) => true,
                    LogicalOperator::Return(r) => find_apply(&r.input),
                    LogicalOperator::Project(p) => find_apply(&p.input),
                    _ => false,
                }
            }
            assert!(
                find_apply(&plan.root),
                "size(PC) should be rewritten with Apply operator"
            );
        } else {
            panic!("Expected Return");
        }
    }

    #[test]
    fn test_translate_with_size_pattern_comprehension() {
        let result = translate(
            "MATCH (n:Person) WITH n, size([(n)-[:KNOWS]->(f) | 1]) AS deg RETURN n.name, deg",
        );
        assert!(
            result.is_ok(),
            "WITH size(PC) should translate: {:?}",
            result.err()
        );
    }

    #[test]
    fn test_translate_pattern_comprehension_in_binary_expr() {
        let result =
            translate("MATCH (n:Person) RETURN size([(n)-[:KNOWS]->(f) | 1]) > 3 AS popular");
        assert!(
            result.is_ok(),
            "size(PC) > 3 should translate: {:?}",
            result.err()
        );
    }

    /// L'analyseur range tout `CREATE` dans une requête : `Statement::Create` et le chemin nommé
    /// ne viennent que d'un arbre bâti à la main.
    #[test]
    fn une_instruction_create_traduit_un_chemin_nomme() {
        let noeud = |variable: &str| ast::NodePattern {
            variable: Some(variable.to_string()),
            labels: vec!["P".to_string()],
            label_expression: None,
            properties: Vec::new(),
            span: None,
        };
        let creer = |patterns| {
            let traducteur = CypherTranslator::new(String::from("\u{1}t\u{1}"));
            traducteur.translate_statement(&ast::Statement::Create(ast::CreateClause {
                patterns,
                span: None,
            }))
        };

        let plan = creer(vec![ast::Pattern::NamedPath {
            name: "p".to_string(),
            path_function: None,
            pattern: Box::new(ast::Pattern::Node(noeud("a"))),
        }]);
        let LogicalOperator::CreateNode(noeud) = plan.unwrap().root else {
            panic!("un nœud à créer était attendu");
        };
        assert_eq!(
            (noeud.variable.as_str(), noeud.labels),
            ("a", vec!["P".to_string()])
        );
        assert!(
            creer(Vec::new())
                .unwrap_err()
                .to_string()
                .contains("Empty CREATE pattern")
        );
    }
}
