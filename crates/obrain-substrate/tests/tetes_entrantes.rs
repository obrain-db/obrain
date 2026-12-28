//! Une relation vivante se lit depuis son arrivée, base rouverte comprise. Le départ de
//! la chaîne entrante se cherchait à « la relation d'identifiant le plus haut » : une
//! suppression annulée, un second écrivain ou une synapse suffisaient à en perdre.

use obrain_common::types::{EdgeId, EpochId, NodeId, TransactionId};
use obrain_core::graph::{Direction, GraphStore, GraphStoreMut};
use obrain_substrate::SubstrateStore;
use std::path::{Path, PathBuf};

const N: usize = 6;

/// Un centre et `N` nœuds, sans relation.
fn base(td: &tempfile::TempDir) -> (PathBuf, NodeId, Vec<NodeId>) {
    let chemin = td.path().join("b");
    let s = SubstrateStore::create(&chemin).unwrap();
    let centre = s.create_node(&["Centre"]);
    let autour = (0..N).map(|_| s.create_node(&["N"])).collect();
    s.flush().unwrap();
    (chemin, centre, autour)
}

fn entrantes(s: &SubstrateStore, n: NodeId) -> Vec<EdgeId> {
    let mut e: Vec<_> = (s.edges_from(n, Direction::Incoming).into_iter())
        .map(|(_, e)| e)
        .collect();
    e.sort_unstable();
    let combien = e.len();
    e.dedup();
    assert_eq!(e.len(), combien, "une relation rendue deux fois");
    e
}

/// Rouverte par un écrivain, puis par un lecteur.
fn relire(chemin: &Path, centre: NodeId, attendues: &[EdgeId], cas: &str) {
    for lecteur in [false, true] {
        let s = if lecteur {
            SubstrateStore::open_read_only(chemin).unwrap()
        } else {
            SubstrateStore::open(chemin).unwrap()
        };
        assert_eq!(entrantes(&s, centre), attendues, "{cas}, lecteur {lecteur}");
        assert!(
            s.has_backward_adjacency(),
            "{cas} : adjacence jugée incohérente"
        );
    }
}

fn annuler_une_suppression(s: &SubstrateStore, e: EdgeId, tx: u64) {
    let tx = TransactionId::new(tx);
    s.delete_edge_versioned(e, EpochId::new(1), tx);
    s.discard_uncommitted_versions(tx);
}

#[test]
fn une_suppression_annulee() {
    let td = tempfile::tempdir().unwrap();
    let (chemin, centre, autour) = base(&td);
    let e: Vec<EdgeId> = {
        let s = SubstrateStore::open(&chemin).unwrap();
        let e: Vec<_> = (autour.iter())
            .map(|n| s.create_edge(*n, centre, "R"))
            .collect();
        annuler_une_suppression(&s, e[1], 40);
        annuler_une_suppression(&s, e[3], 41);
        assert_eq!(entrantes(&s, centre), e);
        s.flush().unwrap();
        e
    };
    relire(&chemin, centre, &e, "annulée");
    // On écrit dans la base rouverte : la tête, le milieu, puis tout.
    let s = SubstrateStore::open(&chemin).unwrap();
    let neuve = s.create_edge(autour[0], centre, "R");
    let mut reste: Vec<_> = e.iter().copied().chain([neuve]).collect();
    for id in [e[5], e[3], e[0], neuve, e[1], e[4], e[2]] {
        assert!(s.delete_edge(id));
        reste.retain(|r| *r != id);
        assert_eq!(entrantes(&s, centre), reste);
        s.flush().unwrap();
        let lu = SubstrateStore::open_read_only(&chemin);
        // Un écrivain exclusif peut refuser le lecteur : la réouverture tranche.
        if let Ok(lu) = lu {
            assert_eq!(entrantes(&lu, centre), reste);
        }
    }
}

/// Poids, courbure, empreinte et propriétés : annuler la suppression les rend, et le rejeu aussi.
#[test]
fn une_relation_retablie_garde_ce_qu_elle_portait() {
    let td = tempfile::tempdir().unwrap();
    let (chemin, centre, autour) = base(&td);
    let s = SubstrateStore::open(&chemin).unwrap();
    let e = s.create_edge(autour[0], centre, "R");
    s.create_edge(autour[0], centre, "R");
    s.set_edge_property(e, "k", 7.into());
    let mut rec = s.writer().read_edge(e.0).unwrap().unwrap();
    (rec.weight_u16, rec.ricci_u8, rec.engram_tag) = (300, 40, 5);
    s.writer().update_edge(e.0, rec).unwrap();
    s.flush().unwrap();
    annuler_une_suppression(&s, e, 40);
    let porte = |s: &SubstrateStore| {
        let r = s.writer().read_edge(e.0).unwrap().unwrap();
        (r.weight_u16, r.ricci_u8, r.engram_tag, r.first_prop_off)
    };
    assert_eq!(porte(&s), (300, 40, 5, rec.first_prop_off));
    // Sans flush ni fermeture : la copie se rejoue.
    let copie = td.path().join("copie");
    std::fs::create_dir(&copie).unwrap();
    for f in std::fs::read_dir(&chemin).unwrap() {
        let f = f.unwrap();
        if f.file_type().unwrap().is_file() {
            std::fs::copy(f.path(), copie.join(f.file_name())).unwrap();
        }
    }
    let rejouee = SubstrateStore::open(&copie).unwrap();
    assert_eq!(porte(&rejouee), (300, 40, 5, rec.first_prop_off));
    assert_eq!(rejouee.get_edge_property(e, &"k".into()), Some(7.into()));
}

#[test]
fn deux_ecrivains_partages() {
    let td = tempfile::tempdir().unwrap();
    let (chemin, centre, autour) = base(&td);
    let lecteur;
    let mut e;
    {
        let a = SubstrateStore::open_shared_write(&chemin).unwrap();
        let b = SubstrateStore::open_shared_write(&chemin).unwrap();
        lecteur = SubstrateStore::open_read_only(&chemin).unwrap();
        assert!(entrantes(&lecteur, centre).is_empty());
        e = Vec::new();
        for (rang, n) in autour.iter().enumerate() {
            let s = if rang % 2 == 0 { &a } else { &b };
            e.push(s.create_edge(*n, centre, "R"));
            s.flush().unwrap();
            e.sort_unstable();
            assert_eq!(entrantes(&lecteur, centre), e, "le lecteur suit");
        }
        // Plus de relations sortantes que ce lecteur n'en connaissait à l'ouverture.
        for (rang, n) in autour.iter().enumerate() {
            a.create_edge(centre, *n, "S");
            a.flush().unwrap();
            let sortantes = lecteur.edges_from(centre, Direction::Outgoing);
            assert_eq!(sortantes.len(), rang + 1, "sortantes, le lecteur suit");
        }
    }
    drop(lecteur);
    relire(&chemin, centre, &e, "deux écrivains");
}

#[test]
fn une_synapse_ne_cache_rien_et_ne_se_lit_pas() {
    let td = tempfile::tempdir().unwrap();
    let (chemin, centre, autour) = base(&td);
    let e = {
        let s = SubstrateStore::open(&chemin).unwrap();
        let e = vec![
            s.create_edge(autour[0], centre, "R"),
            // Créée comme une relation, elle en est une.
            s.create_edge(autour[1], centre, "SYNAPSE"),
        ];
        s.create_synapse_slot(autour[2], centre, 0.5).unwrap();
        s.create_synapse_slots_batch(&[(autour[3], centre, 0.5), (autour[4], autour[5], 0.5)])
            .unwrap();
        assert_eq!(entrantes(&s, centre), e);
        s.flush().unwrap();
        e
    };
    relire(&chemin, centre, &e, "synapse");
    let s = SubstrateStore::open(&chemin).unwrap();
    assert!(entrantes(&s, autour[5]).is_empty());
    // La réparation des chaînes ne les y fait pas entrer.
    let faits = s.rebuild_edge_chains(false).unwrap();
    assert_eq!(faits.edges_rewritten, 0);
    assert_eq!(entrantes(&s, centre), e);
}

#[test]
fn seule_relation_d_un_noeud_de_type_synapse() {
    let td = tempfile::tempdir().unwrap();
    let (chemin, centre, autour) = base(&td);
    let e = {
        let s = SubstrateStore::open(&chemin).unwrap();
        let e = s.create_edge(autour[0], centre, "SYNAPSE");
        s.flush().unwrap();
        e
    };
    relire(&chemin, centre, &[e], "seule");
}
