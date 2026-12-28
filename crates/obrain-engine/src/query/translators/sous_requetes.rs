//! Les sous-requêtes d'une expression : `EXISTS { … }`, `COUNT { … }`, `VALUE { … }`, une
//! compréhension de motif (`[(a)-->(b) | b.nom]`).
//!
//! Une sous-requête se joue pour chaque ligne externe, avec ses variables. Deux questions
//! ont ici la même réponse en Cypher et en GQL.
//!
//! **Que lit-elle de la ligne externe ?** ([`variables_a_importer`]) Souvent, les seules
//! variables de son motif (`EXISTS { MATCH (n)-[:R]->(m) }`) : elle se traduit seule, et le
//! planificateur l'évalue une fois puis la joint sur elles. Mais `EXISTS { MATCH (z:X)
//! WHERE z.k = n.k }` lit aussi `n`, que son plan ne connaît pas : la comparaison valait
//! NULL, et la sous-requête était toujours vide, sans erreur (obrain#525). Elle doit partir
//! de la ligne externe, comme le corps d'un `CALL { WITH n … }`.
//!
//! **Qui la joue ?** Dans un `WHERE`, le planificateur fait d'`EXISTS` et de `COUNT` une
//! semi-jointure. Dans une projection, et à côté d'une compréhension de motif ou d'un
//! `VALUE`, elle est relevée ici ([`Releveur`]) : un `Apply` posé sous la clause en calcule le
//! résultat dans une colonne, que l'expression lit à sa place.

use std::collections::{HashMap, HashSet};

use obrain_common::types::Value;
use obrain_common::utils::error::{Error, QueryError, QueryErrorKind, Result};
use obrain_core::execution::operators::AggregateSemantics;

use super::common::{
    VariableKind, collect_expression_variables, variable_porteuse, visible_variables, wrap_filter,
    wrap_limit,
};
use crate::query::plan::{
    AggregateExpr, AggregateFunction, AggregateOp, ApplyOp, BinaryOp, CountExpr, ExpandOp,
    FilterOp, JoinOp, JoinType, LimitOp, LogicalExpression, LogicalOperator, NodeScanOp,
    ParameterScanOp, ReturnItem,
};

// ---------------------------------------------------------------------------
// Ce qu'une sous-requête lit de la ligne externe
// ---------------------------------------------------------------------------

/// Ajoute à `noms` tous ceux que cite le plan `op`, sous-requêtes comprises : ceux que ses
/// motifs lient (ils désignent la variable externe de même nom, s'il y en a une) et ceux
/// que ses expressions lisent.
fn noms_cites(op: &LogicalOperator, noms: &mut HashSet<String>) {
    match op {
        LogicalOperator::NodeScan(scan) => {
            noms.insert(scan.variable.clone());
        }
        LogicalOperator::EdgeScan(scan) => {
            noms.insert(scan.variable.clone());
        }
        LogicalOperator::Expand(saut) => {
            noms.extend([saut.from_variable.clone(), saut.to_variable.clone()]);
            noms.extend(saut.edge_variable.iter().chain(&saut.path_alias).cloned());
        }
        LogicalOperator::ShortestPath(chemin) => {
            noms.extend([chemin.source_var.clone(), chemin.target_var.clone()]);
            noms.extend(chemin.edge_variable.clone());
        }
        LogicalOperator::ParameterScan(scan) => noms.extend(scan.columns.iter().cloned()),
        // Les autres ne citent un nom que dans leurs expressions.
        _ => {}
    }
    for expression in op.expressions() {
        noms_cites_par(expression, noms);
    }
    for entree in op.children() {
        noms_cites(entree, noms);
    }
}

/// Ajoute à `noms` tous ceux que cite une expression, sous-requêtes comprises.
pub(crate) fn noms_cites_par(expression: &LogicalExpression, noms: &mut HashSet<String>) {
    let mut lus = HashSet::new();
    collect_expression_variables(expression, &mut lus);
    noms.extend(lus.iter().map(|nom| variable_porteuse(nom).to_string()));
    for (corps, _) in sous_requetes(expression) {
        noms_cites(corps, noms);
    }
}

/// Les nœuds et les relations que lient les motifs des sous-requêtes d'une expression. Celui
/// que la ligne ne lie pas n'est qu'à elles.
pub(crate) fn lies_par_les_sous_requetes(expression: &LogicalExpression) -> HashSet<String> {
    fn ajouter(corps: &LogicalOperator, noms: &mut HashSet<String>) {
        noms.extend(
            (visible_variables(corps).into_iter())
                .filter(|(_, genre)| matches!(genre, VariableKind::Node | VariableKind::Edge))
                .map(|(nom, _)| nom),
        );
        for (emboitee, _) in corps.expressions().into_iter().flat_map(sous_requetes) {
            ajouter(emboitee, noms);
        }
        for entree in corps.children() {
            ajouter(entree, noms);
        }
    }
    let mut noms = HashSet::new();
    for (corps, _) in sous_requetes(expression) {
        ajouter(corps, &mut noms);
    }
    noms
}

/// Le plan d'une sous-requête, et ce qu'elle calcule en plus de lui : la projection d'une
/// compréhension de motif.
type SousRequete<'a> = (&'a LogicalOperator, Option<&'a LogicalExpression>);

/// Les sous-requêtes d'une expression, où qu'elles y soient.
fn sous_requetes(expression: &LogicalExpression) -> Vec<SousRequete<'_>> {
    fn visiter<'a>(expression: &'a LogicalExpression, corps: &mut Vec<SousRequete<'a>>) {
        use LogicalExpression as Ex;
        match expression {
            Ex::ExistsSubquery(plan) | Ex::CountSubquery(plan) | Ex::ValueSubquery(plan) => {
                corps.push((plan, None));
            }
            Ex::PatternComprehension {
                subplan,
                projection,
            } => {
                corps.push((subplan, Some(projection)));
                visiter(projection, corps);
            }
            // Ce qui se calcule pour chaque élément d'une liste.
            Ex::ListComprehension {
                filter_expr,
                map_expr,
                ..
            } => {
                if let Some(filtre) = filter_expr {
                    visiter(filtre, corps);
                }
                visiter(map_expr, corps);
            }
            Ex::ListPredicate { predicate, .. } => visiter(predicate, corps),
            Ex::Reduce { expression, .. } => visiter(expression, corps),
            _ => {}
        }
        for sous_expression in expression.sur_la_ligne() {
            visiter(sous_expression, corps);
        }
    }
    let mut corps = Vec::new();
    visiter(expression, &mut corps);
    corps
}

/// Les variables de `portee`, la ligne externe, que cite la sous-requête `corps`.
/// `resultat` : ce qu'elle calcule en plus de son plan (la projection d'une compréhension
/// de motif).
fn variables_de_la_ligne(
    corps: &LogicalOperator,
    resultat: Option<&LogicalExpression>,
    portee: &HashMap<String, VariableKind>,
) -> HashSet<String> {
    let mut citees = HashSet::new();
    noms_cites(corps, &mut citees);
    if let Some(resultat) = resultat {
        noms_cites_par(resultat, &mut citees);
    }
    citees.retain(|nom| portee.contains_key(nom));
    citees
}

/// Les variables de `portee` que la sous-requête `corps`, traduite seule, doit importer ;
/// `None` si elle peut rester ainsi. Voir la tête de ce module.
///
/// `relevee` : elle deviendra un `Apply`, qui ne se corrèle que par le premier nœud du
/// motif. Toute autre variable externe doit alors être importée aussi.
pub(crate) fn variables_a_importer(
    corps: &LogicalOperator,
    resultat: Option<&LogicalExpression>,
    portee: &HashMap<String, VariableKind>,
    relevee: bool,
) -> Option<Vec<String>> {
    let citees = variables_de_la_ligne(corps, resultat, portee);
    let seule = if relevee {
        let premier = premier_noeud(corps);
        citees.iter().all(|nom| Some(nom) == premier)
    } else {
        // Un plus court chemin se cherche entre les nœuds de la ligne : seul, il se
        // chercherait entre tous.
        let liees = visible_variables(corps);
        citees.iter().all(|nom| liees.contains_key(nom))
            && (citees.is_empty() || !cherche_un_plus_court_chemin(corps))
            && !lit_avant_de_lier(corps, portee)
    };
    if seule {
        return None;
    }
    let mut importees: Vec<String> = citees.into_iter().collect();
    importees.sort_unstable();
    Some(importees)
}

/// `op` lit-il un nom de la ligne externe avant que son motif ne le lie ? Dans
/// `(x {id: o.id})-->(o)`, `o` n'est encore rien quand `x` se compare à lui : jouée seule, la
/// sous-requête était toujours vide, sans erreur.
fn lit_avant_de_lier(op: &LogicalOperator, portee: &HashMap<String, VariableKind>) -> bool {
    let mut lus = HashSet::new();
    for expression in op.expressions() {
        noms_cites_par(expression, &mut lus);
    }
    lus.retain(|nom| portee.contains_key(nom));
    let lies = |nom: &String| {
        (op.children().into_iter()).any(|entree| visible_variables(entree).contains_key(nom))
    };
    !lus.iter().all(lies)
        || (op.children().into_iter()).any(|entree| lit_avant_de_lier(entree, portee))
}

fn cherche_un_plus_court_chemin(op: &LogicalOperator) -> bool {
    matches!(op, LogicalOperator::ShortestPath(_))
        || op.children().into_iter().any(cherche_un_plus_court_chemin)
}

/// Le départ d'une sous-requête jouée pour chaque ligne externe : les variables qu'elle en
/// importe.
///
/// Un `NodeScan` redéclare chaque nœud, et le planificateur ne le joue pas : il réutilise la
/// variable. Sans lui, un motif qui FINIT sur un nœud de la ligne (`(c)-[:APPELLE]->(f)`) ne
/// saurait pas qu'il peut en repartir, et balaierait tous les `c` à chaque ligne.
pub(crate) fn partir_de_la_ligne(
    importees: Vec<String>,
    portee: &HashMap<String, VariableKind>,
) -> LogicalOperator {
    let noeuds: Vec<String> = (importees.iter())
        .filter(|nom| portee.get(*nom) == Some(&VariableKind::Node))
        .cloned()
        .collect();
    let ligne = LogicalOperator::ParameterScan(ParameterScanOp { columns: importees });
    noeuds.into_iter().fold(ligne, |entree, variable| {
        LogicalOperator::NodeScan(NodeScanOp {
            variable,
            label: None,
            input: Some(Box::new(entree)),
            pushdown_hint: None,
        })
    })
}

/// Les variables que la sous-requête `corps` importe de la ligne externe, si elle en part.
pub(crate) fn variables_importees(corps: &LogicalOperator) -> Option<&[String]> {
    match corps {
        LogicalOperator::ParameterScan(scan) => Some(&scan.columns),
        // Un sous-plan emboîté a sa propre ligne externe.
        LogicalOperator::Apply(apply) => variables_importees(&apply.input),
        autre => autre.children().into_iter().find_map(variables_importees),
    }
}

/// Le nœud d'où part un motif simple : celui de son unique scan.
fn premier_noeud(motif: &LogicalOperator) -> Option<&String> {
    match motif {
        LogicalOperator::NodeScan(scan) => match &scan.input {
            Some(entree) => premier_noeud(entree),
            None => Some(&scan.variable),
        },
        LogicalOperator::Expand(saut) => premier_noeud(&saut.input),
        LogicalOperator::Filter(filtre) => premier_noeud(&filtre.input),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Le relèvement en `Apply`
// ---------------------------------------------------------------------------

/// Cette expression contient-elle une sous-requête à relever, dans une projection ?
///
/// `EXISTS { … }` n'y a pas d'évaluation directe, et `COUNT { … }` n'en a que pour le saut nu
/// (obrain#195). Dans le filtre d'une compréhension de liste, elle ne peut pas l'être : elle y
/// lit une variable que la ligne, `entree`, n'a pas.
pub(crate) fn a_relever(expression: &LogicalExpression, entree: &LogicalOperator) -> bool {
    match expression {
        LogicalExpression::PatternComprehension { .. }
        | LogicalExpression::ExistsSubquery(_)
        | LogicalExpression::ValueSubquery(_) => true,
        LogicalExpression::CountSubquery(corps) => !se_compte_sur_la_ligne(corps, entree),
        autre => (autre.sur_la_ligne().into_iter()).any(|partie| a_relever(partie, entree)),
    }
}

/// Cette valeur, que `SET` ou `CREATE` écrit, contient-elle une sous-requête à relever ? Le
/// saut nu, `EXISTS` compris, s'y évalue sur la ligne, sans sous-plan.
pub(crate) fn a_relever_pour_ecrire(
    expression: &LogicalExpression,
    entree: &LogicalOperator,
) -> bool {
    match expression {
        LogicalExpression::PatternComprehension { .. } | LogicalExpression::ValueSubquery(_) => {
            true
        }
        LogicalExpression::CountSubquery(corps) | LogicalExpression::ExistsSubquery(corps) => {
            !se_compte_sur_la_ligne(corps, entree)
        }
        autre => {
            (autre.sur_la_ligne().into_iter()).any(|partie| a_relever_pour_ecrire(partie, entree))
        }
    }
}

/// Contient-elle une sous-requête que l'évaluateur ne sait pas jouer sur une ligne ? Il ne sait
/// que chercher ou compter un saut seul.
fn hors_de_l_evaluateur(expression: &LogicalExpression) -> bool {
    match expression {
        LogicalExpression::PatternComprehension { .. } | LogicalExpression::ValueSubquery(_) => {
            true
        }
        LogicalExpression::CountSubquery(corps) | LogicalExpression::ExistsSubquery(corps) => {
            corps.saut_seul().is_none()
        }
        autre => (autre.sur_la_ligne().into_iter()).any(hors_de_l_evaluateur),
    }
}

/// Cette expression contient-elle une sous-requête, où que ce soit ?
pub(crate) fn contient_une_sous_requete(expression: &LogicalExpression) -> bool {
    !sous_requetes(expression).is_empty()
}

/// Dans un `WHERE`, cette expression oblige-t-elle à relever ? `EXISTS` et `COUNT` y ont leur
/// semi-jointure ; une compréhension de motif et `VALUE` n'ont rien.
pub(crate) fn oblige_a_relever(expression: &LogicalExpression) -> bool {
    matches!(
        expression,
        LogicalExpression::PatternComprehension { .. } | LogicalExpression::ValueSubquery(_)
    ) || (expression.sur_la_ligne().into_iter()).any(oblige_a_relever)
}

/// Le saut nu, `(n)-[:T]->()`, que `COUNT { … }` compte sur la ligne `entree`, sans sous-plan.
fn se_compte_sur_la_ligne(corps: &LogicalOperator, entree: &LogicalOperator) -> bool {
    let portee = visible_variables(entree);
    (corps.saut_nu(|nom| portee.contains_key(nom))).is_some()
}

/// Relève les sous-requêtes : chacune devient un `Apply` sous la clause, et l'expression lit
/// la colonne qu'il ajoute. Il rend une ligne par ligne d'entrée.
pub(crate) struct Releveur<'a> {
    /// Les règles d'agrégation du langage.
    pub semantique: AggregateSemantics,
    /// Un nom de variable que la requête n'emploie pas.
    pub nom_neuf: &'a dyn Fn() -> String,
}

impl Releveur<'_> {
    /// Relève les sous-requêtes d'une liste de colonnes, posées sur `entree`. Une colonne
    /// qui en contenait une garde son alias, ou en reçoit un.
    pub(crate) fn colonnes(
        &self,
        entree: LogicalOperator,
        colonnes: Vec<ReturnItem>,
    ) -> Result<(LogicalOperator, Vec<ReturnItem>)> {
        let mut entree = entree;
        let mut relevees = Vec::with_capacity(colonnes.len());
        for mut colonne in colonnes {
            if a_relever(&colonne.expression, &entree) {
                let alias = colonne.alias.take().unwrap_or_else(self.nom_neuf);
                self.relever(&mut entree, &mut colonne.expression, Some(&alias))?;
                colonne.alias = Some(alias);
            }
            relevees.push(colonne);
        }
        Ok((entree, relevees))
    }

    /// Relève les sous-requêtes d'une expression posée sur `entree`.
    pub(crate) fn expression(
        &self,
        entree: LogicalOperator,
        expression: LogicalExpression,
    ) -> Result<(LogicalOperator, LogicalExpression)> {
        let mut entree = entree;
        let mut expression = expression;
        self.relever(&mut entree, &mut expression, None)?;
        Ok((entree, expression))
    }

    /// Les sous-requêtes que lit un agrégat, dans une clé ou un argument, se calculent avant
    /// lui, sauf un saut seul, qui s'évalue sur la ligne.
    pub(crate) fn sous_l_agregat(
        &self,
        entree: &mut LogicalOperator,
        cles: &mut [LogicalExpression],
        agregats: &mut [AggregateExpr],
    ) -> Result<()> {
        let arguments = (agregats.iter_mut())
            .flat_map(|a| a.expression.iter_mut().chain(a.expression2.iter_mut()));
        for lue in cles.iter_mut().chain(arguments) {
            self.relever_ici(entree, lue)?;
        }
        Ok(())
    }

    /// Celles qui entourent un agrégat se calculent après lui, sur le groupe.
    pub(crate) fn sur_le_groupe(
        &self,
        groupe: LogicalOperator,
        colonnes: Option<&mut Vec<ReturnItem>>,
    ) -> Result<LogicalOperator> {
        let mut groupe = groupe;
        for colonne in colonnes.into_iter().flatten() {
            self.relever_ici(&mut groupe, &mut colonne.expression)?;
        }
        Ok(groupe)
    }

    fn relever_ici(
        &self,
        entree: &mut LogicalOperator,
        expression: &mut LogicalExpression,
    ) -> Result<()> {
        if hors_de_l_evaluateur(expression) {
            self.relever(entree, expression, Some(&(self.nom_neuf)()))?;
        }
        Ok(())
    }

    /// Relève celles d'`expression`, et ajoute leurs `Apply` à `entree`. `alias` : le nom de
    /// la colonne, si `expression` est elle-même une sous-requête.
    ///
    /// Les branches d'un `CASE` le sont pour toutes les lignes : elles n'écrivent rien.
    fn relever(
        &self,
        entree: &mut LogicalOperator,
        expression: &mut LogicalExpression,
        alias: Option<&String>,
    ) -> Result<()> {
        use LogicalExpression as Ex;
        let alias = || alias.cloned().unwrap_or_else(self.nom_neuf);
        *expression = match std::mem::replace(expression, Ex::Literal(Value::Null)) {
            // Une compréhension garde un élément par motif trouvé, NULL compris, et `collect`
            // écarte les NULL (#583). Chaque élément est donc collecté dans une liste d'un
            // élément, qui n'est jamais NULL, puis en est tiré.
            Ex::PatternComprehension {
                subplan,
                projection,
            } => {
                let (enveloppes, enveloppe) = ((self.nom_neuf)(), (self.nom_neuf)());
                let element = Ex::List(vec![*projection]);
                let resume = agregat(AggregateFunction::Collect, Some(element), &enveloppes);
                self.poser(entree, *subplan, resume)?;
                Ex::ListComprehension {
                    variable: enveloppe.clone(),
                    list_expr: Box::new(Ex::Variable(enveloppes)),
                    filter_expr: None,
                    map_expr: Box::new(Ex::IndexAccess {
                        base: Box::new(Ex::Variable(enveloppe)),
                        index: Box::new(Ex::Literal(Value::Int64(0))),
                    }),
                }
            }
            Ex::CountSubquery(corps) if !se_compte_sur_la_ligne(&corps, entree) => {
                let compte = alias();
                self.poser(
                    entree,
                    *corps,
                    agregat(AggregateFunction::Count, None, &compte),
                )?;
                Ex::Variable(compte)
            }
            // Au moins une ligne : la première suffit.
            Ex::ExistsSubquery(corps) => {
                let compte = alias();
                let premiere = wrap_limit(*corps, CountExpr::Literal(1));
                self.poser(
                    entree,
                    premiere,
                    agregat(AggregateFunction::Count, None, &compte),
                )?;
                Ex::Binary {
                    left: Box::new(Ex::Variable(compte)),
                    op: BinaryOp::Gt,
                    right: Box::new(Ex::Literal(Value::Int64(0))),
                }
            }
            Ex::ValueSubquery(corps) => {
                let valeur = alias();
                let seule = colonne_rendue(&corps).cloned().map(Ex::Variable);
                let resume = agregat(AggregateFunction::Single, seule, &valeur);
                self.poser(entree, *corps, resume)?;
                Ex::Variable(valeur)
            }
            mut autre => {
                for sous_expression in autre.sur_la_ligne_mut() {
                    self.relever(entree, sous_expression, None)?;
                }
                autre
            }
        };
        Ok(())
    }

    /// Ajoute à `entree` la colonne où `resume` résume les lignes de `corps`.
    fn poser(
        &self,
        entree: &mut LogicalOperator,
        corps: LogicalOperator,
        resume: AggregateExpr,
    ) -> Result<()> {
        let resumer = |corps, resume| {
            Box::new(LogicalOperator::Aggregate(AggregateOp {
                semantics: self.semantique,
                group_by: vec![],
                aggregates: vec![resume],
                input: Box::new(corps),
                having: None,
            }))
        };
        let input = Box::new(std::mem::replace(entree, LogicalOperator::Empty));
        // Elle ouvre la requête : son résultat en est la première ligne.
        if matches!(*input, LogicalOperator::Empty) {
            *entree = *resumer(corps, resume);
            return Ok(());
        }
        // Elle part déjà de la ligne externe.
        if let Some(importees) = variables_importees(&corps) {
            *entree = LogicalOperator::Apply(ApplyOp {
                shared_variables: importees.to_vec(),
                input,
                subplan: resumer(corps, resume),
                optional: false,
            });
            return Ok(());
        }
        // Traduite seule : elle ne se corrèle que par son premier nœud. Une autre variable
        // de la ligne y serait prise pour une neuve, et rendrait le motif de TOUTES les
        // lignes : l'expression a été traduite sans dire qu'elle serait relevée.
        let portee = visible_variables(&input);
        let citees = variables_de_la_ligne(&corps, resume.expression.as_ref(), &portee);
        let premier = premier_noeud(corps_sans_limite(&corps)).cloned();
        if let Some(autre) = citees
            .iter()
            .filter(|nom| Some(*nom) != premier.as_ref())
            .min()
        {
            return Err(Error::Query(QueryError::new(
                QueryErrorKind::Semantic,
                format!(
                    "sous-requête corrélée par '{autre}', qui n'est pas le premier nœud de \
                     son motif : non prise en charge à cette place. La calculer dans un WITH."
                ),
            )));
        }
        *entree = match premier {
            Some(premier) if citees.contains(&premier) => LogicalOperator::Apply(ApplyOp {
                input,
                subplan: resumer(partir_de(corps, &premier), resume),
                shared_variables: vec![premier],
                optional: false,
            }),
            // Elle ne dépend pas de la ligne : un produit avec son résultat la calcule UNE
            // fois (la jointure matérialise son côté droit). Un `Apply` la rejouait à
            // chaque ligne ; sur le graphe de code d'obrain (33 k nœuds), `WHERE m.name IN
            // [(t)-[:CALLS]->(x {name: 'v'}) | t.name]` ne finissait pas.
            _ => LogicalOperator::Join(JoinOp {
                left: input,
                right: resumer(corps, resume),
                join_type: JoinType::Cross,
                conditions: Vec::new(),
            }),
        };
        Ok(())
    }
}

/// La colonne que rend le corps d'un `VALUE { … }`. Il n'en a qu'une, et elle a un alias.
fn colonne_rendue(corps: &LogicalOperator) -> Option<&String> {
    match corps {
        LogicalOperator::Return(retour) => retour.items.first()?.alias.as_ref(),
        LogicalOperator::Project(projection) => projection.projections.first()?.alias.as_ref(),
        LogicalOperator::Aggregate(agregat) => agregat.aggregates.first()?.alias.as_ref(),
        LogicalOperator::Sort(_)
        | LogicalOperator::Skip(_)
        | LogicalOperator::Limit(_)
        | LogicalOperator::Distinct(_) => {
            corps.children().first().copied().and_then(colonne_rendue)
        }
        _ => None,
    }
}

/// `corps`, sans la limite que [`Releveur`] pose sur un `EXISTS`.
fn corps_sans_limite(corps: &LogicalOperator) -> &LogicalOperator {
    match corps {
        LogicalOperator::Limit(limite) => &limite.input,
        autre => autre,
    }
}

/// `motif`, dont le premier nœud vient de la ligne externe au lieu d'un scan. Il garde
/// l'étiquette que le motif lui demande.
fn partir_de(motif: LogicalOperator, noeud: &str) -> LogicalOperator {
    let suite = |entree: Box<LogicalOperator>| Box::new(partir_de(*entree, noeud));
    match motif {
        LogicalOperator::NodeScan(scan) => match scan.input {
            Some(entree) => LogicalOperator::NodeScan(NodeScanOp {
                input: Some(suite(entree)),
                ..scan
            }),
            None => {
                let depart = LogicalOperator::ParameterScan(ParameterScanOp {
                    columns: vec![noeud.to_string()],
                });
                match scan.label {
                    Some(label) => wrap_filter(depart, a_le_label(noeud, &label)),
                    None => depart,
                }
            }
        },
        LogicalOperator::Expand(saut) => LogicalOperator::Expand(ExpandOp {
            input: suite(saut.input),
            ..saut
        }),
        LogicalOperator::Filter(filtre) => LogicalOperator::Filter(FilterOp {
            input: suite(filtre.input),
            ..filtre
        }),
        LogicalOperator::Limit(limite) => LogicalOperator::Limit(LimitOp {
            input: suite(limite.input),
            ..limite
        }),
        // `premier_noeud` n'a rien trouvé au-delà.
        autre => autre,
    }
}

/// `hasLabel(noeud, label)`.
fn a_le_label(noeud: &str, label: &str) -> LogicalExpression {
    LogicalExpression::FunctionCall {
        name: "hasLabel".to_string(),
        args: vec![
            LogicalExpression::Variable(noeud.to_string()),
            LogicalExpression::Literal(Value::from(label)),
        ],
        distinct: false,
    }
}

fn agregat(
    function: AggregateFunction,
    expression: Option<LogicalExpression>,
    alias: &str,
) -> AggregateExpr {
    AggregateExpr {
        function,
        expression,
        expression2: None,
        distinct: false,
        alias: Some(alias.to_string()),
        percentile: None,
        separator: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::plan::{
        BindOp, EdgeScanOp, ExpandDirection, JoinCondition, LeftJoinOp, MultiWayJoinOp,
        ShortestPathOp,
    };

    fn variable(nom: &str) -> LogicalExpression {
        LogicalExpression::Variable(nom.to_string())
    }

    fn scan(nom: &str) -> Box<LogicalOperator> {
        Box::new(LogicalOperator::NodeScan(NodeScanOp {
            variable: nom.to_string(),
            label: None,
            input: None,
            pushdown_hint: None,
        }))
    }

    fn cites(plan: &LogicalOperator) -> Vec<String> {
        let mut noms = HashSet::new();
        noms_cites(plan, &mut noms);
        let mut noms: Vec<String> = noms.into_iter().collect();
        noms.sort_unstable();
        noms
    }

    /// `f` n'est lue que dans la clause que chaque requête nomme.
    #[cfg(feature = "cypher")]
    #[test]
    fn un_nom_lu_dans_n_importe_quelle_clause_est_cite() {
        for requete in [
            "MATCH (x) WHERE f.p = 1 RETURN x",
            "MATCH (x) WITH x, f.p AS y RETURN y",
            "MATCH (x) RETURN f.p",
            "MATCH (x) RETURN x ORDER BY f.p",
            "MATCH (x) RETURN x.k, sum(f.p)",
            "MATCH (x) RETURN f.p, count(x)",
            "UNWIND f.p AS u RETURN u",
            "CREATE (x {p: f.p})",
            "MATCH (x) CREATE (x)-[:R {p: f.p}]->(x)",
            "MATCH (x) SET x.p = f.p",
            "MERGE (x:X {p: f.p})",
            "MERGE (x:X) ON CREATE SET x.p = f.p",
            "MERGE (x:X) ON MATCH SET x.p = f.p",
            "MATCH (x) MERGE (x)-[r:R {p: f.p}]->(x)",
            "MATCH (x) MERGE (x)-[r:R]->(x) ON CREATE SET r.p = f.p",
            "MATCH (x) MERGE (x)-[r:R]->(x) ON MATCH SET r.p = f.p",
            "CALL db.labels(f.p) YIELD label RETURN label",
            "MATCH (x) WHERE EXISTS { MATCH (y) WHERE f.p = 1 } RETURN x",
            "MATCH (x) RETURN [(x)-->(y) | f.p]",
        ] {
            let plan = crate::query::translators::cypher::translate(requete)
                .unwrap_or_else(|e| panic!("{requete} : {e}"));
            assert!(cites(&plan.root).contains(&"f".to_string()), "{requete}");
        }
    }

    /// Les nœuds que `plan` balaie, sous-requêtes comprises.
    #[cfg(all(feature = "cypher", feature = "gql"))]
    fn balayes(plan: &LogicalOperator) -> Vec<String> {
        fn dans(expression: &LogicalExpression) -> Vec<String> {
            use LogicalExpression as Ex;
            let mut noms: Vec<String> = match expression {
                Ex::ExistsSubquery(corps) | Ex::CountSubquery(corps) => balayes(corps),
                Ex::PatternComprehension { subplan, .. } => balayes(subplan),
                _ => Vec::new(),
            };
            noms.extend(expression.sur_la_ligne().into_iter().flat_map(dans));
            noms
        }
        let mut noms: Vec<String> = match plan {
            // Une variable que l'entrée lie déjà est réutilisée.
            LogicalOperator::NodeScan(scan)
                if !(scan.input.as_ref()).is_some_and(|entree| {
                    visible_variables(entree).contains_key(&scan.variable)
                }) =>
            {
                vec![scan.variable.clone()]
            }
            _ => Vec::new(),
        };
        noms.extend(plan.children().into_iter().flat_map(balayes));
        noms.extend(plan.expressions().into_iter().flat_map(dans));
        noms.sort_unstable();
        noms
    }

    /// Un motif qui FINIT sur un nœud de la ligne en repart à rebours : ni `c` ni `d` n'est
    /// balayé.
    #[cfg(all(feature = "cypher", feature = "gql"))]
    #[test]
    fn un_motif_qui_finit_sur_un_noeud_de_la_ligne_en_repart() {
        for requete in [
            "MATCH (f:F), (p:P) WHERE EXISTS { MATCH (c:F)-[:A]->(f) WHERE c.v = p.v } RETURN f",
            "MATCH (f:F), (p:P) WHERE COUNT { MATCH (c)-[:A]->(f) WHERE c.v = p.v } > 1 RETURN f",
            "MATCH (f:F), (p:P) RETURN COUNT { MATCH (c)<-[:A]-(d)-[:B]->(f) WHERE c.v = p.v }",
            "MATCH (f:F), (p:P) RETURN [(c:F)-[:A]->(f) WHERE c.v = p.v | c.k] AS l",
        ] {
            for traduit in [
                crate::query::translators::cypher::translate(requete),
                crate::query::translators::gql::translate(requete),
            ] {
                let plan = traduit.unwrap_or_else(|e| panic!("{requete} : {e}"));
                assert_eq!(balayes(&plan.root), ["f", "p"], "{requete}");
            }
        }
    }

    /// Les opérateurs qu'aucune requête Cypher ne donne avant l'optimiseur.
    #[test]
    fn les_noms_d_une_jointure_d_un_chemin_et_d_un_lien() {
        let conditions = || {
            vec![JoinCondition {
                left: variable("g"),
                right: variable("d"),
            }]
        };
        let jointure = LogicalOperator::Join(JoinOp {
            left: scan("x"),
            right: scan("y"),
            join_type: JoinType::Inner,
            conditions: conditions(),
        });
        assert_eq!(cites(&jointure), ["d", "g", "x", "y"]);
        let multiple = LogicalOperator::MultiWayJoin(MultiWayJoinOp {
            inputs: vec![*scan("x")],
            conditions: conditions(),
            shared_variables: Vec::new(),
        });
        assert_eq!(cites(&multiple), ["d", "g", "x"]);
        let externe = LogicalOperator::LeftJoin(LeftJoinOp {
            left: scan("x"),
            right: scan("y"),
            condition: Some(variable("c")),
        });
        assert_eq!(cites(&externe), ["c", "x", "y"]);
        let lien = LogicalOperator::Bind(BindOp {
            expression: variable("e"),
            variable: "neuve".to_string(),
            input: scan("x"),
        });
        assert_eq!(cites(&lien), ["e", "x"]);
        let aretes = LogicalOperator::EdgeScan(EdgeScanOp {
            variable: "r".to_string(),
            edge_types: Vec::new(),
            input: None,
        });
        assert_eq!(cites(&aretes), ["r"]);
        let chemin = LogicalOperator::ShortestPath(ShortestPathOp {
            input: scan("x"),
            source_var: "de".to_string(),
            target_var: "vers".to_string(),
            edge_types: Vec::new(),
            direction: ExpandDirection::Outgoing,
            path_alias: "p".to_string(),
            edge_variable: None,
            all_paths: false,
            selection: Default::default(),
            min_hops: 1,
            max_hops: None,
        });
        assert_eq!(cites(&chemin), ["de", "vers", "x"]);
    }

    /// Une sous-requête corrélée par un nœud qui n'est pas le premier, traduite sans dire
    /// qu'elle serait relevée : refusée, plutôt que jouée pour toutes les lignes.
    #[test]
    fn relever_une_sous_requete_mal_ancree_est_refuse() {
        let entree = LogicalOperator::Join(JoinOp {
            left: scan("a"),
            right: scan("c"),
            join_type: JoinType::Cross,
            conditions: Vec::new(),
        });
        let corps = wrap_filter(
            *scan("z"),
            LogicalExpression::Binary {
                left: Box::new(variable("z")),
                op: BinaryOp::Eq,
                right: Box::new(variable("c")),
            },
        );
        let releveur = Releveur {
            semantique: AggregateSemantics::default(),
            nom_neuf: &|| "neuve".to_string(),
        };
        let refus = releveur
            .expression(entree, LogicalExpression::ExistsSubquery(Box::new(corps)))
            .unwrap_err()
            .to_string();
        assert!(refus.contains("corrélée par 'c'"), "{refus}");
    }
}
