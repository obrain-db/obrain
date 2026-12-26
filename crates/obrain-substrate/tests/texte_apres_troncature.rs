//! Un index de texte persisté est daté par un numéro qui ne recule pas quand le WAL est
//! tronqué (obrain#662) : daté par une position, il passait pour presque à jour une fois
//! le WAL revenu à cette position.

use obrain_common::types::Value;
use obrain_core::graph::{GraphStore, GraphStoreMut};
use obrain_substrate::SubstrateStore;

fn ecrire(s: &SubstrateStore, noms: impl IntoIterator<Item = String>) {
    for nom in noms {
        let n = s.create_node(&["N"]);
        s.set_node_property(n, "nom", Value::String(nom.into()));
    }
}

fn trouves(s: &SubstrateStore) -> Option<usize> {
    s.find_nodes_by_property_contains("nom", "xyz")
        .map(|v| v.len())
}

#[test]
fn un_index_d_avant_la_troncature_ne_sert_plus() {
    let td = tempfile::tempdir().unwrap();
    let chemin = td.path().join("b");
    {
        let s = SubstrateStore::create(&chemin).unwrap();
        ecrire(&s, (0..2000).map(|i| format!("banal {i}")));
        ecrire(&s, (0..5).map(|i| format!("a xyz {i}")));
        for _ in 0..20 {
            trouves(&s);
        }
        assert_eq!(trouves(&s), Some(5));
        assert!(chemin.join("substrate.trigrammes.nom.v2").exists());
        s.flush().unwrap();
    }
    {
        let s = SubstrateStore::open(&chemin).unwrap();
        s.checkpoint().unwrap();
        // Entre le début du nouveau segment et la position d'avant, puis au-delà.
        ecrire(&s, (0..3).map(|i| format!("b xyz {i}")));
        ecrire(&s, (0..4000).map(|i| format!("autre {i}")));
        s.flush().unwrap();
    }
    let s = SubstrateStore::open(&chemin).unwrap();
    for _ in 0..20 {
        // `None` : « balaie », toujours juste.
        assert!(matches!(trouves(&s), None | Some(8)), "{:?}", trouves(&s));
    }
}
