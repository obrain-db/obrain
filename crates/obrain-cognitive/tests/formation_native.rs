//! Formation NATIVE d'un engramme par observation durable, sur vrai magasin :
//! idempotence, réouverture, concurrence, définition divergente, entrées et
//! autorité refusées AVANT toute allocation. Les scénarios qui exigent le
//! protocole interne du registre (reprise, état incomplet, entrelacements,
//! provenance, ACK historique) sont des tests unitaires de `formation_native`.

#![cfg(all(feature = "engram", feature = "substrate"))]

use std::sync::Arc;

use obrain_cognitive::InMemoryVectorIndex;
use obrain_cognitive::engram::{
    AbandonOutcome, AtomicEventLedger, CognitiveObservationAdapter, EngramId, EngramManager,
    EngramManagerConfig, FormationNative, FormationNativeError, FormationNativeEtat,
    InMemoryAtomicEventLedger, LedgerOutcome, ObservationDefinition, ObservationId,
    ObservationOutcome, ResolvedState, RevisionError, SourceRevision, SubstrateAtomicEventLedger,
};
use obrain_common::types::{NodeId, Value};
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

    // LECTURE NATIVE du slot après réouverture : l'état RÉVISÉ (membre 3 ajouté,
    // poids de la reconsolidation), pas la version initiale de la formation.
    let (membres, poids) = store
        .writer()
        .read_engram_state(id.0 as u16)
        .unwrap()
        .expect("slot occupé après réouverture");
    let mut tries = membres.clone();
    tries.sort_unstable();
    assert_eq!(tries, vec![1, 2, 3], "membres relus du slot natif");
    let poids = poids.expect("poids présents");
    assert_eq!(poids.len(), membres.len());
    assert!(
        poids.iter().any(|w| *w < 1.0),
        "les poids sont ceux de la révision : {poids:?}"
    );
    // Le cache rechargé et le slot disent la même chose, membre par membre.
    let recharge = m.store().get(id).expect("engramme rechargé");
    for (n, w) in &recharge.ensemble {
        let i = membres.iter().position(|x| u64::from(*x) == n.0).unwrap();
        assert_eq!((*w as f32).to_bits(), poids[i].to_bits(), "poids de {n:?}");
    }

    // REJEU de la révision après formation et réouverture : même identité, aucun
    // second effet, slot inchangé.
    let (rejeu, _) = m
        .revise_with_id(obs(100), id, &[NodeId(3)], 0.5, SourceRevision(0))
        .unwrap();
    assert!(
        matches!(rejeu, ObservationOutcome::Replayed { .. }),
        "{rejeu:?}"
    );
    assert_eq!(m.observation_revision(id).unwrap(), 1, "aucun second effet");
    assert_eq!(
        store.writer().read_engram_state(id.0 as u16).unwrap(),
        Some((membres, Some(poids))),
        "slot inchangé par le rejeu"
    );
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

/// Une identité enregistrée par l'ANCIEN chemin (effet historique) n'est jamais
/// adoptée comme formation native : refus explicite, rien d'alloué.
#[test]
fn identite_de_l_ancien_chemin_n_est_pas_adoptee() {
    let store = magasin(3);
    let m = manager_natif(&store);
    let ancien = CognitiveObservationAdapter::new(SubstrateAtomicEventLedger::new(store.clone()));
    let d = ObservationDefinition::new(&[NodeId(1), NodeId(2)], 0.0).unwrap();
    let mut ressource = b"F:".to_vec();
    ressource.extend_from_slice(&obs(70).0);
    assert_eq!(
        ancien.apply_formation(obs(70), &ressource, &d).unwrap(),
        ObservationOutcome::Formed
    );
    let avant = store.next_engram_id();
    assert_eq!(
        m.form_native(obs(70), &[NodeId(1), NodeId(2)]).unwrap_err(),
        FormationNativeError::HistoriqueNonNatif
    );
    assert_eq!(
        m.formation_native_de(obs(70)).unwrap_err(),
        FormationNativeError::HistoriqueNonNatif
    );
    assert_eq!(store.next_engram_id(), avant, "aucun identifiant consommé");
    assert_eq!(m.store().count(), 0);
    assert_eq!(nb_incarnations(&store), 0);
}

/// Une identité ABANDONNÉE n'est jamais formée.
#[test]
fn identite_abandonnee_refusee() {
    let store = magasin(3);
    let m = manager_natif(&store);
    let adapter = CognitiveObservationAdapter::new(SubstrateAtomicEventLedger::new(store.clone()));
    adapter.abandon(obs(71)).unwrap();
    let avant = store.next_engram_id();
    assert_eq!(
        m.form_native(obs(71), &[NodeId(1), NodeId(2)]).unwrap_err(),
        FormationNativeError::Abandoned
    );
    assert_eq!(
        m.formation_native_de(obs(71)).unwrap_err(),
        FormationNativeError::Abandoned
    );
    assert_eq!(store.next_engram_id(), avant);
    assert_eq!(m.store().count(), 0);
    assert_eq!(nb_incarnations(&store), 0);
}

/// Rejeu d'une formation CONFIRMÉE dont l'engramme a été retiré : refus, jamais
/// de résurrection ni de nouvel engramme.
#[test]
fn rejeu_d_une_formation_retiree_est_refuse() {
    let store = magasin(3);
    let m = manager_natif(&store);
    let FormationNative::Formed { engram_id: id } =
        m.form_native(obs(72), &[NodeId(1), NodeId(2)]).unwrap()
    else {
        panic!("Formed attendu");
    };
    assert!(m.store().remove(id).is_some());
    let avant = store.next_engram_id();
    assert_eq!(
        m.form_native(obs(72), &[NodeId(1), NodeId(2)]).unwrap_err(),
        FormationNativeError::Retiree(id)
    );
    assert_eq!(store.next_engram_id(), avant, "aucun identifiant consommé");
    assert_eq!(m.store().count(), 0, "pas de résurrection");
    assert!(
        store
            .writer()
            .read_engram_state(id.0 as u16)
            .unwrap()
            .is_none_or(|(membres, _)| membres.is_empty()),
        "slot resté vide"
    );
}

/// Rejeu d'une formation CONFIRMÉE dont le slot a disparu : jamais « rejoué »
/// sur un slot vide (état incohérent nommé).
#[test]
fn rejeu_refuse_si_le_slot_d_une_formation_confirmee_est_vide() {
    let store = magasin(3);
    let m = manager_natif(&store);
    let FormationNative::Formed { engram_id: id } =
        m.form_native(obs(73), &[NodeId(1), NodeId(2)]).unwrap()
    else {
        panic!("Formed attendu");
    };
    store
        .writer()
        .set_engram_state(id.0 as u16, Vec::new(), Vec::new())
        .unwrap();
    let e = m.form_native(obs(73), &[NodeId(1), NodeId(2)]).unwrap_err();
    assert!(matches!(e, FormationNativeError::Incoherent(_)), "{e:?}");
}

/// Les refus se lisent et se distinguent : chaque variante a un message propre
/// (le refus est « explicite » pour le consommateur, pas seulement typé).
#[test]
fn les_erreurs_se_lisent_et_se_distinguent() {
    let d = ObservationDefinition::new(&[NodeId(1)], 0.0).unwrap();
    let id = EngramId(7);
    let toutes = [
        FormationNativeError::NonNatif,
        FormationNativeError::RegistreIncompatible,
        FormationNativeError::DefinitionInvalide("x".into()),
        FormationNativeError::IdentityConflict { recorded: d },
        FormationNativeError::Abandoned,
        FormationNativeError::Indeterminate,
        FormationNativeError::HistoriqueNonNatif,
        FormationNativeError::Retiree(id),
        FormationNativeError::SlotDivergent(id),
        FormationNativeError::AdoptionRefusee(id),
        FormationNativeError::Incoherent("y".into()),
        FormationNativeError::Persistance("z".into()),
    ];
    let messages: std::collections::BTreeSet<String> =
        toutes.iter().map(ToString::to_string).collect();
    assert_eq!(
        messages.len(),
        toutes.len(),
        "messages distincts : {messages:?}"
    );
    assert!(messages.iter().all(|m| m.starts_with("formation native")));
    let _: &dyn std::error::Error = &toutes[0];
}

/// Un nœud non représentable (nul, hors `u32`) est refusé avant toute allocation.
#[test]
fn noeud_non_representable_refuse() {
    let store = magasin(2);
    let m = manager_natif(&store);
    let avant = store.next_engram_id();
    for faux in [NodeId(0), NodeId(u64::from(u32::MAX) + 1)] {
        let e = m.form_native(obs(80), &[NodeId(1), faux]).unwrap_err();
        assert!(
            matches!(e, FormationNativeError::DefinitionInvalide(_)),
            "{e:?}"
        );
    }
    assert_eq!(store.next_engram_id(), avant);
    assert_eq!(m.formation_native_de(obs(80)).unwrap(), None);
}

/// Allocateur natif épuisé : refus explicite AVANT d'enregistrer l'identité.
#[test]
fn allocateur_epuise_refuse_avant_enregistrement() {
    let store = magasin(2);
    let m = manager_natif(&store);
    store.raise_engram_floor(1 << 20);
    let e = m.form_native(obs(81), &[NodeId(1), NodeId(2)]).unwrap_err();
    assert!(matches!(e, FormationNativeError::Persistance(_)), "{e:?}");
    assert_eq!(
        m.formation_native_de(obs(81)).unwrap(),
        None,
        "aucun K enregistré"
    );
    assert_eq!(m.store().count(), 0);
}

/// Rejeu d'une formation confirmée dont l'incarnation devient ambiguë, illisible
/// ou de propriété mal typée : refus nommé, jamais un faux `Replayed`.
#[test]
fn rejeu_refuse_sur_une_incarnation_ambigue_illisible_ou_mal_possedee() {
    let incoherent = |e: FormationNativeError, mot: &str| match e {
        FormationNativeError::Incoherent(c) => assert!(c.contains(mot), "{c}"),
        autre => panic!("Incoherent attendu : {autre:?}"),
    };
    let former = |o: u128| {
        let store = magasin(3);
        let m = manager_natif(&store);
        let FormationNative::Formed { engram_id } =
            m.form_native(obs(o), &[NodeId(1), NodeId(2)]).unwrap()
        else {
            panic!("Formed attendu");
        };
        (store, m, engram_id)
    };
    let intrus = |store: &SubstrateStore, id: Value| {
        let n = store.create_node(&["__engram_incarnation__"]);
        store.set_node_property(n, "_engram_id", id);
    };

    // Ambiguë.
    let (store, m, id) = former(82);
    intrus(&store, Value::from(id.0 as i64));
    incoherent(
        m.form_native(obs(82), &[NodeId(1), NodeId(2)]).unwrap_err(),
        "ambiguë",
    );
    // Illisible : une identité mal typée rend la lecture entière illisible.
    let (store, m, _) = former(83);
    intrus(&store, Value::from("sept"));
    incoherent(
        m.form_native(obs(83), &[NodeId(1), NodeId(2)]).unwrap_err(),
        "illisible",
    );
    // Propriété (observation propriétaire) mal typée.
    let (store, m, _) = former(84);
    let noeud = store.nodes_by_label_balayage("__engram_incarnation__")[0];
    store.set_node_property(noeud, "_formation", Value::from(5i64));
    incoherent(
        m.form_native(obs(84), &[NodeId(1), NodeId(2)]).unwrap_err(),
        "mal typé",
    );
}

/// Registre dont les réponses sont scriptées : chaque réponse ambiguë ou
/// refusante du registre devient un refus explicite, sans engramme créé.
struct RegistreScripte {
    domaine: u128,
    mode: Mode,
}

#[derive(Clone, Copy)]
enum Mode {
    Indetermine,
    ApplicationIndeterminee,
    ApplicationAbandonnee,
    ApplicationAncienChemin,
    ApplicationEnConflitDeRevision,
    /// La lecture du registre échoue.
    LectureEnErreur,
    /// Un registre TIERS projette l'état natif réservé en `Applied` et REFUSE
    /// l'acquittement natif.
    AckRefuse,
}

impl AtomicEventLedger for RegistreScripte {
    fn resource_revision(&self, _: &[u8]) -> Result<u64, String> {
        Ok(0)
    }
    fn resource_state(&self, _: &[u8]) -> Result<Option<(Vec<u8>, u64)>, String> {
        Ok(None)
    }
    fn apply_event(
        &self,
        _: &[u8; 16],
        _: &[u8],
        _: &[u8],
        _: u64,
        _: &[u8],
        _: u64,
    ) -> Result<LedgerOutcome, String> {
        Ok(match self.mode {
            Mode::ApplicationIndeterminee => LedgerOutcome::Indeterminate,
            Mode::ApplicationAbandonnee => LedgerOutcome::Abandoned,
            Mode::ApplicationAncienChemin => LedgerOutcome::AlreadyApplied {
                state: vec![0x03],
                revision: 1,
            },
            Mode::ApplicationEnConflitDeRevision => LedgerOutcome::PreconditionFailed {
                current_revision: 9,
            },
            Mode::Indetermine | Mode::LectureEnErreur => LedgerOutcome::Applied,
            Mode::AckRefuse => LedgerOutcome::AlreadyApplied {
                state: etat_natif_reserve(1),
                revision: 1,
            },
        })
    }
    fn resolve(&self, _: &[u8; 16]) -> Result<ResolvedState, String> {
        match self.mode {
            Mode::Indetermine => Ok(ResolvedState::Indeterminate {
                definition: Vec::new(),
                state: Vec::new(),
                revision: 0,
            }),
            Mode::LectureEnErreur => Err("registre illisible".to_string()),
            Mode::AckRefuse => Ok(ResolvedState::Applied {
                definition: Vec::new(),
                state: etat_natif_reserve(1),
                revision: 1,
            }),
            _ => Ok(ResolvedState::NotApplied),
        }
    }
    fn abandon(&self, _: &[u8; 16]) -> Result<AbandonOutcome, String> {
        Err("non scripté".into())
    }
    fn complete_formation(&self, _: &[u8; 16]) -> Result<bool, String> {
        Ok(false)
    }
    fn complete_formation_native(&self, _: &[u8; 16], _: u64) -> Result<bool, String> {
        Ok(false)
    }
    fn domaine_substrat(&self) -> Option<u128> {
        Some(self.domaine)
    }
}

/// Effet natif RÉSERVÉ pour l'engramme `id` : préfixe `0x04` puis l'identifiant
/// en u64 big-endian (format enregistré par le registre).
fn etat_natif_reserve(id: u64) -> Vec<u8> {
    let mut e = vec![0x04];
    e.extend_from_slice(&id.to_be_bytes());
    e
}

#[test]
fn les_reponses_du_registre_deviennent_des_refus_explicites() {
    let cas = [
        (Mode::Indetermine, FormationNativeError::Indeterminate),
        (
            Mode::ApplicationIndeterminee,
            FormationNativeError::Indeterminate,
        ),
        (Mode::ApplicationAbandonnee, FormationNativeError::Abandoned),
        (
            Mode::ApplicationAncienChemin,
            FormationNativeError::HistoriqueNonNatif,
        ),
        (
            Mode::ApplicationEnConflitDeRevision,
            FormationNativeError::Indeterminate,
        ),
    ];
    for (mode, attendu) in cas {
        let store = magasin(2);
        let m = manager_natif(&store).with_observation_ledger(Arc::new(RegistreScripte {
            domaine: store.domaine_id(),
            mode,
        }));
        assert_eq!(
            m.form_native(obs(90), &[NodeId(1), NodeId(2)]).unwrap_err(),
            attendu
        );
        assert_eq!(m.store().count(), 0, "aucun engramme créé");
        assert_eq!(nb_incarnations(&store), 0, "aucune incarnation");
    }
    // Lecture seule : un état indéterminé reste un refus, jamais « absent ».
    let store = magasin(1);
    let m = manager_natif(&store).with_observation_ledger(Arc::new(RegistreScripte {
        domaine: store.domaine_id(),
        mode: Mode::Indetermine,
    }));
    assert_eq!(
        m.formation_native_de(obs(91)).unwrap_err(),
        FormationNativeError::Indeterminate
    );
}

/// Un registre qui échoue en lecture, ou qui REFUSE l'acquittement natif, n'est
/// jamais présenté comme un succès : refus explicite, la formation reste
/// « réservée » et rien n'est annoncé confirmé.
#[test]
fn registre_en_erreur_ou_refusant_l_ack_n_annonce_pas_de_succes() {
    // Lecture du registre en erreur : refus de persistance, rien d'alloué.
    let store = magasin(2);
    let m = manager_natif(&store).with_observation_ledger(Arc::new(RegistreScripte {
        domaine: store.domaine_id(),
        mode: Mode::LectureEnErreur,
    }));
    let avant = store.next_engram_id();
    let e = m.form_native(obs(95), &[NodeId(1), NodeId(2)]).unwrap_err();
    assert!(
        matches!(&e, FormationNativeError::Persistance(c) if c.contains("registre illisible")),
        "{e:?}"
    );
    assert_eq!(store.next_engram_id(), avant, "aucun identifiant consommé");
    assert_eq!(m.store().count(), 0);

    // Registre tiers qui projette l'état réservé en `Applied` et refuse l'ack :
    // l'activation a eu lieu, mais la formation n'est PAS annoncée confirmée.
    let store = magasin(2);
    let m = manager_natif(&store).with_observation_ledger(Arc::new(RegistreScripte {
        domaine: store.domaine_id(),
        mode: Mode::AckRefuse,
    }));
    let e = m.form_native(obs(96), &[NodeId(1), NodeId(2)]).unwrap_err();
    assert!(
        matches!(&e, FormationNativeError::Incoherent(c) if c.contains("acquittement")),
        "{e:?}"
    );
    assert_eq!(
        m.formation_native_de(obs(96)).unwrap(),
        Some(FormationNativeEtat::Reservee(EngramId(1))),
        "jamais confirmée"
    );
}

/// REJEU par un SECOND manager (attaché AVANT la formation, donc au cache qui
/// l'ignore) : l'engramme rendu doit lui être UTILISABLE — présent dans son cache
/// et révisable — pas seulement un identifiant.
#[test]
fn le_rejeu_par_un_second_manager_rend_un_engramme_revisable() {
    let store = magasin(4);
    let (a, b) = (manager_natif(&store), manager_natif(&store));
    let FormationNative::Formed { engram_id } =
        a.form_native(obs(33), &[NodeId(1), NodeId(2)]).unwrap()
    else {
        panic!("Formed attendu");
    };
    assert!(
        b.store().get(engram_id).is_none(),
        "le cache de B ignore l'engramme formé par A"
    );
    assert_eq!(
        b.form_native(obs(33), &[NodeId(1), NodeId(2)]).unwrap(),
        FormationNative::Replayed { engram_id }
    );
    assert!(
        b.store().get(engram_id).is_some(),
        "le rejeu installe l'engramme dans le cache de B"
    );
    let (issue, _) = b
        .revise_with_id(obs(133), engram_id, &[NodeId(3)], 0.5, SourceRevision(0))
        .expect("B révise l'engramme rejoué");
    assert!(
        matches!(issue, ObservationOutcome::Applied { .. }),
        "{issue:?}"
    );
    assert_eq!(nb_incarnations(&store), 1, "toujours une seule incarnation");
}

/// Réviser avec l'identité d'une FORMATION native est un refus, jamais un faux
/// succès ni un second effet.
#[test]
fn une_revision_sur_l_identite_d_une_formation_native_est_refusee() {
    let store = magasin(3);
    let m = manager_natif(&store);
    let FormationNative::Formed { engram_id } =
        m.form_native(obs(34), &[NodeId(1), NodeId(2)]).unwrap()
    else {
        panic!("Formed attendu");
    };
    // Même identité, même définition que la formation (erreur de prédiction 0).
    match m.revise_with_id(
        obs(34),
        engram_id,
        &[NodeId(1), NodeId(2)],
        0.0,
        SourceRevision(0),
    ) {
        // La CAUSE est nommée : l'identité est enregistrée pour une autre
        // ressource (la formation), et l'engramme typé est refusé au rejeu.
        Err(RevisionError::PersistenceFailed(cause)) => {
            assert!(cause.contains("autre ressource"), "{cause}");
            assert!(cause.contains("engramme typé"), "{cause}");
        }
        autre => panic!("refus attendu, reçu {autre:?}"),
    }
    assert_eq!(m.store().get(engram_id).unwrap().revision, 0, "aucun effet");
    assert_eq!(nb_incarnations(&store), 1);
}

/// REJEU APRÈS RÉVISION par un second manager : le cache de B reflète l'état
/// RÉVISÉ du slot (membre ajouté, poids de la reconsolidation), pas la définition
/// initiale ; aucune écriture du slot.
#[test]
fn le_rejeu_apres_revision_installe_l_etat_revise_du_slot() {
    let store = magasin(4);
    let (a, b) = (manager_natif(&store), manager_natif(&store));
    let FormationNative::Formed { engram_id } =
        a.form_native(obs(35), &[NodeId(1), NodeId(2)]).unwrap()
    else {
        panic!("Formed attendu");
    };
    a.revise_with_id(obs(135), engram_id, &[NodeId(3)], 0.5, SourceRevision(0))
        .expect("A révise");
    let slot_avant = store
        .writer()
        .read_engram_state(engram_id.0 as u16)
        .unwrap();
    assert!(b.store().get(engram_id).is_none());

    assert_eq!(
        b.form_native(obs(35), &[NodeId(1), NodeId(2)]).unwrap(),
        FormationNative::Replayed { engram_id }
    );
    let (membres, poids) = slot_avant.clone().expect("slot occupé");
    let poids = poids.expect("poids présents");
    let cache_b = b.store().get(engram_id).expect("cache de B");
    assert_eq!(
        cache_b.ensemble.len(),
        membres.len(),
        "membres du slot révisé"
    );
    for (n, w) in &cache_b.ensemble {
        let i = membres.iter().position(|m| u64::from(*m) == n.0).unwrap();
        assert_eq!((*w as f32).to_bits(), poids[i].to_bits(), "poids de {n:?}");
    }
    assert!(
        cache_b.ensemble.iter().any(|(n, _)| *n == NodeId(3)),
        "le membre ajouté par la révision est présent"
    );
    assert_eq!(
        store
            .writer()
            .read_engram_state(engram_id.0 as u16)
            .unwrap(),
        slot_avant,
        "aucune écriture du slot par le rejeu"
    );
}
