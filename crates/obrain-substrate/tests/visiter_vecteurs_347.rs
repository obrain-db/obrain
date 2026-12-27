//! (obrain#347) Le reclassement exact d'une recherche lit les vecteurs de ses candidats dans leur
//! colonne, sans les copier. Il doit en recevoir exactement ce que `get_node_property` rend.

use obrain_common::types::{NodeId, PropertyKey, Value};
use obrain_core::graph::{GraphStore as _, GraphStoreMut as _};
use obrain_substrate::SubstrateStore;

#[test]
fn visiter_rend_ce_que_la_propriete_rend() {
    let store = SubstrateStore::open_tempfile().unwrap();
    let valeurs = [
        Some(Value::Vector(vec![1.0, 2.0, 3.0].into())),
        None,
        // Une autre dimension : la colonne ne la prend pas, la valeur est ailleurs.
        Some(Value::Vector(vec![4.0; 5].into())),
        Some(Value::Vector(vec![0.0; 3].into())),
        Some(Value::Int64(7)),
        Some(Value::Vector(vec![-1.0, 0.5, 0.0].into())),
    ];
    let cle = PropertyKey::new("v");
    let ids: Vec<NodeId> = (valeurs.iter())
        .map(|valeur| {
            let id = store.create_node(&["Doc"]);
            if let Some(v) = valeur {
                store.set_node_property(id, "v", v.clone());
            }
            id
        })
        .collect();
    let noeuds: Vec<u32> = ids.iter().map(|id| id.0 as u32).collect();
    let mut vus = vec![None; ids.len()];
    store.visiter_vecteurs(&noeuds, &cle, |rang, v| {
        assert!(vus[rang].is_none(), "rang {rang} donné deux fois");
        vus[rang] = Some(v.to_vec());
    });
    for (id, vu) in ids.iter().zip(vus) {
        let attendu = match store.get_node_property(*id, &cle) {
            Some(Value::Vector(v)) => Some(v.to_vec()),
            _ => None,
        };
        assert_eq!(vu, attendu, "{id:?}");
    }
    store.visiter_vecteurs(&noeuds, &PropertyKey::new("inconnue"), |rang, _| {
        panic!("rien à donner au rang {rang}")
    });
}
