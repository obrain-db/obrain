//! Les clés d'un `ORDER BY` qui demandent quelque chose à la clause qu'elles trient.
//!
//! Le planificateur calcule une clé sur les colonnes que lit la projection triée. Deux
//! formes n'y sont pas encore, en Cypher comme en GQL :
//!
//! - un agrégat (`RETURN a.g, count(*) ORDER BY max(a.x)`) : il se calcule avec ceux de la
//!   clause, sans être rendu ([`rattacher_les_agregats`]) ;
//! - une sous-requête (`RETURN a ORDER BY COUNT { (a)-->() }`) : elle se joue sous la
//!   projection, comme celle d'une colonne rendue ([`relever_la_cle`]).

use std::collections::{HashMap, HashSet};

use obrain_common::utils::error::{Error, QueryError, QueryErrorKind, Result};

use super::common::{VariableKind, visible_variables, wrap_return};
use super::sous_requetes::{Releveur, contient_une_sous_requete, noms_cites_par};
use crate::query::plan::{
    AggregateExpr, AggregateOp, LogicalExpression, LogicalOperator, ProjectOp, Projection,
    ReturnItem,
};
use crate::query::planner::common::{
    default_aggregate_column_name, expression_to_string, group_key_column_names,
};

fn refus(message: &str) -> Error {
    Error::Query(QueryError::new(
        QueryErrorKind::Semantic,
        format!("ORDER BY {message}"),
    ))
}

/// Les variables qu'une clé peut nommer : celles que rend la clause triée, puis celles
/// qu'elle lit.
pub(crate) fn portee_des_cles(plan: &LogicalOperator) -> HashMap<String, VariableKind> {
    let projection = match plan {
        LogicalOperator::Distinct(distinct) => distinct.input.as_ref(),
        _ => plan,
    };
    let lue = match projection {
        LogicalOperator::Return(ret) => ret.input.as_ref(),
        LogicalOperator::Project(projet) => projet.input.as_ref(),
        _ => projection,
    };
    let mut portee = match lue {
        LogicalOperator::Aggregate(agregat) => visible_variables(&agregat.input),
        _ => HashMap::new(),
    };
    portee.extend(visible_variables(lue));
    portee.extend(visible_variables(plan));
    portee
}

/// La clause qu'un `ORDER BY` trie.
#[derive(Clone, Copy, Default)]
pub(crate) struct ClauseTriee {
    /// Un `RETURN`, pas un `WITH`.
    pub un_return: bool,
    /// Elle regroupe les lignes : ses clés de tri peuvent porter un agrégat.
    pub agrege: bool,
}

/// L'agrégat que calcule la clause triée, et s'il est encore possible d'y ajouter une colonne
/// sans la rendre.
fn agregat_trie(plan: &mut LogicalOperator) -> Option<(&mut AggregateOp, bool)> {
    let (dessous, ouvert) = match plan {
        LogicalOperator::Aggregate(agregat) => return Some((agregat, false)),
        LogicalOperator::Return(ret) => (&mut ret.input, !ret.distinct),
        LogicalOperator::Project(projet) => (&mut projet.input, true),
        LogicalOperator::Distinct(distinct) => {
            return agregat_trie(&mut distinct.input).map(|(agregat, _)| (agregat, false));
        }
        _ => return None,
    };
    match dessous.as_mut() {
        LogicalOperator::Aggregate(agregat) => Some((agregat, ouvert)),
        _ => None,
    }
}

/// Le premier numéro `n` dont aucun agrégat de la clause triée n'emploie l'alias `_agg_n`.
pub(crate) fn premier_agregat_libre(plan: &mut LogicalOperator) -> u32 {
    let Some((agregat, _)) = agregat_trie(plan) else {
        return 0;
    };
    (agregat.aggregates.iter())
        .filter_map(|a| a.alias.as_deref()?.strip_prefix("_agg_"))
        .filter_map(|suite| suite.split('_').next()?.parse::<u32>().ok())
        .max()
        .map_or(0, |n| n + 1)
}

/// Rattache les agrégats `trouves` dans une clé à ceux que calcule la clause triée. Celui
/// qu'elle ne calcule pas s'y ajoute, sans être rendu. La clé `cle` en lit la colonne.
///
/// # Errors
///
/// La clause n'agrège rien, ou un `DISTINCT` a déjà fondu ses lignes.
pub(crate) fn rattacher_les_agregats(
    plan: &mut LogicalOperator,
    trouves: Vec<AggregateExpr>,
    cle: &mut LogicalExpression,
    clause: ClauseTriee,
) -> Result<()> {
    fn deja_calcule<'a>(agregat: &'a AggregateOp, trouve: &AggregateExpr) -> Option<&'a String> {
        let sans_alias = |a: &AggregateExpr| {
            format!(
                "{:?}",
                AggregateExpr {
                    alias: None,
                    ..a.clone()
                }
            )
        };
        let voulu = sans_alias(trouve);
        (agregat.aggregates.iter())
            .find(|a| a.alias.is_some() && sans_alias(a) == voulu)
            .and_then(|a| a.alias.as_ref())
    }

    if trouves.is_empty() {
        return Ok(());
    }
    if let LogicalOperator::Aggregate(agregat) = plan
        && !(trouves.iter()).all(|trouve| deja_calcule(agregat, trouve).is_some())
    {
        projeter_l_agregat(plan, clause.un_return);
    }
    let (true, Some((agregat, ouvert))) = (clause.agrege, agregat_trie(plan)) else {
        return Err(refus(
            "porte un agrégat, mais la clause qu'il trie n'en calcule aucun",
        ));
    };
    let mut colonnes: HashMap<String, String> = HashMap::new();
    for trouve in trouves {
        if let (Some(posee), Some(colonne)) = (&trouve.alias, deja_calcule(agregat, &trouve)) {
            colonnes.insert(posee.clone(), colonne.clone());
        } else if ouvert {
            agregat.aggregates.push(trouve);
        } else {
            return Err(refus(
                "porte un agrégat que la clause ne rend pas : après un DISTINCT, rendre \
                 l'agrégat sous un alias et trier sur lui",
            ));
        }
    }
    cle.pour_chaque_nom(&mut |nom| {
        if let Some(colonne) = colonnes.get(nom) {
            nom.clone_from(colonne);
        }
    });
    Ok(())
}

/// Pose sur un agrégat qui finit la clause une projection qui rend les mêmes colonnes : une
/// colonne ajoutée ensuite à l'agrégat ne sort pas.
fn projeter_l_agregat(plan: &mut LogicalOperator, un_return: bool) {
    let mut entree = std::mem::replace(plan, LogicalOperator::Empty);
    let mut items = Vec::new();
    if let LogicalOperator::Aggregate(agregat) = &mut entree {
        items.extend(
            (group_key_column_names(&agregat.group_by).into_iter()).map(|nom| ReturnItem {
                expression: LogicalExpression::Variable(nom.clone()),
                alias: Some(nom),
            }),
        );
        for (rang, a) in agregat.aggregates.iter_mut().enumerate() {
            let visible =
                (a.alias.clone()).unwrap_or_else(|| default_aggregate_column_name(a.function));
            let colonne = a.alias.get_or_insert_with(|| format!("_agg_direct_{rang}"));
            items.push(ReturnItem {
                expression: LogicalExpression::Variable(colonne.clone()),
                alias: Some(visible),
            });
        }
    }
    *plan = if un_return {
        wrap_return(entree, items, false)
    } else {
        LogicalOperator::Project(ProjectOp {
            projections: (items.into_iter())
                .map(|item| Projection {
                    expression: item.expression,
                    alias: item.alias,
                })
                .collect(),
            input: Box::new(entree),
            pass_through_input: false,
        })
    };
}

/// Relève les sous-requêtes d'une clé sous la projection triée : elles lisent ce qu'elle lit.
///
/// # Errors
///
/// Une sous-requête lit un alias de la projection, qui n'existe pas dessous, ou un `DISTINCT`
/// a déjà fondu les lignes.
pub(crate) fn relever_la_cle(
    releveur: &Releveur<'_>,
    plan: &mut LogicalOperator,
    cle: LogicalExpression,
) -> Result<LogicalExpression> {
    if !contient_une_sous_requete(&cle) {
        return Ok(cle);
    }
    let mut cites = HashSet::new();
    noms_cites_par(&cle, &mut cites);
    let change = |alias: Option<&String>, expression: &LogicalExpression| {
        let nom = (alias.cloned()).unwrap_or_else(|| expression_to_string(expression));
        cites.contains(&nom) && !matches!(expression, LogicalExpression::Variable(v) if *v == nom)
    };
    let (entree, change) = match plan {
        LogicalOperator::Return(ret) if !ret.distinct => {
            let change = (ret.items.iter()).any(|i| change(i.alias.as_ref(), &i.expression));
            (&mut ret.input, change)
        }
        LogicalOperator::Project(projet) if !projet.pass_through_input => {
            let change =
                (projet.projections.iter()).any(|p| change(p.alias.as_ref(), &p.expression));
            (&mut projet.input, change)
        }
        _ => return Err(sous_requete_refusee()),
    };
    if change {
        return Err(sous_requete_refusee());
    }
    let dessous = std::mem::replace(entree.as_mut(), LogicalOperator::Empty);
    let (dessous, cle) = releveur.expression(dessous, cle)?;
    **entree = dessous;
    Ok(cle)
}

fn sous_requete_refusee() -> Error {
    refus(
        "porte une sous-requête sur ce que la clause rend : la calculer dans la clause, sous un \
         alias, et trier sur lui",
    )
}
