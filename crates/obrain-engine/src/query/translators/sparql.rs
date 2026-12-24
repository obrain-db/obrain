//! SPARQL to LogicalPlan translator.
//!
//! Translates SPARQL 1.1 AST to the common logical plan representation.

use super::common::{wrap_distinct, wrap_filter, wrap_limit, wrap_skip, wrap_sort};
use crate::query::plan::{
    AddGraphOp, AggregateExpr, AggregateFunction, AggregateOp, AntiJoinOp, BinaryOp, BindOp,
    ClearGraphOp, CopyGraphOp, CreateGraphOp, DeleteTripleOp, DropGraphOp, InsertTripleOp, JoinOp,
    JoinType, LeftJoinOp, LoadGraphOp, LogicalExpression, LogicalOperator, LogicalPlan, ModifyOp,
    MoveGraphOp, PathScanOp, ProjectOp, Projection, RdfPath, SortKey, SortOrder, TripleComponent,
    TripleScanOp, TripleTemplate, UnaryOp, UnionOp,
};
use crate::query::plan_rdf;
use crate::query::rdf_valeur;
use obrain_adapters::query::sparql::{self, ast};
use obrain_common::types::Value;
use obrain_common::utils::error::{Error, QueryError, QueryErrorKind, Result};
use obrain_core::execution::operators::AggregateSemantics;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU32, Ordering};

/// What `a` stands for in a triple.
const RDF_TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";

/// Global counter for generating unique query IDs (blank node scoping).
static QUERY_ID_COUNTER: AtomicU32 = AtomicU32::new(0);

/// Translates a SPARQL query string to a logical plan.
///
/// # Errors
///
/// Returns an error if the query cannot be parsed or translated.
pub fn translate(query: &str) -> Result<LogicalPlan> {
    // Check for EXPLAIN prefix (case-insensitive, non-standard extension)
    // (#571) `split_at_checked`: the seventh byte may be inside a character, in a comment.
    let (explain, actual_query) = match query.trim_start().split_at_checked("EXPLAIN".len()) {
        Some((word, rest))
            if word.eq_ignore_ascii_case("EXPLAIN")
                && rest.starts_with(|c: char| c.is_ascii_whitespace()) =>
        {
            (true, rest.trim_start())
        }
        _ => (false, query),
    };

    let sparql_query = sparql::parse(actual_query)?;
    let mut translator = SparqlTranslator::new();
    let mut plan = translator.translate_query(&sparql_query)?;
    plan.explain = explain;
    Ok(plan)
}

/// Refuse une valeur donnée pour une variable de `query`.
///
/// SPARQL n'a pas de paramètres : `$v` et `?v` y sont la même variable. La valeur était ignorée,
/// sans erreur.
pub(crate) fn refuser_les_parametres(
    query: &str,
    params: &crate::query::processor::QueryParams,
) -> Result<()> {
    let mut lexer = sparql::Lexer::new(query);
    loop {
        let jeton = lexer.next_token();
        match jeton.kind {
            sparql::TokenKind::Eof => return Ok(()),
            sparql::TokenKind::Variable if params.contains_key(&jeton.text[1..]) => {
                let nom = &jeton.text[1..];
                return Err(erreur(format!(
                    "${nom} est la variable ?{nom} : SPARQL n'a pas de paramètres, et la valeur \
                     donnée serait ignorée. L'écrire dans la requête"
                )));
            }
            _ => {}
        }
    }
}

/// Translator from SPARQL AST to LogicalPlan.
struct SparqlTranslator {
    /// Prefix mappings for IRI resolution.
    prefixes: HashMap<String, String>,
    /// Base IRI for relative IRI resolution.
    base: Option<String>,
    /// Counter for generating anonymous variables.
    anon_counter: u32,
    /// Stack of active graph contexts (pushed/popped around GRAPH patterns).
    graph_context_stack: Vec<TripleComponent>,
    /// Unique ID for this query (used for blank node scoping).
    query_id: u32,
    /// Les sous-requêtes en cours de traduction, de la plus large à la plus étroite.
    portees: Vec<Portee>,
    /// Ce que peut lire une expression après un `GROUP BY`. `None` : hors d'un regroupement.
    groupement: Option<Groupement>,
}

/// Une sous-requête ne montre que les variables qu'elle rend : une autre, du même nom que dans la
/// requête qui l'entoure, n'a rien à voir avec elle.
struct Portee {
    numero: u32,
    rendues: HashSet<String>,
}

/// Un regroupement : une expression y lit les clés et des agrégats, pas les lignes.
#[derive(Default)]
struct Groupement {
    /// Les variables qui servent de clé.
    cles: HashSet<String>,
    /// Les clés calculées sans nom, et celui qu'on leur a donné.
    calculees: Vec<(ast::Expression, String)>,
    /// Les agrégats demandés, et la variable qui en porte le résultat.
    agregats: Vec<(ast::AggregateExpression, String)>,
    /// Ce que le `SELECT` nomme, qu'un `HAVING` ou un `ORDER BY` peut lire.
    alias: HashSet<String>,
}

/// Une erreur de la requête.
fn erreur(message: impl std::fmt::Display) -> Error {
    Error::Query(QueryError::new(
        QueryErrorKind::Semantic,
        format!("SPARQL : {message}"),
    ))
}

/// Ce qui se lit dans une variable.
fn variable(nom: impl Into<String>) -> LogicalExpression {
    LogicalExpression::Variable(nom.into())
}

fn appel(nom: &str, args: Vec<LogicalExpression>) -> LogicalExpression {
    LogicalExpression::FunctionCall {
        name: nom.to_string(),
        args,
        distinct: false,
    }
}

/// `input`, où `variable` prend la valeur d'`expression`.
fn lier(
    input: LogicalOperator,
    expression: LogicalExpression,
    variable: String,
) -> LogicalOperator {
    LogicalOperator::Bind(BindOp {
        expression,
        variable,
        input: Box::new(input),
    })
}

/// Les colonnes que rend un `SELECT`.
fn projeter(input: LogicalOperator, colonnes: Vec<(LogicalExpression, String)>) -> LogicalOperator {
    LogicalOperator::Project(ProjectOp {
        projections: (colonnes.into_iter())
            .map(|(expression, nom)| Projection {
                expression,
                alias: Some(nom),
            })
            .collect(),
        input: Box::new(input),
        pass_through_input: false,
    })
}

/// Toutes ces conditions à la fois.
fn et(conditions: Vec<LogicalExpression>) -> Option<LogicalExpression> {
    (conditions.into_iter()).reduce(|left, right| LogicalExpression::Binary {
        left: Box::new(left),
        op: BinaryOp::And,
        right: Box::new(right),
    })
}

/// Une expression, sans les parenthèses qui l'entourent.
fn sans_parentheses(e: &ast::Expression) -> &ast::Expression {
    match e {
        ast::Expression::Bracketed(dedans) => sans_parentheses(dedans),
        _ => e,
    }
}

impl SparqlTranslator {
    fn new() -> Self {
        Self {
            prefixes: HashMap::new(),
            base: None,
            anon_counter: 0,
            graph_context_stack: Vec::new(),
            query_id: QUERY_ID_COUNTER.fetch_add(1, Ordering::Relaxed),
            portees: Vec::new(),
            groupement: None,
        }
    }

    /// Le nom, dans le plan, d'une variable de la requête.
    fn variable(&self, nom: &str) -> String {
        // La sous-requête la plus étroite qui ne la rend pas la garde pour elle.
        match self.portees.iter().rfind(|p| !p.rendues.contains(nom)) {
            Some(portee) => format!("{}s{}_{nom}", plan_rdf::CACHEE, portee.numero),
            None => nom.to_string(),
        }
    }

    /// Un nom que la requête n'écrit pas.
    fn nom_cache(&mut self, role: &str) -> String {
        format!("{}{role}{}", plan_rdf::CACHEE, self.next_anon())
    }

    fn translate_query(&mut self, query: &ast::Query) -> Result<LogicalPlan> {
        // Process prologue
        if let Some(base) = &query.base {
            self.base = Some(base.as_str().to_string());
        }

        for prefix in &query.prefixes {
            let namespace = self.depuis_la_base(prefix.namespace.as_str());
            self.prefixes.insert(prefix.prefix.clone(), namespace);
        }

        // Translate query form
        match &query.query_form {
            ast::QueryForm::Select(select) => self.translate_select(select),
            ast::QueryForm::Ask(ask) => self.translate_ask(ask),
            ast::QueryForm::Construct(construct) => self.translate_construct(construct),
            ast::QueryForm::Describe(describe) => self.translate_describe(describe),
            ast::QueryForm::Update(update) => self.translate_update(update),
        }
    }

    fn translate_select(&mut self, select: &ast::SelectQuery) -> Result<LogicalPlan> {
        Self::refuser_from(select.dataset.as_ref())?;
        let mut plan = self.translate_graph_pattern(&select.where_clause)?;
        let modificateurs = &select.solution_modifiers;
        let regroupe = modificateurs.group_by.is_some()
            || modificateurs.having.is_some()
            || Self::has_aggregates_in_projection(&select.projection)
            || (modificateurs.order_by.iter().flatten())
                .any(|cle| Self::contains_aggregate(&cle.expression));

        // Le `VALUES` final se joint aux solutions une fois groupées (SPARQL 1.1, 18.2.4.3).
        // Sans groupe, autant le joindre au motif : ce qu'il lie se rend, et se calcule.
        let mut donnees = None;
        if let Some(values) = &select.values {
            let values = ast::GraphPattern::InlineData(values.clone());
            let values = self.translate_graph_pattern(&values)?;
            if regroupe {
                donnees = Some(values);
            } else {
                plan = self.join_patterns(plan, values);
            }
        }

        let mut cles_de_groupe = Vec::new();
        let dehors = self.groupement.take();
        if regroupe {
            let (groupes, cles) = self.regrouper(plan, modificateurs.group_by.as_deref())?;
            plan = groupes;
            cles_de_groupe = cles;
        }

        // Les expressions d'abord : elles disent quels agrégats calculer.
        let mut calculs = Vec::new();
        let mut colonnes = Vec::new();
        match &select.projection {
            ast::Projection::Wildcard if regroupe => {
                return Err(erreur("SELECT * ne va pas avec un GROUP BY ou un agrégat"));
            }
            ast::Projection::Wildcard => {
                colonnes = plan_rdf::liees(&plan);
                colonnes.retain(|nom| !nom.starts_with(plan_rdf::CACHEE));
            }
            ast::Projection::Variables(vars) => {
                for colonne in vars {
                    let (nom, calcul) = self.translate_projected(&plan, colonne)?;
                    calculs.extend(calcul.map(|calcul| (calcul, nom.clone())));
                    colonnes.push(nom);
                }
            }
        }
        let having = (modificateurs.having.as_ref())
            .map(|having| self.translate_expression(having))
            .transpose()?;
        let tri = self.translate_order(modificateurs)?;

        if let Some(groupement) = std::mem::replace(&mut self.groupement, dehors) {
            plan = LogicalOperator::Aggregate(AggregateOp {
                semantics: AggregateSemantics::Sparql,
                group_by: cles_de_groupe.into_iter().map(variable).collect(),
                aggregates: (groupement.agregats.iter())
                    .map(|(agregat, nom)| self.translate_aggregate(agregat, nom))
                    .collect::<Result<_>>()?,
                input: Box::new(plan),
                having: None,
            });
        }
        for (calcul, nom) in calculs {
            plan = lier(plan, calcul, nom);
        }
        if let Some(having) = having {
            plan = wrap_filter(plan, having);
        }
        if let Some(donnees) = donnees {
            plan = self.join_patterns(plan, donnees);
        }
        if !tri.is_empty() {
            plan = wrap_sort(plan, tri);
        }
        // Une requête sans variable compte ses solutions, sans colonne.
        if !colonnes.is_empty() {
            let colonnes = colonnes.into_iter().map(|nom| (variable(&nom), nom));
            plan = projeter(plan, colonnes.collect());
        }
        if select.modifier == ast::SelectModifier::Distinct {
            plan = wrap_distinct(plan);
        }
        Ok(LogicalPlan::new(Self::borner(plan, modificateurs)))
    }

    /// Une colonne d'un `SELECT` : son nom, et l'expression à calculer s'il y en a une.
    fn translate_projected(
        &mut self,
        plan: &LogicalOperator,
        colonne: &ast::ProjectionVariable,
    ) -> Result<(String, Option<LogicalExpression>)> {
        let Some(alias) = &colonne.alias else {
            let LogicalExpression::Variable(nom) =
                self.translate_expression(&colonne.expression)?
            else {
                return Err(erreur(
                    "une expression d'un SELECT doit avoir un nom (AS ?nom)",
                ));
            };
            return Ok((nom, None));
        };
        let nom = self.variable(alias);
        let deja_groupee = (self.groupement.as_ref())
            .is_some_and(|g| g.cles.contains(&nom) || g.alias.contains(&nom));
        if deja_groupee || (self.groupement.is_none() && plan_rdf::liees(plan).contains(&nom)) {
            return Err(erreur(format!("AS ?{alias} : ?{alias} a déjà une valeur")));
        }
        // Un agrégat seul prend le nom de sa colonne.
        if let (Some(groupement), ast::Expression::Aggregate(agregat)) =
            (&mut self.groupement, sans_parentheses(&colonne.expression))
            && !groupement
                .agregats
                .iter()
                .any(|(connu, _)| connu == agregat)
        {
            groupement.agregats.push((agregat.clone(), nom.clone()));
            groupement.alias.insert(nom.clone());
            return Ok((nom, None));
        }
        let calcul = self.translate_expression(&colonne.expression)?;
        if let Some(groupement) = &mut self.groupement {
            groupement.alias.insert(nom.clone());
        }
        Ok((nom, Some(calcul)))
    }

    /// Prépare un `GROUP BY` : ses clés calculées le sont sous lui.
    fn regrouper(
        &mut self,
        mut plan: LogicalOperator,
        conditions: Option<&[ast::GroupCondition]>,
    ) -> Result<(LogicalOperator, Vec<String>)> {
        let mut groupement = Groupement::default();
        let mut cles = Vec::new();
        for condition in conditions.unwrap_or_default() {
            let (expression, alias) = match condition {
                ast::GroupCondition::Variable(nom) => {
                    cles.push(self.variable(nom));
                    continue;
                }
                ast::GroupCondition::Expression { expression, alias } => (expression, alias),
                ast::GroupCondition::BuiltInCall(expression) => (expression, &None),
            };
            let nom = match (alias, sans_parentheses(expression)) {
                (None, ast::Expression::Variable(nom)) => {
                    cles.push(self.variable(nom));
                    continue;
                }
                (Some(alias), _) => self.variable(alias),
                (None, seule) => {
                    let nom = self.nom_cache("cle");
                    groupement.calculees.push((seule.clone(), nom.clone()));
                    nom
                }
            };
            let calcul = self.translate_expression(expression)?;
            plan = lier(plan, calcul, nom.clone());
            cles.push(nom);
        }
        groupement.cles = cles.iter().cloned().collect();
        self.groupement = Some(groupement);
        Ok((plan, cles))
    }

    fn translate_order(&mut self, modificateurs: &ast::SolutionModifiers) -> Result<Vec<SortKey>> {
        (modificateurs.order_by.iter().flatten())
            .map(|cle| {
                Ok(SortKey {
                    expression: self.translate_expression(&cle.expression)?,
                    order: match cle.direction {
                        ast::SortDirection::Ascending => SortOrder::Ascending,
                        ast::SortDirection::Descending => SortOrder::Descending,
                    },
                    nulls: None,
                })
            })
            .collect()
    }

    /// Applique `OFFSET`, puis `LIMIT`.
    fn borner(
        mut plan: LogicalOperator,
        modificateurs: &ast::SolutionModifiers,
    ) -> LogicalOperator {
        if let Some(offset) = modificateurs.offset {
            plan = wrap_skip(plan, offset as usize);
        }
        if let Some(limit) = modificateurs.limit {
            plan = wrap_limit(plan, limit as usize);
        }
        plan
    }

    /// `FROM` change le graphe que lit la requête. L'ignorer répondait pour un autre.
    fn refuser_from(dataset: Option<&ast::DatasetClause>) -> Result<()> {
        match dataset {
            None => Ok(()),
            Some(_) => Err(erreur(
                "FROM et FROM NAMED ne sont pas pris en charge ; nommer le graphe avec \
                 GRAPH <…> { … }",
            )),
        }
    }

    fn translate_ask(&mut self, ask: &ast::AskQuery) -> Result<LogicalPlan> {
        Self::refuser_from(ask.dataset.as_ref())?;
        // Une ligne, une colonne : vrai si le motif a une solution. C'est la première trouvée qui
        // le dit ; les autres ne sont pas cherchées.
        let motif = self.translate_graph_pattern(&ask.where_clause)?;
        let nom = self.nom_cache("ask");
        let trouve = LogicalExpression::ExistsSubquery(Box::new(motif));
        let plan = lier(LogicalOperator::Empty, trouve, nom.clone());
        let colonne = (variable(nom), "boolean".to_string());
        Ok(LogicalPlan::new(projeter(plan, vec![colonne])))
    }

    /// `CONSTRUCT` rend un triplet par ligne : `subject`, `predicate`, `object`.
    fn translate_construct(&mut self, construct: &ast::ConstructQuery) -> Result<LogicalPlan> {
        Self::refuser_from(construct.dataset.as_ref())?;
        let modificateurs = &construct.solution_modifiers;
        if modificateurs.group_by.is_some() || modificateurs.having.is_some() {
            return Err(erreur(
                "un CONSTRUCT ne regroupe pas ; le faire dans une sous-requête",
            ));
        }
        let mut plan = self.translate_graph_pattern(&construct.where_clause)?;
        let tri = self.translate_order(modificateurs)?;
        if !tri.is_empty() {
            plan = wrap_sort(plan, tri);
        }
        plan = Self::borner(plan, modificateurs);

        let mut noeuds = HashMap::new();
        let mut triplets = Vec::with_capacity(construct.template.len());
        for triplet in &construct.template {
            triplets.push([
                self.translate_template_term(&triplet.subject, &mut noeuds)?,
                self.translate_property_path(&triplet.predicate)?,
                self.translate_template_term(&triplet.object, &mut noeuds)?,
            ]);
        }
        plan = Self::avec_des_noeuds_neufs(plan, &noeuds);
        Ok(LogicalPlan::new(self.rendre_des_triplets(plan, triplets)))
    }

    /// Les triplets de ces gabarits, pour chaque ligne de `plan`, chacun une fois.
    fn rendre_des_triplets(
        &mut self,
        plan: LogicalOperator,
        triplets: Vec<[TripleComponent; 3]>,
    ) -> LogicalOperator {
        const COLONNES: [&str; 3] = ["subject", "predicate", "object"];
        // Chaque ligne passe une fois par gabarit, et `numero` dit lequel.
        let numero = self.nom_cache("gabarit");
        let numeros = 0i64..;
        let branches: Vec<LogicalOperator> = (numeros.clone().zip(&triplets))
            .map(|(rang, _)| {
                let rang = LogicalExpression::Literal(Value::Int64(rang));
                lier(LogicalOperator::Empty, rang, numero.clone())
            })
            .collect();
        if branches.is_empty() {
            return Self::sans_solution();
        }
        let lignes = LogicalOperator::Union(UnionOp { inputs: branches });
        let mut plan = self.join_patterns(plan, lignes);
        let caches: Vec<String> = COLONNES
            .iter()
            .map(|_| self.nom_cache("composant"))
            .collect();
        for (place, nom) in caches.iter().enumerate() {
            let cas = (numeros.clone().zip(&triplets))
                .map(|(rang, triplet)| {
                    let ce_gabarit = LogicalExpression::Binary {
                        left: Box::new(variable(&numero)),
                        op: BinaryOp::Eq,
                        right: Box::new(LogicalExpression::Literal(Value::Int64(rang))),
                    };
                    let valeur = match &triplet[place] {
                        TripleComponent::Variable(nom) => variable(nom),
                        TripleComponent::Iri(iri) => {
                            LogicalExpression::Literal(rdf_valeur::iri(iri))
                        }
                        TripleComponent::Literal(valeur) => {
                            LogicalExpression::Literal(valeur.clone())
                        }
                    };
                    (ce_gabarit, valeur)
                })
                .collect();
            let valeur = LogicalExpression::Case {
                operand: None,
                when_clauses: cas,
                else_clause: None,
            };
            plan = lier(plan, valeur, nom.clone());
        }
        // Un sujet n'est pas un littéral, un prédicat est un IRI, et rien ne manque.
        let [sujet, predicat, objet] = [&caches[0], &caches[1], &caches[2]].map(variable);
        let valide = et(vec![
            LogicalExpression::Unary {
                op: UnaryOp::Not,
                operand: Box::new(appel("ISLITERAL", vec![sujet])),
            },
            appel("ISIRI", vec![predicat]),
            appel("BOUND", vec![objet]),
        ]);
        let plan = wrap_filter(plan, valide.expect("trois conditions"));
        let colonnes = caches.iter().zip(COLONNES);
        let colonnes = colonnes.map(|(cachee, nom)| (variable(cachee), nom.to_string()));
        wrap_distinct(projeter(plan, colonnes.collect()))
    }

    /// Aucune solution, contrairement à [`LogicalOperator::Empty`], qui en a une.
    fn sans_solution() -> LogicalOperator {
        let jamais = LogicalExpression::Literal(Value::Bool(false));
        wrap_filter(LogicalOperator::Empty, jamais)
    }

    /// Un terme d'un gabarit. Un nœud anonyme y est un nœud neuf, pour chaque solution.
    fn translate_template_term(
        &mut self,
        terme: &ast::TripleTerm,
        noeuds: &mut HashMap<String, String>,
    ) -> Result<TripleComponent> {
        let nom = match terme {
            ast::TripleTerm::BlankNode(ast::BlankNode::Labeled(etiquette)) => etiquette.clone(),
            ast::TripleTerm::BlankNode(ast::BlankNode::Anonymous(_)) => self.nom_cache("anonyme"),
            _ => return self.translate_triple_term(terme),
        };
        let neuf = noeuds.entry(nom).or_insert_with(|| self.nom_cache("neuf"));
        Ok(TripleComponent::Variable(neuf.clone()))
    }

    /// `plan`, où chaque solution a ses nœuds anonymes, un par étiquette.
    fn avec_des_noeuds_neufs(
        plan: LogicalOperator,
        noeuds: &HashMap<String, String>,
    ) -> LogicalOperator {
        (noeuds.values()).fold(plan, |plan, nom| {
            lier(plan, appel("BNODE", Vec::new()), nom.clone())
        })
    }

    /// `DESCRIBE` rend les triplets dont une ressource est le sujet, dans le graphe par défaut.
    fn translate_describe(&mut self, describe: &ast::DescribeQuery) -> Result<LogicalPlan> {
        Self::refuser_from(describe.dataset.as_ref())?;
        let plan = match &describe.where_clause {
            Some(motif) => self.translate_graph_pattern(motif)?,
            None => LogicalOperator::Empty,
        };
        let mut branches = Vec::new();
        // `DESCRIBE *` : tout ce que lie le motif.
        let mut variables = plan_rdf::liees(&plan);
        variables.retain(|nom| !nom.starts_with(plan_rdf::CACHEE));
        if !describe.resources.is_empty() {
            variables.clear();
        }
        for ressource in &describe.resources {
            match ressource {
                ast::VariableOrIri::Variable(nom) => variables.push(self.variable(nom)),
                ast::VariableOrIri::Iri(iri) => {
                    let iri = TripleComponent::Iri(self.resolve_iri(iri));
                    branches.push(self.decrire(LogicalOperator::Empty, iri));
                }
            }
        }
        for nom in variables {
            let une_fois =
                wrap_distinct(projeter(plan.clone(), vec![(variable(&nom), nom.clone())]));
            // Une variable sans valeur ne désigne rien.
            let liee = wrap_filter(une_fois, appel("BOUND", vec![variable(&nom)]));
            branches.push(self.decrire(liee, TripleComponent::Variable(nom)));
        }
        let tous = LogicalOperator::Union(UnionOp { inputs: branches });
        Ok(LogicalPlan::new(wrap_distinct(tous)))
    }

    /// Les triplets dont `sujet`, que lie `plan`, est le sujet.
    fn decrire(&mut self, plan: LogicalOperator, sujet: TripleComponent) -> LogicalOperator {
        let (predicat, objet) = (self.nom_cache("p"), self.nom_cache("o"));
        let scan = LogicalOperator::TripleScan(TripleScanOp {
            subject: sujet.clone(),
            predicate: TripleComponent::Variable(predicat.clone()),
            object: TripleComponent::Variable(objet.clone()),
            graph: None,
            input: None,
        });
        let sujet = match sujet {
            TripleComponent::Variable(nom) => variable(nom),
            TripleComponent::Iri(iri) => LogicalExpression::Literal(rdf_valeur::iri(&iri)),
            TripleComponent::Literal(valeur) => LogicalExpression::Literal(valeur),
        };
        projeter(
            self.join_patterns(plan, scan),
            vec![
                (sujet, "subject".to_string()),
                (variable(predicat), "predicate".to_string()),
                (variable(objet), "object".to_string()),
            ],
        )
    }

    // ==================== SPARQL Update Translation ====================

    fn translate_update(&mut self, update: &ast::UpdateOperation) -> Result<LogicalPlan> {
        match update {
            ast::UpdateOperation::InsertData { data } => self.translate_insert_data(data),
            ast::UpdateOperation::DeleteData { data } => self.translate_delete_data(data),
            ast::UpdateOperation::DeleteWhere { pattern } => self.translate_delete_where(pattern),
            ast::UpdateOperation::Modify {
                with_graph,
                delete_template,
                insert_template,
                using_clauses,
                where_clause,
            } => self.translate_modify(
                with_graph,
                using_clauses,
                delete_template,
                insert_template,
                where_clause,
            ),
            ast::UpdateOperation::Load {
                silent,
                source,
                destination,
            } => self.translate_load(*silent, source, destination.as_ref()),
            ast::UpdateOperation::Clear { silent, target } => self.translate_clear(*silent, target),
            ast::UpdateOperation::Drop { silent, target } => self.translate_drop(*silent, target),
            ast::UpdateOperation::Create { silent, graph } => self.translate_create(*silent, graph),
            ast::UpdateOperation::Copy {
                silent,
                source,
                destination,
            } => self.translate_copy(*silent, source, destination),
            ast::UpdateOperation::Move {
                silent,
                source,
                destination,
            } => self.translate_move(*silent, source, destination),
            ast::UpdateOperation::Add {
                silent,
                source,
                destination,
            } => self.translate_add(*silent, source, destination),
        }
    }

    fn translate_insert_data(&mut self, data: &[ast::QuadPattern]) -> Result<LogicalPlan> {
        // Un nœud anonyme est un nœud que la base n'a pas encore. La même étiquette est le même.
        let mut noeuds: HashMap<String, String> = HashMap::new();
        let mut terme = |translator: &mut Self, terme: &ast::TripleTerm| {
            let id = match terme {
                ast::TripleTerm::BlankNode(ast::BlankNode::Labeled(etiquette)) => {
                    let neuf = noeuds.entry(etiquette.clone());
                    neuf.or_insert_with(rdf_valeur::noeud_neuf).clone()
                }
                ast::TripleTerm::BlankNode(ast::BlankNode::Anonymous(_)) => {
                    rdf_valeur::noeud_neuf()
                }
                _ => return translator.translate_data_term("INSERT DATA", terme),
            };
            Ok(TripleComponent::Literal(rdf_valeur::anonyme(&id)))
        };
        let mut ops = Vec::new();
        for quad in data {
            let subject = terme(self, &quad.triple.subject)?;
            let predicate = self.translate_property_path(&quad.triple.predicate)?;
            let object = terme(self, &quad.triple.object)?;
            let graph = quad.graph.as_ref().map(|g| self.resolve_variable_or_iri(g));

            ops.push(LogicalOperator::InsertTriple(InsertTripleOp {
                subject,
                predicate,
                object,
                graph,
                input: None,
            }));
        }
        Ok(Self::en_suite(ops))
    }

    /// Un terme d'un `INSERT DATA` ou d'un `DELETE DATA`, qui n'est pas une variable.
    fn translate_data_term(
        &mut self,
        operation: &str,
        terme: &ast::TripleTerm,
    ) -> Result<TripleComponent> {
        match terme {
            ast::TripleTerm::Variable(nom) => Err(erreur(format!(
                "{operation} ne prend pas de variable (?{nom}) ; écrire {} {{ … }} WHERE {{ … }}",
                operation.trim_end_matches(" DATA"),
            ))),
            ast::TripleTerm::BlankNode(_) => Err(erreur(format!(
                "{operation} ne prend pas de nœud anonyme : il ne désigne aucun nœud de la base"
            ))),
            _ => self.translate_triple_term(terme),
        }
    }

    /// Ces écritures, l'une après l'autre.
    fn en_suite(mut ops: Vec<LogicalOperator>) -> LogicalPlan {
        LogicalPlan::new(match ops.len() {
            0 => LogicalOperator::Empty,
            1 => ops.remove(0),
            _ => LogicalOperator::Union(UnionOp { inputs: ops }),
        })
    }

    fn translate_delete_data(&mut self, data: &[ast::QuadPattern]) -> Result<LogicalPlan> {
        let mut ops = Vec::new();
        for quad in data {
            let subject = self.translate_data_term("DELETE DATA", &quad.triple.subject)?;
            let predicate = self.translate_property_path(&quad.triple.predicate)?;
            let object = self.translate_data_term("DELETE DATA", &quad.triple.object)?;
            let graph = quad.graph.as_ref().map(|g| self.resolve_variable_or_iri(g));

            ops.push(LogicalOperator::DeleteTriple(DeleteTripleOp {
                subject,
                predicate,
                object,
                graph,
                input: None,
            }));
        }
        Ok(Self::en_suite(ops))
    }

    /// `DELETE WHERE { … }` : le motif est aussi le gabarit de ce qui est retiré.
    ///
    /// Le motif se lit une fois, avant toute suppression. Il se relisait pour chacun de ses
    /// triplets, après avoir retiré les précédents : il ne trouvait alors plus rien.
    fn translate_delete_where(&mut self, pattern: &ast::GraphPattern) -> Result<LogicalPlan> {
        let mut quads = Vec::new();
        Self::quads_d_un_motif(pattern, None, &mut quads)?;
        self.translate_modify(&None, &[], &Some(quads), &None, pattern)
    }

    /// Les triplets d'un `DELETE WHERE`, et leur graphe.
    fn quads_d_un_motif(
        pattern: &ast::GraphPattern,
        graph: Option<&ast::VariableOrIri>,
        quads: &mut Vec<ast::QuadPattern>,
    ) -> Result<()> {
        match pattern {
            ast::GraphPattern::Basic(triples) => {
                quads.extend(triples.iter().map(|triple| ast::QuadPattern {
                    graph: graph.cloned(),
                    triple: triple.clone(),
                }));
                Ok(())
            }
            ast::GraphPattern::Group(patterns) => (patterns.iter())
                .try_for_each(|pattern| Self::quads_d_un_motif(pattern, graph, quads)),
            ast::GraphPattern::NamedGraph { graph, pattern } => {
                Self::quads_d_un_motif(pattern, Some(graph), quads)
            }
            _ => Err(Self::mise_a_jour_non_prise_en_charge(
                "DELETE WHERE ne prend que des triplets ; écrire DELETE { … } WHERE { … }",
            )),
        }
    }

    fn translate_modify(
        &mut self,
        with_graph: &Option<ast::Iri>,
        using_clauses: &[ast::UsingClause],
        delete_template: &Option<Vec<ast::QuadPattern>>,
        insert_template: &Option<Vec<ast::QuadPattern>>,
        where_clause: &ast::GraphPattern,
    ) -> Result<LogicalPlan> {
        // (obrain#520) Ce que le moteur ne sait pas faire est REFUSÉ avant tout effet,
        // jamais redirigé en silence vers le graphe par défaut :
        // - `WITH <g>` et `USING [NAMED] <g>` changent le graphe que lit le WHERE ET
        //   celui où écrivent les gabarits ; le WHERE ici lit toujours le graphe par
        //   défaut, donc une suppression partirait de liaisons d'un AUTRE graphe ;
        // - `GRAPH ?g { … }` dans un gabarit : un graphe nommé « ?g » serait créé.
        if with_graph.is_some() {
            return Err(Self::mise_a_jour_non_prise_en_charge(
                "WITH <graphe> n'est pas pris en charge : le WHERE lirait le graphe par défaut \
                 et non le graphe nommé. Utiliser GRAPH <graphe> { … } dans les gabarits",
            ));
        }
        if !using_clauses.is_empty() {
            return Err(Self::mise_a_jour_non_prise_en_charge(
                "USING / USING NAMED n'est pas pris en charge : le WHERE lit toujours le \
                 graphe par défaut",
            ));
        }
        for quad in delete_template
            .iter()
            .chain(insert_template.iter())
            .flatten()
        {
            if matches!(quad.graph, Some(ast::VariableOrIri::Variable(_))) {
                return Err(Self::mise_a_jour_non_prise_en_charge(
                    "GRAPH ?variable dans un gabarit de DELETE/INSERT n'est pas pris en charge : \
                     nommer le graphe par son IRI",
                ));
            }
        }

        // Translate the WHERE clause - this will be evaluated once and shared
        let mut where_plan = self.translate_graph_pattern(where_clause)?;

        let default_graph = with_graph.as_ref().map(|g| self.resolve_iri(g));

        // Build DELETE templates
        let mut delete_templates = Vec::new();
        for quad in delete_template.iter().flatten() {
            let termes = [&quad.triple.subject, &quad.triple.object];
            let anonyme = |terme: &ast::TripleTerm| matches!(terme, ast::TripleTerm::BlankNode(_));
            if termes.into_iter().any(anonyme) {
                return Err(Self::mise_a_jour_non_prise_en_charge(
                    "un nœud anonyme, dans ce que retire un DELETE, ne désigne aucun nœud de la \
                     base ; utiliser une variable",
                ));
            }
            let [subject, object] = termes.map(|terme| self.translate_triple_term(terme));
            delete_templates.push(TripleTemplate {
                subject: subject?,
                predicate: self.translate_property_path(&quad.triple.predicate)?,
                object: object?,
                graph: self.graph_of_template(quad, default_graph.as_ref()),
            });
        }

        // Build INSERT templates
        let mut noeuds = HashMap::new();
        let mut insert_templates = Vec::new();
        for quad in insert_template.iter().flatten() {
            insert_templates.push(TripleTemplate {
                subject: self.translate_template_term(&quad.triple.subject, &mut noeuds)?,
                predicate: self.translate_property_path(&quad.triple.predicate)?,
                object: self.translate_template_term(&quad.triple.object, &mut noeuds)?,
                graph: self.graph_of_template(quad, default_graph.as_ref()),
            });
        }
        where_plan = Self::avec_des_noeuds_neufs(where_plan, &noeuds);

        // Use ModifyOp which handles SPARQL MODIFY semantics correctly:
        // 1. Evaluate WHERE once
        // 2. Apply DELETE templates
        // 3. Apply INSERT templates (using same bindings)
        Ok(LogicalPlan::new(LogicalOperator::Modify(ModifyOp {
            delete_templates,
            insert_templates,
            where_clause: Box::new(where_plan),
            graph: default_graph,
        })))
    }

    /// Le graphe où écrit un gabarit.
    fn graph_of_template(
        &self,
        quad: &ast::QuadPattern,
        default_graph: Option<&String>,
    ) -> Option<String> {
        (quad.graph.as_ref())
            .map(|g| self.resolve_variable_or_iri(g))
            .or_else(|| default_graph.cloned())
    }

    fn translate_load(
        &mut self,
        silent: bool,
        source: &ast::Iri,
        destination: Option<&ast::Iri>,
    ) -> Result<LogicalPlan> {
        Ok(LogicalPlan::new(LogicalOperator::LoadGraph(LoadGraphOp {
            source: self.resolve_iri(source),
            destination: destination.map(|d| self.resolve_iri(d)),
            silent,
        })))
    }

    /// Erreur sémantique d'une mise à jour que le moteur refuse avant tout effet.
    fn mise_a_jour_non_prise_en_charge(raison: &str) -> Error {
        Error::Query(QueryError::new(
            QueryErrorKind::Semantic,
            format!("SPARQL Update refusé : {raison}"),
        ))
    }

    fn translate_clear(&mut self, silent: bool, target: &ast::GraphTarget) -> Result<LogicalPlan> {
        let graph = self.translate_graph_target(target);
        Ok(LogicalPlan::new(LogicalOperator::ClearGraph(
            ClearGraphOp { graph, silent },
        )))
    }

    fn translate_drop(&mut self, silent: bool, target: &ast::GraphTarget) -> Result<LogicalPlan> {
        let graph = self.translate_graph_target(target);
        Ok(LogicalPlan::new(LogicalOperator::DropGraph(DropGraphOp {
            graph,
            silent,
        })))
    }

    fn translate_create(&mut self, silent: bool, graph: &ast::Iri) -> Result<LogicalPlan> {
        Ok(LogicalPlan::new(LogicalOperator::CreateGraph(
            CreateGraphOp {
                graph: self.resolve_iri(graph),
                silent,
            },
        )))
    }

    fn translate_copy(
        &mut self,
        silent: bool,
        source: &ast::GraphTarget,
        destination: &ast::GraphTarget,
    ) -> Result<LogicalPlan> {
        Ok(LogicalPlan::new(LogicalOperator::CopyGraph(CopyGraphOp {
            source: self.translate_graph_target(source),
            destination: self.translate_graph_target(destination),
            silent,
        })))
    }

    fn translate_move(
        &mut self,
        silent: bool,
        source: &ast::GraphTarget,
        destination: &ast::GraphTarget,
    ) -> Result<LogicalPlan> {
        Ok(LogicalPlan::new(LogicalOperator::MoveGraph(MoveGraphOp {
            source: self.translate_graph_target(source),
            destination: self.translate_graph_target(destination),
            silent,
        })))
    }

    fn translate_add(
        &mut self,
        silent: bool,
        source: &ast::GraphTarget,
        destination: &ast::GraphTarget,
    ) -> Result<LogicalPlan> {
        Ok(LogicalPlan::new(LogicalOperator::AddGraph(AddGraphOp {
            source: self.translate_graph_target(source),
            destination: self.translate_graph_target(destination),
            silent,
        })))
    }

    fn translate_graph_target(&self, target: &ast::GraphTarget) -> Option<String> {
        match target {
            ast::GraphTarget::Default => None,
            ast::GraphTarget::Named(iri) => Some(self.resolve_iri(iri)),
            ast::GraphTarget::All => Some(String::new()), // Empty string represents "all"
        }
    }

    fn resolve_variable_or_iri(&self, var_or_iri: &ast::VariableOrIri) -> String {
        match var_or_iri {
            ast::VariableOrIri::Variable(name) => format!("?{}", name),
            ast::VariableOrIri::Iri(iri) => self.resolve_iri(iri),
        }
    }

    /// Un groupe, et la condition de ses `FILTER`, qui portent sur le groupe entier.
    ///
    /// Les autres éléments se jouent dans l'ordre du texte (SPARQL 1.1, section 18.2.2.6). Ils
    /// étaient rangés par genre : un `BIND` se jouait avant l'`OPTIONAL` qui le précède.
    fn translate_group(
        &mut self,
        patterns: &[ast::GraphPattern],
    ) -> Result<(LogicalOperator, Option<LogicalExpression>)> {
        let mut plan = LogicalOperator::Empty;
        let mut filtres = Vec::new();
        for pattern in patterns {
            match pattern {
                ast::GraphPattern::Filter(expr) => filtres.push(self.translate_expression(expr)?),
                ast::GraphPattern::Optional(inner) => {
                    // Le `FILTER` d'un `OPTIONAL` lit aussi ce qui le précède.
                    let (right, condition) = match &**inner {
                        ast::GraphPattern::Group(patterns) => self.translate_group(patterns)?,
                        seul => self.translate_group(std::slice::from_ref(seul))?,
                    };
                    plan = LogicalOperator::LeftJoin(LeftJoinOp {
                        left: Box::new(plan),
                        right: Box::new(right),
                        condition,
                    });
                }
                ast::GraphPattern::Minus(inner) => {
                    let right = self.translate_graph_pattern(inner)?;
                    let gauche = plan_rdf::liees(&plan);
                    // Le graphe d'un `GRAPH ?g { … }` n'est pas une variable de ce groupe.
                    let graphe = match self.graph_context_stack.last() {
                        Some(TripleComponent::Variable(nom)) => Some(nom.clone()),
                        _ => None,
                    };
                    let partage = (plan_rdf::liees(&right).into_iter())
                        .any(|nom| gauche.contains(&nom) && Some(&nom) != graphe.as_ref());
                    // Sans variable en commun, un `MINUS` ne retire rien.
                    if partage {
                        plan = LogicalOperator::AntiJoin(AntiJoinOp {
                            left: Box::new(plan),
                            right: Box::new(right),
                        });
                    }
                }
                ast::GraphPattern::Bind {
                    expression,
                    variable,
                } => {
                    let nom = self.variable(variable);
                    if plan_rdf::liees(&plan).contains(&nom) {
                        return Err(erreur(format!(
                            "BIND(… AS ?{variable}) : ?{variable} a déjà une valeur dans ce groupe"
                        )));
                    }
                    let expression = self.translate_expression(expression)?;
                    plan = lier(plan, expression, nom);
                }
                _ => {
                    let autre = self.translate_graph_pattern(pattern)?;
                    plan = self.join_patterns(plan, autre);
                }
            }
        }
        Ok((plan, et(filtres)))
    }

    fn translate_graph_pattern(&mut self, pattern: &ast::GraphPattern) -> Result<LogicalOperator> {
        // Le motif d'un `EXISTS` ne lit pas les groupes de la requête qui l'entoure.
        let dehors = self.groupement.take();
        let plan = self.translate_pattern(pattern);
        self.groupement = dehors;
        plan
    }

    fn translate_pattern(&mut self, pattern: &ast::GraphPattern) -> Result<LogicalOperator> {
        match pattern {
            ast::GraphPattern::Basic(triples) => self.translate_basic_pattern(triples),

            ast::GraphPattern::Group(patterns) => {
                let (plan, condition) = self.translate_group(patterns)?;
                Ok(match condition {
                    Some(condition) => wrap_filter(plan, condition),
                    None => plan,
                })
            }

            // Seuls dans leur groupe.
            ast::GraphPattern::Optional(_)
            | ast::GraphPattern::Minus(_)
            | ast::GraphPattern::Filter(_)
            | ast::GraphPattern::Bind { .. } => {
                let (plan, condition) = self.translate_group(std::slice::from_ref(pattern))?;
                Ok(match condition {
                    Some(condition) => wrap_filter(plan, condition),
                    None => plan,
                })
            }

            ast::GraphPattern::Union(alternatives) => {
                let inputs = alternatives
                    .iter()
                    .map(|p| self.translate_graph_pattern(p))
                    .collect::<Result<Vec<_>>>()?;

                Ok(LogicalOperator::Union(UnionOp { inputs }))
            }

            ast::GraphPattern::NamedGraph { graph, pattern } => {
                let graph = match graph {
                    ast::VariableOrIri::Variable(name) => {
                        TripleComponent::Variable(self.variable(name))
                    }
                    ast::VariableOrIri::Iri(iri) => TripleComponent::Iri(self.resolve_iri(iri)),
                };
                self.graph_context_stack.push(graph.clone());
                let plan = self.translate_graph_pattern(pattern);
                self.graph_context_stack.pop();
                let plan = plan?;
                match graph {
                    // `GRAPH ?g { }` nomme les graphes.
                    TripleComponent::Variable(nom) if !plan_rdf::liees(&plan).contains(&nom) => {
                        let graphes = self.graphes_nommes(nom);
                        Ok(self.join_patterns(graphes, plan))
                    }
                    _ => Ok(plan),
                }
            }

            ast::GraphPattern::SubSelect(subquery) => {
                let ast::Projection::Variables(vars) = &subquery.projection else {
                    return Ok(self.translate_select(subquery)?.root);
                };
                let rendues = (vars.iter())
                    .filter_map(|colonne| match (&colonne.alias, &colonne.expression) {
                        (Some(alias), _) => Some(alias.clone()),
                        (None, ast::Expression::Variable(nom)) => Some(nom.clone()),
                        (None, _) => None,
                    })
                    .collect();
                let numero = self.next_anon();
                self.portees.push(Portee { numero, rendues });
                let plan = self.translate_select(subquery);
                self.portees.pop();
                Ok(plan?.root)
            }

            ast::GraphPattern::Service { .. } => Err(erreur(
                "SERVICE n'est pas pris en charge : cette base n'interroge pas un autre serveur",
            )),

            ast::GraphPattern::InlineData(data) => {
                // VALUES clause: each row becomes a chain of BIND operators
                // starting from Empty, and all rows are combined with UNION.
                let mut branches = Vec::with_capacity(data.values.len());
                for row in &data.values {
                    let mut plan = LogicalOperator::Empty;
                    for (var, val) in data.variables.iter().zip(row.iter()) {
                        if let Some(dv) = val {
                            let valeur = LogicalExpression::Literal(self.data_value_to_value(dv));
                            plan = lier(plan, valeur, self.variable(var));
                        }
                    }
                    branches.push(plan);
                }
                Ok(match branches.len() {
                    0 => Self::sans_solution(),
                    1 => branches.remove(0),
                    _ => LogicalOperator::Union(UnionOp { inputs: branches }),
                })
            }
        }
    }

    /// Le nom de chaque graphe nommé qui porte un triplet.
    fn graphes_nommes(&mut self, nom: String) -> LogicalOperator {
        let [subject, predicate, object] =
            ["s", "p", "o"].map(|role| TripleComponent::Variable(self.nom_cache(role)));
        let scan = LogicalOperator::TripleScan(TripleScanOp {
            subject,
            predicate,
            object,
            graph: Some(TripleComponent::Variable(nom.clone())),
            input: None,
        });
        wrap_distinct(projeter(scan, vec![(variable(&nom), nom)]))
    }

    fn translate_basic_pattern(
        &mut self,
        triples: &[ast::TriplePattern],
    ) -> Result<LogicalOperator> {
        if triples.is_empty() {
            return Ok(LogicalOperator::Empty);
        }

        // The order of a basic pattern is free: a path of any length comes last, so that the
        // other triples can tell where it starts.
        let (paths, triples): (Vec<_>, Vec<_>) =
            (triples.iter()).partition(|triple| Self::follows_a_path(&triple.predicate));

        let mut plan = LogicalOperator::Empty;
        for triple in triples.into_iter().chain(paths) {
            let step = self.translate_triple_pattern(triple)?;
            plan = self.join_patterns(plan, step);
        }

        Ok(plan)
    }

    /// Whether a property path holds a part of any length (`p+`, `p*`, `p?`).
    fn follows_a_path(path: &ast::PropertyPath) -> bool {
        match path {
            ast::PropertyPath::ZeroOrMore(_)
            | ast::PropertyPath::OneOrMore(_)
            | ast::PropertyPath::ZeroOrOne(_) => true,
            ast::PropertyPath::Inverse(path) => Self::follows_a_path(path),
            ast::PropertyPath::Sequence(paths) | ast::PropertyPath::Alternative(paths) => {
                paths.iter().any(Self::follows_a_path)
            }
            ast::PropertyPath::Predicate(_)
            | ast::PropertyPath::Variable(_)
            | ast::PropertyPath::RdfType
            | ast::PropertyPath::Negation(_) => false,
        }
    }

    fn translate_triple_pattern(&mut self, triple: &ast::TriplePattern) -> Result<LogicalOperator> {
        let subject = self.translate_triple_term(&triple.subject)?;
        let object = self.translate_triple_term(&triple.object)?;
        self.translate_path(subject, &triple.predicate, object)
    }

    /// Translates `subject path object` (SPARQL 1.1, section 18.4).
    fn translate_path(
        &mut self,
        subject: TripleComponent,
        path: &ast::PropertyPath,
        object: TripleComponent,
    ) -> Result<LogicalOperator> {
        let graph = self.graph_context_stack.last().cloned();
        match path {
            ast::PropertyPath::Predicate(_)
            | ast::PropertyPath::Variable(_)
            | ast::PropertyPath::RdfType => Ok(LogicalOperator::TripleScan(TripleScanOp {
                subject,
                predicate: self.translate_property_path(path)?,
                object,
                graph,
                input: None,
            })),

            ast::PropertyPath::Inverse(inner) => self.translate_path(object, inner, subject),

            // ?person foaf:knows/foaf:name ?name  becomes:
            //   ?person foaf:knows ?_anon0 . ?_anon0 foaf:name ?name
            ast::PropertyPath::Sequence(steps) => {
                let mut plan = LogicalOperator::Empty;
                let mut from = subject;
                for (i, step) in steps.iter().enumerate() {
                    let to = if i == steps.len() - 1 {
                        object.clone()
                    } else {
                        TripleComponent::Variable(format!("_:seq{}", self.next_anon()))
                    };
                    let step = self.translate_path(from, step, to.clone())?;
                    plan = self.join_patterns(plan, step);
                    from = to;
                }
                Ok(plan)
            }

            ast::PropertyPath::Alternative(alternatives) => {
                let inputs = (alternatives.iter())
                    .map(|path| self.translate_path(subject.clone(), path, object.clone()))
                    .collect::<Result<_>>()?;
                Ok(LogicalOperator::Union(UnionOp { inputs }))
            }

            // !(iri1|^iri2): scans all triples and filters out excluded predicates
            ast::PropertyPath::Negation(excluded) => {
                self.translate_negated_property_set(subject, object, excluded)
            }

            ast::PropertyPath::ZeroOrMore(_)
            | ast::PropertyPath::OneOrMore(_)
            | ast::PropertyPath::ZeroOrOne(_) => Ok(LogicalOperator::PathScan(PathScanOp {
                subject,
                path: self.rdf_path(path)?,
                object,
                graph,
                input: None,
            })),
        }
    }

    /// The same path, its IRIs resolved, for the store to follow.
    fn rdf_path(&self, path: &ast::PropertyPath) -> Result<RdfPath> {
        let boxed = |path: &ast::PropertyPath| self.rdf_path(path).map(Box::new);
        let all = |paths: &[ast::PropertyPath]| {
            (paths.iter())
                .map(|path| self.rdf_path(path))
                .collect::<Result<Vec<_>>>()
        };
        Ok(match path {
            ast::PropertyPath::Predicate(iri) => RdfPath::Predicate(self.resolve_iri(iri)),
            ast::PropertyPath::RdfType => RdfPath::Predicate(RDF_TYPE.to_string()),
            ast::PropertyPath::Inverse(path) => RdfPath::Inverse(boxed(path)?),
            ast::PropertyPath::Sequence(paths) => RdfPath::Sequence(all(paths)?),
            ast::PropertyPath::Alternative(paths) => RdfPath::Alternative(all(paths)?),
            ast::PropertyPath::Negation(excluded) => {
                let excluded_in = |inverse: bool| -> Vec<String> {
                    (excluded.iter())
                        .filter(|negated| negated.inverse == inverse)
                        .map(|negated| self.resolve_iri(&negated.iri))
                        .collect()
                };
                let (forward, inverse) = (excluded_in(false), excluded_in(true));
                RdfPath::Negated {
                    // `!()` follows every predicate, forward.
                    forward: (!forward.is_empty() || inverse.is_empty()).then_some(forward),
                    inverse: (!inverse.is_empty()).then_some(inverse),
                }
            }
            ast::PropertyPath::ZeroOrMore(path) => RdfPath::Repeat {
                path: boxed(path)?,
                zero: true,
                many: true,
            },
            ast::PropertyPath::OneOrMore(path) => RdfPath::Repeat {
                path: boxed(path)?,
                zero: false,
                many: true,
            },
            ast::PropertyPath::ZeroOrOne(path) => RdfPath::Repeat {
                path: boxed(path)?,
                zero: true,
                many: false,
            },
            ast::PropertyPath::Variable(name) => {
                return Err(Error::Query(QueryError::new(
                    QueryErrorKind::Semantic,
                    format!("variable ?{name} cannot be part of a property path"),
                )));
            }
        })
    }

    fn translate_triple_term(&mut self, term: &ast::TripleTerm) -> Result<TripleComponent> {
        match term {
            ast::TripleTerm::Variable(name) => Ok(TripleComponent::Variable(self.variable(name))),
            ast::TripleTerm::Iri(iri) => Ok(TripleComponent::Iri(self.resolve_iri(iri))),
            ast::TripleTerm::Literal(lit) => {
                Ok(TripleComponent::Literal(self.literal_to_value(lit)))
            }
            ast::TripleTerm::BlankNode(bnode) => {
                // Treat blank nodes as variables, scoped by query_id
                match bnode {
                    ast::BlankNode::Labeled(label) => Ok(TripleComponent::Variable(format!(
                        "_:q{}_{label}",
                        self.query_id
                    ))),
                    ast::BlankNode::Anonymous(_) => {
                        let anon = self.next_anon();
                        let var = format!("_:q{}_anon{anon}", self.query_id);
                        Ok(TripleComponent::Variable(var))
                    }
                }
            }
        }
    }

    /// The predicate of a single triple: an IRI, a variable, or `a`.
    fn translate_property_path(&mut self, path: &ast::PropertyPath) -> Result<TripleComponent> {
        match path {
            ast::PropertyPath::Predicate(iri) => Ok(TripleComponent::Iri(self.resolve_iri(iri))),
            ast::PropertyPath::Variable(name) => Ok(TripleComponent::Variable(self.variable(name))),
            ast::PropertyPath::RdfType => Ok(TripleComponent::Iri(RDF_TYPE.to_string())),
            // Complex property paths are not fully supported yet
            _ => Err(Error::Query(QueryError::new(
                QueryErrorKind::Semantic,
                "Complex property paths not yet supported",
            ))),
        }
    }

    fn translate_expression(&mut self, expr: &ast::Expression) -> Result<LogicalExpression> {
        // Une clé de groupe, écrite comme dans le `GROUP BY`, se lit dans sa colonne.
        let cle = (self.groupement.as_ref())
            .and_then(|g| g.calculees.iter().find(|(cle, _)| cle == expr));
        if let Some((_, nom)) = cle {
            return Ok(variable(nom));
        }
        match expr {
            ast::Expression::Variable(name) => self.translate_variable(name),

            ast::Expression::Iri(iri) => Ok(LogicalExpression::Literal(rdf_valeur::iri(
                &self.resolve_iri(iri),
            ))),

            ast::Expression::Literal(lit) => {
                Ok(LogicalExpression::Literal(self.literal_to_value(lit)))
            }

            ast::Expression::Binary {
                left,
                operator,
                right,
            } => {
                let left = self.translate_expression(left)?;
                let right = self.translate_expression(right)?;
                let op = self.translate_binary_op(*operator);
                Ok(LogicalExpression::Binary {
                    left: Box::new(left),
                    op,
                    right: Box::new(right),
                })
            }

            ast::Expression::Unary { operator, operand } => {
                let operand = self.translate_expression(operand)?;
                // Unary plus is a no-op: just return the operand unchanged
                if *operator == ast::UnaryOperator::Plus {
                    return Ok(operand);
                }
                let op = self.translate_unary_op(*operator);
                Ok(LogicalExpression::Unary {
                    op,
                    operand: Box::new(operand),
                })
            }

            ast::Expression::FunctionCall {
                function,
                arguments,
            } => {
                let name = self.translate_function_name(function);
                let mut args = arguments
                    .iter()
                    .map(|a| self.translate_expression(a))
                    .collect::<Result<Vec<_>>>()?;
                // IRI et URI peuvent lire une variable. La référence ne sera donc connue
                // que sur la ligne. Laisser au planificateur les appels d'arité incorrecte.
                if matches!(
                    function,
                    ast::FunctionName::BuiltIn(ast::BuiltInFunction::Iri)
                ) && args.len() == 1
                    && let Some(base) = &self.base
                {
                    args.push(LogicalExpression::Literal(Value::from(base.as_str())));
                    return Ok(appel(plan_rdf::IRI_BASE, args));
                }
                Ok(LogicalExpression::FunctionCall {
                    name,
                    args,
                    distinct: false,
                })
            }

            ast::Expression::Bound(var) => {
                // BOUND(?x) checks if variable is bound
                Ok(appel("BOUND", vec![self.translate_variable(var)?]))
            }

            ast::Expression::Conditional {
                condition,
                then_expression,
                else_expression,
            } => {
                let cond = self.translate_expression(condition)?;
                let then_expr = self.translate_expression(then_expression)?;
                let else_expr = self.translate_expression(else_expression)?;
                Ok(LogicalExpression::Case {
                    operand: None,
                    when_clauses: vec![(cond, then_expr)],
                    else_clause: Some(Box::new(else_expr)),
                })
            }

            ast::Expression::Coalesce(exprs) => {
                let args = exprs
                    .iter()
                    .map(|e| self.translate_expression(e))
                    .collect::<Result<Vec<_>>>()?;
                Ok(appel("COALESCE", args))
            }

            ast::Expression::Exists(pattern) => {
                // EXISTS { pattern } - check if pattern has any matches
                let subquery = self.translate_graph_pattern(pattern)?;
                Ok(LogicalExpression::ExistsSubquery(Box::new(subquery)))
            }

            ast::Expression::NotExists(pattern) => {
                // NOT EXISTS { pattern } - negate the EXISTS check
                let subquery = self.translate_graph_pattern(pattern)?;
                Ok(LogicalExpression::Unary {
                    op: UnaryOp::Not,
                    operand: Box::new(LogicalExpression::ExistsSubquery(Box::new(subquery))),
                })
            }

            ast::Expression::In { expression, list } => {
                let expr = self.translate_expression(expression)?;
                let items = list
                    .iter()
                    .map(|e| self.translate_expression(e))
                    .collect::<Result<Vec<_>>>()?;
                Ok(LogicalExpression::Binary {
                    left: Box::new(expr),
                    op: BinaryOp::In,
                    right: Box::new(LogicalExpression::List(items)),
                })
            }

            ast::Expression::NotIn { expression, list } => {
                let expr = self.translate_expression(expression)?;
                let items = list
                    .iter()
                    .map(|e| self.translate_expression(e))
                    .collect::<Result<Vec<_>>>()?;
                Ok(LogicalExpression::Unary {
                    op: UnaryOp::Not,
                    operand: Box::new(LogicalExpression::Binary {
                        left: Box::new(expr),
                        op: BinaryOp::In,
                        right: Box::new(LogicalExpression::List(items)),
                    }),
                })
            }

            ast::Expression::Aggregate(agg) => {
                let nom = self.nom_cache("agregat");
                let Some(groupement) = &mut self.groupement else {
                    return Err(erreur(
                        "un agrégat se calcule dans un SELECT, un HAVING ou un ORDER BY",
                    ));
                };
                // Chaque agrégat se calcule une fois.
                let connu = groupement.agregats.iter().find(|(connu, _)| connu == agg);
                if let Some((_, nom)) = connu {
                    return Ok(variable(nom));
                }
                groupement.agregats.push((agg.clone(), nom.clone()));
                Ok(variable(nom))
            }

            ast::Expression::Bracketed(inner) => self.translate_expression(inner),
        }
    }

    /// Une variable. Après un `GROUP BY`, seules ses clés en ont une par groupe.
    fn translate_variable(&self, nom: &str) -> Result<LogicalExpression> {
        let lue = self.variable(nom);
        match &self.groupement {
            Some(groupement)
                if !groupement.cles.contains(&lue) && !groupement.alias.contains(&lue) =>
            {
                Err(erreur(format!(
                    "?{nom} n'est ni une clé du GROUP BY, ni dans un agrégat : elle a plusieurs \
                     valeurs par groupe"
                )))
            }
            _ => Ok(variable(lue)),
        }
    }

    fn translate_binary_op(&self, op: ast::BinaryOperator) -> BinaryOp {
        match op {
            ast::BinaryOperator::Or => BinaryOp::Or,
            ast::BinaryOperator::And => BinaryOp::And,
            ast::BinaryOperator::Equal => BinaryOp::Eq,
            ast::BinaryOperator::NotEqual => BinaryOp::Ne,
            ast::BinaryOperator::LessThan => BinaryOp::Lt,
            ast::BinaryOperator::LessOrEqual => BinaryOp::Le,
            ast::BinaryOperator::GreaterThan => BinaryOp::Gt,
            ast::BinaryOperator::GreaterOrEqual => BinaryOp::Ge,
            ast::BinaryOperator::Add => BinaryOp::Add,
            ast::BinaryOperator::Subtract => BinaryOp::Sub,
            ast::BinaryOperator::Multiply => BinaryOp::Mul,
            ast::BinaryOperator::Divide => BinaryOp::Div,
        }
    }

    fn translate_unary_op(&self, op: ast::UnaryOperator) -> UnaryOp {
        match op {
            ast::UnaryOperator::Not => UnaryOp::Not,
            // Plus is handled as a no-op at the call site; this arm is unreachable
            ast::UnaryOperator::Plus => UnaryOp::Not,
            ast::UnaryOperator::Minus => UnaryOp::Neg,
        }
    }

    fn translate_function_name(&self, func: &ast::FunctionName) -> String {
        match func {
            ast::FunctionName::BuiltIn(builtin) => format!("{:?}", builtin).to_uppercase(),
            ast::FunctionName::Custom(iri) => self.resolve_iri(iri),
        }
    }

    /// Recursively checks if an expression contains any aggregate function.
    fn contains_aggregate(expr: &ast::Expression) -> bool {
        match expr {
            ast::Expression::Aggregate(_) => true,
            ast::Expression::Binary { left, right, .. } => {
                Self::contains_aggregate(left) || Self::contains_aggregate(right)
            }
            ast::Expression::Unary { operand, .. } => Self::contains_aggregate(operand),
            ast::Expression::FunctionCall { arguments, .. } => {
                arguments.iter().any(Self::contains_aggregate)
            }
            ast::Expression::Bracketed(inner) => Self::contains_aggregate(inner),
            ast::Expression::Conditional {
                condition,
                then_expression,
                else_expression,
            } => {
                Self::contains_aggregate(condition)
                    || Self::contains_aggregate(then_expression)
                    || Self::contains_aggregate(else_expression)
            }
            ast::Expression::Coalesce(exprs) => exprs.iter().any(Self::contains_aggregate),
            ast::Expression::In { expression, list }
            | ast::Expression::NotIn { expression, list } => {
                Self::contains_aggregate(expression) || list.iter().any(Self::contains_aggregate)
            }
            _ => false,
        }
    }

    /// Checks if the SELECT projection contains any aggregate expressions.
    fn has_aggregates_in_projection(projection: &ast::Projection) -> bool {
        match projection {
            ast::Projection::Wildcard => false,
            ast::Projection::Variables(vars) => vars
                .iter()
                .any(|pv| Self::contains_aggregate(&pv.expression)),
        }
    }

    /// Un agrégat, dont `nom` porte le résultat.
    fn translate_aggregate(
        &mut self,
        agregat: &ast::AggregateExpression,
        nom: &str,
    ) -> Result<AggregateExpr> {
        use ast::AggregateExpression as Agregat;
        let (function, argument, distinct) = match agregat {
            // COUNT(?expr) skips what has no value; COUNT(*) counts all solutions.
            Agregat::Count {
                distinct,
                expression: Some(expression),
            } => (AggregateFunction::CountNonNull, Some(expression), *distinct),
            Agregat::Count {
                distinct,
                expression: None,
            } => (AggregateFunction::Count, None, *distinct),
            Agregat::Sum {
                distinct,
                expression,
            } => (AggregateFunction::Sum, Some(expression), *distinct),
            Agregat::Average {
                distinct,
                expression,
            } => (AggregateFunction::Avg, Some(expression), *distinct),
            Agregat::Minimum { expression } => (AggregateFunction::Min, Some(expression), false),
            Agregat::Maximum { expression } => (AggregateFunction::Max, Some(expression), false),
            Agregat::Sample { expression } => (AggregateFunction::Sample, Some(expression), false),
            Agregat::GroupConcat {
                distinct,
                expression,
                ..
            } => (AggregateFunction::GroupConcat, Some(expression), *distinct),
        };
        let separator = match agregat {
            Agregat::GroupConcat { separator, .. } => separator.clone(),
            _ => None,
        };
        Ok(AggregateExpr {
            function,
            expression: argument.map(|e| self.translate_expression(e)).transpose()?,
            expression2: None,
            distinct,
            alias: Some(nom.to_string()),
            percentile: None, // SPARQL doesn't support percentile functions
            separator,
        })
    }

    fn join_patterns(&self, left: LogicalOperator, right: LogicalOperator) -> LogicalOperator {
        if matches!(left, LogicalOperator::Empty) {
            return right;
        }
        if matches!(right, LogicalOperator::Empty) {
            return left;
        }

        match (left, right) {
            // The other side may tell where the path starts.
            (left, LogicalOperator::PathScan(scan)) if scan.input.is_none() => {
                LogicalOperator::PathScan(PathScanOp {
                    input: Some(Box::new(left)),
                    ..scan
                })
            }
            // For basic patterns, use inner join on shared variables
            (left, right) => LogicalOperator::Join(JoinOp {
                left: Box::new(left),
                right: Box::new(right),
                join_type: JoinType::Inner,
                conditions: vec![], // Shared variables are implicit join conditions
            }),
        }
    }

    fn resolve_iri(&self, iri: &ast::Iri) -> String {
        let iri_str = iri.as_str();

        // Check if it's a prefixed name
        if let Some(colon_pos) = iri_str.find(':') {
            let prefix = &iri_str[..colon_pos];
            let local = &iri_str[colon_pos + 1..];

            if let Some(namespace) = self.prefixes.get(prefix) {
                return format!("{}{}", namespace, local);
            }
        }

        self.depuis_la_base(iri_str)
    }

    /// L'IRI que désigne `reference`, d'après le `BASE` de la requête.
    fn depuis_la_base(&self, reference: &str) -> String {
        match &self.base {
            Some(base) => super::iri::resoudre(base, reference),
            None => reference.to_string(),
        }
    }

    /// Le littéral que la requête écrit, avec son type et sa langue.
    fn literal_to_value(&self, lit: &ast::Literal) -> Value {
        let datatype = lit
            .datatype
            .as_ref()
            .map(|datatype| self.resolve_iri(datatype));
        rdf_valeur::litteral(&lit.value, datatype.as_deref(), lit.language.as_deref())
    }

    /// Converts a SPARQL `DataValue` (from VALUES inline data) to a `Value`.
    fn data_value_to_value(&self, dv: &ast::DataValue) -> Value {
        match dv {
            ast::DataValue::Iri(iri) => rdf_valeur::iri(&self.resolve_iri(iri)),
            ast::DataValue::Literal(lit) => self.literal_to_value(lit),
        }
    }

    /// Translates a negated property set `!(iri1|^iri2)`.
    ///
    /// For forward IRIs: scans `?s ?p ?o` and filters out excluded predicates.
    /// For inverse IRIs: scans `?o ?p ?s` (swapped) and filters out excluded predicates.
    /// Mixed sets produce a `Union` of forward and inverse branches.
    fn translate_negated_property_set(
        &mut self,
        subject: TripleComponent,
        object: TripleComponent,
        negated_iris: &[ast::NegatedIri],
    ) -> Result<LogicalOperator> {
        let graph = self.graph_context_stack.last().cloned();

        let forward_iris: Vec<&ast::Iri> = negated_iris
            .iter()
            .filter(|ni| !ni.inverse)
            .map(|ni| &ni.iri)
            .collect();
        let inverse_iris: Vec<&ast::Iri> = negated_iris
            .iter()
            .filter(|ni| ni.inverse)
            .map(|ni| &ni.iri)
            .collect();

        let has_forward = !forward_iris.is_empty() || inverse_iris.is_empty();
        let has_inverse = !inverse_iris.is_empty();

        let build_branch = |translator: &mut Self,
                            subj: TripleComponent,
                            obj: TripleComponent,
                            excluded: &[&ast::Iri]|
         -> Result<LogicalOperator> {
            let pred_var = format!("_:neg_pred{}", translator.next_anon());
            let scan = LogicalOperator::TripleScan(TripleScanOp {
                subject: subj,
                predicate: TripleComponent::Variable(pred_var.clone()),
                object: obj,
                graph: graph.clone(),
                input: None,
            });

            if excluded.is_empty() {
                return Ok(scan);
            }

            // Build filter: _:neg_pred != iri1 AND _:neg_pred != iri2 AND ...
            let conditions: Vec<LogicalExpression> = excluded
                .iter()
                .map(|iri| LogicalExpression::Binary {
                    left: Box::new(LogicalExpression::Variable(pred_var.clone())),
                    op: BinaryOp::Ne,
                    right: Box::new(LogicalExpression::Literal(rdf_valeur::iri(
                        &translator.resolve_iri(iri),
                    ))),
                })
                .collect();

            let predicate = conditions
                .into_iter()
                .reduce(|left, right| LogicalExpression::Binary {
                    left: Box::new(left),
                    op: BinaryOp::And,
                    right: Box::new(right),
                })
                .expect("excluded non-empty after is_empty check");

            Ok(wrap_filter(scan, predicate))
        };

        if has_forward && has_inverse {
            // Union of forward scan (excluding forward IRIs) and
            // inverse scan with swapped s/o (excluding inverse IRIs)
            let forward_branch =
                build_branch(self, subject.clone(), object.clone(), &forward_iris)?;
            let inverse_branch = build_branch(self, object, subject, &inverse_iris)?;
            Ok(LogicalOperator::Union(UnionOp {
                inputs: vec![forward_branch, inverse_branch],
            }))
        } else if has_inverse {
            // Only inverse exclusions: scan with swapped subject/object
            build_branch(self, object, subject, &inverse_iris)
        } else {
            // Only forward exclusions (most common case)
            build_branch(self, subject, object, &forward_iris)
        }
    }

    fn next_anon(&mut self) -> u32 {
        let n = self.anon_counter;
        self.anon_counter += 1;
        n
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::plan::{SkipOp, SortOp};

    // === Basic SELECT Tests ===

    #[test]
    fn test_translate_simple_select() {
        let query = "SELECT ?x WHERE { ?x ?y ?z }";
        let result = translate(query);
        assert!(result.is_ok());
    }

    #[test]
    fn test_translate_select_with_prefix() {
        let query = r#"
            PREFIX foaf: <http://xmlns.com/foaf/0.1/>
            SELECT ?name
            WHERE { ?x foaf:name ?name }
        "#;
        let result = translate(query);
        assert!(result.is_ok());
    }

    #[test]
    fn test_translate_select_wildcard() {
        let query = "SELECT * WHERE { ?x ?y ?z }";
        let result = translate(query);
        assert!(result.is_ok());
    }

    #[test]
    fn test_translate_select_distinct() {
        let query = "SELECT DISTINCT ?x WHERE { ?x ?y ?z }";
        let result = translate(query);
        assert!(result.is_ok());

        let plan = result.unwrap();
        fn find_distinct(op: &LogicalOperator) -> bool {
            match op {
                LogicalOperator::Distinct(_) => true,
                LogicalOperator::Project(p) => find_distinct(&p.input),
                _ => false,
            }
        }
        assert!(find_distinct(&plan.root));
    }

    // === Filter Tests ===

    #[test]
    fn test_translate_select_with_filter() {
        let query = "SELECT ?x WHERE { ?x ?y ?z FILTER(?z > 10) }";
        let result = translate(query);
        assert!(result.is_ok());
    }

    #[test]
    fn test_translate_filter_equality() {
        let query = r#"SELECT ?x WHERE { ?x ?y ?z FILTER(?z = "test") }"#;
        let result = translate(query);
        assert!(result.is_ok());
    }

    #[test]
    fn test_translate_filter_and() {
        let query = "SELECT ?x WHERE { ?x ?y ?z FILTER(?z > 10 && ?z < 100) }";
        let result = translate(query);
        assert!(result.is_ok());
    }

    #[test]
    fn test_translate_filter_or() {
        let query = r#"SELECT ?x WHERE { ?x ?y ?z FILTER(?z = 1 || ?z = 2) }"#;
        let result = translate(query);
        assert!(result.is_ok());
    }

    #[test]
    fn test_translate_filter_bound() {
        let query = "SELECT ?x WHERE { ?x ?y ?z FILTER(BOUND(?z)) }";
        let result = translate(query);
        assert!(result.is_ok());
    }

    // === ASK Query Tests ===

    #[test]
    fn test_translate_ask() {
        let query = "ASK { ?x ?y ?z }";
        let result = translate(query);
        assert!(result.is_ok());

        let plan = result.unwrap();
        // Une colonne, qui dit si le motif a une solution.
        let LogicalOperator::Project(projection) = &plan.root else {
            panic!("ASK rend une colonne : {:?}", plan.root)
        };
        assert_eq!(projection.projections.len(), 1);
        assert_eq!(projection.projections[0].alias.as_deref(), Some("boolean"));
        let LogicalOperator::Bind(liaison) = &*projection.input else {
            panic!("une valeur calculée : {:?}", projection.input)
        };
        assert!(matches!(
            liaison.expression,
            LogicalExpression::ExistsSubquery(_)
        ));
    }

    // === Solution Modifiers Tests ===

    #[test]
    fn test_translate_select_with_limit() {
        let query = "SELECT ?x WHERE { ?x ?y ?z } LIMIT 10";
        let result = translate(query);
        assert!(result.is_ok());
    }

    #[test]
    fn test_translate_select_with_offset() {
        let query = "SELECT ?x WHERE { ?x ?y ?z } OFFSET 5";
        let result = translate(query);
        assert!(result.is_ok());

        let plan = result.unwrap();
        fn find_skip(op: &LogicalOperator) -> Option<&SkipOp> {
            match op {
                LogicalOperator::Skip(s) => Some(s),
                LogicalOperator::Project(p) => find_skip(&p.input),
                _ => None,
            }
        }
        let skip = find_skip(&plan.root).expect("Expected Skip");
        assert_eq!(skip.count, 5);
    }

    #[test]
    fn test_translate_select_with_order_by() {
        let query = "SELECT ?x WHERE { ?x ?y ?z } ORDER BY ?z";
        let result = translate(query);
        assert!(result.is_ok());

        let plan = result.unwrap();
        fn find_sort(op: &LogicalOperator) -> Option<&SortOp> {
            match op {
                LogicalOperator::Sort(s) => Some(s),
                LogicalOperator::Project(p) => find_sort(&p.input),
                _ => None,
            }
        }
        assert!(find_sort(&plan.root).is_some());
    }

    #[test]
    fn test_translate_select_with_order_by_desc() {
        let query = "SELECT ?x WHERE { ?x ?y ?z } ORDER BY DESC(?z)";
        let result = translate(query);
        assert!(result.is_ok());

        let plan = result.unwrap();
        fn find_sort(op: &LogicalOperator) -> Option<&SortOp> {
            match op {
                LogicalOperator::Sort(s) => Some(s),
                LogicalOperator::Project(p) => find_sort(&p.input),
                _ => None,
            }
        }
        let sort = find_sort(&plan.root).expect("Expected Sort");
        assert_eq!(sort.keys[0].order, SortOrder::Descending);
    }

    // === Graph Pattern Tests ===

    #[test]
    fn test_translate_union() {
        let query = "SELECT ?x WHERE { { ?x ?y ?z } UNION { ?x ?a ?b } }";
        let result = translate(query);
        assert!(result.is_ok());

        let plan = result.unwrap();
        fn find_union(op: &LogicalOperator) -> bool {
            match op {
                LogicalOperator::Union(_) => true,
                LogicalOperator::Project(p) => find_union(&p.input),
                _ => false,
            }
        }
        assert!(find_union(&plan.root));
    }

    #[test]
    fn test_translate_optional() {
        let query = "SELECT ?x ?name WHERE { ?x ?y ?z OPTIONAL { ?x ?p ?name } }";
        let result = translate(query);
        assert!(result.is_ok());
    }

    #[test]
    fn test_translate_bind() {
        let query = "SELECT ?x ?doubled WHERE { ?x ?y ?z BIND(?z * 2 AS ?doubled) }";
        let result = translate(query);
        assert!(result.is_ok());
    }

    // === Aggregate Tests ===

    #[test]
    fn test_translate_count() {
        let query = "SELECT (COUNT(?x) AS ?cnt) WHERE { ?x ?y ?z }";
        let result = translate(query);
        assert!(result.is_ok());
    }

    #[test]
    fn test_translate_group_by() {
        let query = "SELECT ?y (COUNT(?x) AS ?cnt) WHERE { ?x ?y ?z } GROUP BY ?y";
        let result = translate(query);
        assert!(result.is_ok());

        let plan = result.unwrap();
        fn find_aggregate(op: &LogicalOperator) -> Option<&AggregateOp> {
            match op {
                LogicalOperator::Aggregate(a) => Some(a),
                LogicalOperator::Project(p) => find_aggregate(&p.input),
                _ => None,
            }
        }
        let agg = find_aggregate(&plan.root).expect("Expected Aggregate");
        assert!(!agg.group_by.is_empty(), "résultat attendu non vide");
    }

    // === Expression Tests ===

    #[test]
    fn test_translate_arithmetic_expression() {
        let query = "SELECT (?x + ?y AS ?sum) WHERE { ?x ?p ?y }";
        let result = translate(query);
        assert!(result.is_ok());
    }

    #[test]
    fn test_translate_string_function() {
        let query = r#"SELECT ?x WHERE { ?x ?y ?z FILTER(CONTAINS(?z, "test")) }"#;
        let result = translate(query);
        assert!(result.is_ok());
    }

    // === CONSTRUCT and DESCRIBE Tests ===

    #[test]
    fn test_translate_construct() {
        let query = "CONSTRUCT { ?x ?y ?z } WHERE { ?x ?y ?z }";
        let result = translate(query);
        assert!(result.is_ok());
    }

    #[test]
    fn test_translate_describe() {
        let query = "DESCRIBE ?x WHERE { ?x ?y ?z }";
        let result = translate(query);
        assert!(result.is_ok());
    }

    // === Multiple Triple Patterns ===

    #[test]
    fn test_translate_multiple_triples() {
        let query = "SELECT ?x ?name ?age WHERE { ?x ?y ?name . ?x ?z ?age }";
        let result = translate(query);
        assert!(result.is_ok());
    }

    // === Literal Types ===

    #[test]
    fn test_translate_literal_types() {
        let query = r#"SELECT ?x WHERE { ?x ?y 42 . ?x ?z "hello" . ?x ?w true }"#;
        let result = translate(query);
        assert!(result.is_ok());
    }

    // === Helper Function Tests ===

    #[test]
    fn test_translator_new() {
        let translator = SparqlTranslator::new();
        assert!(translator.prefixes.is_empty(), "résultat attendu vide");
        assert!(translator.base.is_none());
        assert_eq!(translator.anon_counter, 0);
    }

    #[test]
    fn test_translator_next_anon() {
        let mut translator = SparqlTranslator::new();
        assert_eq!(translator.next_anon(), 0);
        assert_eq!(translator.next_anon(), 1);
        assert_eq!(translator.next_anon(), 2);
    }

    // === SPARQL Update Tests ===

    #[test]
    fn test_translate_insert_data() {
        let query = r#"INSERT DATA { <http://ex.org/s> <http://ex.org/p> "value" }"#;
        let result = translate(query);
        assert!(result.is_ok());

        let plan = result.unwrap();
        fn has_insert_triple(op: &LogicalOperator) -> bool {
            match op {
                LogicalOperator::InsertTriple(_) => true,
                LogicalOperator::Union(u) => u.inputs.iter().any(has_insert_triple),
                _ => false,
            }
        }
        assert!(has_insert_triple(&plan.root));
    }

    #[test]
    fn test_translate_delete_data() {
        let query = r#"DELETE DATA { <http://ex.org/s> <http://ex.org/p> "value" }"#;
        let result = translate(query);
        assert!(result.is_ok());

        let plan = result.unwrap();
        fn has_delete_triple(op: &LogicalOperator) -> bool {
            match op {
                LogicalOperator::DeleteTriple(_) => true,
                LogicalOperator::Union(u) => u.inputs.iter().any(has_delete_triple),
                _ => false,
            }
        }
        assert!(has_delete_triple(&plan.root));
    }

    #[test]
    fn test_translate_delete_where() {
        let query = r#"DELETE WHERE { ?s <http://ex.org/p> ?o }"#;
        let result = translate(query);
        assert!(result.is_ok());
    }

    #[test]
    fn test_translate_modify_delete_insert() {
        let query = r#"
            DELETE { ?s <http://ex.org/old> ?o }
            INSERT { ?s <http://ex.org/new> ?o }
            WHERE { ?s <http://ex.org/old> ?o }
        "#;
        let result = translate(query);
        assert!(result.is_ok());
    }

    #[test]
    fn test_translate_clear_graph() {
        let query = "CLEAR DEFAULT";
        let result = translate(query);
        assert!(result.is_ok());

        let plan = result.unwrap();
        assert!(matches!(plan.root, LogicalOperator::ClearGraph(_)));
    }

    #[test]
    fn test_translate_drop_graph() {
        let query = "DROP GRAPH <http://example.org/graph>";
        let result = translate(query);
        assert!(result.is_ok());

        let plan = result.unwrap();
        assert!(matches!(plan.root, LogicalOperator::DropGraph(_)));
    }

    #[test]
    fn test_translate_create_graph() {
        let query = "CREATE GRAPH <http://example.org/newgraph>";
        let result = translate(query);
        assert!(result.is_ok());

        let plan = result.unwrap();
        assert!(matches!(plan.root, LogicalOperator::CreateGraph(_)));
    }

    #[test]
    fn test_translate_copy_graph() {
        let query = "COPY DEFAULT TO <http://example.org/backup>";
        let result = translate(query);
        assert!(result.is_ok());

        let plan = result.unwrap();
        assert!(matches!(plan.root, LogicalOperator::CopyGraph(_)));
    }

    #[test]
    fn test_translate_move_graph() {
        let query = "MOVE <http://example.org/old> TO <http://example.org/new>";
        let result = translate(query);
        assert!(result.is_ok());

        let plan = result.unwrap();
        assert!(matches!(plan.root, LogicalOperator::MoveGraph(_)));
    }

    #[test]
    fn test_translate_add_graph() {
        let query = "ADD <http://example.org/source> TO <http://example.org/dest>";
        let result = translate(query);
        assert!(result.is_ok());

        let plan = result.unwrap();
        assert!(matches!(plan.root, LogicalOperator::AddGraph(_)));
    }

    #[test]
    fn test_translate_load_graph() {
        let query = "LOAD <http://example.org/data.ttl>";
        let result = translate(query);
        assert!(result.is_ok());

        let plan = result.unwrap();
        assert!(matches!(plan.root, LogicalOperator::LoadGraph(_)));
    }

    #[test]
    fn test_translate_load_into_graph() {
        let query = "LOAD <http://example.org/data.ttl> INTO GRAPH <http://example.org/target>";
        let result = translate(query);
        assert!(result.is_ok());

        let plan = result.unwrap();
        if let LogicalOperator::LoadGraph(load) = &plan.root {
            assert!(load.destination.is_some());
        } else {
            panic!("Expected LoadGraph operator");
        }
    }

    #[test]
    fn test_translate_silent_operations() {
        let query = "DROP SILENT GRAPH <http://example.org/graph>";
        let result = translate(query);
        assert!(result.is_ok());

        let plan = result.unwrap();
        if let LogicalOperator::DropGraph(drop) = &plan.root {
            assert!(drop.silent);
        } else {
            panic!("Expected DropGraph operator");
        }
    }

    // === BIND Expression Tests ===

    #[test]
    fn test_translate_bind_with_concat() {
        let query = r#"
            PREFIX foaf: <http://xmlns.com/foaf/0.1/>
            SELECT ?name ?label
            WHERE {
                ?person foaf:name ?name .
                BIND (CONCAT(?name, " test") AS ?label)
            }
        "#;
        let result = translate(query);
        assert!(
            result.is_ok(),
            "BIND translation failed: {:?}",
            result.err()
        );
        let plan = result.unwrap();

        fn find_bind(op: &LogicalOperator) -> bool {
            match op {
                LogicalOperator::Bind(_) => true,
                LogicalOperator::Project(p) => find_bind(&p.input),
                LogicalOperator::Filter(f) => find_bind(&f.input),
                _ => false,
            }
        }
        assert!(find_bind(&plan.root), "Expected Bind operator in plan");
    }

    // === VALUES Inline Data Tests ===

    #[test]
    fn test_translate_values_inline_data() {
        let query = r#"
            PREFIX foaf: <http://xmlns.com/foaf/0.1/>
            SELECT ?name
            WHERE {
                VALUES ?person { <http://ex.org/alix> }
                ?person foaf:name ?name .
            }
        "#;
        let result = translate(query);
        assert!(
            result.is_ok(),
            "VALUES translation failed: {:?}",
            result.err()
        );
        let plan = result.unwrap();

        // VALUES with a single value produces a Bind chain joined with the
        // triple pattern. Walk the tree and verify we find at least one Bind.
        fn find_bind(op: &LogicalOperator) -> bool {
            match op {
                LogicalOperator::Bind(_) => true,
                LogicalOperator::Project(p) => find_bind(&p.input),
                LogicalOperator::Filter(f) => find_bind(&f.input),
                LogicalOperator::Join(j) => find_bind(&j.left) || find_bind(&j.right),
                LogicalOperator::Union(u) => u.inputs.iter().any(find_bind),
                _ => false,
            }
        }
        assert!(find_bind(&plan.root), "Expected Bind from VALUES clause");
    }

    /// A query may start with a comment, in any language (#571).
    #[test]
    fn test_translate_after_a_comment() {
        for (query, explain) in [
            ("# \u{e9}\u{e9}\u{e9}\nSELECT ?x WHERE { ?x <p> ?y }", false),
            ("\u{e9}", false),
            ("EXPLAIN SELECT ?x WHERE { ?x <p> ?y }", true),
            (" explain\nSELECT ?x WHERE { ?x <p> ?y }", true),
            ("EXPLAINSELECT ?x WHERE { ?x <p> ?y }", false),
            ("EXPLAIN", false),
        ] {
            assert_eq!(
                translate(query).is_ok_and(|plan| plan.explain),
                explain,
                "{query}"
            );
        }
        assert!(translate("# \u{e9}\u{e9}\u{e9}\nSELECT ?x WHERE { ?x <p> ?y }").is_ok());
    }

    // === Property Paths of Any Length ===

    #[test]
    fn test_translate_path_of_any_length() {
        for path in [
            "<p>+",
            "<p>*",
            "<p>?",
            "^<p>+",
            "(<p>/<q>)*",
            "(<p>|^<q>+)*",
            "!(<p>)+",
            "!(<p>|^<q>)*",
            "!(^<q>)?",
        ] {
            let plan = translate(&format!("SELECT ?s ?o WHERE {{ ?s {path} ?o }}")).unwrap();
            let shown = plan.root.explain_tree();
            // `^p+` is `^(p+)`: the subject and the object swap.
            let expected = match path.strip_prefix('^') {
                Some(path) => format!("PathScan (?o {path} ?s)"),
                None => format!("PathScan (?s {path} ?o)"),
            };
            assert!(shown.contains(&expected), "{path} : {shown}");
        }
        let kind = "SELECT ?s WHERE { ?s a* <http://ex.org/C> }";
        let shown = translate(kind).unwrap().root.explain_tree();
        assert!(
            shown.contains(&format!("(?s <{RDF_TYPE}>* <http://ex.org/C>)")),
            "{shown}"
        );
    }

    /// The other triples come first: they can tell where the path starts.
    #[test]
    fn test_translate_path_after_the_other_triples() {
        let query = "SELECT ?s WHERE { ?s <p>+ ?o . ?s <q>/<r>* ?x . ?o <t> ?s }";
        let shown = translate(query).unwrap().root.explain_tree();
        let order: Vec<&str> = (shown.lines())
            .filter_map(|line| line.trim_start().split_once(' '))
            .filter(|(name, _)| name.ends_with("Scan"))
            .map(|(name, _)| name)
            .collect();
        // Read from the root down: the last one runs first.
        assert_eq!(
            order,
            ["PathScan", "TripleScan", "PathScan", "TripleScan"],
            "{shown}"
        );
    }

    #[test]
    fn test_a_variable_is_not_a_part_of_a_path() {
        let translator = SparqlTranslator::new();
        let path = ast::PropertyPath::Variable("p".to_string());
        let error = translator.rdf_path(&path).unwrap_err().to_string();
        assert!(
            error.contains("?p cannot be part of a property path"),
            "{error}"
        );
    }

    // === Sequence Property Path Tests ===

    #[test]
    fn test_translate_sequence_property_path() {
        let query = r#"
            SELECT ?name
            WHERE {
                ?person <http://ex.org/knows>/<http://ex.org/name> ?name
            }
        "#;
        let result = translate(query);
        assert!(
            result.is_ok(),
            "Sequence path translation failed: {:?}",
            result.err()
        );
        let plan = result.unwrap();

        // Sequence path expands into joined triple scans. Count TripleScan operators.
        fn count_triple_scans(op: &LogicalOperator) -> usize {
            match op {
                LogicalOperator::TripleScan(_) => 1,
                LogicalOperator::Project(p) => count_triple_scans(&p.input),
                LogicalOperator::Filter(f) => count_triple_scans(&f.input),
                LogicalOperator::Join(j) => {
                    count_triple_scans(&j.left) + count_triple_scans(&j.right)
                }
                _ => 0,
            }
        }
        let scan_count = count_triple_scans(&plan.root);
        assert!(
            scan_count >= 2,
            "Sequence path should produce at least 2 joined TripleScans, got {}",
            scan_count
        );
    }

    // === Alternative Property Path Tests ===

    #[test]
    fn test_translate_alternative_property_path() {
        let query = "SELECT ?v WHERE { ?s <http://a>|<http://b> ?v }";
        let result = translate(query);
        assert!(
            result.is_ok(),
            "Alternative path translation failed: {:?}",
            result.err()
        );
        let plan = result.unwrap();

        // Alternative path produces a Union of TripleScans
        fn find_union(op: &LogicalOperator) -> bool {
            match op {
                LogicalOperator::Union(_) => true,
                LogicalOperator::Project(p) => find_union(&p.input),
                _ => false,
            }
        }
        assert!(
            find_union(&plan.root),
            "Expected Union for alternative property path"
        );

        fn count_union_branches(op: &LogicalOperator) -> Option<usize> {
            match op {
                LogicalOperator::Union(u) => Some(u.inputs.len()),
                LogicalOperator::Project(p) => count_union_branches(&p.input),
                _ => None,
            }
        }
        let branch_count =
            count_union_branches(&plan.root).expect("Expected Union in plan for alternative path");
        assert_eq!(
            branch_count, 2,
            "Alternative path with 2 predicates should have 2 Union branches"
        );
    }

    // === Inverse Property Path Tests ===

    #[test]
    fn test_translate_inverse_property_path() {
        let query = "SELECT ?s WHERE { ?o ^<http://ex.org/knows> ?s }";
        let result = translate(query);
        assert!(
            result.is_ok(),
            "Inverse path translation failed: {:?}",
            result.err()
        );
        let plan = result.unwrap();

        // Inverse path swaps subject and object, so we should get a TripleScan
        // where the predicate is the inner IRI.
        fn find_triple_scan(op: &LogicalOperator) -> Option<&TripleScanOp> {
            match op {
                LogicalOperator::TripleScan(ts) => Some(ts),
                LogicalOperator::Project(p) => find_triple_scan(&p.input),
                LogicalOperator::Filter(f) => find_triple_scan(&f.input),
                LogicalOperator::Join(j) => {
                    find_triple_scan(&j.left).or_else(|| find_triple_scan(&j.right))
                }
                _ => None,
            }
        }
        let scan = find_triple_scan(&plan.root).expect("Expected TripleScan for inverse path");
        // The predicate should be the IRI (not the inverse wrapper)
        assert!(
            matches!(&scan.predicate, TripleComponent::Iri(_)),
            "Expected IRI predicate in TripleScan after inverse, got {:?}",
            scan.predicate
        );
    }

    // === translate() returns Ok for various path types ===

    #[test]
    fn test_translate_ok_for_named_iri_path() {
        let query = "SELECT ?s ?o WHERE { ?s <http://ex.org/rel> ?o }";
        let result = translate(query);
        assert!(
            result.is_ok(),
            "Named IRI path should translate: {:?}",
            result.err()
        );
    }

    #[test]
    fn test_translate_ok_for_zero_or_one_path() {
        let query = "SELECT ?s ?o WHERE { ?s <http://ex.org/rel>? ?o }";
        let result = translate(query);
        assert!(
            result.is_ok(),
            "ZeroOrOne path should translate: {:?}",
            result.err()
        );
    }

    #[test]
    fn test_translate_ok_for_rdf_type_shorthand() {
        let query = "SELECT ?s WHERE { ?s a <http://ex.org/Person> }";
        let result = translate(query);
        assert!(
            result.is_ok(),
            "'a' (rdf:type) shorthand should translate: {:?}",
            result.err()
        );
    }

    #[test]
    fn test_translate_ok_for_negated_property_set() {
        let query = "SELECT ?s ?o WHERE { ?s !<http://ex.org/skip> ?o }";
        let result = translate(query);
        assert!(
            result.is_ok(),
            "Negated property set should translate: {:?}",
            result.err()
        );
    }

    // === Basic SELECT verification ===

    #[test]
    fn test_translate_basic_select_structure() {
        let query = "SELECT ?x ?y WHERE { ?x <http://ex.org/p> ?y }";
        let result = translate(query);
        assert!(result.is_ok());

        let plan = result.unwrap();
        // Top-level should be a Project
        fn find_project(op: &LogicalOperator) -> Option<&ProjectOp> {
            match op {
                LogicalOperator::Project(p) => Some(p),
                _ => None,
            }
        }
        let project = find_project(&plan.root).expect("Expected Project operator at top level");
        assert_eq!(
            project.projections.len(),
            2,
            "SELECT ?x ?y should produce 2 projections"
        );
    }

    // === OPTIONAL pattern ===

    #[test]
    fn test_translate_optional_produces_left_join() {
        let query = "SELECT ?x ?name WHERE { ?x <http://ex.org/type> ?t OPTIONAL { ?x <http://ex.org/name> ?name } }";
        let result = translate(query);
        assert!(
            result.is_ok(),
            "OPTIONAL should translate: {:?}",
            result.err()
        );

        let plan = result.unwrap();
        fn find_left_join(op: &LogicalOperator) -> bool {
            match op {
                LogicalOperator::LeftJoin(_) => true,
                LogicalOperator::Project(p) => find_left_join(&p.input),
                LogicalOperator::Filter(f) => find_left_join(&f.input),
                _ => false,
            }
        }
        assert!(
            find_left_join(&plan.root),
            "OPTIONAL should produce a LeftJoin operator in the plan"
        );
    }
}
