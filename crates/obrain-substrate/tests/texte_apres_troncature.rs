//! Un index de texte persisté est daté par un numéro qui ne recule pas quand le WAL est
//! tronqué (obrain#662) : daté par une position, il passait pour presque à jour une fois
//! le WAL revenu à cette position.
//!
//! Il ne se perd pas pour autant : le segment tronqué laisse les nœuds qu'il nommait, et
//! l'index se complète en les relisant (obrain#731).

use obrain_common::types::{NodeId, Value};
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

/// Une base dont l'index sur `nom` est persisté, où cinq noms contiennent « xyz ».
fn base_indexee(chemin: &std::path::Path) {
    let s = SubstrateStore::create(chemin).unwrap();
    ecrire(&s, (0..2000).map(|i| format!("banal {i}")));
    ecrire(&s, (0..5).map(|i| format!("a xyz {i}")));
    for _ in 0..20 {
        trouves(&s);
    }
    assert_eq!(trouves(&s), Some(5));
    assert!(chemin.join("substrate.trigrammes.nom.v2").exists());
    s.flush().unwrap();
}

/// `None` dirait « balaie » : dès la première recherche d'une session, c'est l'index qui répond.
#[test]
fn un_index_d_avant_la_troncature_se_complete() {
    let td = tempfile::tempdir().unwrap();
    let chemin = td.path().join("b");
    base_indexee(&chemin);
    let texte = |t: String| Value::String(t.into());
    // Chaque session trouve ce qu'ont laissé les précédentes, WAL tronqué ou non.
    type Ecriture<'a> = (&'a str, usize, &'a dyn Fn(&SubstrateStore));
    let ecritures: [Ecriture<'_>; 6] = [
        ("des créations", 8, &|s| {
            ecrire(s, (0..3).map(|i| format!("b xyz {i}")));
        }),
        ("une valeur changée sur place", 9, &|s| {
            s.set_node_property(NodeId(7), "nom", texte("un xyz".into()));
        }),
        ("une valeur trop longue pour sa page", 10, &|s| {
            let long = format!("{} xyz", "mot ".repeat(4000));
            s.set_node_property(NodeId(8), "nom", texte(long));
        }),
        ("une valeur longue changée", 9, &|s| {
            s.set_node_property(NodeId(8), "nom", texte("rien".into()));
        }),
        ("un retrait", 8, &|s| {
            s.remove_node_property(NodeId(7), "nom");
        }),
        ("une suppression", 7, &|s| {
            assert!(s.delete_node(NodeId(2001)));
        }),
    ];
    for tronquer in [true, false, true] {
        let copie = td
            .path()
            .join(format!("copie-{tronquer}-{:?}", std::time::Instant::now()));
        std::fs::create_dir(&copie).unwrap();
        for fichier in std::fs::read_dir(&chemin).unwrap().flatten() {
            if fichier.file_type().unwrap().is_file() {
                std::fs::copy(fichier.path(), copie.join(fichier.file_name())).unwrap();
            }
        }
        let mut attendus = 5;
        for (quoi, ensuite, ecriture) in ecritures {
            let s = SubstrateStore::open(&copie).unwrap();
            assert_eq!(trouves(&s), Some(attendus), "avant {quoi}");
            ecriture(&s);
            attendus = ensuite;
            assert_eq!(trouves(&s), Some(attendus), "après {quoi}");
            if tronquer {
                s.checkpoint().unwrap();
                assert_eq!(trouves(&s), Some(attendus), "{quoi}, WAL tronqué");
            }
            s.flush().unwrap();
        }
        let s = SubstrateStore::open(&copie).unwrap();
        assert_eq!(trouves(&s), Some(attendus), "à la fin");
    }
}

/// Le numéro d'un nœud change avec sa place : l'index d'avant ne se complète pas.
#[test]
fn une_permutation_des_places_fait_refuser_l_index() {
    let td = tempfile::tempdir().unwrap();
    let chemin = td.path().join("b");
    base_indexee(&chemin);
    {
        let s = SubstrateStore::open(&chemin).unwrap();
        for i in 1..2000 {
            s.create_edge(NodeId(i), NodeId(1 + (i * 37) % 2000), "R");
        }
        s.repermuter_par_hilbert(8, 64).unwrap();
        assert!(matches!(trouves(&s), None | Some(5)), "{:?}", trouves(&s));
        s.checkpoint().unwrap();
    }
    let s = SubstrateStore::open(&chemin).unwrap();
    assert_eq!(trouves(&s), None);
    for _ in 0..20 {
        assert!(matches!(trouves(&s), None | Some(5)), "{:?}", trouves(&s));
    }
}

#[test]
fn un_index_d_avant_la_troncature_ne_passe_pas_pour_a_jour() {
    let td = tempfile::tempdir().unwrap();
    let chemin = td.path().join("b");
    base_indexee(&chemin);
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
