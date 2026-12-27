//! Un vecteur se remplace et se retire comme une autre valeur, y compris quand le processus
//! meurt avant d'avoir vidé ses colonnes, et par les chemins en lot (obrain-db/obrain#696).

use std::path::Path;
use std::sync::Arc;

use obrain_common::types::{EdgeId, NodeId, PropertyKey, Value};
use obrain_core::graph::traits::{GraphStore, GraphStoreMut};
use obrain_substrate::SubstrateStore;

fn vecteur(valeurs: &[f32]) -> Value {
    Value::Vector(valeurs.to_vec().into())
}

/// `v` du nœud, `v` de la relation.
fn lire(s: &SubstrateStore, n: NodeId, e: EdgeId) -> [Option<Value>; 2] {
    let v = PropertyKey::new("v");
    [s.get_node_property(n, &v), s.get_edge_property(e, &v)]
}

/// Un nœud et une relation porteurs de `[1, 2, 3]`, puis `suite`, puis la mort du processus.
fn mourir_apres(racine: &Path, suite: impl Fn(&SubstrateStore, NodeId, EdgeId)) -> SubstrateStore {
    let s = SubstrateStore::create(racine).unwrap();
    let (a, b) = (s.create_node(&["A"]), s.create_node(&["B"]));
    let r = s.create_edge(a, b, "R");
    s.flush().unwrap();
    s.set_node_property(a, "v", vecteur(&[1.0, 2.0, 3.0]));
    s.set_edge_property(r, "v", vecteur(&[1.0, 2.0, 3.0]));
    suite(&s, a, r);
    s.fsync_wal().unwrap();
    s.deverrouiller_pour_simuler_un_kill();
    std::mem::forget(s);
    SubstrateStore::open(racine).unwrap()
}

/// Le rejeu voit l'écriture du vecteur, puis ce qui l'a suivie : il ne le ressuscite pas.
#[test]
fn le_rejeu_ne_ressuscite_pas_un_vecteur() {
    let (n, e) = (NodeId(1), EdgeId(1));
    let remplacants = [
        None,
        Some(Value::Int64(7)),
        Some(Value::from("x".repeat(2_000))),
        Some(vecteur(&[4.0, 5.0])),
        Some(vecteur(&[0.0, 0.0, 0.0])),
    ];
    for remplacant in remplacants {
        let dossier = tempfile::tempdir().unwrap();
        let s = mourir_apres(&dossier.path().join("base"), |s, a, r| {
            assert_eq!((a, r), (n, e));
            match &remplacant {
                None => {
                    let avant = Some(vecteur(&[1.0, 2.0, 3.0]));
                    assert_eq!(s.remove_node_property(a, "v"), avant);
                    assert_eq!(s.remove_edge_property(r, "v"), avant);
                }
                Some(valeur) => {
                    s.set_node_property(a, "v", valeur.clone());
                    s.set_edge_property(r, "v", valeur.clone());
                }
            }
        });
        assert_eq!(lire(&s, n, e), [remplacant.clone(), remplacant]);
    }
}

/// Un vecteur nul écrit en lot est une valeur, son voisin que rien n'a écrit reste sans.
#[test]
fn le_lot_distingue_un_vecteur_nul_d_une_absence() {
    let s = SubstrateStore::open_tempfile().unwrap();
    let noeuds: Vec<NodeId> = (0..4).map(|_| s.create_node(&["A"])).collect();
    s.set_node_property(noeuds[0], "v", vecteur(&[1.0, 2.0]));
    let nul: Arc<[f32]> = vec![0.0; 2].into();
    let autre: Arc<[f32]> = vec![3.0; 5].into();
    let entrees = [(noeuds[3], nul), (noeuds[2], autre)];
    assert_eq!(s.ecrire_vecteurs_en_lot("v", &entrees), 1);
    let v = PropertyKey::new("v");
    let lus = noeuds.iter().map(|n| s.get_node_property(*n, &v));
    let attendus = [
        Some(vecteur(&[1.0, 2.0])),
        None,
        Some(vecteur(&[3.0; 5])),
        Some(vecteur(&[0.0, 0.0])),
    ];
    assert!(lus.eq(attendus));
}
