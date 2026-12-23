//! Integration tests for
//! `obrain_core::execution::operators::VariableLengthExpandOperator` against
//! the substrate backend.
//!
//! ## Why this lives in obrain-substrate and not in obrain-core
//!
//! Relocated as part of T17 Step 3 W2/Class-2 follow-up (decision
//! `b1dfe229`). `obrain-core` cannot take `obrain-substrate` as a
//! dev-dependency without creating two distinct compilation units of
//! `obrain-core` (gotcha `598dda40`). The forward direction
//! (`obrain-substrate → obrain-core`) has no cycle, so moving operator
//! tests into an integration test of `obrain-substrate` is the
//! post-T17-cutover home for the LPG-era fixtures.
//!
//! Run with:
//!
//! ```bash
//! cargo test -p obrain-substrate --test operators_variable_length_expand
//! ```

use obrain_common::types::{EdgeId, LogicalType, NodeId, Value};
use obrain_core::execution::chunk::DataChunkBuilder;
use obrain_core::execution::operators::{
    ExecutionPathMode as PathMode, Operator, OperatorError, OperatorResult, ScanOperator,
    VariableLengthExpandOperator, chemins_enumeres,
};
use obrain_core::graph::Direction;
use obrain_core::graph::GraphStore;
use obrain_core::graph::traits::GraphStoreMut;
use obrain_substrate::SubstrateStore;
use std::sync::Arc;

fn new_store() -> Arc<dyn GraphStoreMut> {
    Arc::new(SubstrateStore::open_tempfile().unwrap())
}

#[test]
fn test_variable_length_expand_chain() {
    let store = new_store();

    // Create chain: a -> b -> c -> d
    let a = store.create_node(&["Node"]);
    let b = store.create_node(&["Node"]);
    let c = store.create_node(&["Node"]);
    let d = store.create_node(&["Node"]);

    store.set_node_property(a, "name", "a".into());
    store.set_node_property(b, "name", "b".into());
    store.set_node_property(c, "name", "c".into());
    store.set_node_property(d, "name", "d".into());

    store.create_edge(a, b, "NEXT");
    store.create_edge(b, c, "NEXT");
    store.create_edge(c, d, "NEXT");

    // Create scan for all nodes
    let scan = Box::new(ScanOperator::with_label(
        Arc::clone(&store) as Arc<dyn GraphStore>,
        "Node",
    ));

    // Expand 1-3 hops from all nodes
    let mut expand = VariableLengthExpandOperator::new(
        Arc::clone(&store) as Arc<dyn GraphStore>,
        scan,
        0,
        Direction::Outgoing,
        vec!["NEXT".to_string()],
        1,
        3,
    );

    let mut results = Vec::new();
    while let Ok(Some(chunk)) = expand.next() {
        for i in 0..chunk.row_count() {
            let src = chunk.column(0).unwrap().get_node_id(i).unwrap();
            let dst = chunk.column(2).unwrap().get_node_id(i).unwrap();
            results.push((src, dst));
        }
    }

    // From 'a', we should reach b (1 hop), c (2 hops), d (3 hops)
    let a_targets: Vec<NodeId> = results
        .iter()
        .filter(|(s, _)| *s == a)
        .map(|(_, t)| *t)
        .collect();
    assert!(a_targets.contains(&b), "a should reach b");
    assert!(a_targets.contains(&c), "a should reach c");
    assert!(a_targets.contains(&d), "a should reach d");
    assert_eq!(a_targets.len(), 3, "a should reach exactly 3 nodes");
}

#[test]
fn test_variable_length_expand_min_hops() {
    let store = new_store();

    // Create chain: a -> b -> c
    let a = store.create_node(&["Node"]);
    let b = store.create_node(&["Node"]);
    let c = store.create_node(&["Node"]);

    store.create_edge(a, b, "NEXT");
    store.create_edge(b, c, "NEXT");

    let scan = Box::new(ScanOperator::with_label(
        Arc::clone(&store) as Arc<dyn GraphStore>,
        "Node",
    ));

    // Expand 2-3 hops only (skip 1 hop)
    let mut expand = VariableLengthExpandOperator::new(
        Arc::clone(&store) as Arc<dyn GraphStore>,
        scan,
        0,
        Direction::Outgoing,
        vec!["NEXT".to_string()],
        2, // min 2 hops
        3, // max 3 hops
    );

    let mut results = Vec::new();
    while let Ok(Some(chunk)) = expand.next() {
        for i in 0..chunk.row_count() {
            let src = chunk.column(0).unwrap().get_node_id(i).unwrap();
            let dst = chunk.column(2).unwrap().get_node_id(i).unwrap();
            results.push((src, dst));
        }
    }

    // From 'a', we should reach c (2 hops) but NOT b (1 hop)
    let a_targets: Vec<NodeId> = results
        .iter()
        .filter(|(s, _)| *s == a)
        .map(|(_, t)| *t)
        .collect();
    assert!(
        !a_targets.contains(&b),
        "a should NOT reach b with min_hops=2"
    );
    assert!(a_targets.contains(&c), "a should reach c");
}

#[test]
fn test_variable_length_expand_diamond() {
    let store = new_store();

    //     a
    //    / \
    //   b   c
    //    \ /
    //     d
    let a = store.create_node(&["Node"]);
    let b = store.create_node(&["Node"]);
    let c = store.create_node(&["Node"]);
    let d = store.create_node(&["Node"]);

    store.create_edge(a, b, "EDGE");
    store.create_edge(a, c, "EDGE");
    store.create_edge(b, d, "EDGE");
    store.create_edge(c, d, "EDGE");

    let scan = Box::new(ScanOperator::with_label(
        Arc::clone(&store) as Arc<dyn GraphStore>,
        "Node",
    ));
    let mut expand = VariableLengthExpandOperator::new(
        Arc::clone(&store) as Arc<dyn GraphStore>,
        scan,
        0,
        Direction::Outgoing,
        vec![],
        1,
        2,
    );

    let mut results = Vec::new();
    while let Ok(Some(chunk)) = expand.next() {
        for i in 0..chunk.row_count() {
            let src = chunk.column(0).unwrap().get_node_id(i).unwrap();
            let dst = chunk.column(2).unwrap().get_node_id(i).unwrap();
            results.push((src, dst));
        }
    }

    // From 'a': b (1 hop), c (1 hop), d (2 hops via b), d (2 hops via c)
    let a_targets: Vec<NodeId> = results
        .iter()
        .filter(|(s, _)| *s == a)
        .map(|(_, t)| *t)
        .collect();
    assert!(a_targets.contains(&b));
    assert!(a_targets.contains(&c));
    assert!(a_targets.contains(&d));
    // d appears twice (two paths)
    assert_eq!(a_targets.iter().filter(|&&t| t == d).count(), 2);
}

#[test]
fn test_variable_length_expand_no_matching_edges() {
    let store = new_store();

    let a = store.create_node(&["Node"]);
    let b = store.create_node(&["Node"]);
    store.create_edge(a, b, "KNOWS");

    let scan = Box::new(ScanOperator::with_label(
        Arc::clone(&store) as Arc<dyn GraphStore>,
        "Node",
    ));
    // Filter for LIKES edges (which don't exist)
    let mut expand = VariableLengthExpandOperator::new(
        Arc::clone(&store) as Arc<dyn GraphStore>,
        scan,
        0,
        Direction::Outgoing,
        vec!["LIKES".to_string()],
        1,
        3,
    );

    let result = expand.next().unwrap();
    assert!(result.is_none());
}

#[test]
fn test_variable_length_expand_single_hop() {
    let store = new_store();

    let a = store.create_node(&["Node"]);
    let b = store.create_node(&["Node"]);
    store.create_edge(a, b, "EDGE");

    let scan = Box::new(ScanOperator::with_label(
        Arc::clone(&store) as Arc<dyn GraphStore>,
        "Node",
    ));
    // Exactly 1 hop
    let mut expand = VariableLengthExpandOperator::new(
        Arc::clone(&store) as Arc<dyn GraphStore>,
        scan,
        0,
        Direction::Outgoing,
        vec![],
        1,
        1,
    );

    let mut results = Vec::new();
    while let Ok(Some(chunk)) = expand.next() {
        for i in 0..chunk.row_count() {
            let src = chunk.column(0).unwrap().get_node_id(i).unwrap();
            let dst = chunk.column(2).unwrap().get_node_id(i).unwrap();
            results.push((src, dst));
        }
    }

    // Only a -> b (1 hop)
    let a_results: Vec<_> = results.iter().filter(|(s, _)| *s == a).collect();
    assert_eq!(a_results.len(), 1);
    assert_eq!(a_results[0].1, b);
}

#[test]
fn test_variable_length_expand_with_path_length() {
    let store = new_store();

    let a = store.create_node(&["Node"]);
    let b = store.create_node(&["Node"]);
    let c = store.create_node(&["Node"]);
    store.create_edge(a, b, "EDGE");
    store.create_edge(b, c, "EDGE");

    let scan = Box::new(ScanOperator::with_label(
        Arc::clone(&store) as Arc<dyn GraphStore>,
        "Node",
    ));
    let mut expand = VariableLengthExpandOperator::new(
        Arc::clone(&store) as Arc<dyn GraphStore>,
        scan,
        0,
        Direction::Outgoing,
        vec![],
        1,
        2,
    )
    .with_path_length_output();

    let mut found_path_lengths = false;
    while let Ok(Some(chunk)) = expand.next() {
        // With path_length_output, there should be an extra column
        assert!(chunk.column_count() >= 4); // source, edge, target, path_length
        found_path_lengths = true;
    }
    assert!(found_path_lengths);
}

#[test]
fn test_variable_length_expand_reset() {
    let store = new_store();

    let a = store.create_node(&["Node"]);
    let b = store.create_node(&["Node"]);
    store.create_edge(a, b, "EDGE");

    let scan = Box::new(ScanOperator::with_label(
        Arc::clone(&store) as Arc<dyn GraphStore>,
        "Node",
    ));
    let mut expand = VariableLengthExpandOperator::new(
        Arc::clone(&store) as Arc<dyn GraphStore>,
        scan,
        0,
        Direction::Outgoing,
        vec![],
        1,
        1,
    );

    // First pass
    let mut count1 = 0;
    while let Ok(Some(chunk)) = expand.next() {
        count1 += chunk.row_count();
    }

    expand.reset();

    // Second pass
    let mut count2 = 0;
    while let Ok(Some(chunk)) = expand.next() {
        count2 += chunk.row_count();
    }

    assert_eq!(count1, count2);
}

#[test]
fn test_variable_length_expand_name() {
    let store = new_store();
    let scan = Box::new(ScanOperator::with_label(
        Arc::clone(&store) as Arc<dyn GraphStore>,
        "Node",
    ));
    let expand = VariableLengthExpandOperator::new(
        Arc::clone(&store) as Arc<dyn GraphStore>,
        scan,
        0,
        Direction::Outgoing,
        vec![],
        1,
        3,
    );
    assert_eq!(expand.name(), "VariableLengthExpand");
}

#[test]
fn test_variable_length_expand_empty_input() {
    let store = new_store();
    let scan = Box::new(ScanOperator::with_label(
        Arc::clone(&store) as Arc<dyn GraphStore>,
        "Nonexistent",
    ));
    let mut expand = VariableLengthExpandOperator::new(
        Arc::clone(&store) as Arc<dyn GraphStore>,
        scan,
        0,
        Direction::Outgoing,
        vec![],
        1,
        3,
    );

    let result = expand.next().unwrap();
    assert!(result.is_none());
}

#[test]
fn test_variable_length_expand_with_chunk_capacity() {
    let store = new_store();

    // Create a star graph: center -> 5 outer nodes
    let center = store.create_node(&["Node"]);
    for _ in 0..5 {
        let outer = store.create_node(&["Node"]);
        store.create_edge(center, outer, "EDGE");
    }

    let scan = Box::new(ScanOperator::with_label(
        Arc::clone(&store) as Arc<dyn GraphStore>,
        "Node",
    ));
    let mut expand = VariableLengthExpandOperator::new(
        Arc::clone(&store) as Arc<dyn GraphStore>,
        scan,
        0,
        Direction::Outgoing,
        vec![],
        1,
        1,
    )
    .with_chunk_capacity(2);

    let mut total = 0;
    let mut chunk_count = 0;
    while let Ok(Some(chunk)) = expand.next() {
        chunk_count += 1;
        total += chunk.row_count();
    }

    assert_eq!(total, 5);
    assert!(chunk_count >= 2);
}

#[test]
fn test_trail_mode_no_repeated_edges() {
    let store = new_store();

    // Create cycle: a -> b -> a (same edge types)
    let a = store.create_node(&["Node"]);
    let b = store.create_node(&["Node"]);
    store.create_edge(a, b, "EDGE");
    store.create_edge(b, a, "EDGE");

    let scan = Box::new(ScanOperator::with_label(
        Arc::clone(&store) as Arc<dyn GraphStore>,
        "Node",
    ));
    let mut expand = VariableLengthExpandOperator::new(
        Arc::clone(&store) as Arc<dyn GraphStore>,
        scan,
        0,
        Direction::Outgoing,
        vec![],
        1,
        4,
    )
    .with_path_mode(PathMode::Trail);

    let mut results = Vec::new();
    while let Ok(Some(chunk)) = expand.next() {
        for i in 0..chunk.row_count() {
            let src = chunk.column(0).unwrap().get_node_id(i).unwrap();
            let dst = chunk.column(2).unwrap().get_node_id(i).unwrap();
            results.push((src, dst));
        }
    }

    // From 'a': Trail allows a->b (1 hop) and a->b->a (2 hops, different edges)
    // but NOT a->b->a->b (3 hops, would reuse the a->b edge)
    let a_results: Vec<_> = results.iter().filter(|(s, _)| *s == a).collect();
    assert_eq!(a_results.len(), 2, "Trail from a: a->b and a->b->a only");
}

#[test]
fn test_acyclic_mode_no_repeated_nodes() {
    let store = new_store();

    // Create cycle: a -> b -> a
    let a = store.create_node(&["Node"]);
    let b = store.create_node(&["Node"]);
    store.create_edge(a, b, "EDGE");
    store.create_edge(b, a, "EDGE");

    let scan = Box::new(ScanOperator::with_label(
        Arc::clone(&store) as Arc<dyn GraphStore>,
        "Node",
    ));
    let mut expand = VariableLengthExpandOperator::new(
        Arc::clone(&store) as Arc<dyn GraphStore>,
        scan,
        0,
        Direction::Outgoing,
        vec![],
        1,
        4,
    )
    .with_path_mode(PathMode::Acyclic);

    let mut results = Vec::new();
    while let Ok(Some(chunk)) = expand.next() {
        for i in 0..chunk.row_count() {
            let src = chunk.column(0).unwrap().get_node_id(i).unwrap();
            let dst = chunk.column(2).unwrap().get_node_id(i).unwrap();
            results.push((src, dst));
        }
    }

    // From 'a': Acyclic allows a->b only (cannot revisit a)
    let a_results: Vec<_> = results.iter().filter(|(s, _)| *s == a).collect();
    assert_eq!(a_results.len(), 1, "Acyclic from a: only a->b");
    assert_eq!(a_results[0].1, b);
}

/// `*0..n` : le chemin de longueur 0 existe (obrain-db/obrain#189). Depuis
/// `a` de degré 2 (`a -> b`, `a -> c`), `*0..1` rend trois chemins : `a`
/// lui-même (longueur 0, arête NULL, `nodes = [a]`, `edges = []`), puis `b`
/// et `c`. `*0..0` rend exactement `a`. Les modes Trail et Acyclic aussi :
/// un chemin vide ne répète rien.
#[test]
fn test_zero_hop_path_is_emitted() {
    let store = new_store();
    let a = store.create_node(&["Start"]);
    let b = store.create_node(&["Node"]);
    let c = store.create_node(&["Node"]);
    store.create_edge(a, b, "NEXT");
    store.create_edge(a, c, "NEXT");

    let collect = |min: u32, max: u32, mode: PathMode| {
        let scan = Box::new(ScanOperator::with_label(
            Arc::clone(&store) as Arc<dyn GraphStore>,
            "Start",
        ));
        let mut expand = VariableLengthExpandOperator::new(
            Arc::clone(&store) as Arc<dyn GraphStore>,
            scan,
            0,
            Direction::Outgoing,
            vec!["NEXT".to_string()],
            min,
            max,
        )
        .with_path_mode(mode)
        .with_path_length_output()
        .with_path_detail_output();
        // Schéma : [source, edge, target, path_length, path_nodes, path_edges, path]
        let mut rows = Vec::new();
        while let Ok(Some(chunk)) = expand.next() {
            for i in 0..chunk.row_count() {
                let edge = chunk.column(1).unwrap().get_edge_id(i);
                let target = chunk.column(2).unwrap().get_node_id(i).unwrap();
                let length = chunk.column(3).unwrap().get_value(i);
                let nodes = chunk.column(4).unwrap().get_value(i);
                let edges = chunk.column(5).unwrap().get_value(i);
                rows.push((edge, target, length, nodes, edges));
            }
        }
        rows
    };

    for mode in [PathMode::Walk, PathMode::Trail, PathMode::Acyclic] {
        let rows = collect(0, 1, mode);
        assert_eq!(rows.len(), 3, "*0..1 en {mode:?} : a lui-même, b, c");
        let zero: Vec<_> = rows.iter().filter(|r| r.1 == a).collect();
        assert_eq!(
            zero.len(),
            1,
            "exactement un chemin de longueur 0 ({mode:?})"
        );
        let (edge, _, length, nodes, edges) = zero[0];
        assert!(edge.is_none(), "l'arête du chemin vide est NULL ({mode:?})");
        assert!(
            matches!(length, Some(Value::Int64(0))),
            "length = 0 ({mode:?}) : {length:?}"
        );
        match nodes {
            Some(Value::List(items)) => assert_eq!(
                items.as_ref(),
                &[Value::Int64(a.0 as i64)],
                "nodes(p) = [a] ({mode:?})"
            ),
            autre => panic!("nodes(p) doit être une liste ({mode:?}) : {autre:?}"),
        }
        match edges {
            Some(Value::List(items)) => {
                assert!(items.is_empty(), "relationships(p) = [] ({mode:?})");
            }
            autre => panic!("relationships(p) doit être une liste ({mode:?}) : {autre:?}"),
        }
        let mut reached: Vec<NodeId> = rows.iter().filter(|r| r.1 != a).map(|r| r.1).collect();
        reached.sort();
        let mut attendu = vec![b, c];
        attendu.sort();
        assert_eq!(
            reached, attendu,
            "les voisins à 1 saut restent là ({mode:?})"
        );
    }

    let rows = collect(0, 0, PathMode::Walk);
    assert_eq!(rows.len(), 1, "*0..0 rend exactement le nœud lui-même");
    assert_eq!(rows[0].1, a);

    let rows = collect(1, 1, PathMode::Walk);
    assert_eq!(
        rows.len(),
        2,
        "*1..1 : pas de chemin vide quand min_hops = 1"
    );
}

// ---------------------------------------------------------------------------
// Sans borne haute, et au fur et à mesure (obrain#535)
// ---------------------------------------------------------------------------

/// Rend un lot de couples (source, cible).
struct Couples(Vec<(NodeId, NodeId)>, bool);

impl Operator for Couples {
    fn next(&mut self) -> OperatorResult {
        if std::mem::replace(&mut self.1, true) {
            return Ok(None);
        }
        let schema = [LogicalType::Node, LogicalType::Node];
        let mut builder = DataChunkBuilder::with_capacity(&schema, self.0.len());
        for (source, cible) in &self.0 {
            builder.column_mut(0).unwrap().push_node_id(*source);
            builder.column_mut(1).unwrap().push_node_id(*cible);
            builder.advance_row();
        }
        Ok(Some(builder.finish()))
    }

    fn reset(&mut self) {
        self.1 = false;
    }

    fn name(&self) -> &'static str {
        "Couples"
    }
}

/// L'expansion sortante, sans filtre de type, depuis la source de chaque couple.
fn depuis(
    store: &Arc<dyn GraphStoreMut>,
    couples: Vec<(NodeId, NodeId)>,
    (min, max): (u32, u32),
    direction: Direction,
) -> VariableLengthExpandOperator {
    VariableLengthExpandOperator::new(
        Arc::clone(store) as Arc<dyn GraphStore>,
        Box::new(Couples(couples, false)),
        0,
        direction,
        Vec::new(),
        min,
        max,
    )
}

/// Un chemin rendu : la source de sa ligne, ses nœuds et ses relations.
type Chemin = (NodeId, Vec<NodeId>, Vec<EdgeId>);

/// Les chemins que rend `op`, triés. Colonnes : source, cible, relation, arrivée, longueur,
/// nœuds, relations, chemin.
fn chemins(mut op: VariableLengthExpandOperator) -> Result<Vec<Chemin>, OperatorError> {
    let entiers = |valeur: Option<Value>| -> Vec<u64> {
        let Some(Value::List(liste)) = valeur else {
            panic!("pas une liste : {valeur:?}");
        };
        (liste.iter())
            .map(|v| v.as_int64().unwrap() as u64)
            .collect()
    };
    let mut chemins = Vec::new();
    while let Some(lot) = op.next()? {
        for i in 0..lot.row_count() {
            let noeud = |c: usize| lot.column(c).unwrap().get_node_id(i).unwrap();
            let noeuds: Vec<NodeId> = entiers(lot.column(5).unwrap().get_value(i))
                .into_iter()
                .map(NodeId)
                .collect();
            let aretes: Vec<EdgeId> = entiers(lot.column(6).unwrap().get_value(i))
                .into_iter()
                .map(EdgeId)
                .collect();
            assert_eq!(noeuds.first(), Some(&noeud(0)));
            assert_eq!(noeuds.last(), Some(&noeud(3)));
            assert_eq!(
                lot.column(2).unwrap().get_edge_id(i),
                aretes.last().copied()
            );
            chemins.push((noeud(0), noeuds, aretes));
        }
    }
    chemins.sort();
    Ok(chemins)
}

/// Le chemin (`noeuds`, `aretes`) respecte-t-il `mode` ?
fn permis(mode: PathMode, noeuds: &[NodeId], aretes: &[EdgeId]) -> bool {
    fn distincts<T: Ord + Copy>(v: &[T]) -> bool {
        let uniques: std::collections::BTreeSet<T> = v.iter().copied().collect();
        uniques.len() == v.len()
    }
    match mode {
        PathMode::Walk => true,
        PathMode::Trail => distincts(aretes),
        PathMode::Acyclic => distincts(noeuds),
        PathMode::Simple => {
            let cycle = noeuds.len() > 1 && noeuds.first() == noeuds.last();
            distincts(&noeuds[usize::from(cycle)..])
        }
    }
}

/// Tous les chemins de `source`, cherchés sans astuce : on prolonge, puis on vérifie tout le
/// chemin. Un chemin refusé ne se prolonge pas.
fn sans_astuce(
    aretes: &[(NodeId, NodeId, EdgeId)],
    source: NodeId,
    (min, max): (u32, u32),
    direction: Direction,
    mode: PathMode,
) -> Vec<Chemin> {
    let mut trouves = Vec::new();
    let mut courants = vec![(vec![source], Vec::new())];
    let mut longueur = 0;
    while !courants.is_empty() {
        if longueur >= min {
            trouves.extend(courants.iter().map(|(n, a)| (source, n.clone(), a.clone())));
        }
        if longueur == max {
            break;
        }
        let mut suivants = Vec::new();
        for (noeuds, pris) in &courants {
            let bout = noeuds[noeuds.len() - 1];
            // Un chemin SIMPLE revenu à sa source est fini.
            if mode == PathMode::Simple && !pris.is_empty() && bout == source {
                continue;
            }
            for &(de, vers, arete) in aretes {
                let mut arrivees = Vec::new();
                if direction != Direction::Incoming && de == bout {
                    arrivees.push(vers);
                }
                // Une boucle n'est qu'une relation, dans les deux sens.
                if direction != Direction::Outgoing && vers == bout && arrivees != [de] {
                    arrivees.push(de);
                }
                for arrivee in arrivees {
                    let noeuds: Vec<NodeId> = noeuds.iter().copied().chain([arrivee]).collect();
                    let pris: Vec<EdgeId> = pris.iter().copied().chain([arete]).collect();
                    if permis(mode, &noeuds, &pris) {
                        suivants.push((noeuds, pris));
                    }
                }
            }
        }
        courants = suivants;
        longueur += 1;
    }
    trouves
}

/// Sur des graphes tirés au sort, avec boucles et relations parallèles, l'opérateur rend
/// exactement les chemins d'une énumération sans astuce : dans chaque mode, borné ou non,
/// quelle que soit la taille des lots, et guidé ou non par une cible.
#[test]
fn les_memes_chemins_qu_une_enumeration_sans_astuce() {
    let mut graine = 535_u64;
    let mut tirer = |borne: usize| {
        graine = graine
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        ((graine >> 33) as usize) % borne
    };
    let mut vus = 0;
    for tour in 0..10 {
        let store = new_store();
        let n = 3 + tirer(3);
        let noeuds: Vec<NodeId> = (0..n).map(|_| store.create_node(&["Node"])).collect();
        let aretes: Vec<_> = (0..n + 2)
            .map(|_| {
                let (de, vers) = (noeuds[tirer(n)], noeuds[tirer(n)]);
                (de, vers, store.create_edge(de, vers, "R"))
            })
            .collect();
        let capacite = [1, 3, 2048][tour % 3];
        // Deux lignes par source : la seconde reprend les chemins de la première.
        let cible = noeuds[tirer(n)];
        let couples: Vec<_> = (noeuds.iter().chain(&noeuds))
            .map(|&s| (s, cible))
            .collect();
        for direction in [Direction::Outgoing, Direction::Incoming, Direction::Both] {
            for mode in [
                PathMode::Walk,
                PathMode::Trail,
                PathMode::Simple,
                PathMode::Acyclic,
            ] {
                for bornes in [(0, 2), (1, 3), (2, 4), (1, u32::MAX), (0, u32::MAX)] {
                    // Un cycle donne une infinité de marches.
                    if mode == PathMode::Walk && bornes.1 == u32::MAX {
                        continue;
                    }
                    let operateur = || {
                        depuis(&store, couples.clone(), bornes, direction)
                            .with_path_mode(mode)
                            .with_path_length_output()
                            .with_path_detail_output()
                            .with_chunk_capacity(capacite)
                    };
                    let mut attendus: Vec<Chemin> = (couples.iter())
                        .flat_map(|(s, _)| sans_astuce(&aretes, *s, bornes, direction, mode))
                        .collect();
                    attendus.sort();
                    vus += attendus.len();
                    let cas = format!("graphe {tour}, {direction:?}, {mode:?}, {bornes:?}");
                    let mut rendus = chemins(operateur()).unwrap();
                    // Sans direction, une boucle sort deux fois du store : défaut à part (#537).
                    if direction == Direction::Both {
                        rendus.dedup();
                        attendus.dedup();
                    }
                    assert_eq!(rendus, attendus, "{cas}");
                    // Guidé : ceux qui finissent sur la cible. Sans effet dans les deux sens.
                    if direction != Direction::Both {
                        attendus.retain(|(_, noeuds, _)| noeuds.last() == Some(&cible));
                        let guides = chemins(operateur().with_target_column(1)).unwrap();
                        assert_eq!(guides, attendus, "{cas}, vers {cible:?}");
                    }
                }
            }
        }
    }
    assert!(vus > 10_000, "trop peu de chemins : {vus}");
}

/// Un graphe complet de `n` nœuds, sans boucle.
fn complet(store: &Arc<dyn GraphStoreMut>, n: usize) -> Vec<NodeId> {
    let noeuds: Vec<NodeId> = (0..n).map(|_| store.create_node(&["Node"])).collect();
    for &de in &noeuds {
        for &vers in noeuds.iter().filter(|&&vers| vers != de) {
            store.create_edge(de, vers, "R");
        }
    }
    noeuds
}

/// Douze nœuds tous reliés ont plus de chemins qu'on n'en peut énumérer : en demander dix
/// n'en énumère pas davantage.
#[test]
fn une_lecture_partielle_n_enumere_pas_tout() {
    let store = new_store();
    let noeuds = complet(&store, 12);
    for mode in [PathMode::Walk, PathMode::Trail] {
        let mut op = depuis(
            &store,
            vec![(noeuds[0], noeuds[1])],
            (1, u32::MAX),
            Direction::Outgoing,
        )
        .with_path_mode(mode)
        .with_chunk_capacity(10);
        let avant = chemins_enumeres();
        assert_eq!(op.next().unwrap().unwrap().row_count(), 10);
        assert_eq!(chemins_enumeres() - avant, 10, "{mode:?}");
    }
}

#[test]
fn trop_de_chemins_est_une_erreur_pas_un_resultat_tronque() {
    let store = new_store();
    let noeuds = complet(&store, 6);
    let operateur = |limite| {
        depuis(
            &store,
            vec![(noeuds[0], noeuds[1])],
            (1, u32::MAX),
            Direction::Outgoing,
        )
        .with_path_mode(PathMode::Trail)
        .with_path_length_output()
        .with_path_detail_output()
        .with_path_limit(limite)
    };
    let erreur = chemins(operateur(1_000)).unwrap_err().to_string();
    assert!(erreur.contains("plus de 1000 chemins"), "{erreur}");
    assert!(erreur.contains("OBRAIN_MAX_CHEMINS"), "{erreur}");
    // Sans tenir compte des détails, la limite est la même.
    let mut nu = depuis(
        &store,
        vec![(noeuds[0], noeuds[1])],
        (1, u32::MAX),
        Direction::Outgoing,
    )
    .with_path_limit(5_000);
    let mut lignes = 0;
    let erreur = loop {
        match nu.next() {
            Ok(lot) => lignes += lot.expect("une marche ne finit jamais").row_count(),
            Err(erreur) => break erreur.to_string(),
        }
    };
    assert!(erreur.contains("plus de 5000 chemins"), "{erreur}");
    assert!(lignes < 5_000, "{lignes} lignes rendues avant l'erreur");
}

/// Un chemin de vingt mille relations : ni la pile ni la borne ne l'arrêtent.
#[test]
fn un_chemin_tres_long_va_au_bout() {
    const N: usize = 20_000;
    let store = new_store();
    let noeuds: Vec<NodeId> = (0..=N).map(|_| store.create_node(&["Node"])).collect();
    for bout in noeuds.windows(2) {
        store.create_edge(bout[0], bout[1], "NEXT");
    }
    let couple = vec![(noeuds[0], noeuds[N])];
    for mode in [PathMode::Walk, PathMode::Trail] {
        let mut op =
            depuis(&store, couple.clone(), (1, u32::MAX), Direction::Outgoing).with_path_mode(mode);
        let mut lignes = 0;
        while let Some(lot) = op.next().unwrap() {
            lignes += lot.row_count();
        }
        assert_eq!(lignes, N, "{mode:?}");
    }
    let op = depuis(&store, couple, (1, u32::MAX), Direction::Outgoing)
        .with_path_mode(PathMode::Trail)
        .with_path_length_output()
        .with_path_detail_output()
        .with_target_column(1);
    let rendus = chemins(op).unwrap();
    assert_eq!(rendus.len(), 1);
    assert_eq!(rendus[0].1, noeuds);
}
