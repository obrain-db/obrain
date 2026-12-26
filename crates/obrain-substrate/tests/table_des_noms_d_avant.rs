//! La table partagée des noms (`substrate.noms`) écrite par une version antérieure.

use std::os::unix::fs::FileExt;
use std::path::Path;

use obrain_common::types::PropertyKey;
use obrain_core::graph::traits::{GraphStore, GraphStoreMut};
use obrain_substrate::SubstrateStore;

/// Le deuxième mot du fichier dit son format ; la version 2 faisait seize mégaoctets.
fn vieillir(chemin: &Path) {
    let table = std::fs::OpenOptions::new()
        .write(true)
        .open(chemin.join("substrate.noms"))
        .unwrap();
    table.write_all_at(&2u64.to_le_bytes(), 8).unwrap();
}

#[test]
fn elle_est_refaite_du_dictionnaire_a_l_ouverture() {
    let td = tempfile::tempdir().unwrap();
    let chemin = td.path().join("b");
    let id = {
        let store = SubstrateStore::create(&chemin).unwrap();
        let id = store.create_node(&["N"]);
        store.set_node_property(id, "a", 1i64.into());
        store.flush().unwrap();
        id
    };
    vieillir(&chemin);
    let table = std::fs::OpenOptions::new()
        .write(true)
        .open(chemin.join("substrate.noms"))
        .unwrap();
    table.set_len(16 << 20).unwrap();
    for tour in 0..2 {
        let store = SubstrateStore::open(&chemin).unwrap();
        store.set_node_property(id, "b", 2i64.into());
        let lue = |cle: &str| store.get_node_property(id, &PropertyKey::new(cle));
        assert_eq!(lue("a"), Some(1i64.into()), "ouverture {tour}");
        assert_eq!(lue("b"), Some(2i64.into()), "ouverture {tour}");
        assert_eq!(store.nodes_by_label("N"), vec![id]);
        store.flush().unwrap();
    }
}

/// Un processus d'une version antérieure a la table sous les yeux : la refaire lui donnerait des
/// noms faux. On refuse d'ouvrir, et on ne touche à rien.
#[test]
fn elle_n_est_pas_refaite_sous_un_processus_qui_la_lit() {
    let td = tempfile::tempdir().unwrap();
    let chemin = td.path().join("b");
    drop(SubstrateStore::create(&chemin).unwrap());
    let present = SubstrateStore::open_shared_write(&chemin).unwrap();
    present.create_node(&["N"]);
    vieillir(&chemin);
    let avant = std::fs::read(chemin.join("substrate.noms")).unwrap();
    let refus = SubstrateStore::open_shared_write(&chemin).err().unwrap();
    assert!(refus.to_string().contains("version antérieure"), "{refus}");
    assert!(avant == std::fs::read(chemin.join("substrate.noms")).unwrap());
    drop(present);
    SubstrateStore::open_shared_write(&chemin).unwrap();
}
