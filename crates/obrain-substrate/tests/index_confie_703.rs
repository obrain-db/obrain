//! L'index d'une grande base se confie à un fil que l'appelant prête, et ne répond qu'une fois
//! bâti (obrain-db/obrain#703).

use std::sync::{Arc, Mutex};

use obrain_common::types::{NodeId, Value};
use obrain_core::graph::traits::{GraphStore, GraphStoreMut};
use obrain_substrate::SubstrateStore;

/// Au-delà de 50 000 nœuds, l'index se confie.
const NOEUDS: u64 = 50_100;

fn base() -> SubstrateStore {
    let store = SubstrateStore::open_tempfile().unwrap();
    for i in 0..NOEUDS {
        let noeud = store.create_node(&["A"]);
        store.set_node_property(noeud, "cle", Value::Int64(i as i64));
    }
    store
}

/// L'atelier a pris la demande et n'a encore rien bâti : qui a mieux à faire s'en passe, sans
/// attendre ni bâtir, et une seule demande est partie.
#[test]
fn tant_qu_il_n_est_pas_bati_on_s_en_passe() {
    let store = base();
    let recues: Arc<Mutex<Vec<String>>> = Arc::default();
    let boite = Arc::clone(&recues);
    store.confier_les_index(move |propriete| {
        boite.lock().unwrap().push(propriete.to_string());
        true
    });
    for _ in 0..5 {
        assert!(!store.peut_indexer_propriete("cle", NOEUDS));
        assert!(!store.has_property_index("cle"));
    }
    assert_eq!(*recues.lock().unwrap(), ["cle"]);
    assert_eq!(store.passes_de_construction_index(), 0);

    store.batir_index_confie("cle");
    assert!(store.peut_indexer_propriete("cle", 1) && store.has_property_index("cle"));
    let trouves = store.find_nodes_by_property("cle", &Value::Int64(41));
    assert_eq!(trouves, [NodeId(42)]);
    assert_eq!(store.passes_de_construction_index(), 1);
}

/// Sans atelier, ou s'il refuse, l'appelant bâtit comme avant.
#[test]
fn un_atelier_qui_refuse_laisse_batir() {
    for atelier in [false, true] {
        let store = base();
        if atelier {
            store.confier_les_index(|_| false);
        }
        let reponses: Vec<bool> = (0..3)
            .map(|_| store.peut_indexer_propriete("cle", NOEUDS))
            .collect();
        assert_eq!(reponses, [false, true, true], "atelier : {atelier}");
    }
}

/// Une construction arrêtée ne laisse pas un index à moitié bâti répondre.
#[test]
fn une_construction_arretee_ne_repond_pas() {
    let store = base();
    store.confier_les_index(|_| true);
    store.peut_indexer_propriete("cle", NOEUDS);
    assert!(!store.peut_indexer_propriete("cle", NOEUDS));
    store.annuler_preparation_index();
    store.batir_index_confie("cle");
    assert_eq!(store.passes_de_construction_index(), 0);
    let trouves = store.find_nodes_by_property("cle", &Value::Int64(41));
    assert_eq!(trouves, [NodeId(42)]);
}
