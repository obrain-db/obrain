//! API publique de lecture native en LECTURE SEULE d'un engramme VIVANT
//! (`obrain_cognitive::engram::lire_etat_natif_vivant`) : attesté lu, retiré /
//! legacy / absent = rien, liaison ambiguë ou illisible = refus ; utilisable sur
//! un store ouvert en lecture seule.

#![cfg(all(feature = "engram", feature = "substrate"))]

use std::sync::Arc;

use obrain_cognitive::InMemoryVectorIndex;
use obrain_cognitive::engram::{
    Engram, EngramId, EngramManager, EngramManagerConfig, ErreurLectureNative,
    lire_etat_natif_vivant,
};
use obrain_common::types::{NodeId, Value};
use obrain_core::graph::GraphStoreMut;
use obrain_substrate::SubstrateStore;

fn manager() -> EngramManager {
    EngramManager::new(
        EngramManagerConfig::default(),
        Arc::new(InMemoryVectorIndex::new()),
    )
}

#[test]
fn lecture_native_publique_vivant_retire_legacy_et_lecture_seule() {
    let td = tempfile::tempdir().unwrap();
    let chemin = td.path().join("kb");
    let (vivant, retire, legacy) = {
        let store = Arc::new(SubstrateStore::create(&chemin).unwrap());
        for _ in 0..4 {
            store.create_node(&["membre"]);
        }
        let m = manager();
        m.attach_substrate_natif(store.clone());
        let vivant = m.store().form(&[NodeId(1), NodeId(2)]).unwrap();
        let retire = m.store().form(&[NodeId(3), NodeId(4)]).unwrap();

        let etat = lire_etat_natif_vivant(&store, vivant.0).unwrap().unwrap();
        assert_eq!(etat.membres.len(), 2);
        assert_eq!(etat.poids.map(|p| p.len()), Some(2));

        // Retiré par le chemin public : rien.
        m.store().remove(retire).expect("retrait");
        assert_eq!(lire_etat_natif_vivant(&store, retire.0).unwrap(), None);

        // Legacy : écrivain seul, aucune incarnation.
        let ml = manager();
        ml.attach_substrate(store.writer_arc());
        let legacy = EngramId(9);
        ml.store().insert(Engram::new(
            legacy,
            vec![(NodeId(1), 1.0), (NodeId(3), 1.0)],
        ));
        assert_eq!(lire_etat_natif_vivant(&store, legacy.0).unwrap(), None);

        store.flush().unwrap();
        store.close().unwrap();
        (vivant, retire, legacy)
    };

    // Réouverture en LECTURE SEULE : mêmes verdicts, aucune écriture requise.
    let store = SubstrateStore::open_read_only(&chemin).unwrap();
    assert!(lire_etat_natif_vivant(&store, vivant.0).unwrap().is_some());
    assert_eq!(lire_etat_natif_vivant(&store, retire.0).unwrap(), None);
    assert_eq!(lire_etat_natif_vivant(&store, legacy.0).unwrap(), None);
}

#[test]
fn lecture_native_publique_refuse_une_liaison_ambigue() {
    let store = SubstrateStore::open_memory().unwrap();
    for _ in 0..2 {
        let n = store.create_node(&["__engram_incarnation__"]);
        store.set_node_property(n, "_engram_id", Value::from(5i64));
    }
    assert_eq!(
        lire_etat_natif_vivant(&store, 5),
        Err(ErreurLectureNative::LiaisonAmbigue)
    );
}
