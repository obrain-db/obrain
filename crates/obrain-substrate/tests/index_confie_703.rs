//! L'index d'une grande base se confie à un fil que l'appelant prête, et ne répond qu'une fois
//! bâti (obrain-db/obrain#703).

use std::sync::{Arc, Mutex};

use obrain_common::types::{NodeId, Value};
use obrain_core::graph::traits::{GraphStore, GraphStoreMut, PredicatTexte};
use obrain_substrate::SubstrateStore;
use obrain_substrate::store::IndexConfie;

/// Au-delà de 50 000 nœuds, l'index se confie.
const NOEUDS: u64 = 50_100;

fn cle() -> IndexConfie {
    IndexConfie::Egalite("cle".into())
}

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
    let recues: Arc<Mutex<Vec<IndexConfie>>> = Arc::default();
    let boite = Arc::clone(&recues);
    store.confier_les_index(move |index| {
        boite.lock().unwrap().push(index.clone());
        true
    });
    for _ in 0..5 {
        assert!(!store.peut_indexer_propriete("cle", NOEUDS));
        assert!(!store.has_property_index("cle"));
    }
    assert_eq!(*recues.lock().unwrap(), [cle()]);
    assert_eq!(store.passes_de_construction_index(), 0);

    store.batir_index_confie(&cle());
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
    store.batir_index_confie(&cle());
    assert_eq!(store.passes_de_construction_index(), 0);
    let trouves = store.find_nodes_by_property("cle", &Value::Int64(41));
    assert_eq!(trouves, [NodeId(42)]);
}

fn sous_chaines() -> IndexConfie {
    IndexConfie::SousChaines("nom".into())
}

/// Ce que rend `CONTAINS` par l'index, ou `None` s'il faut balayer.
fn contient(store: &SubstrateStore, aiguille: &str) -> Option<Vec<NodeId>> {
    let mut trouves = store.noeuds_par_predicat_texte(
        &"nom".into(),
        &PredicatTexte::Contient(aiguille),
        NOEUDS,
    )?;
    trouves.sort_unstable();
    Some(trouves)
}

/// La requête qui réclame l'index balaie ; il se bâtit à côté pendant qu'on écrit, et rien de
/// ce qui s'est écrit ne lui manque.
#[test]
fn l_index_de_sous_chaines_se_batit_pendant_qu_on_ecrit() {
    let store = Arc::new(SubstrateStore::open_tempfile().unwrap());
    let ids: Vec<NodeId> = (0..NOEUDS)
        .map(|i| {
            let id = store.create_node(&["A"]);
            store.set_node_property(id, "nom", Value::from(format!("avant {i:05}").as_str()));
            id
        })
        .collect();
    store.confier_les_index(|_| true);
    for _ in 0..20 {
        assert_eq!(contient(&store, "avant 00041"), None, "elle balaie");
    }

    let fini = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let ecrivain = {
        let (store, ids, fini) = (Arc::clone(&store), ids.clone(), Arc::clone(&fini));
        std::thread::spawn(move || {
            let mut ecrits = 0;
            while !fini.load(std::sync::atomic::Ordering::Acquire) || ecrits < 50 {
                let id = ids[(ecrits * 977) % ids.len()];
                store.set_node_property(
                    id,
                    "nom",
                    Value::from(format!("neuf {ecrits:05}").as_str()),
                );
                ecrits += 1;
                std::thread::sleep(std::time::Duration::from_micros(200));
            }
            ecrits
        })
    };
    store.batir_index_confie(&sous_chaines());
    fini.store(true, std::sync::atomic::Ordering::Release);
    let ecrits = ecrivain.join().unwrap();

    for i in 0..ecrits {
        let id = ids[(i * 977) % ids.len()];
        assert_eq!(
            contient(&store, &format!("neuf {i:05}")),
            Some(vec![id]),
            "{i} sur {ecrits}"
        );
    }
    assert_eq!(contient(&store, "avant 00000"), Some(vec![]), "réécrit");
    assert_eq!(contient(&store, "avant 00041"), Some(vec![ids[41]]));
    assert_eq!(contient(&store, "introuvable"), Some(vec![]));
}

/// Arrêtée, elle ne laisse rien répondre.
#[test]
fn une_construction_de_sous_chaines_arretee_ne_repond_pas() {
    let store = base();
    store.set_node_property(NodeId(42), "nom", Value::from("quarante-deux"));
    store.confier_les_index(|_| true);
    store.annuler_preparation_index();
    store.batir_index_confie(&sous_chaines());
    for _ in 0..5 {
        assert_eq!(contient(&store, "quarante"), None);
    }
}
