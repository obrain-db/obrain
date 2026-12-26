//! Les K nœuds les plus reliés (`ORDER BY count(DISTINCT x) DESC LIMIT k`), sans compter les
//! voisins de tous.
//!
//! ```cypher
//! MATCH (f:File)
//! OPTIONAL MATCH (f)-[:IMPORTS]->(x:File)
//! OPTIONAL MATCH (y)-[:IMPORTS]->(f)
//! WITH f, count(DISTINCT x) AS a, count(DISTINCT y) AS b
//! RETURN f.path, a + b AS n ORDER BY n DESC LIMIT 50
//! ```
//!
//! Le degré par type, une lecture, MAJORE le nombre de voisins distincts : deux relations
//! parallèles comptent deux fois, un voisin d'une autre étiquette compte aussi. Les candidats
//! sont donc comptés exactement par degré décroissant, jusqu'à ce qu'aucun des suivants ne
//! puisse plus entrer dans les K premiers. Le plan ordinaire se joue ensuite sur ces K nœuds
//! seuls (`Planner::restriction_scan`, comme `ORDER BY` par un index) : les colonnes, leurs
//! noms, leurs valeurs et leur ordre sont les siens.

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::sync::atomic::Ordering;

use obrain_common::types::{EpochId, NodeId};
use obrain_core::execution::operators::TYPED_DEGREE_REWRITE_COUNTER;
use obrain_core::graph::{Direction, GraphStore};

use super::{
    AggregateOp, BinaryOp, ExpandDirection, LimitOp, LogicalAggregateFunction, LogicalExpression,
    LogicalOperator, ReturnOp, SortOrder,
};

/// Un `OPTIONAL MATCH` d'une relation, vu du nœud groupé.
struct Branche<'a> {
    voisin: &'a str,
    relation: Option<&'a str>,
    sens: Direction,
    types: Vec<String>,
    etiquette: Option<&'a str>,
}

/// La variable à restreindre, et les seuls nœuds que la requête rendra. `None` : le plan
/// ordinaire, sur tous.
pub(super) fn les_plus_relies(
    planner: &super::Planner,
    limit: &LimitOp,
) -> Option<(String, Vec<NodeId>)> {
    // Les tests comparent au plan ordinaire.
    if std::env::var_os("OBRAIN_DISABLE_TYPED_DEGREE_TOPK").is_some() {
        return None;
    }
    let store: &dyn GraphStore = planner.store.as_ref();
    // Lu à la planification : seulement si l'exécution lira le même graphe.
    if !store.supports_typed_degree()
        || !planner.lecture_precoce_permise()
        || planner.session_context.base_registry.is_some()
        || store.has_pending_writes()
        || planner.viewing_epoch != store.current_epoch()
    {
        return None;
    }
    let k = limit.count.try_value().ok()?;
    let (groupe, etiquette, mut branches) = forme(limit)?;
    // Un type s'écrit sans égard à la casse ; la colonne des degrés, elle, l'exige.
    let connus = store.all_edge_types();
    for branche in &mut branches {
        let demandes = std::mem::take(&mut branche.types);
        branche.types = (connus.iter())
            .filter(|connu| demandes.iter().any(|t| t.eq_ignore_ascii_case(connu)))
            .cloned()
            .collect();
        if !(branche.types.iter()).all(|t| store.typed_degree_reliable(t))
            || branche.sens != Direction::Outgoing && !store.has_backward_adjacency()
        {
            return None;
        }
    }
    let candidats = store.nodes_by_label(etiquette);
    if k == 0 || candidats.len() <= k {
        return None;
    }
    let retenus = compter(store, planner.viewing_epoch, &candidats, &branches, k)?;
    TYPED_DEGREE_REWRITE_COUNTER.fetch_add(1, Ordering::Relaxed);
    Some((groupe.to_string(), retenus))
}

/// Les `k` premiers candidats par nombre de voisins, à égalité dans l'ordre du balayage.
fn compter(
    store: &dyn GraphStore,
    epoque: EpochId,
    candidats: &[NodeId],
    branches: &[Branche<'_>],
    k: usize,
) -> Option<Vec<NodeId>> {
    let majorant = |noeud: NodeId| -> usize {
        let degre = |b: &Branche<'_>, t: &String| match b.sens {
            Direction::Outgoing => store.out_degree_by_type(noeud, Some(t)),
            _ => store.in_degree_by_type(noeud, Some(t)),
        };
        (branches.iter())
            .flat_map(|b| b.types.iter().map(move |t| degre(b, t)))
            .sum()
    };
    // Le rang d'un nœud : son compte, puis sa place dans le balayage.
    let majorants: Vec<(usize, Reverse<NodeId>)> = (candidats.iter())
        .map(|n| (majorant(*n), Reverse(*n)))
        .collect();
    // Au-delà, autant tout compter : c'est ce que fait le plan ordinaire.
    let mut budget = majorants.iter().map(|(m, _)| m).sum::<usize>() / 2;
    let mut restants = BinaryHeap::from(majorants);
    let mut retenus = BinaryHeap::with_capacity(k + 1);
    while let Some((majorant, noeud)) = restants.pop() {
        let dernier: Option<&Reverse<(usize, Reverse<NodeId>)>> = retenus.peek();
        if retenus.len() == k && dernier.is_some_and(|d| (majorant, noeud) < d.0) {
            break;
        }
        budget = budget.checked_sub(majorant)?;
        let compte = match majorant {
            0 => 0,
            _ => (branches.iter())
                .map(|b| voisins_distincts(store, epoque, noeud.0, b))
                .sum(),
        };
        retenus.push(Reverse((compte, noeud)));
        if retenus.len() > k {
            retenus.pop();
        }
    }
    // Rendus comme un balayage les donne : le tri qui suit départage les ex æquo par l'arrivée.
    let mut ids: Vec<NodeId> = (retenus.into_iter()).map(|Reverse((_, n))| n.0).collect();
    ids.sort_unstable();
    Some(ids)
}

/// Ce que `count(DISTINCT voisin)` vaut pour ce nœud.
fn voisins_distincts(
    store: &dyn GraphStore,
    epoque: EpochId,
    noeud: NodeId,
    branche: &Branche<'_>,
) -> usize {
    let mut voisins: Vec<NodeId> = (store.edges_from(noeud, branche.sens).into_iter())
        .filter(|(voisin, relation)| {
            (store.edge_type(*relation)).is_some_and(|t| branche.types.iter().any(|b| *b == *t))
                && store.is_edge_visible_at_epoch(*relation, epoque)
                && store.is_node_visible_at_epoch(*voisin, epoque)
        })
        .map(|(voisin, _)| voisin)
        .collect();
    voisins.sort_unstable();
    voisins.dedup();
    if let Some(etiquette) = branche.etiquette {
        voisins.retain(|v| store.node_has_label(*v, etiquette) == Some(true));
    }
    voisins.len()
}

/// `Limit → Sort → Return → Aggregate → LeftJoin… → NodeScan` : la variable groupée, son
/// étiquette, et les branches que la clé de tri additionne.
fn forme(limit: &LimitOp) -> Option<(&str, &str, Vec<Branche<'_>>)> {
    let LogicalOperator::Sort(tri) = limit.input.as_ref() else {
        return None;
    };
    let ([cle], LogicalOperator::Return(ret)) = (tri.keys.as_slice(), tri.input.as_ref()) else {
        return None;
    };
    let LogicalOperator::Aggregate(agregat) = ret.input.as_ref() else {
        return None;
    };
    let [LogicalExpression::Variable(groupe)] = agregat.group_by.as_slice() else {
        return None;
    };
    if cle.order != SortOrder::Descending || ret.distinct || agregat.having.is_some() {
        return None;
    }
    let mut branches: Vec<Branche<'_>> = Vec::new();
    let mut entree = agregat.input.as_ref();
    while let LogicalOperator::LeftJoin(jointure) = entree {
        let branche = branche(&jointure.right, groupe)?;
        // Un nom repris d'une branche à l'autre les lierait.
        let noms = |b: &Branche<'_>| [Some(b.voisin.to_string()), b.relation.map(String::from)];
        let siens = noms(&branche);
        if jointure.condition.is_some()
            || (branches.iter().flat_map(noms).flatten()).any(|n| siens.contains(&Some(n)))
        {
            return None;
        }
        branches.push(branche);
        entree = &jointure.left;
    }
    let LogicalOperator::NodeScan(scan) = entree else {
        return None;
    };
    if scan.variable != *groupe || scan.input.is_some() {
        return None;
    }
    let additionnes = voisins_de_la_cle(&cle.expression, ret, agregat)?;
    let nombre = branches.len();
    branches.retain(|b| additionnes.contains(&b.voisin));
    (nombre > 0 && branches.len() == additionnes.len()).then_some((
        groupe.as_str(),
        scan.label.as_deref()?,
        branches,
    ))
}

/// La colonne triée est-elle `count(DISTINCT x)`, ou la somme de deux ? Les variables comptées.
fn voisins_de_la_cle<'a>(
    cle: &LogicalExpression,
    ret: &'a ReturnOp,
    agregat: &'a AggregateOp,
) -> Option<Vec<&'a str>> {
    let LogicalExpression::Variable(triee) = cle else {
        return None;
    };
    // `RETURN f.i AS n, n AS m ORDER BY n` trie par `f.i`.
    let mut rendues = ret.items.iter().filter(|item| {
        let nom = item.alias.as_ref().or(match &item.expression {
            LogicalExpression::Variable(v) => Some(v),
            _ => None,
        });
        nom == Some(triee)
    });
    let (rendue, None) = (rendues.next()?, rendues.next()) else {
        return None;
    };
    let comptee = |expression: &LogicalExpression| {
        let LogicalExpression::Variable(alias) = expression else {
            return None;
        };
        let mut du_nom = (agregat.aggregates.iter()).filter(|a| a.alias.as_ref() == Some(alias));
        let (compte, None) = (du_nom.next()?, du_nom.next()) else {
            return None;
        };
        match &compte.expression {
            Some(LogicalExpression::Variable(v))
                if compte.distinct && compte.function == LogicalAggregateFunction::CountNonNull =>
            {
                Some(v.as_str())
            }
            _ => None,
        }
    };
    match &rendue.expression {
        LogicalExpression::Binary {
            left,
            op: BinaryOp::Add,
            right,
        } => {
            let (a, b) = (comptee(left)?, comptee(right)?);
            (a != b).then(|| vec![a, b])
        }
        seule => Some(vec![comptee(seule)?]),
    }
}

/// `(groupe)-[:T]->(voisin)` ou l'inverse, une seule relation, le voisin sous une étiquette ou
/// aucune : rien d'autre ne restreint ce qui est compté.
fn branche<'a>(optionnel: &'a LogicalOperator, groupe: &str) -> Option<Branche<'a>> {
    let (filtree, motif) = match optionnel {
        LogicalOperator::Filter(filtre) => {
            (Some(a_l_etiquette(&filtre.predicate)?), &*filtre.input)
        }
        motif => (None, motif),
    };
    let LogicalOperator::Expand(expand) = motif else {
        return None;
    };
    let LogicalOperator::NodeScan(scan) = expand.input.as_ref() else {
        return None;
    };
    let sortante = expand.from_variable == groupe;
    let voisin = if sortante {
        &expand.to_variable
    } else {
        &expand.from_variable
    };
    let sens = match (expand.direction, sortante) {
        (ExpandDirection::Outgoing, true) | (ExpandDirection::Incoming, false) => {
            Direction::Outgoing
        }
        (ExpandDirection::Incoming, true) | (ExpandDirection::Outgoing, false) => {
            Direction::Incoming
        }
        (ExpandDirection::Both, _) => return None,
    };
    let depart = scan.label.as_deref();
    if !(sortante || expand.to_variable == groupe)
        || voisin == groupe
        || scan.variable != expand.from_variable
        || scan.input.is_some()
        || !expand.une_seule_relation()
        || expand.path_alias.is_some()
        || expand.edge_types.is_empty()
        || depart.is_some() && (sortante || filtree.is_some())
        || filtree.is_some_and(|(variable, _)| variable != voisin)
    {
        return None;
    }
    Some(Branche {
        voisin,
        relation: expand.edge_variable.as_deref(),
        sens,
        types: expand.edge_types.clone(),
        etiquette: depart.or(filtree.map(|(_, etiquette)| etiquette)),
    })
}

/// `hasLabel(variable, 'Etiquette')`, et rien d'autre.
fn a_l_etiquette(predicat: &LogicalExpression) -> Option<(&str, &str)> {
    let LogicalExpression::FunctionCall { name, args, .. } = predicat else {
        return None;
    };
    match args.as_slice() {
        [
            LogicalExpression::Variable(variable),
            LogicalExpression::Literal(obrain_common::types::Value::String(etiquette)),
        ] if name.eq_ignore_ascii_case("hasLabel") => Some((variable, etiquette)),
        _ => None,
    }
}
