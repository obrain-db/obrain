//! (obrain#716) Les arêtes vers une autre base vivent dans la mémoire d'un processus, qui réécrit
//! leur fichier entier. En écriture partagée, le checkpoint d'un pair les perdait et deux
//! processus donnaient le même numéro. Une base qui en porte y était déjà refusée ; en créer une
//! l'est aussi.
#![cfg(unix)]

use std::process::Command;

use obrain_core::graph::{GraphStore as _, GraphStoreMut as _};
use obrain_substrate::{SubstrateError, SubstrateStore};

const BASE: &str = "OBRAIN_TEST_716";

#[test]
fn l_ecriture_partagee_ne_cree_pas_d_arete_externe() {
    let racine = tempfile::tempdir().unwrap();
    let base = racine.path().join("base");
    SubstrateStore::create(&base).unwrap().close().unwrap();
    let store = SubstrateStore::open_shared_write(&base).unwrap();
    let id = store.create_node(&["Note"]);
    let creee = store.create_external_edge(id, "VOIR", None, "ailleurs", "cle");
    assert_eq!(creee, None);
    assert_eq!(store.external_edge_count(), 0);
}

/// L'arête n'est encore que dans le journal : son auteur est mort avant tout flush.
#[test]
fn une_base_dont_le_journal_en_porte_une_est_refusee() {
    if let Ok(base) = std::env::var(BASE) {
        let store = SubstrateStore::create(base).unwrap();
        let id = store.create_node(&["Note"]);
        store.create_external_edge(id, "VOIR", None, "ailleurs", "cle");
        std::process::abort();
    }
    let racine = tempfile::tempdir().unwrap();
    let base = racine.path().join("base");
    let fin = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "une_base_dont_le_journal_en_porte_une_est_refusee",
        ])
        .env(BASE, &base)
        .output()
        .unwrap();
    assert!(!fin.status.success(), "l'enfant devait mourir");
    for _ in 0..2 {
        let refus = SubstrateStore::open_shared_write(&base).err();
        assert!(
            matches!(&refus, Some(SubstrateError::BaseHeritee { sidecar }) if sidecar == "substrate.extedges"),
            "{refus:?}"
        );
    }
    let store = SubstrateStore::open(&base).unwrap();
    assert_eq!(store.external_edge_count(), 1, "le refus ne perd rien");
}
