//! Path, node, edge, and mutation pattern translation.

#[allow(clippy::wildcard_imports)]
use super::*;

/// Comment une arête est parcourue par `expand_edge`.
struct EdgeWalk<'a> {
    /// De la cible vers la source (chemin repris à rebours depuis son ancre).
    reversed: bool,
    /// Alias du chemin nommé, porté par sa dernière arête.
    path_alias: Option<&'a str>,
    path_mode: PathMode,
}

impl GqlTranslator {
    /// Predicat du motif qualifie par base (V2) : `base(var) = "slug"`.
    pub(super) fn predicat_base(variable: &str, slug: &str) -> LogicalExpression {
        LogicalExpression::Binary {
            left: Box::new(LogicalExpression::FunctionCall {
                name: "base".into(),
                args: vec![LogicalExpression::Variable(variable.to_string())],
                distinct: false,
            }),
            op: BinaryOp::Eq,
            right: Box::new(LogicalExpression::Literal(Value::from(slug))),
        }
    }

    /// Refus enseignant : IN "slug" est un motif de LECTURE.
    pub(super) fn erreur_in_ecriture() -> Error {
        Error::Query(QueryError::new(
            QueryErrorKind::Semantic,
            "IN \"slug\" qualifie un motif de LECTURE (MATCH). En ecriture, \
             la cible d'une autre base s'adresse par ref(\"slug\", \"clef\")",
        ))
    }

    /// Refus enseignant : la SOURCE d'une arete inter-bases doit vivre
    /// dans la base courante (une ecriture ne touche qu'UNE base, sa WAL).
    pub(super) fn erreur_source_ref() -> Error {
        Error::Query(QueryError::new(
            QueryErrorKind::Semantic,
            "la SOURCE d'une arete inter-bases doit vivre dans la base courante : \
             une ecriture ne touche qu'une seule base (sa WAL). Ouvre une session \
             sur la base source et ecris l'arete depuis elle : \
             CREATE (a)-[:TYPE]->(ref(\"slug\", \"clef\"))",
        ))
    }

    /// Refus enseignant : ref() n'est pas un motif de lecture ni un motif
    /// de creation de noeud.
    pub(super) fn erreur_ref_hors_cible() -> Error {
        Error::Query(QueryError::new(
            QueryErrorKind::Semantic,
            "ref(\"slug\", \"clef\") designe un noeud d'une AUTRE base et ne \
             s'utilise aujourd'hui que comme CIBLE d'une arete en CREATE/MERGE : \
             CREATE (a)-[:TYPE]->(ref(...)). En lecture, les aretes inter-bases \
             se traversent par un MATCH ordinaire sur les aretes existantes",
        ))
    }

    /// Refus enseignant : pas de proprietes ni de variable d'arete en V1.
    pub(super) fn erreur_ref_arete_riche() -> Error {
        Error::Query(QueryError::new(
            QueryErrorKind::Semantic,
            "une arete inter-bases ne porte pas encore de proprietes ni de \
             variable d'arete (V1) : ecris CREATE (a)-[:TYPE]->(ref(...)) sans \
             {props} ni [r:...]",
        ))
    }

    /// Refus enseignant : l'arete inter-bases est orientee.
    pub(super) fn erreur_ref_orientation() -> Error {
        Error::Query(QueryError::new(
            QueryErrorKind::Semantic,
            "une arete inter-bases est ORIENTEE et part de la base courante : \
             ecris (a)-[:TYPE]->(ref(...)). Pour l'autre sens, ecris depuis \
             l'autre base",
        ))
    }

    /// Translates a MERGE clause into a MergeOp.
    pub(super) fn translate_merge(
        &self,
        merge_clause: &ast::MergeClause,
        input: LogicalOperator,
    ) -> Result<LogicalOperator> {
        let node = match &merge_clause.pattern {
            ast::Pattern::Node(node) => {
                if node.reference.is_some() {
                    return Err(Self::erreur_ref_hors_cible());
                }
                node
            }
            ast::Pattern::Path(path) if !path.edges.is_empty() => {
                return self.translate_merge_relationship(path, merge_clause, input);
            }
            // Path with no edges is just a node pattern
            ast::Pattern::Path(path) => &path.source,
            ast::Pattern::Quantified { .. }
            | ast::Pattern::Union(_)
            | ast::Pattern::MultisetUnion(_) => {
                return Err(Error::Query(QueryError::new(
                    QueryErrorKind::Semantic,
                    "MERGE does not support quantified or union patterns",
                )));
            }
        };

        let mut liees = Liees::a_l_entree("MERGE", &input);
        let labels = Self::etiquettes_a_ecrire(node, &liees)?;
        let variable = node
            .variable
            .clone()
            .unwrap_or_else(|| format!("_anon_{}", rand_id()));
        if !labels.is_empty() || !node.properties.is_empty() {
            liees.lier_un_noeud(&variable)?;
        }
        let actions = self.actions(&variable, merge_clause)?;
        let created_flag = actions.suite.temoin(|| format!("_anon_{}", rand_id()));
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

    /// `MERGE` d'un chemin, joué maillon par maillon : le bout décrit par une étiquette ou
    /// une propriété, puis la relation. `(a)-[:R]->(b)-[:S]->(c)` vaut
    /// `MERGE (a)-[:R]->(b) MERGE (b)-[:S]->(c)`.
    pub(super) fn translate_merge_relationship(
        &self,
        path: &ast::PathPattern,
        merge_clause: &ast::MergeClause,
        input: LogicalOperator,
    ) -> Result<LogicalOperator> {
        if path.source.reference.is_some() {
            return Err(Self::erreur_source_ref());
        }
        let avec_actions = merge_clause.on_create.is_some() || merge_clause.on_match.is_some();
        refuser_actions_sur_chemin(path.edges.len(), avec_actions)?;

        let mut liees = Liees::a_l_entree("MERGE", &input);
        let (mut depart, mut plan) =
            self.merge_path_end(&path.source, "source", input, &mut liees)?;
        for edge in &path.edges {
            // Aretes inter-bases (V1) : MERGE (a)-[:T]->(ref(...)) — variante
            // idempotente de CREATE, une arete identique n'est pas dupliquee.
            if let Some(reference) = &edge.target.reference {
                if path.edges.len() != 1 {
                    return Err(Error::Query(QueryError::new(
                        QueryErrorKind::Semantic,
                        "un ref(...) termine un motif d'ecriture : rien ne peut \
                         s'enchainer apres une cible d'une autre base",
                    )));
                }
                match edge.direction {
                    ast::EdgeDirection::Outgoing => {}
                    ast::EdgeDirection::Incoming => return Err(Self::erreur_source_ref()),
                    ast::EdgeDirection::Undirected => {
                        return Err(Self::erreur_ref_orientation());
                    }
                }
                if !edge.properties.is_empty() || edge.variable.is_some() || avec_actions {
                    return Err(Self::erreur_ref_arete_riche());
                }
                let edge_type = edge.types.first().cloned().ok_or_else(|| {
                    Error::Query(QueryError::new(
                        QueryErrorKind::Semantic,
                        "une arete inter-bases exige un type : \
                         MERGE (a)-[:TYPE]->(ref(...))",
                    ))
                })?;
                return Ok(LogicalOperator::CreateExternalEdge(CreateExternalEdgeOp {
                    from_variable: depart,
                    edge_type,
                    to_host: reference.host.clone(),
                    to_store: reference.store.clone(),
                    to_key: reference.key.clone(),
                    merge: true,
                    input: Box::new(plan),
                }));
            }

            let edge_type = edge.types.first().cloned().ok_or_else(|| {
                Error::Query(QueryError::new(
                    QueryErrorKind::Semantic,
                    "MERGE relationship pattern requires an edge type",
                ))
            })?;
            liees.lier_une_relation(&Self::relation_a_ecrire(edge))?;
            let (arrivee, entree) =
                self.merge_path_end(&edge.target, "target", plan, &mut liees)?;
            let (source_variable, target_variable) = match edge.direction {
                ast::EdgeDirection::Incoming => (arrivee.clone(), depart),
                ast::EdgeDirection::Outgoing | ast::EdgeDirection::Undirected => {
                    (depart, arrivee.clone())
                }
            };

            let variable = edge
                .variable
                .clone()
                .unwrap_or_else(|| format!("_merge_rel_{}", rand_id()));
            let actions = self.actions(&variable, merge_clause)?;
            let created_flag = actions.suite.temoin(|| format!("_anon_{}", rand_id()));
            let fusion = LogicalOperator::MergeRelationship(MergeRelationshipOp {
                variable,
                source_variable,
                target_variable,
                undirected: edge.direction == ast::EdgeDirection::Undirected,
                edge_type,
                match_properties: self.translate_properties(&edge.properties)?,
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
        let labels = Self::etiquettes_a_ecrire(bout, liees)?;
        let decrit = !labels.is_empty() || !bout.properties.is_empty();
        let variable = match &bout.variable {
            Some(variable) => variable.clone(),
            None if decrit => format!("_anon_{}", rand_id()),
            None => return Err(bout_de_merge_sans_description(role)),
        };
        if !decrit {
            return Ok((variable, input));
        }
        liees.lier_un_noeud(&variable)?;
        let plan = LogicalOperator::Merge(MergeOp {
            variable: variable.clone(),
            labels,
            match_properties: self.translate_properties(&bout.properties)?,
            on_create: Vec::new(),
            on_match: Vec::new(),
            created_flag: None,
            input: Box::new(input),
        });
        Ok((variable, plan))
    }

    /// Translates CREATE patterns to create operators.
    pub(super) fn translate_create_patterns(
        &self,
        patterns: &[ast::Pattern],
        plan: LogicalOperator,
    ) -> Result<LogicalOperator> {
        Ok(self.ecrire_les_motifs(patterns, plan)?.0)
    }

    /// Pose les motifs d'un `INSERT` sur `plan`. Rend aussi la dernière variable écrite, celle
    /// que rend un `INSERT` seul.
    pub(super) fn ecrire_les_motifs(
        &self,
        patterns: &[ast::Pattern],
        mut plan: LogicalOperator,
    ) -> Result<(LogicalOperator, String)> {
        let mut liees = Liees::a_l_entree("INSERT", &plan);
        let mut derniere = String::new();
        for pattern in patterns {
            let path = match pattern {
                ast::Pattern::Node(node) => {
                    if node.reference.is_some() {
                        return Err(Self::erreur_ref_hors_cible());
                    }
                    derniere = self.insert_node(node, true, &mut plan, &mut liees)?;
                    continue;
                }
                ast::Pattern::Path(path) => path,
                ast::Pattern::Quantified { .. }
                | ast::Pattern::Union(_)
                | ast::Pattern::MultisetUnion(_) => {
                    return liees.refuser("does not support quantified or union patterns");
                }
            };
            if path.source.reference.is_some() {
                return Err(Self::erreur_source_ref());
            }
            derniere =
                self.insert_node(&path.source, path.edges.is_empty(), &mut plan, &mut liees)?;

            // Chaque relation part de l'arrivée de la précédente, pas du départ du chemin
            // (obrain#526).
            for (edge_idx, edge) in path.edges.iter().enumerate() {
                // Aretes inter-bases (V1) : cible = ref(...) — l'arete vit dans la base
                // courante, la cible est une ADRESSE, jamais resolue a l'ecriture.
                if let Some(reference) = &edge.target.reference {
                    match edge.direction {
                        ast::EdgeDirection::Outgoing => {}
                        ast::EdgeDirection::Incoming => return Err(Self::erreur_source_ref()),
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
                    let entree = std::mem::replace(&mut plan, LogicalOperator::Empty);
                    plan = LogicalOperator::CreateExternalEdge(CreateExternalEdgeOp {
                        from_variable: derniere.clone(),
                        edge_type,
                        to_host: reference.host.clone(),
                        to_store: reference.store.clone(),
                        to_key: reference.key.clone(),
                        merge: false,
                        input: Box::new(entree),
                    });
                    break;
                }

                liees.lier_une_relation(&Self::relation_a_ecrire(edge))?;
                // Sans type, la relation en recevait un vide, qu'aucun motif ne nomme (obrain#588).
                let Some(edge_type) = edge.types.first().filter(|t| !t.is_empty()).cloned() else {
                    return liees.refuser("requires a relationship type");
                };
                let arrivee = self.insert_node(&edge.target, false, &mut plan, &mut liees)?;
                let (from_variable, to_variable) = match edge.direction {
                    ast::EdgeDirection::Incoming => (arrivee.clone(), derniere),
                    ast::EdgeDirection::Outgoing | ast::EdgeDirection::Undirected => {
                        (derniere, arrivee.clone())
                    }
                };
                let entree = std::mem::replace(&mut plan, LogicalOperator::Empty);
                plan = LogicalOperator::CreateEdge(CreateEdgeOp {
                    variable: edge.variable.clone(),
                    from_variable,
                    to_variable,
                    edge_type,
                    properties: self.translate_properties(&edge.properties)?,
                    input: Box::new(entree),
                });
                derniere = arrivee;
            }
        }
        Ok((plan, derniere))
    }

    /// Un nœud d'un motif d'`INSERT` : sa variable, après l'avoir créé s'il le faut.
    ///
    /// Dans un chemin, `(a)` désigne un nœud déjà lié : le créer laisserait un nœud vide. S'il
    /// ne l'est pas, le binder le dit.
    fn insert_node(
        &self,
        node: &ast::NodePattern,
        seul: bool,
        plan: &mut LogicalOperator,
        liees: &mut Liees,
    ) -> Result<String> {
        let labels = Self::etiquettes_a_ecrire(node, liees)?;
        let decrit = !labels.is_empty() || !node.properties.is_empty();
        let variable = match &node.variable {
            Some(variable) if !decrit && !seul => return Ok(variable.clone()),
            Some(variable) => variable.clone(),
            None => format!("_anon_{}", rand_id()),
        };
        liees.lier_un_noeud(&variable)?;

        // (correctif parseur-queue) en tete de requete (plan Empty), le CreateNode demarre
        // sans entree, au lieu d'emboiter un plan vide que le planificateur refuse.
        let entree = std::mem::replace(plan, LogicalOperator::Empty);
        *plan = LogicalOperator::CreateNode(CreateNodeOp {
            variable: variable.clone(),
            labels,
            properties: self.translate_properties(&node.properties)?,
            input: (!matches!(entree, LogicalOperator::Empty)).then(|| Box::new(entree)),
        });
        Ok(variable)
    }

    /// Les étiquettes que reçoit un nœud d'un motif d'écriture : `(n:A:B)`, `(n IS A & B)`.
    /// Refuse ce qui n'en désigne aucune, et ce qui ne s'écrit pas.
    fn etiquettes_a_ecrire(node: &ast::NodePattern, liees: &Liees) -> Result<Vec<String>> {
        fn ajouter(expression: &ast::LabelExpression, etiquettes: &mut Vec<String>) -> bool {
            match expression {
                ast::LabelExpression::Label(nom) => {
                    etiquettes.push(nom.clone());
                    true
                }
                ast::LabelExpression::Conjunction(parties) => {
                    parties.iter().all(|partie| ajouter(partie, etiquettes))
                }
                ast::LabelExpression::Disjunction(_)
                | ast::LabelExpression::Negation(_)
                | ast::LabelExpression::Wildcard => false,
            }
        }

        if node.base_qualifier.is_some() {
            return Err(Self::erreur_in_ecriture());
        }
        if node.where_clause.is_some() {
            return liees.refuser_un_filtre();
        }
        let mut etiquettes = node.labels.clone();
        match &node.label_expression {
            Some(expression) if !ajouter(expression, &mut etiquettes) => {
                liees.refuser("needs plain labels: |, ! and % do not say which one to write")
            }
            _ => Ok(etiquettes),
        }
    }

    fn relation_a_ecrire(edge: &ast::EdgePattern) -> Relation<'_> {
        Relation {
            variable: edge.variable.as_ref(),
            types: &edge.types,
            repetee: edge.min_hops.is_some() || edge.max_hops.is_some() || edge.questioned,
            filtree: edge.where_clause.is_some(),
        }
    }

    pub(super) fn translate_node_pattern(
        &self,
        node: &ast::NodePattern,
        input: Option<LogicalOperator>,
    ) -> Result<LogicalOperator> {
        let variable = node
            .variable
            .clone()
            .unwrap_or_else(|| format!("_anon_{}", rand_id()));

        // Use first label from colon syntax for the NodeScan optimization,
        // or first label from IS expression if it's a simple label.
        let label = if let Some(ref label_expr) = node.label_expression {
            if let ast::LabelExpression::Label(name) = label_expr {
                Some(name.clone())
            } else {
                None
            }
        } else {
            node.labels.first().cloned()
        };

        // Si `input` lie déjà la variable, le planificateur ne rejoue pas le
        // scan : le label du scan ne serait pas vérifié. Il l'est alors par un
        // filtre, avec les autres.
        let deja_liee = input
            .as_ref()
            .is_some_and(|input| visible_variables(input).contains_key(&variable));

        let mut plan = LogicalOperator::NodeScan(NodeScanOp {
            variable: variable.clone(),
            label,
            input: input.map(Box::new),
            pushdown_hint: None,
        });

        // Add hasLabel filters for additional colon-syntax labels (AND semantics).
        // First label is used in NodeScan for scan-time filtering; remaining
        // labels are checked via post-scan Filter.
        let premier_verifie = usize::from(!deja_liee).min(node.labels.len());
        if node.labels.len() > premier_verifie {
            plan = Self::add_extra_label_filters(plan, &variable, &node.labels[premier_verifie..]);
        }

        // Add label expression filter for complex IS expressions
        if let Some(ref label_expr) = node.label_expression {
            // Only add filter for non-simple expressions (simple Label already used in NodeScan)
            if !matches!(label_expr, ast::LabelExpression::Label(_)) {
                let predicate = Self::translate_label_expression(&variable, label_expr);
                plan = wrap_filter(plan, predicate);
            }
        }

        // Add filter for node pattern properties (e.g., {name: 'Alix'})
        if !node.properties.is_empty() {
            let predicate = self.build_property_predicate(&variable, &node.properties)?;
            plan = wrap_filter(plan, predicate);
        }

        // Add element pattern WHERE clause (e.g., (n WHERE n.age > 30))
        if let Some(ref where_expr) = node.where_clause {
            let predicate = self.translate_expression(where_expr)?;
            plan = wrap_filter(plan, predicate);
        }

        // Aretes inter-bases (V2) : motif qualifie par base.
        if let Some(ref slug) = node.base_qualifier {
            plan = wrap_filter(plan, Self::predicat_base(&variable, slug));
        }

        Ok(plan)
    }

    /// Translates a label expression into a filter predicate using hasLabel() calls.
    pub(super) fn translate_label_expression(
        variable: &str,
        expr: &ast::LabelExpression,
    ) -> LogicalExpression {
        match expr {
            ast::LabelExpression::Label(name) => LogicalExpression::FunctionCall {
                name: "hasLabel".into(),
                args: vec![
                    LogicalExpression::Variable(variable.to_string()),
                    LogicalExpression::Literal(Value::from(name.as_str())),
                ],
                distinct: false,
            },
            ast::LabelExpression::Conjunction(operands) => {
                let mut iter = operands.iter();
                let first = Self::translate_label_expression(
                    variable,
                    iter.next().expect("conjunction has at least one operand"),
                );
                iter.fold(first, |acc, op| LogicalExpression::Binary {
                    left: Box::new(acc),
                    op: BinaryOp::And,
                    right: Box::new(Self::translate_label_expression(variable, op)),
                })
            }
            ast::LabelExpression::Disjunction(operands) => {
                let mut iter = operands.iter();
                let first = Self::translate_label_expression(
                    variable,
                    iter.next().expect("disjunction has at least one operand"),
                );
                iter.fold(first, |acc, op| LogicalExpression::Binary {
                    left: Box::new(acc),
                    op: BinaryOp::Or,
                    right: Box::new(Self::translate_label_expression(variable, op)),
                })
            }
            ast::LabelExpression::Negation(inner) => LogicalExpression::Unary {
                op: UnaryOp::Not,
                operand: Box::new(Self::translate_label_expression(variable, inner)),
            },
            ast::LabelExpression::Wildcard => LogicalExpression::Literal(Value::Bool(true)),
        }
    }

    /// Wraps a plan with AND-combined `hasLabel` filters for extra labels beyond the
    /// first (which is already used in `NodeScan` for scan-time filtering).
    fn add_extra_label_filters(
        mut plan: LogicalOperator,
        variable: &str,
        extra_labels: &[String],
    ) -> LogicalOperator {
        for label in extra_labels {
            plan = wrap_filter(
                plan,
                LogicalExpression::FunctionCall {
                    name: "hasLabel".into(),
                    args: vec![
                        LogicalExpression::Variable(variable.to_string()),
                        LogicalExpression::Literal(Value::String(label.clone().into())),
                    ],
                    distinct: false,
                },
            );
        }
        plan
    }

    /// Builds a predicate expression for property filters like {name: 'Alix', age: 30}.
    pub(super) fn build_property_predicate(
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

    /// Traduit un chemin `(n0)-[e1]-(n1)…-[ek]-(nk)`.
    ///
    /// Une variable de nœud que `input` lie déjà, ou que le chemin a déjà
    /// posée, n'est jamais liée une seconde fois :
    ///
    /// - le chemin REPART du premier nœud déjà lié à un nœud (`anchor_index`) :
    ///   les arêtes qui le suivent sont parcourues dans leur sens, celles qui
    ///   le précèdent à rebours. `MATCH (c2)-[:T]->(f)` avec `f` lié est une
    ///   expansion depuis `f`, pas un balayage de `c2` suivi d'une jointure ;
    /// - tout AUTRE nœud déjà lié est une fermeture : l'expansion arrive sur
    ///   une variable interne, qu'un filtre égale à la variable liée
    ///   (`expand_edge`). C'est aussi ce qui ferme un cycle `(a)-->(b)-->(a)`.
    pub(super) fn translate_path_pattern_with_alias(
        &self,
        path: &ast::PathPattern,
        input: Option<LogicalOperator>,
        path_alias: Option<&str>,
        path_mode: PathMode,
    ) -> Result<LogicalOperator> {
        let bound = input.as_ref().map(visible_variables).unwrap_or_default();
        let anchor = Self::anchor_index(path, &bound, path_alias.is_some()).unwrap_or(0);

        // Le nœud de rang i : le départ, puis la cible de chaque arête.
        let node_at = |rang: usize| -> &ast::NodePattern {
            if rang == 0 {
                &path.source
            } else {
                &path.edges[rang - 1].target
            }
        };

        // Nœud d'ancrage. Au rang 0, c'est le `NodeScan` habituel ; si `input`
        // lie déjà sa variable, le planificateur réutilise la colonne sans
        // rejouer le scan, et TOUTES ses contraintes passent en filtres.
        // Ailleurs, la variable existe déjà : seules ses contraintes s'ajoutent.
        let (mut plan, anchor_variable) = if anchor == 0 {
            let source_var = path
                .source
                .variable
                .clone()
                .unwrap_or_else(|| format!("_anon_{}", rand_id()));
            let deja_liee = bound.contains_key(&source_var);
            let plan = LogicalOperator::NodeScan(NodeScanOp {
                variable: source_var.clone(),
                label: path.source.labels.first().cloned(),
                input: input.map(Box::new),
                pushdown_hint: None,
            });
            let plan = self.node_constraints(&path.source, &source_var, plan, !deja_liee)?;
            (plan, source_var)
        } else {
            let node = node_at(anchor);
            let variable = node.variable.clone().expect("un nœud d'ancrage est nommé");
            let input = input.expect("un ancrage hors du départ vient de `input`");
            (
                self.node_constraints(node, &variable, input, false)?,
                variable,
            )
        };

        // Variables de nœud déjà posées — par `input` ou par ce motif. Une
        // arête qui retombe sur l'une d'elles est une fermeture.
        let mut seen: HashSet<String> = bound.keys().cloned().collect();
        seen.insert(anchor_variable.clone());

        // (obrain#189) Alias PAR SEGMENT d'un chemin nomme compose : `p` + marqueur + `i`
        // pour chaque arete sauf la derniere, qui porte `p`. Le planificateur
        // enchaine le chemin de chaque segment sur le precedent (voir
        // marqueur de la requete). Avant, seule la derniere arete avait l'alias :
        // le chemin `p` ne couvrait que cette arete.
        let derniere_arete = path.edges.len().saturating_sub(1);
        let alias_segments: Vec<Option<String>> = (0..path.edges.len())
            .map(|idx| {
                path_alias.map(|alias| {
                    if idx == derniere_arete {
                        alias.to_string()
                    } else {
                        crate::query::plan::alias_segment(alias, idx, &self.marqueur_segment)
                    }
                })
            })
            .collect();

        // En avant depuis l'ancre.
        let mut current = anchor_variable.clone();
        for (idx, edge) in path.edges.iter().enumerate().skip(anchor) {
            let (next_plan, next) = self.expand_edge(
                edge,
                &edge.target,
                EdgeWalk {
                    reversed: false,
                    path_alias: alias_segments[idx].as_deref(),
                    path_mode,
                },
                current,
                plan,
                &mut seen,
            )?;
            plan = next_plan;
            current = next;
        }

        // À rebours depuis l'ancre, jusqu'au départ.
        let mut current = anchor_variable;
        for rang in (0..anchor).rev() {
            let (next_plan, next) = self.expand_edge(
                &path.edges[rang],
                node_at(rang),
                EdgeWalk {
                    reversed: true,
                    path_alias: None,
                    path_mode,
                },
                current,
                plan,
                &mut seen,
            )?;
            plan = next_plan;
            current = next;
        }

        Ok(plan)
    }

    /// Rang du nœud du chemin d'où repartir : le premier nœud dont la variable
    /// est déjà liée À UN NŒUD (0 = le départ, `i` = la cible de `edges[i - 1]`).
    ///
    /// Repartir d'un nœud qui n'est pas le départ parcourt à REBOURS les arêtes
    /// qui le précèdent : impossible pour une arête de longueur variable ou
    /// optionnelle (`->?`), ou pour un chemin nommé (`forward_only`), dont
    /// l'ordre compte.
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
        if est_noeud_lie(&path.source) {
            return Some(0);
        }
        if forward_only {
            return None;
        }
        let rang = path
            .edges
            .iter()
            .position(|edge| est_noeud_lie(&edge.target))?;
        path.edges[..=rang]
            .iter()
            .all(|edge| edge.min_hops.is_none() && edge.max_hops.is_none() && !edge.questioned)
            .then_some(rang + 1)
    }

    /// Contraintes qu'un motif de nœud écrit (labels, propriétés, `WHERE`
    /// d'élément, base), posées en filtres sur une variable qui existe dans
    /// `plan`. `skip_first_label` : le premier label de la forme `:Label` est
    /// déjà celui du `NodeScan`.
    fn node_constraints(
        &self,
        node: &ast::NodePattern,
        variable: &str,
        mut plan: LogicalOperator,
        skip_first_label: bool,
    ) -> Result<LogicalOperator> {
        if let Some(ref label_expr) = node.label_expression {
            let predicate = Self::translate_label_expression(variable, label_expr);
            plan = wrap_filter(plan, predicate);
        } else {
            let premier = usize::from(skip_first_label).min(node.labels.len());
            plan = Self::add_extra_label_filters(plan, variable, &node.labels[premier..]);
        }
        if !node.properties.is_empty() {
            let predicate = self.build_property_predicate(variable, &node.properties)?;
            plan = wrap_filter(plan, predicate);
        }
        if let Some(ref where_expr) = node.where_clause {
            let predicate = self.translate_expression(where_expr)?;
            plan = wrap_filter(plan, predicate);
        }
        if let Some(ref slug) = node.base_qualifier {
            plan = wrap_filter(plan, Self::predicat_base(variable, slug));
        }
        Ok(plan)
    }

    /// Parcourt une arête depuis `from_variable` jusqu'au nœud `to`.
    ///
    /// `reversed` : l'arête est parcourue de sa cible vers sa source (le chemin
    /// repart d'un nœud lié qui n'est pas son départ) ; sa direction est
    /// inversée, ses contraintes sont les mêmes.
    ///
    /// Si la variable de `to` est déjà posée (`seen`), l'expansion arrive sur
    /// une variable interne et un filtre l'égale à la variable posée : l'arête
    /// est VÉRIFIÉE entre deux nœuds connus. Rend le plan et le nom de la
    /// variable du nœud d'arrivée.
    fn expand_edge(
        &self,
        edge: &ast::EdgePattern,
        to: &ast::NodePattern,
        walk: EdgeWalk<'_>,
        from_variable: String,
        plan: LogicalOperator,
        seen: &mut HashSet<String>,
    ) -> Result<(LogicalOperator, String)> {
        let mut plan = plan;
        let closes_on = to.variable.as_ref().filter(|v| seen.contains(*v)).cloned();
        let target_var = match (&closes_on, &to.variable) {
            (None, Some(variable)) => variable.clone(),
            _ => format!("_anon_{}", rand_id()),
        };

        // Une arête anonyme qui porte des propriétés reçoit une variable :
        // sans elle, ses propriétés n'étaient pas filtrées du tout.
        let single_hop = edge.min_hops.is_none() && edge.max_hops.is_none();
        let edge_var = edge.variable.clone().or_else(|| {
            (single_hop && !edge.properties.is_empty()).then(|| format!("_anon_edge_{}", rand_id()))
        });
        let edge_types = edge.types.clone();

        let direction = match (edge.direction, walk.reversed) {
            (ast::EdgeDirection::Outgoing, false) | (ast::EdgeDirection::Incoming, true) => {
                ExpandDirection::Outgoing
            }
            (ast::EdgeDirection::Incoming, false) | (ast::EdgeDirection::Outgoing, true) => {
                ExpandDirection::Incoming
            }
            (ast::EdgeDirection::Undirected, _) => ExpandDirection::Both,
        };

        let edge_var_for_filter = edge_var.clone();
        let expand_path_alias = walk.path_alias.map(String::from);

        let min_hops = edge.min_hops.unwrap_or(1);
        let max_hops = if single_hop { Some(1) } else { edge.max_hops };
        let is_variable_length = min_hops != 1 || max_hops.is_none() || max_hops != Some(1);
        if is_variable_length && !edge.properties.is_empty() {
            // Voir le traducteur Cypher : refusé franchement plutôt qu'ignoré.
            return Err(Error::Query(QueryError::new(
                QueryErrorKind::Semantic,
                "les propriétés en ligne d'une arête de longueur variable ne sont pas \
                 prises en charge (elles ne seraient pas filtrées)",
            )));
        }

        // For variable-length edges with a named edge variable, auto-generate
        // a path alias if none exists, so path detail columns are available
        // for horizontal aggregation (GE09).
        let expand_path_alias =
            if is_variable_length && edge_var_for_filter.is_some() && expand_path_alias.is_none() {
                Some(format!("_auto_path_{}", rand_id()))
            } else {
                expand_path_alias
            };

        // Track group-list variables for horizontal aggregation detection
        if is_variable_length
            && let (Some(ev), Some(pa)) = (&edge_var_for_filter, &expand_path_alias)
        {
            self.group_list_variables
                .borrow_mut()
                .insert(ev.clone(), pa.clone());
        }

        // For questioned edges (->?), save the plan BEFORE the expand so the
        // left side of the LeftJoin contains only the required patterns.
        let pre_expand_plan = if edge.questioned {
            Some(plan.clone())
        } else {
            None
        };

        plan = LogicalOperator::Expand(ExpandOp {
            from_variable,
            to_variable: target_var.clone(),
            edge_variable: edge_var,
            direction,
            edge_types,
            min_hops,
            max_hops,
            repeated: false,
            input: Box::new(plan),
            path_alias: expand_path_alias,
            // Un saut simple en Trail est un Walk (une seule arête) : le
            // ramener à Walk garde les raccourcis du planificateur qui
            // l'exigent. Simple / Acyclic gardent leur sens (boucle sur soi).
            path_mode: if single_hop && walk.path_mode == PathMode::Trail {
                PathMode::Walk
            } else {
                walk.path_mode
            },
            backwards: false,
        });

        if let Some(ref bound_variable) = closes_on {
            plan = wrap_filter(
                plan,
                LogicalExpression::Binary {
                    left: Box::new(LogicalExpression::Variable(target_var.clone())),
                    op: BinaryOp::Eq,
                    right: Box::new(LogicalExpression::Variable(bound_variable.clone())),
                },
            );
        }

        // Add filter for edge properties
        if !edge.properties.is_empty()
            && let Some(ref ev) = edge_var_for_filter
        {
            let predicate = self.build_property_predicate(ev, &edge.properties)?;
            plan = wrap_filter(plan, predicate);
        }

        // Add element WHERE clause for edge
        if let Some(ref where_expr) = edge.where_clause {
            let predicate = self.translate_expression(where_expr)?;
            plan = wrap_filter(plan, predicate);
        }

        // Contraintes du nœud d'arrivée (TOUS ses labels, ses propriétés, son
        // `WHERE`, sa base).
        plan = self.node_constraints(to, &target_var, plan, false)?;

        // Questioned edge: wrap expand + all filters in a LeftJoin so the
        // edge is optional (rows without a matching edge are preserved with nulls).
        if let Some(left) = pre_expand_plan {
            plan = LogicalOperator::LeftJoin(LeftJoinOp {
                left: Box::new(left),
                right: Box::new(plan),
                condition: None,
            });
        }

        let arrival = closes_on.unwrap_or(target_var);
        seen.insert(arrival.clone());
        Ok((plan, arrival))
    }
}
