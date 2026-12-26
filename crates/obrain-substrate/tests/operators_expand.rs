//! Integration tests for `obrain_core::execution::operators::ExpandOperator`
//! against the substrate backend.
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
//! cargo test -p obrain-substrate --test operators_expand
//! ```

use obrain_common::types::{EdgeId, LogicalType, NodeId, Value};
use obrain_core::execution::DataChunk;
use obrain_core::execution::operators::{
    ExpandOperator, Operator, OperatorResult, ScanOperator, relations_lues,
};
use obrain_core::graph::Direction;
use obrain_core::graph::GraphStore;
use obrain_core::graph::traits::GraphStoreMut;
use obrain_substrate::SubstrateStore;
use std::sync::Arc;

/// Creates a new `SubstrateStore` wrapped in an `Arc` and returns both the
/// `GraphStoreMut` handle (for mutation) and a `GraphStore` trait-object
/// handle (for operators).
fn test_store() -> (Arc<dyn GraphStoreMut>, Arc<dyn GraphStore>) {
    let store: Arc<dyn GraphStoreMut> = Arc::new(SubstrateStore::open_tempfile().unwrap());
    let dyn_store: Arc<dyn GraphStore> = Arc::clone(&store) as Arc<dyn GraphStore>;
    (store, dyn_store)
}

#[test]
fn test_expand_outgoing() {
    let (store, dyn_store) = test_store();

    // Create nodes
    let alix = store.create_node(&["Person"]);
    let gus = store.create_node(&["Person"]);
    let vincent = store.create_node(&["Person"]);

    // Create edges: Alix -> Gus, Alix -> Vincent
    store.create_edge(alix, gus, "KNOWS");
    store.create_edge(alix, vincent, "KNOWS");

    // Scan Alix only
    let scan = Box::new(ScanOperator::with_label(Arc::clone(&dyn_store), "Person"));

    let mut expand = ExpandOperator::new(
        Arc::clone(&dyn_store),
        scan,
        0, // source column
        Direction::Outgoing,
        vec![],
    );

    // Collect all results
    let mut results = Vec::new();
    while let Ok(Some(chunk)) = expand.next() {
        for i in 0..chunk.row_count() {
            let src = chunk.column(0).unwrap().get_node_id(i).unwrap();
            let edge = chunk.column(1).unwrap().get_edge_id(i).unwrap();
            let dst = chunk.column(2).unwrap().get_node_id(i).unwrap();
            results.push((src, edge, dst));
        }
    }

    // Alix -> Gus, Alix -> Vincent
    assert_eq!(results.len(), 2);

    // All source nodes should be Alix
    for (src, _, _) in &results {
        assert_eq!(*src, alix);
    }

    // Target nodes should be Gus and Vincent
    let targets: Vec<NodeId> = results.iter().map(|(_, _, dst)| *dst).collect();
    assert!(targets.contains(&gus));
    assert!(targets.contains(&vincent));
}

#[test]
fn test_expand_with_edge_type_filter() {
    let (store, dyn_store) = test_store();

    let alix = store.create_node(&["Person"]);
    let gus = store.create_node(&["Person"]);
    let company = store.create_node(&["Company"]);

    store.create_edge(alix, gus, "KNOWS");
    store.create_edge(alix, company, "WORKS_AT");

    let scan = Box::new(ScanOperator::with_label(Arc::clone(&dyn_store), "Person"));

    let mut expand = ExpandOperator::new(
        Arc::clone(&dyn_store),
        scan,
        0,
        Direction::Outgoing,
        vec!["KNOWS".to_string()],
    );

    let mut results = Vec::new();
    while let Ok(Some(chunk)) = expand.next() {
        for i in 0..chunk.row_count() {
            let dst = chunk.column(2).unwrap().get_node_id(i).unwrap();
            results.push(dst);
        }
    }

    // Only KNOWS edges should be followed
    assert_eq!(results.len(), 1);
    assert_eq!(results[0], gus);
}

#[test]
fn test_expand_incoming() {
    let (store, dyn_store) = test_store();

    let alix = store.create_node(&["Person"]);
    let gus = store.create_node(&["Person"]);

    store.create_edge(alix, gus, "KNOWS");

    // Scan Gus
    let scan = Box::new(ScanOperator::with_label(Arc::clone(&dyn_store), "Person"));

    let mut expand =
        ExpandOperator::new(Arc::clone(&dyn_store), scan, 0, Direction::Incoming, vec![]);

    let mut results = Vec::new();
    while let Ok(Some(chunk)) = expand.next() {
        for i in 0..chunk.row_count() {
            let src = chunk.column(0).unwrap().get_node_id(i).unwrap();
            let dst = chunk.column(2).unwrap().get_node_id(i).unwrap();
            results.push((src, dst));
        }
    }

    // Gus <- Alix (Gus's incoming edge from Alix)
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].0, gus); // source in the expand is Gus
    assert_eq!(results[0].1, alix); // target is Alix (who points to Gus)
}

#[test]
fn test_expand_no_edges() {
    let (store, dyn_store) = test_store();

    store.create_node(&["Person"]);

    let scan = Box::new(ScanOperator::with_label(Arc::clone(&dyn_store), "Person"));

    let mut expand =
        ExpandOperator::new(Arc::clone(&dyn_store), scan, 0, Direction::Outgoing, vec![]);

    let result = expand.next().unwrap();
    assert!(result.is_none());
}

#[test]
fn test_expand_reset() {
    let (store, dyn_store) = test_store();

    let a = store.create_node(&["Person"]);
    let b = store.create_node(&["Person"]);
    store.create_edge(a, b, "KNOWS");

    let scan = Box::new(ScanOperator::with_label(Arc::clone(&dyn_store), "Person"));
    let mut expand =
        ExpandOperator::new(Arc::clone(&dyn_store), scan, 0, Direction::Outgoing, vec![]);

    // First pass
    let mut count1 = 0;
    while let Ok(Some(chunk)) = expand.next() {
        count1 += chunk.row_count();
    }

    // Reset and run again
    expand.reset();
    let mut count2 = 0;
    while let Ok(Some(chunk)) = expand.next() {
        count2 += chunk.row_count();
    }

    assert_eq!(count1, count2);
    assert_eq!(count1, 1);
}

#[test]
fn test_expand_name() {
    let (_store, dyn_store) = test_store();
    let scan = Box::new(ScanOperator::with_label(Arc::clone(&dyn_store), "Person"));
    let expand = ExpandOperator::new(Arc::clone(&dyn_store), scan, 0, Direction::Outgoing, vec![]);
    assert_eq!(expand.name(), "Expand");
}

#[test]
fn test_expand_with_chunk_capacity() {
    let (store, dyn_store) = test_store();

    let a = store.create_node(&["Person"]);
    for _ in 0..5 {
        let b = store.create_node(&["Person"]);
        store.create_edge(a, b, "KNOWS");
    }

    let scan = Box::new(ScanOperator::with_label(Arc::clone(&dyn_store), "Person"));
    let mut expand =
        ExpandOperator::new(Arc::clone(&dyn_store), scan, 0, Direction::Outgoing, vec![])
            .with_chunk_capacity(2);

    // With capacity 2 and 5 edges from node a, we should get multiple chunks
    let mut total = 0;
    let mut chunk_count = 0;
    while let Ok(Some(chunk)) = expand.next() {
        chunk_count += 1;
        total += chunk.row_count();
    }

    assert_eq!(total, 5);
    assert!(
        chunk_count >= 2,
        "Expected multiple chunks with small capacity"
    );
}

#[test]
fn test_expand_edge_type_case_insensitive() {
    let (store, dyn_store) = test_store();

    let a = store.create_node(&["Person"]);
    let b = store.create_node(&["Person"]);
    store.create_edge(a, b, "KNOWS");

    let scan = Box::new(ScanOperator::with_label(Arc::clone(&dyn_store), "Person"));
    let mut expand = ExpandOperator::new(
        Arc::clone(&dyn_store),
        scan,
        0,
        Direction::Outgoing,
        vec!["knows".to_string()], // lowercase
    );

    let mut count = 0;
    while let Ok(Some(chunk)) = expand.next() {
        count += chunk.row_count();
    }

    // Should match case-insensitively
    assert_eq!(count, 1);
}

#[test]
fn test_expand_multiple_source_nodes() {
    let (store, dyn_store) = test_store();

    let a = store.create_node(&["Person"]);
    let b = store.create_node(&["Person"]);
    let c = store.create_node(&["Person"]);

    store.create_edge(a, c, "KNOWS");
    store.create_edge(b, c, "KNOWS");

    let scan = Box::new(ScanOperator::with_label(Arc::clone(&dyn_store), "Person"));
    let mut expand =
        ExpandOperator::new(Arc::clone(&dyn_store), scan, 0, Direction::Outgoing, vec![]);

    let mut results = Vec::new();
    while let Ok(Some(chunk)) = expand.next() {
        for i in 0..chunk.row_count() {
            let src = chunk.column(0).unwrap().get_node_id(i).unwrap();
            let dst = chunk.column(2).unwrap().get_node_id(i).unwrap();
            results.push((src, dst));
        }
    }

    // Both a->c and b->c
    assert_eq!(results.len(), 2);
}

#[test]
fn test_expand_empty_input() {
    let (_store, dyn_store) = test_store();

    // No nodes with this label
    let scan = Box::new(ScanOperator::with_label(
        Arc::clone(&dyn_store),
        "Nonexistent",
    ));
    let mut expand =
        ExpandOperator::new(Arc::clone(&dyn_store), scan, 0, Direction::Outgoing, vec![]);

    let result = expand.next().unwrap();
    assert!(result.is_none());
}

/// Des lignes `(source, cible)`, toutes deux déjà liées, ou NULL.
struct Paires(Vec<[Option<NodeId>; 2]>);

impl Operator for Paires {
    fn next(&mut self) -> OperatorResult {
        if self.0.is_empty() {
            return Ok(None);
        }
        let mut lot = DataChunk::with_capacity(&[LogicalType::Node, LogicalType::Node], 2048);
        for paire in &self.0 {
            for (colonne, noeud) in paire.iter().enumerate() {
                let colonne = lot.column_mut(colonne).unwrap();
                match noeud {
                    Some(noeud) => colonne.push_node_id(*noeud),
                    None => colonne.push_value(Value::Null),
                }
            }
        }
        lot.set_count(self.0.len());
        self.0.clear();
        Ok(Some(lot))
    }

    fn reset(&mut self) {}

    fn name(&self) -> &'static str {
        "Paires"
    }
}

/// Les relations que rend l'expansion de ces lignes, et combien elle en a lu.
fn expansion(
    store: &Arc<dyn GraphStore>,
    paires: Vec<[Option<NodeId>; 2]>,
    (direction, types): (Direction, &[&str]),
    vers_la_cible: bool,
) -> (Vec<[u64; 3]>, u64) {
    let types = types.iter().map(ToString::to_string).collect();
    let entree = Box::new(Paires(paires));
    let mut expansion = ExpandOperator::new(Arc::clone(store), entree, 0, direction, types);
    if vers_la_cible {
        expansion = expansion.with_target_column(1);
    }
    let avant = relations_lues();
    let mut rendues = Vec::new();
    while let Some(lot) = expansion.next().unwrap() {
        for ligne in 0..lot.row_count() {
            let noeud = |colonne| lot.column(colonne).unwrap().get_node_id(ligne);
            let relation: EdgeId = lot.column(2).unwrap().get_edge_id(ligne).unwrap();
            let (source, arrivee) = (noeud(0).unwrap(), noeud(3).unwrap());
            // Sans cible, l'expansion rend tous les voisins : on garde celui de la ligne.
            if noeud(1) == Some(arrivee) {
                rendues.push([source.0, relation.0, arrivee.0]);
            }
        }
    }
    rendues.sort_unstable();
    (rendues, relations_lues() - avant)
}

/// Une fonction appelée de partout, et le seul fichier qui la contient : ce fichier se cherche une
/// fois, pas à chaque appel. Une requête qui écrit relit, elle, à chaque ligne.
#[test]
fn un_moyeu_ne_se_relit_pas_a_chaque_ligne() {
    let (store, dyn_store) = test_store();
    let [fichier, moyeu, voisin] = [(); 3].map(|()| store.create_node(&["N"]));
    store.create_edge(fichier, moyeu, "CONTAINS");
    store.create_edge(fichier, voisin, "CONTAINS");
    for _ in 0..500 {
        let appelant = store.create_node(&["N"]);
        store.create_edge(appelant, moyeu, "CALLS");
    }
    let sources = || (0..400).map(|i| [Some(if i % 4 == 0 { voisin } else { moyeu }), None]);
    let jouer = |lecture_seule: bool, types: &[&str]| {
        let types = types.iter().map(ToString::to_string).collect();
        let entree = Box::new(Paires(sources().collect()));
        let store = Arc::clone(&dyn_store);
        let mut expansion = ExpandOperator::new(store, entree, 0, Direction::Incoming, types)
            .with_read_only(lecture_seule);
        let (avant, mut rendues) = (relations_lues(), Vec::new());
        while let Some(lot) = expansion.next().unwrap() {
            for ligne in 0..lot.row_count() {
                let noeud = |colonne| lot.column(colonne).unwrap().get_node_id(ligne);
                let relation = lot.column(2).unwrap().get_edge_id(ligne);
                rendues.push((noeud(0), relation, noeud(3)));
            }
        }
        (rendues, relations_lues() - avant)
    };
    let (attendues, relues) = jouer(false, &["CONTAINS"]);
    let (rendues, lues) = jouer(true, &["contains"]);
    assert_eq!(attendues.len(), 400);
    assert_eq!(rendues, attendues);
    assert_eq!((relues, lues), (300 * 501 + 100, 501 + 100));
    // Tout y passe : le garder ne ferait rien gagner.
    let (toutes, lues) = jouer(true, &[]);
    assert_eq!((toutes.len(), lues), (300 * 501 + 100, 300 * 501 + 100));
}

/// Une expansion qui lit beaucoup sans rien rendre s'arrête quand on le lui demande.
#[test]
fn une_expansion_sans_resultat_s_annule() {
    use obrain_common::utils::cancel::{CancelToken, scope_en_vigueur};
    /// Annule la requête en rendant ses lignes : l'expansion est déjà entrée dans sa boucle.
    struct Annule(CancelToken, Paires);
    impl Operator for Annule {
        fn next(&mut self) -> OperatorResult {
            self.0.cancel();
            self.1.next()
        }
        fn reset(&mut self) {}
        fn name(&self) -> &'static str {
            "Annule"
        }
    }
    let (store, dyn_store) = test_store();
    let seul = store.create_node(&["N"]);
    let jeton = CancelToken::new();
    let entree = Annule(jeton.clone(), Paires(vec![[Some(seul), None]; 2_000]));
    let types = vec!["R".to_string()];
    let mut expansion =
        ExpandOperator::new(dyn_store, Box::new(entree), 0, Direction::Incoming, types);
    let lu = scope_en_vigueur(&jeton, || expansion.next());
    assert!(lu.is_err(), "{lu:?}");
}

/// Vers une cible déjà liée, l'expansion rend les relations que garderait le filtre, d'où qu'elle
/// les lise : boucles et relations parallèles comprises.
#[test]
fn vers_une_cible_liee_les_memes_relations() {
    let (store, dyn_store) = test_store();
    let noeuds: Vec<NodeId> = (0..5).map(|_| store.create_node(&["N"])).collect();
    for (de, vers, genre) in [
        (0, 1, "R"),
        (0, 1, "R"),
        (1, 0, "S"),
        (0, 0, "R"),
        (0, 2, "S"),
        (0, 3, "R"),
        (3, 3, "S"),
        (3, 0, "R"),
        (2, 1, "R"),
        (4, 0, "R"),
        (4, 0, "S"),
    ] {
        store.create_edge(noeuds[de], noeuds[vers], genre);
    }
    let toutes: Vec<[Option<NodeId>; 2]> = (noeuds.iter())
        .flat_map(|a| noeuds.iter().map(|b| [Some(*a), Some(*b)]))
        .collect();
    let mut avec_une_boucle = 0;
    for direction in [
        Direction::Outgoing,
        Direction::Incoming,
        Direction::Both,
        Direction::Undirected,
    ] {
        for types in [&[][..], &["R"], &["r", "S"], &["ABSENT"]] {
            let (attendues, _) = expansion(&dyn_store, toutes.clone(), (direction, types), false);
            let (rendues, _) = expansion(&dyn_store, toutes.clone(), (direction, types), true);
            assert_eq!(rendues, attendues, "{direction:?} {types:?}");
            avec_une_boucle += rendues.iter().filter(|r| r[0] == r[2]).count();
        }
    }
    assert!(avec_une_boucle > 0);
    // Une cible NULL, ou une source NULL, ne se relie à rien.
    let nulles = vec![[Some(noeuds[0]), None], [None, Some(noeuds[1])]];
    let sortantes = (Direction::Outgoing, &[][..]);
    assert_eq!(expansion(&dyn_store, nulles, sortantes, true), (vec![], 0));
}

/// Un nœud relié à tout ne se lit pas s'il en rejoint un qui l'est à peu.
#[test]
fn vers_une_cible_liee_on_lit_le_bout_qui_a_le_moins_de_relations() {
    let (store, dyn_store) = test_store();
    let moyeu = store.create_node(&["Project"]);
    let fichiers: Vec<NodeId> = (0..500).map(|_| store.create_node(&["File"])).collect();
    for fichier in &fichiers {
        store.create_edge(moyeu, *fichier, "CONTAINS");
    }
    let paires = |retourner: bool| {
        let paire = |fichier: &NodeId| {
            let [de, vers] = if retourner {
                [*fichier, moyeu]
            } else {
                [moyeu, *fichier]
            };
            [Some(de), Some(vers)]
        };
        fichiers[..10].iter().map(paire).collect::<Vec<_>>()
    };
    for (retourner, direction) in [
        (false, Direction::Outgoing),
        (true, Direction::Incoming),
        (false, Direction::Undirected),
        (true, Direction::Undirected),
    ] {
        let sens = (direction, &["CONTAINS"][..]);
        let (rendues, lues) = expansion(&dyn_store, paires(retourner), sens, true);
        assert_eq!((rendues.len(), lues), (10, 10), "{retourner} {direction:?}");
    }
    let (_, lues) = expansion(
        &dyn_store,
        paires(false),
        (Direction::Outgoing, &["CONTAINS"]),
        false,
    );
    assert_eq!(lues, 5_000, "sans cible, le moyeu se lit à chaque ligne");
}
