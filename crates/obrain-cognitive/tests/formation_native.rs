//! Formation NATIVE d'un engramme par observation durable, sur vrai magasin :
//! idempotence, réouverture, concurrence, définition divergente, entrées et
//! autorité refusées AVANT toute allocation. Les scénarios qui exigent le
//! protocole interne du registre (reprise, état incomplet, entrelacements,
//! provenance, ACK historique) sont des tests unitaires de `formation_native`.

#![cfg(all(feature = "engram", feature = "substrate"))]

use std::sync::Arc;

use obrain_cognitive::InMemoryVectorIndex;
use obrain_cognitive::engram::{
    EngramId, EngramManager, EngramManagerConfig, FormationNative, FormationNativeError,
    FormationNativeEtat, InMemoryAtomicEventLedger, ObservationId, ObservationOutcome,
    SourceRevision, SubstrateAtomicEventLedger,
};
use obrain_common::types::NodeId;
use obrain_core::graph::GraphStoreMut;
use obrain_substrate::SubstrateStore;

fn obs(n: u128) -> ObservationId {
    ObservationId::from_u128(0xF000_0000_0000_0000 + n)
}

fn manager_vide() -> EngramManager {
    EngramManager::new(
        EngramManagerConfig::default(),
        Arc::new(InMemoryVectorIndex::new()),
    )
}

fn manager_natif(store: &Arc<SubstrateStore>) -> EngramManager {
    let m = manager_vide();
    m.attach_substrate_natif(store.clone());
    m
}

fn magasin(nb_noeuds: usize) -> Arc<SubstrateStore> {
    let store = Arc::new(SubstrateStore::open_memory().unwrap());
    for _ in 0..nb_noeuds {
        store.create_node(&["membre"]);
    }
    store
}

fn nb_incarnations(store: &SubstrateStore) -> usize {
    store
        .nodes_by_label_balayage("__engram_incarnation__")
        .len()
}

/// Même observation, rejeu, révision, réouverture : un seul engramme, le même
/// identifiant, aucun identifiant consommé par un rejeu, `revise_with_id` intact.
#[test]
fn formation_native_idempotente_revisable_et_durable() {
    let td = tempfile::tempdir().unwrap();
    let chemin = td.path().join("kb");
    let id = {
        let store = Arc::new(SubstrateStore::create(&chemin).unwrap());
        for _ in 0..4 {
            store.create_node(&["membre"]);
        }
        let m = manager_natif(&store);
        let r = m.form_native(obs(1), &[NodeId(1), NodeId(2)]).unwrap();
        let FormationNative::Formed { engram_id: id } = r else {
            panic!("Formed attendu : {r:?}");
        };
        let apres_formation = store.next_engram_id();
        // Rejeu : même identifiant, AUCUN identifiant consommé.
        assert_eq!(
            m.form_native(obs(1), &[NodeId(2), NodeId(1), NodeId(1)])
                .unwrap(),
            FormationNative::Replayed { engram_id: id }
        );
        assert_eq!(
            store.next_engram_id(),
            apres_formation,
            "rejeu sans réservation"
        );
        assert_eq!(nb_incarnations(&store), 1);
        assert_eq!(
            m.formation_native_de(obs(1)).unwrap(),
            Some(FormationNativeEtat::Confirmee(id))
        );
        // revise_with_id préservé sur l'engramme formé.
        let (issue, _) = m
            .revise_with_id(obs(100), id, &[NodeId(3)], 0.5, SourceRevision(0))
            .unwrap();
        assert!(
            matches!(issue, ObservationOutcome::Applied { .. }),
            "{issue:?}"
        );
        store.flush().unwrap();
        store.close().unwrap();
        id
    };
    // Réouverture : toujours le même engramme, la révision survit, rien de refait.
    let store = Arc::new(SubstrateStore::open(&chemin).unwrap());
    let m = manager_natif(&store);
    assert_eq!(m.store().count(), 1);
    assert_eq!(
        m.form_native(obs(1), &[NodeId(1), NodeId(2)]).unwrap(),
        FormationNative::Replayed { engram_id: id }
    );
    assert_eq!(m.store().count(), 1, "pas de seconde formation");
    assert_eq!(m.observation_revision(id).unwrap(), 1);
}

/// Définition divergente refusée : aucun nouvel engramme, aucun id consommé.
#[test]
fn definition_divergente_refusee() {
    let store = magasin(4);
    let m = manager_natif(&store);
    m.form_native(obs(2), &[NodeId(1), NodeId(2)]).unwrap();
    let avant = store.next_engram_id();
    let err = m.form_native(obs(2), &[NodeId(1), NodeId(3)]).unwrap_err();
    assert!(
        matches!(err, FormationNativeError::IdentityConflict { .. }),
        "{err:?}"
    );
    assert_eq!(m.store().count(), 1);
    assert_eq!(store.next_engram_id(), avant);
}

/// Entrées et autorité refusées AVANT toute allocation, identité ou slot.
#[test]
fn entrees_et_autorite_refusees_avant_toute_allocation() {
    let store = magasin(3);
    let m = manager_natif(&store);
    let avant = store.next_engram_id();
    let rien = |m: &EngramManager, o: ObservationId| {
        assert_eq!(
            m.formation_native_de(o).unwrap(),
            None,
            "aucun K enregistré"
        );
        assert_eq!(store.next_engram_id(), avant, "aucun identifiant consommé");
        assert_eq!(nb_incarnations(&store), 0);
        assert_eq!(m.store().count(), 0);
    };

    // Vide.
    let e = m.form_native(obs(10), &[]).unwrap_err();
    assert!(
        matches!(e, FormationNativeError::DefinitionInvalide(_)),
        "{e:?}"
    );
    rien(&m, obs(10));
    // Nœud absent de ce substrat.
    let e = m
        .form_native(obs(11), &[NodeId(1), NodeId(999)])
        .unwrap_err();
    assert!(
        matches!(e, FormationNativeError::DefinitionInvalide(_)),
        "{e:?}"
    );
    rien(&m, obs(11));
    // Nœud supprimé.
    assert!(store.delete_node(NodeId(3)));
    let e = m.form_native(obs(12), &[NodeId(1), NodeId(3)]).unwrap_err();
    assert!(
        matches!(e, FormationNativeError::DefinitionInvalide(_)),
        "{e:?}"
    );
    rien(&m, obs(12));

    // Registre volatil (mémoire) : refusé.
    let volatil =
        manager_vide().with_observation_ledger(Arc::new(InMemoryAtomicEventLedger::new()));
    volatil.attach_substrate_store(store.clone()).unwrap();
    let e = volatil
        .form_native(obs(13), &[NodeId(1), NodeId(2)])
        .unwrap_err();
    assert_eq!(e, FormationNativeError::RegistreIncompatible);
    rien(&volatil, obs(13));

    // Registre durable d'un AUTRE domaine, installé APRÈS l'attachement : refusé.
    let autre = magasin(1);
    let autre_domaine = manager_natif(&store)
        .with_observation_ledger(Arc::new(SubstrateAtomicEventLedger::new(autre)));
    let e = autre_domaine
        .form_native(obs(14), &[NodeId(1), NodeId(2)])
        .unwrap_err();
    assert_eq!(e, FormationNativeError::RegistreIncompatible);
    rien(&autre_domaine, obs(14));

    // Sans store natif : refus nommé.
    let historique = manager_vide();
    historique.attach_substrate(store.writer_arc());
    assert_eq!(
        historique
            .form_native(obs(15), &[NodeId(1), NodeId(2)])
            .unwrap_err(),
        FormationNativeError::NonNatif
    );
}

/// Concurrence sur le même K : un seul engramme, un seul identifiant, une seule
/// incarnation, quel que soit le gagnant.
#[test]
fn concurrence_meme_k_un_seul_engramme() {
    let store = magasin(4);
    let m = Arc::new(manager_natif(&store));
    let barriere = Arc::new(std::sync::Barrier::new(6));
    let resultats: Vec<_> = std::thread::scope(|s| {
        let fils: Vec<_> = (0..6)
            .map(|_| {
                let (m, b) = (m.clone(), barriere.clone());
                s.spawn(move || {
                    b.wait();
                    m.form_native(obs(20), &[NodeId(1), NodeId(2), NodeId(3)])
                })
            })
            .collect();
        fils.into_iter().map(|f| f.join().unwrap()).collect()
    });
    let ids: Vec<EngramId> = resultats
        .iter()
        .map(|r| match r.as_ref().expect("aucun échec") {
            FormationNative::Formed { engram_id }
            | FormationNative::Replayed { engram_id }
            | FormationNative::Recovered { engram_id } => *engram_id,
        })
        .collect();
    assert!(
        ids.windows(2).all(|w| w[0] == w[1]),
        "même identifiant : {ids:?}"
    );
    assert_eq!(
        resultats
            .iter()
            .filter(|r| matches!(r, Ok(FormationNative::Formed { .. })))
            .count(),
        1,
        "un seul appel forme"
    );
    assert_eq!(m.store().count(), 1);
    assert_eq!(nb_incarnations(&store), 1);
    assert_eq!(
        m.formation_native_de(obs(20)).unwrap(),
        Some(FormationNativeEtat::Confirmee(ids[0]))
    );
}

/// Deux managers sur le même store : la formation de l'un est rejouée par
/// l'autre, jamais refaite.
#[test]
fn deux_managers_meme_store() {
    let store = magasin(3);
    let (a, b) = (manager_natif(&store), manager_natif(&store));
    let FormationNative::Formed { engram_id } =
        a.form_native(obs(30), &[NodeId(1), NodeId(2)]).unwrap()
    else {
        panic!("Formed attendu");
    };
    assert_eq!(
        b.form_native(obs(30), &[NodeId(1), NodeId(2)]).unwrap(),
        FormationNative::Replayed { engram_id }
    );
    assert_eq!(nb_incarnations(&store), 1);
}
