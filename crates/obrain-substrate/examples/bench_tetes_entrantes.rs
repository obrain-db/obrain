//! ── BANC — LA PREMIÈRE MARCHE ENTRANTE APRÈS UNE OUVERTURE ───────────────
//!
//! Les têtes des chaînes entrantes ne sont pas gardées sur disque : la première
//! marche entrante, ou la première arête écrite, relit toutes les arêtes
//! (`SubstrateStore::incoming_heads`). Le coût se paie à chaque ouverture.
//!
//! Usage :
//!   cargo run --release -p obrain-substrate --example bench_tetes_entrantes -- <dossier> [arêtes]
//!
//! Le dossier est écrit s'il n'existe pas : un nœud pour 1,4 arête, chacune menant loin
//! de la précédente. Sept ouvertures ensuite, médiane rendue.

use std::path::PathBuf;

use obrain_common::types::NodeId;
use obrain_core::graph::Direction;
use obrain_core::graph::traits::{GraphStore, GraphStoreMut};
use obrain_substrate::SubstrateStore;
use web_time::Instant;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let dossier = PathBuf::from(args.next().ok_or("un dossier")?);
    let aretes: u64 = args.next().map_or(Ok(5_600_000), |n| n.parse())?;
    let noeuds = aretes * 10 / 14;
    if !dossier.exists() {
        let debut = Instant::now();
        let store = SubstrateStore::create(&dossier)?;
        let ids: Vec<NodeId> = (0..noeuds).map(|_| store.create_node(&["N"])).collect();
        for a in 0..aretes {
            let (de, vers) = (a % noeuds, a.wrapping_mul(2_654_435_761) % noeuds);
            store.create_edge(ids[de as usize], ids[vers as usize], "E");
        }
        store.close()?;
        println!(
            "{noeuds} nœuds et {aretes} arêtes écrits en {:?}",
            debut.elapsed()
        );
    }
    let mut durees = Vec::new();
    for _ in 0..7 {
        let store = SubstrateStore::open(&dossier)?;
        let noeud = store.nodes_by_label("N")[noeuds as usize / 2];
        let debut = Instant::now();
        let entrantes = store.edges_from(noeud, Direction::Incoming).len();
        durees.push(debut.elapsed());
        println!(
            "première marche entrante : {:?} ({entrantes} arêtes)",
            durees.last()
        );
        store.close()?;
    }
    durees.sort_unstable();
    println!("médiane : {:?}", durees[durees.len() / 2]);
    Ok(())
}
