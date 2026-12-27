//! (obrain#715) Une colonne de vecteurs ou de textes longs n'existe pour une base que si son
//! dictionnaire la déclare. Le processus qui le publiait n'y mettait que les colonnes qu'il
//! connaissait : en retard sur un pair, il retirait la déclaration des siennes.
#![cfg(unix)]

use std::process::Command;

use obrain_common::types::{PropertyKey, Value};
use obrain_core::graph::{GraphStore as _, GraphStoreMut as _};
use obrain_substrate::SubstrateStore;

#[test]
fn un_processus_en_retard_ne_retire_pas_les_colonnes_d_un_pair() {
    let racine = tempfile::tempdir().unwrap();
    let base = racine.path().join("base");
    SubstrateStore::create(&base).unwrap().close().unwrap();
    let vecteur = Value::Vector(vec![1.0; 8].into());
    let texte = Value::from("é".repeat(300).as_str());

    let auteur = SubstrateStore::open_shared_write(&base).unwrap();
    let en_retard = SubstrateStore::open_shared_write(&base).unwrap();
    let id = auteur.create_node(&["Doc"]);
    auteur.set_node_property(id, "v", vecteur.clone());
    auteur.set_node_property(id, "t", texte.clone());
    auteur.flush().unwrap();
    // Il écrit, donc publie le dictionnaire, sans avoir rien lu de ce que l'autre a écrit.
    en_retard.create_node(&["Doc"]);
    en_retard.flush().unwrap();
    drop((auteur, en_retard));

    let store = SubstrateStore::open(&base).unwrap();
    let lire = |cle: &str| store.get_node_property(id, &PropertyKey::new(cle));
    assert_eq!(lire("v"), Some(vecteur));
    assert_eq!(lire("t"), Some(texte));
}

const BASE: &str = "OBRAIN_TEST_715";

/// Un écrivain qui s'ouvre à côté d'un pair vivant ne rejoue pas ses colonnes, où le mort avait
/// tout posé.
#[test]
fn les_colonnes_d_un_ecrivain_tue_se_lisent_a_cote_d_un_pair_vivant() {
    let vecteur = Value::Vector(vec![1.0; 8].into());
    let texte = Value::from("é".repeat(300).as_str());
    if let Ok(base) = std::env::var(BASE) {
        let store = SubstrateStore::open_shared_write(base).unwrap();
        for _ in 0..20 {
            let id = store.create_node(&["Doc"]);
            store.set_node_property(id, "v", vecteur.clone());
            store.set_node_property(id, "t", texte.clone());
        }
        std::process::abort();
    }
    let racine = tempfile::tempdir().unwrap();
    let base = racine.path().join("base");
    SubstrateStore::create(&base).unwrap().close().unwrap();
    let _vivant = SubstrateStore::open_shared_write(&base).unwrap();
    let fin = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "les_colonnes_d_un_ecrivain_tue_se_lisent_a_cote_d_un_pair_vivant",
        ])
        .env(BASE, &base)
        .output()
        .unwrap();
    assert!(!fin.status.success(), "l'enfant devait mourir");

    let ecrivain = SubstrateStore::open_shared_write(&base).unwrap();
    let lecteur = SubstrateStore::open_read_only(&base).unwrap();
    for store in [&ecrivain, &lecteur] {
        let ids = store.nodes_by_label("Doc");
        assert_eq!(ids.len(), 20);
        for id in ids {
            let lire = |cle: &str| store.get_node_property(id, &PropertyKey::new(cle));
            assert_eq!(lire("v").as_ref(), Some(&vecteur));
            assert_eq!(lire("t").as_ref(), Some(&texte));
        }
    }
}
