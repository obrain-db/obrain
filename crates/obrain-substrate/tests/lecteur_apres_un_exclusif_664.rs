//! Un lecteur ne paie pas, à chaque lecture, un registre d'append que personne ne tient :
//! une base ouverte en écriture partagée, puis par un écrivain exclusif qui a tronqué le
//! WAL, coûtait 90 ms par lecture (obrain#664).

use std::time::{Duration, Instant};

use obrain_common::types::{PropertyKey, Value};
use obrain_core::graph::traits::{GraphStore, GraphStoreMut};
use obrain_substrate::SubstrateStore;

#[test]
fn lire_ne_coute_pas_une_attente() {
    for partage_avant in [false, true] {
        let td = tempfile::tempdir().unwrap();
        let dir = td.path().join("kb");
        let s = SubstrateStore::create(&dir).unwrap();
        let id = s.create_node(&["N"]);
        s.checkpoint().unwrap();
        drop(s);
        if partage_avant {
            let s = SubstrateStore::open_shared_write(&dir).unwrap();
            for i in 0..50 {
                s.set_node_property(id, "a", Value::Int64(i));
            }
        }
        let s = SubstrateStore::open(&dir).unwrap();
        s.set_node_property(id, "a", Value::Int64(7));
        s.checkpoint().unwrap();
        drop(s);
        assert!(
            !dir.join("substrate.wal.reg").exists(),
            "un écrivain exclusif ne laisse pas de registre : il n'écrit pas ce qu'il dirait"
        );
        let lecteur = SubstrateStore::open_read_only(&dir).unwrap();
        let debut = Instant::now();
        for _ in 0..200 {
            let lu = lecteur.get_node_property(id, &PropertyKey::new("a"));
            assert_eq!(lu, Some(Value::Int64(7)));
        }
        let mis = debut.elapsed();
        assert!(
            mis < Duration::from_secs(2),
            "200 lectures en {mis:?}, partagée avant : {partage_avant}"
        );
    }
}
