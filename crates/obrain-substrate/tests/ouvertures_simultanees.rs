//! (obrain#674) Le premier écrivain partagé d'une base à rejouer refait la table des noms : ceux
//! qui s'ouvrent au même instant ne doivent pas la voir à moitié remplie.
use std::sync::Barrier;

use obrain_core::graph::{GraphStore as _, GraphStoreMut as _};
use obrain_substrate::SubstrateStore;

#[test]
fn des_ecrivains_s_ouvrent_ensemble_sur_une_base_a_rejouer() {
    for _ in 0..30 {
        let td = tempfile::tempdir().unwrap();
        let s = SubstrateStore::create(td.path()).unwrap();
        for i in 0..40 {
            s.create_node(&[&format!("Etiquette{i}")]);
        }
        s.checkpoint().unwrap();
        let n = s.create_node(&["Neuve"]);
        s.set_node_property(n, "cle", 1.into());
        drop(s);
        let depart = Barrier::new(4);
        std::thread::scope(|fils| {
            for _ in 0..4 {
                fils.spawn(|| {
                    depart.wait();
                    let s = SubstrateStore::open_shared_write(td.path()).expect("ouverture");
                    assert_eq!(s.all_labels().len(), 41);
                });
            }
        });
    }
}
