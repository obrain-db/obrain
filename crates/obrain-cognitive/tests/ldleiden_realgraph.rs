//! Passerelle substrate → `community::Graph` + mesure de la hiérarchie
//! d'agrégation de Leiden sur un graphe obrain RÉEL.
//!
//! Il n'existe aucun chargeur substrate → `Graph` dans le dépôt (le test
//! `ldleiden_substrate_wiring.rs` ne fabrique que des `NodeRecord`
//! synthétiques). Ce fichier fournit :
//!
//! * [`load_substrate_graph`] — la passerelle : ouvre un répertoire substrate
//!   en LECTURE SEULE, énumère les arêtes vivantes, renvoie `(n, edges)`.
//! * [`realgraph_hierarchy_report`] — la mesure : nœuds, arêtes, `depth()`,
//!   communautés par niveau, et la distribution des tailles de communautés
//!   (min / médiane / max / top-10) à chaque niveau, pour trancher « le
//!   graphe a-t-il des échelles exploitables, ou est-il homogène ? ».
//!
//! ## Désignation de la base (jamais devinée)
//!
//! Par défaut la cible se SAUTE. Elle ne s'active que si l'environnement
//! désigne une base :
//!
//! * `OBRAIN_REALGRAPH_DB` — le graphe principal à mesurer ;
//! * `OBRAIN_REALGRAPH_DB_SMALL` — un petit graphe de validation (sans arête
//!   de préférence, pour prouver que la passerelle ne panique pas).
//!
//! Usage :
//! ```text
//! OBRAIN_REALGRAPH_DB_SMALL=/…/chantiers-harness.obrain \
//! OBRAIN_REALGRAPH_DB=/…/base.obrain \
//! cargo test -p obrain-cognitive --features "community substrate" \
//!   --test ldleiden_realgraph -- --nocapture
//! ```

#![cfg(all(feature = "community", feature = "substrate"))]

use std::collections::HashMap;
use std::path::Path;
use std::time::Instant;

use obrain_cognitive::community::{Graph, LeidenConfig, leiden_batch_hierarchical};
use obrain_core::graph::GraphStore;
use obrain_substrate::{EdgeRecord, SubstrateStore};

/// Résultat de la passerelle : `n` nœuds (ids `0..n`, le slot 0 étant le
/// sentinelle réservé du substrate) et les arêtes `(u, v, poids)`.
pub struct SubstrateGraph {
    /// Nombre de nœuds : ids `0..n`, les ids vivants étant `1..n`.
    pub n: u32,
    /// Arêtes `(u, v, poids)` — chaque arc `src → dst` est émis une fois.
    pub edges: Vec<(u32, u32, f64)>,
}

/// Charge un répertoire substrate en liste d'arêtes, en lecture seule.
///
/// * `n` = `slot_high_water()` (le `next_node_id` du dictionnaire) : les ids
///   de nœuds vivants sont `1..n` ; le slot 0 est le sentinelle du substrate
///   et apparaît comme un nœud isolé (inoffensif pour Leiden).
/// * Chaque arc vivant `src → dst` est émis une fois avec poids 1.0 ; le
///   `Graph` de la couche communauté le traite comme non orienté (et somme
///   les paires réciproques, s'il y en a).
/// * Un graphe sans arête renvoie `n` et une liste vide — pas de panique.
pub fn load_substrate_graph(path: &Path) -> Result<SubstrateGraph, String> {
    let store = SubstrateStore::open_read_only(path).map_err(|e| e.to_string())?;
    load_from_store(&store)
}

/// Variante sur un store déjà ouvert (la passerelle au-dessus est le point
/// d'entrée « ouvrir un fichier » ; celle-ci évite de rouvrir quand l'appelant
/// veut aussi d'autres lectures du même store).
fn load_from_store(store: &SubstrateStore) -> Result<SubstrateGraph, String> {
    let n = store.slot_high_water();
    let mut edges = Vec::new();
    let mut skipped = 0u64;
    store
        .for_each_live_edge(|_slot, rec: &EdgeRecord| {
            let (s, d) = (rec.src, rec.dst);
            if s == 0 || d == 0 || s >= n || d >= n {
                skipped += 1;
                return;
            }
            edges.push((s, d, 1.0));
        })
        .map_err(|e| e.to_string())?;
    if skipped > 0 {
        eprintln!("  note: {skipped} arêtes écartées (extrémité 0 ou hors de 0..{n})");
    }
    Ok(SubstrateGraph { n, edges })
}

/// Distribution triée des tailles de communautés d'une partition.
fn community_sizes(partition: &[u32]) -> Vec<usize> {
    let mut counts: HashMap<u32, usize> = HashMap::new();
    for &c in partition {
        *counts.entry(c).or_default() += 1;
    }
    let mut sizes: Vec<usize> = counts.into_values().collect();
    sizes.sort_unstable();
    sizes
}

/// (min, médiane, max, top-10 décroissant) d'une distribution de tailles.
fn summarize(sizes: &[usize]) -> (usize, usize, usize, Vec<usize>) {
    if sizes.is_empty() {
        return (0, 0, 0, Vec::new());
    }
    let min = sizes[0];
    let max = sizes[sizes.len() - 1];
    let median = sizes[sizes.len() / 2];
    let top10: Vec<usize> = sizes.iter().rev().take(10).copied().collect();
    (min, median, max, top10)
}

/// Mesure et imprime le rapport complet pour un répertoire substrate.
fn report(path: &Path) -> Result<(), String> {
    let t_open = Instant::now();
    let store = SubstrateStore::open_read_only(path).map_err(|e| e.to_string())?;
    let n = store.slot_high_water();
    let live_nodes = store.all_node_ids().len();
    let open_elapsed = t_open.elapsed();

    let t_load = Instant::now();
    let g = load_from_store(&store)?;
    let load_elapsed = t_load.elapsed();

    println!("\n=== {} ===", path.display());
    println!(
        "nœuds: n_slots={} (ids 1..{}), live={}  —  ouverture {:.2?}",
        n.saturating_sub(1),
        n.saturating_sub(1),
        live_nodes,
        open_elapsed,
    );
    println!(
        "arêtes: |E_dir|={} (chargement {:.2?})",
        g.edges.len(),
        load_elapsed,
    );

    let t_graph = Instant::now();
    let graph = Graph::from_edges(g.n, g.edges);
    let graph_elapsed = t_graph.elapsed();
    println!(
        "graphe: n={} poids total (arêtes non orientées)={:.0} (construction {:.2?})",
        graph.num_nodes(),
        graph.total_edge_weight(),
        graph_elapsed,
    );
    // Nœuds isolés (degré 0) — explique la médiane = 1 à tous les niveaux :
    // le squelette des échelles vit dans le cœur connecté, pas dans les
    // singletons. Le slot 0 (sentinelle) est exclu.
    let isolated = (1..graph.num_nodes())
        .filter(|&u| graph.neighbors(u).next().is_none())
        .count() as u32;
    println!(
        "isolés: {} / {} ({:.1} %) — cœur connecté: {} nœuds",
        isolated,
        graph.num_nodes() - 1,
        100.0 * isolated as f64 / (graph.num_nodes() - 1) as f64,
        graph.num_nodes() - 1 - isolated,
    );

    let t_leiden = Instant::now();
    let h = leiden_batch_hierarchical(&graph, LeidenConfig::default());
    let leiden_elapsed = t_leiden.elapsed();

    let counts = h.num_communities();
    println!(
        "Leiden: depth={} communities={:?} ({:.2?})",
        h.depth(),
        counts,
        leiden_elapsed
    );

    if h.levels.is_empty() {
        println!("  (aucun niveau — graphe vide)");
        return Ok(());
    }

    for (i, level) in h.levels.iter().enumerate() {
        let sizes = community_sizes(level);
        let (min, med, max, top10) = summarize(&sizes);
        let fin = if i == 0 { "  ← le plus fin" } else { "" };
        let grossier = if i + 1 == h.levels.len() {
            "  ← le plus grossier"
        } else {
            ""
        };
        println!(
            "  niveau {i}: K={:<8} tailles min={} médiane={} max={} top10={:?}{fin}{grossier}",
            counts[i], min, med, max, top10,
        );
    }
    Ok(())
}

/// La mesure de rapport. Se saute sans variable d'environnement (aucune base
/// n'est devinée) ; imprime le rapport pour chaque base désignée.
#[test]
fn realgraph_hierarchy_report() {
    match std::env::var("OBRAIN_REALGRAPH_DB_SMALL") {
        Ok(p) => {
            let path = Path::new(&p);
            if !path.is_dir() {
                eprintln!("OBRAIN_REALGRAPH_DB_SMALL={p} n'est pas un répertoire");
            } else if let Err(e) = report(path) {
                eprintln!("  ERREUR graphe de validation: {e}");
            }
        }
        Err(_) => {
            eprintln!("OBRAIN_REALGRAPH_DB_SMALL non défini : validation petit graphe sautée");
        }
    }

    match std::env::var("OBRAIN_REALGRAPH_DB") {
        Ok(p) => {
            let path = Path::new(&p);
            if !path.is_dir() {
                eprintln!("OBRAIN_REALGRAPH_DB={p} n'est pas un répertoire");
            } else if let Err(e) = report(path) {
                eprintln!("  ERREUR graphe principal: {e}");
            }
        }
        Err(_) => eprintln!("OBRAIN_REALGRAPH_DB non défini : mesure sautée"),
    }
}

/// La passerelle ne panique pas sur un store vide (aucun nœud, aucune arête).
#[test]
fn bridge_handles_empty_store() {
    let store = SubstrateStore::open_memory().unwrap();
    let g = load_from_store(&store).unwrap();
    assert_eq!(g.n, 1, "un store vide n'a que le slot sentinelle");
    assert_eq!(g.edges, [] as [(u32, u32, f64); 0]);

    let graph = Graph::from_edges(g.n, g.edges.clone());
    let h = leiden_batch_hierarchical(&graph, LeidenConfig::default());
    eprintln!(
        "store vide: n={} |E|={} depth={} communities={:?}",
        g.n,
        g.edges.len(),
        h.depth(),
        h.num_communities()
    );
}

/// Un graphe avec nœuds mais SANS arête est servi tel quel (n et liste vide),
/// et Leiden n'y panique pas non plus.
#[test]
fn bridge_handles_edgeless_graph() {
    use obrain_substrate::wal_io::SyncMode;
    use obrain_substrate::{NodeRecord, SubstrateFile, Writer};

    let td = tempfile::tempdir().unwrap();
    let sub_path = td.path().join("kb");
    let sub = SubstrateFile::create(&sub_path).unwrap();
    let w = Writer::new(sub, SyncMode::EveryCommit).unwrap();
    for i in 1..=5u32 {
        w.write_node(
            i,
            NodeRecord {
                label_bitset: 1,
                ..NodeRecord::default()
            },
        )
        .unwrap();
    }
    w.commit().unwrap();
    drop(w);

    let store = SubstrateStore::open_read_only(&sub_path).unwrap();
    let g = load_from_store(&store).unwrap();
    assert_eq!(g.n, 6, "5 nœuds + slot sentinelle");
    assert_eq!(g.edges, [] as [(u32, u32, f64); 0]);

    let n = g.n;
    let n_edges = g.edges.len();
    let graph = Graph::from_edges(n, g.edges);
    let h = leiden_batch_hierarchical(&graph, LeidenConfig::default());
    eprintln!(
        "sans arête: n={} |E|={} depth={} communities={:?}",
        n,
        n_edges,
        h.depth(),
        h.num_communities()
    );
}
