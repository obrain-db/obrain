//! Une base ne prend pas de disque pour ses zéros.
//!
//! Une colonne a une place par nœud. Un type de relation, une propriété longue ou un vecteur que
//! peu de nœuds portent laissent un fichier presque tout en trous. La création d'une colonne de
//! degrés et la permutation de Hilbert y écrivaient des zéros : une base réelle de 4 millions de
//! nœuds en portait 5,3 Gio.
//!
//! Sous Linux seulement : la place prise se lit partout, mais les trous y ont la même taille.
#![cfg(target_os = "linux")]

use std::os::unix::fs::MetadataExt as _;
use std::path::Path;

use obrain_common::types::{NodeId, Value};
use obrain_core::graph::Direction;
use obrain_core::graph::traits::{GraphStore, GraphStoreMut};
use obrain_substrate::SubstrateStore;

const NOEUDS: usize = 100_000;

/// Cent mille nœuds, dont dix ont un long texte et un vecteur, et cinquante une relation de
/// chaque type.
fn remplir(base: &Path) {
    let s = SubstrateStore::create(base).unwrap();
    let ids: Vec<NodeId> = (0..NOEUDS).map(|_| s.create_node(&["N"])).collect();
    for i in 0..50 {
        for t in 0..6 {
            s.create_edge(ids[i * 40 + t], ids[i * 41 + 7], &format!("T{t}"));
        }
    }
    for (i, &id) in ids.iter().step_by(NOEUDS / 10).enumerate() {
        s.set_node_property(id, "rang", Value::from(i as i64));
        s.set_node_property(id, "texte", Value::from(texte(i).as_str()));
        s.set_node_property(id, "vecteur", Value::Vector(vec![i as f32; 768].into()));
    }
    s.checkpoint().unwrap();
}

fn texte(i: usize) -> String {
    format!("{i} ").repeat(2_000)
}

/// Les colonnes que peu de nœuds remplissent : leur taille, et la place qu'elles prennent.
fn colonnes(base: &Path) -> (u64, u64) {
    let fichiers = std::fs::read_dir(base).unwrap().map(Result::unwrap);
    fichiers
        .filter(|f| {
            let nom = f.file_name().into_string().unwrap();
            nom.starts_with("substrate.degrees.node.T") || nom.ends_with(".idx")
        })
        .map(|f| f.metadata().unwrap())
        .fold((0, 0), |s, m| (s.0 + m.len(), s.1 + m.blocks() * 512))
}

fn sont_creuses(base: &Path, quand: &str) {
    let (taille, disque) = colonnes(base);
    assert!(taille > 6 * 8 * NOEUDS as u64, "{quand} : {taille}");
    assert!(
        disque < taille / 4,
        "{quand} : {disque} octets pour {taille}"
    );
}

/// Ce que les colonnes disent, dans l'ordre du rang.
fn contenu(base: &Path) -> (Vec<(i64, Value, Value)>, Vec<usize>) {
    let s = SubstrateStore::open(base).unwrap();
    let mut portes: Vec<_> = (s.nodes_by_label("N").into_iter())
        .filter_map(|n| {
            let lis = |cle: &str| s.get_node_property(n, &cle.into());
            Some((lis("rang")?.as_int64()?, lis("texte")?, lis("vecteur")?))
        })
        .collect();
    portes.sort_by_key(|p| p.0);
    let mut degres: Vec<usize> = (s.nodes_by_label("N").into_iter())
        .map(|n| s.edges_from(n, Direction::Both).len())
        .filter(|&d| d > 0)
        .collect();
    degres.sort_unstable();
    (portes, degres)
}

#[test]
fn une_colonne_que_peu_de_noeuds_remplissent_reste_creuse() {
    let rep = tempfile::tempdir().unwrap();
    let base = rep.path().join("b");
    remplir(&base);
    sont_creuses(&base, "à l'écriture");
    let avant = contenu(&base);
    assert_eq!(avant.0.len(), 10);
    assert_eq!(avant.0[3].1, Value::from(texte(3).as_str()));

    let s = SubstrateStore::open(&base).unwrap();
    s.repermuter_par_hilbert(8, 64).unwrap();
    drop(s);
    sont_creuses(&base, "après une permutation");
    assert_eq!(contenu(&base), avant);
}

/// Une base d'avant, dont les fichiers sont pleins de zéros.
#[test]
fn retasser_rend_les_zeros_au_disque() {
    let rep = tempfile::tempdir().unwrap();
    let (base, copie) = (rep.path().join("b"), rep.path().join("copie"));
    remplir(&base);
    for fichier in std::fs::read_dir(&base).unwrap() {
        let chemin = fichier.unwrap().path();
        let octets = std::fs::read(&chemin).unwrap();
        std::fs::remove_file(&chemin).unwrap();
        std::fs::write(&chemin, octets).unwrap();
    }
    let (taille, disque) = colonnes(&base);
    assert!(disque >= taille, "la source est pleine");
    let avant = contenu(&base);

    obrain_substrate::retassage::retasser(&base, &copie).unwrap();
    sont_creuses(&copie, "la copie");
    assert_eq!(contenu(&copie), avant);
}
