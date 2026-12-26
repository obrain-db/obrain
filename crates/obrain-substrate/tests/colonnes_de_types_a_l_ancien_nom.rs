//! Les colonnes de degrés par type d'une base écrite avant que chaque nom ait son fichier, et
//! leur ouverture après une repermutation des nœuds.

use std::path::Path;

use obrain_common::types::NodeId;
use obrain_core::graph::traits::{GraphStore, GraphStoreMut};
use obrain_substrate::SubstrateStore;

const PREFIXE: &str = "substrate.degrees.node.";

/// Un centre, 19 relations `A B`, une relation `A_B`, deux `TIENT`.
fn base(chemin: &Path) -> Vec<NodeId> {
    let store = SubstrateStore::create(chemin).unwrap();
    let noeuds: Vec<NodeId> = (0..20).map(|_| store.create_node(&["N"])).collect();
    for b in &noeuds[1..] {
        store.create_edge(noeuds[0], *b, "A B");
    }
    store.create_edge(noeuds[0], noeuds[1], "A_B");
    store.create_edge(noeuds[0], noeuds[2], "TIENT");
    store.create_edge(noeuds[0], noeuds[3], "TIENT");
    store.flush().unwrap();
    noeuds
}

fn sortants(store: &SubstrateStore, noeud: NodeId) -> [u32; 3] {
    ["A B", "A_B", "TIENT"].map(|t| store.out_degree_by_type(noeud, t))
}

fn colonnes(chemin: &Path) -> Vec<String> {
    let mut noms: Vec<String> = (std::fs::read_dir(chemin).unwrap())
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| n.starts_with(PREFIXE) && n.len() > PREFIXE.len() + 3)
        .collect();
    noms.sort();
    noms
}

/// `A_B.u32` portait les degrés de `A B` : ni l'un ni l'autre n'est cru, en écriture comme en
/// lecture seule, et la seconde ouverture ne refait rien.
#[test]
fn une_colonne_melee_se_refait_pour_les_deux_types() {
    let dossier = tempfile::tempdir().unwrap();
    let chemin = dossier.path().join("b");
    let noeuds = base(&chemin);
    let neufs = colonnes(&chemin);
    assert_eq!(neufs.len(), 3, "{neufs:?}");
    let espace = chemin.join((neufs.iter()).find(|n| n.contains('~')).unwrap());
    std::fs::rename(&espace, chemin.join(format!("{PREFIXE}A_B.u32"))).unwrap();

    {
        let lecteur = SubstrateStore::open_read_only(&chemin).unwrap();
        assert_eq!(
            sortants(&lecteur, noeuds[0]),
            [19, 1, 2],
            "en lecture seule"
        );
        assert_eq!(colonnes(&chemin).len(), 2, "un lecteur n'écrit rien");
    }
    for fois in 1..=2 {
        let avant = std::fs::metadata(chemin.join(format!("{PREFIXE}A_B.u32")))
            .and_then(|m| m.modified())
            .unwrap();
        let store = SubstrateStore::open(&chemin).unwrap();
        assert_eq!(sortants(&store, noeuds[0]), [19, 1, 2], "ouverture {fois}");
        assert_eq!(store.in_degree_by_type(noeuds[1], "A_B"), 1);
        store.flush().unwrap();
        drop(store);
        assert_eq!(colonnes(&chemin), neufs);
        let apres = std::fs::metadata(chemin.join(format!("{PREFIXE}A_B.u32")))
            .and_then(|m| m.modified())
            .unwrap();
        assert_eq!(fois == 1, avant != apres, "refaite une fois, pas deux");
    }
}

/// La repermutation ouvre les colonnes avant leur premier usage : les compter alors une seconde
/// fois doublait chaque degré.
#[test]
fn repermuter_avant_le_premier_usage_ne_double_pas_les_degres() {
    let dossier = tempfile::tempdir().unwrap();
    let chemin = dossier.path().join("b");
    base(&chemin);
    let store = SubstrateStore::open(&chemin).unwrap();
    store.repermuter_par_hilbert(8, 64).unwrap();
    let mut sommes = [0u32; 3];
    for id in store.node_ids() {
        for (somme, d) in sommes.iter_mut().zip(sortants(&store, id)) {
            *somme += d;
        }
    }
    assert_eq!(sommes, [19, 1, 2]);
}
