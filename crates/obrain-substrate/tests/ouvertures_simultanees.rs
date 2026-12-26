//! (obrain#674) Le premier écrivain partagé d'une base à rejouer refait la table des noms : ceux
//! qui s'ouvrent au même instant ne doivent pas la voir à moitié remplie.
use std::sync::Barrier;

use obrain_core::graph::{GraphStore as _, GraphStoreMut as _};
use obrain_substrate::{SubstrateError, SubstrateStore};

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
            for fil in 0..4 {
                let depart = &depart;
                let chemin = td.path();
                fils.spawn(move || {
                    depart.wait();
                    let s = SubstrateStore::open_shared_write(chemin).expect("ouverture");
                    let connues = s.all_labels();
                    assert!(connues.len() >= 41 && connues.iter().any(|e| e == "Neuve"));
                    // Un nom de plus : il ne doit prendre la place d'aucun autre.
                    let id = s.create_node(&[&format!("Fil{fil}")]);
                    s.set_node_property(id, &format!("cle{fil}"), fil.into());
                });
            }
        });
        let s = SubstrateStore::open(td.path()).unwrap();
        assert_eq!(s.nodes_by_label("Neuve"), [n]);
        assert_eq!(s.get_node_property(n, &"cle".into()), Some(1.into()));
        for fil in 0..4i64 {
            let [id] = s.nodes_by_label(&format!("Fil{fil}"))[..] else {
                panic!("Fil{fil} : {:?}", s.nodes_by_label(&format!("Fil{fil}")));
            };
            let lue = s.get_node_property(id, &format!("cle{fil}").as_str().into());
            assert_eq!(lue, Some(fil.into()), "Fil{fil}");
        }
        assert_eq!(s.all_labels().len(), 45);
    }
}

/// Le même, chacun fermant et rouvrant : un pair réécrit le dictionnaire et tronque le WAL
/// pendant que les autres ouvrent.
#[test]
fn des_ecrivains_ouvrent_et_ferment_en_meme_temps() {
    const FILS: usize = 4;
    const TOURS: usize = 3;
    for _ in 0..10 {
        let td = tempfile::tempdir().unwrap();
        let s = SubstrateStore::create(td.path()).unwrap();
        for i in 0..40 {
            s.create_node(&[&format!("Etiquette{i}")]);
        }
        s.checkpoint().unwrap();
        let n = s.create_node(&["Neuve"]);
        drop(s);
        let depart = Barrier::new(FILS);
        std::thread::scope(|fils| {
            for fil in 0..FILS {
                let depart = &depart;
                let chemin = td.path();
                fils.spawn(move || {
                    depart.wait();
                    for tour in 0..TOURS {
                        let s = SubstrateStore::open_shared_write(chemin).expect("ouverture");
                        s.create_node(&[&format!("Fil{fil}_{tour}")]);
                        match s.checkpoint() {
                            // Un autre s'en charge, ou écrit encore : le WAL reste.
                            Ok(_)
                            | Err(SubstrateError::CheckpointNonElu { .. })
                            | Err(SubstrateError::CheckpointDiffere { .. }) => {}
                            Err(e) => panic!("checkpoint : {e}"),
                        }
                        s.close().expect("fermeture");
                    }
                });
            }
        });
        let s = SubstrateStore::open(td.path()).unwrap();
        assert_eq!(s.nodes_by_label("Neuve"), [n]);
        for fil in 0..FILS {
            for tour in 0..TOURS {
                let nom = format!("Fil{fil}_{tour}");
                assert_eq!(s.nodes_by_label(&nom).len(), 1, "{nom}");
            }
        }
        assert_eq!(s.all_labels().len(), 41 + FILS * TOURS);
    }
}
