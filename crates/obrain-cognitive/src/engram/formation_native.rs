//! Formation NATIVE d'un engramme par observation durable.
//!
//! Une formation est identifiée par une observation (domaine + K, hachés par
//! l'appelant en [`ObservationId`]). Son identifiant d'engramme est RÉSERVÉ sur
//! l'allocateur natif et enregistré dans le registre durable AVEC l'identité
//! (effet `NATIF_PENDING(id)`) : un rejeu ou un concurrent retrouve l'unique
//! incarnation de l'observation, jamais une seconde.
//!
//! L'activation (état natif + incarnation) est IDEMPOTENTE et décide sur l'état
//! RÉEL du slot et de la vie, jamais par un reset : un répétiteur retardé ne
//! réécrit pas un slot déjà attesté (et révisé entre-temps), un retiré n'est pas
//! ressuscité, un état incomplet est réparé seulement s'il est conforme à la
//! définition. La sérialisation par engramme est celle de `revise_with_id`
//! (intra-processus) ; entre processus, seule la précondition stricte du registre
//! protège l'acquittement.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock};

use obrain_common::types::NodeId;
use obrain_core::graph::traits::GraphStore;
use obrain_substrate::SubstrateStore;
use parking_lot::Mutex;

use super::incarnation::{self, Liaison};
use super::observation::{FormationNativeEtat, ObservationDefinition, ObservationId};
use super::store::EngramStore;
use super::types::{Engram, EngramId};

/// Issue d'une formation native réussie.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormationNative {
    /// Cet appel a réservé, activé et confirmé la formation.
    Formed {
        /// Engramme formé (incarnation attestée).
        engram_id: EngramId,
    },
    /// La formation était déjà confirmée : l'identifiant enregistré est rendu,
    /// aucune écriture.
    Replayed {
        /// Engramme déjà formé.
        engram_id: EngramId,
    },
    /// La formation était réservée mais non confirmée (interruption entre
    /// l'effet et l'acquittement, ou concurrent en cours) : l'activation a été
    /// reprise de façon idempotente puis confirmée.
    Recovered {
        /// Engramme dont l'activation a été reprise.
        engram_id: EngramId,
    },
}

/// Refus ou échec d'une formation native.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FormationNativeError {
    /// Aucun store natif attaché ([`super::EngramManager::attach_substrate_natif`]).
    NonNatif,
    /// Le registre d'observations du manager n'est pas le registre durable du
    /// substrat attaché (volatil, ou d'un autre domaine) : refus avant toute
    /// réservation.
    RegistreIncompatible,
    /// Définition inutilisable : vide, nœud non représentable, absent ou supprimé
    /// de CE substrat (cause jointe). Refusée avant toute réservation.
    DefinitionInvalide(String),
    /// Même identité d'observation, définition différente.
    IdentityConflict {
        /// Définition effectivement enregistrée.
        recorded: ObservationDefinition,
    },
    /// Identité abandonnée.
    Abandoned,
    /// État transactionnel indéterminé : ne pas rejouer en aveugle.
    Indeterminate,
    /// Identité enregistrée par l'ancien chemin (ou comme révision) : ce n'est
    /// pas une formation native.
    HistoriqueNonNatif,
    /// L'incarnation de l'engramme est éteinte : jamais ressuscitée.
    Retiree(EngramId),
    /// Le slot existant ne correspond pas à la définition : jamais écrasé.
    SlotDivergent(EngramId),
    /// L'incarnation de cet identifiant n'appartient pas à cette observation
    /// (formée par une autre, ou hors formation native) : jamais adoptée.
    AdoptionRefusee(EngramId),
    /// Liaison ambiguë, illisible ou état natif incohérent (cause jointe).
    Incoherent(String),
    /// Échec de persistance ou de lecture (cause jointe).
    Persistance(String),
}

impl std::fmt::Display for FormationNativeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NonNatif => f.write_str("formation native : aucun store natif attaché"),
            Self::IdentityConflict { .. } => {
                f.write_str("formation native : identité d'observation déjà enregistrée avec une autre définition")
            }
            Self::RegistreIncompatible => f.write_str(
                "formation native : le registre d'observations n'est pas le registre durable du substrat attaché",
            ),
            Self::DefinitionInvalide(e) => write!(f, "formation native : définition invalide ({e})"),
            Self::Abandoned => f.write_str("formation native : identité abandonnée"),
            Self::Indeterminate => f.write_str("formation native : état transactionnel indéterminé"),
            Self::HistoriqueNonNatif => {
                f.write_str("formation native : identité enregistrée par l'ancien chemin")
            }
            Self::Retiree(id) => write!(f, "formation native : incarnation {id} éteinte, non ressuscitée"),
            Self::AdoptionRefusee(id) => write!(
                f,
                "formation native : l'incarnation de {id} n'appartient pas à cette observation"
            ),
            Self::SlotDivergent(id) => {
                write!(f, "formation native : slot de {id} divergent de la définition, non écrasé")
            }
            Self::Incoherent(e) => write!(f, "formation native : état incohérent ({e})"),
            Self::Persistance(e) => write!(f, "formation native : persistance ({e})"),
        }
    }
}

impl std::error::Error for FormationNativeError {}

/// Verrous de sérialisation par (domaine substrat, engramme), PARTAGÉS par tous
/// les managers du processus : révision et activation d'un même engramme ne
/// s'entrelacent pas, même via deux managers sur le même store.
static VERROUS: LazyLock<Mutex<HashMap<(u128, u64), Arc<Mutex<()>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

pub(crate) fn verrou_partage(domaine: u128, id: EngramId) -> Arc<Mutex<()>> {
    VERROUS
        .lock()
        .entry((domaine, id.0))
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

/// Définition non vide et représentable (slots `u32`).
pub(crate) fn valider_definition(ensemble: &[(NodeId, f64)]) -> Result<(), FormationNativeError> {
    if ensemble.is_empty() {
        return Err(FormationNativeError::DefinitionInvalide(
            "aucun nœud".to_string(),
        ));
    }
    for (n, _) in ensemble {
        if u32::try_from(n.0).is_err() || n.0 == 0 {
            return Err(FormationNativeError::DefinitionInvalide(format!(
                "nœud {n:?} non représentable"
            )));
        }
    }
    Ok(())
}

/// Chaque membre existe (non supprimé) dans CE substrat.
pub(crate) fn valider_membres_vivants(
    store: &SubstrateStore,
    ensemble: &[(NodeId, f64)],
) -> Result<(), FormationNativeError> {
    for (n, _) in ensemble {
        if store.get_node(*n).is_none() {
            return Err(FormationNativeError::DefinitionInvalide(format!(
                "nœud {n:?} absent ou supprimé de ce substrat"
            )));
        }
    }
    Ok(())
}

/// Ressource SYNTHÉTIQUE d'une formation : `b"F:" + 16 octets` de l'observation.
pub(crate) fn ressource_formation(observation_id: ObservationId) -> Vec<u8> {
    let mut r = b"F:".to_vec();
    r.extend_from_slice(&observation_id.0);
    r
}

/// L'incarnation de `engram_id` est-elle VIVANTE et son slot OCCUPÉ ?
/// `Ok(false)` : absente, retirée, hors espace natif ou slot vide. Ambiguë ou
/// illisible : erreur. Lecture seule.
pub(crate) fn slot_vivant_occupe(
    store: &SubstrateStore,
    engram_id: u64,
    proprietaire: Option<&[u8; 16]>,
) -> Result<bool, String> {
    slot_vivant_occupe_apres(store, engram_id, proprietaire, || {})
}

/// Corps de [`slot_vivant_occupe`]. La vie et le propriétaire sont ceux du MÊME
/// nœud, capturé une seule fois (le propriétaire n'est pas relu par une seconde
/// résolution de la liaison). Après la lecture du slot, la liaison est
/// REVALIDÉE : elle doit désigner encore ce nœud, vivant ; une incarnation
/// retirée entre-temps (marqueur posé, slot pas encore effacé) donne `Ok(false)`.
/// `apres_lecture` : point d'entrelacement déterministe des tests (no-op en
/// production), exécuté APRÈS la lecture du slot et AVANT la revalidation.
pub(crate) fn slot_vivant_occupe_apres(
    store: &SubstrateStore,
    engram_id: u64,
    proprietaire: Option<&[u8; 16]>,
    apres_lecture: impl FnOnce(),
) -> Result<bool, String> {
    let noeud = match incarnation::lier(store, engram_id) {
        Liaison::Vivante(n) => n,
        Liaison::Absente | Liaison::Retiree(_) => return Ok(false),
        Liaison::Ambigue => return Err("liaison d'incarnation ambiguë".to_string()),
        Liaison::Illisible(e) => return Err(format!("liaison d'incarnation illisible : {e}")),
    };
    // Provenance : l'incarnation capturée doit appartenir à l'observation demandée.
    if let Some(attendu) = proprietaire
        && incarnation::proprietaire_du_noeud(store, noeud)?.as_ref() != Some(attendu)
    {
        return Ok(false);
    }
    let Ok(slot) = u16::try_from(engram_id) else {
        return Ok(false);
    };
    let lu = store
        .writer()
        .read_engram_state(slot)
        .map_err(|e| e.to_string())?;
    apres_lecture();
    match incarnation::lier(store, engram_id) {
        Liaison::Vivante(n) if n == noeud => {}
        Liaison::Ambigue => return Err("liaison d'incarnation ambiguë".to_string()),
        Liaison::Illisible(e) => return Err(format!("liaison d'incarnation illisible : {e}")),
        Liaison::Absente | Liaison::Retiree(_) | Liaison::Vivante(_) => return Ok(false),
    }
    Ok(lu.is_some_and(|(membres, _)| !membres.is_empty()))
}

/// Ce que l'activation a fait.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Activation {
    /// Incarnation vivante et slot occupé : relecture seule, aucune écriture.
    DejaAttestee,
    /// Slot écrit puis incarnation attestée (état neuf).
    Activee,
    /// Slot déjà conforme mais non attesté (arrêt entre miroir et attestation) :
    /// incarnation attestée, slot non réécrit.
    Reparee,
}

fn slot_u16(id: EngramId) -> Result<u16, FormationNativeError> {
    u16::try_from(id.0).map_err(|_| {
        FormationNativeError::Incoherent(format!("identifiant {id} hors de l'espace natif u16"))
    })
}

fn membres_u32(ensemble: &[(NodeId, f64)]) -> Result<Vec<u32>, FormationNativeError> {
    ensemble
        .iter()
        .map(|(n, _)| {
            u32::try_from(n.0).map_err(|_| {
                FormationNativeError::Incoherent(format!("nœud {n:?} hors de l'espace u32"))
            })
        })
        .collect()
}

/// Active (idempotent) l'engramme `id` d'ensemble `ensemble`, sur l'état RÉEL
/// du slot et de la vie. À appeler sous le verrou par engramme.
pub(crate) fn activer(
    store: &EngramStore,
    id: EngramId,
    ensemble: &[(NodeId, f64)],
    observation_id: ObservationId,
) -> Result<Activation, FormationNativeError> {
    let natif = store.natif().ok_or(FormationNativeError::NonNatif)?;
    let slot = slot_u16(id)?;
    let lu = natif
        .writer()
        .read_engram_state(slot)
        .map_err(|e| FormationNativeError::Persistance(e.to_string()))?;
    let occupe = lu.as_ref().is_some_and(|(m, _)| !m.is_empty());

    match incarnation::lier(&natif, id.0) {
        Liaison::Vivante(_) if occupe => {
            // PROVENANCE : l'incarnation vivante doit être celle de CETTE
            // observation ; sinon un autre K adopterait le slot d'un autre.
            let proprietaire = incarnation::proprietaire(&natif, id.0)
                .map_err(FormationNativeError::Incoherent)?;
            if proprietaire != Some(observation_id.0) {
                return Err(FormationNativeError::AdoptionRefusee(id));
            }
            // Déjà attesté : AUCUNE écriture (une révision a pu réussir depuis).
            if store.get(id).is_none() {
                let (membres, poids) = lu.expect("slot occupé");
                let poids = poids.unwrap_or_default();
                let reconstruit: Vec<(NodeId, f64)> = membres
                    .iter()
                    .enumerate()
                    .map(|(i, &m)| {
                        (
                            NodeId(u64::from(m)),
                            poids.get(i).copied().map_or(1.0, f64::from),
                        )
                    })
                    .collect();
                store.installer_en_cache(Engram::new(id, reconstruit));
            }
            Ok(Activation::DejaAttestee)
        }
        Liaison::Vivante(_) => Err(FormationNativeError::Incoherent(format!(
            "incarnation de {id} vivante mais slot vide"
        ))),
        Liaison::Retiree(_) => Err(FormationNativeError::Retiree(id)),
        Liaison::Ambigue => Err(FormationNativeError::Incoherent(
            "liaison d'incarnation ambiguë".to_string(),
        )),
        Liaison::Illisible(e) => Err(FormationNativeError::Incoherent(format!(
            "liaison d'incarnation illisible : {e}"
        ))),
        Liaison::Absente => {
            let membres = membres_u32(ensemble)?;
            valider_membres_vivants(&natif, ensemble)?;
            let reparation = if occupe {
                // État incomplet : conforme à la définition, ou refusé.
                let (existants, poids_existants) = lu.expect("slot occupé");
                // Membres ET poids : un poids absent ou divergent n'est pas la
                // définition (jamais « réparé » en l'écrasant).
                let Some(poids_existants) = poids_existants else {
                    return Err(FormationNativeError::SlotDivergent(id));
                };
                if poids_existants.len() != existants.len() {
                    return Err(FormationNativeError::SlotDivergent(id));
                }
                let mut a: Vec<(u32, u32)> = existants
                    .iter()
                    .zip(&poids_existants)
                    .map(|(m, w)| (*m, w.to_bits()))
                    .collect();
                let mut b: Vec<(u32, u32)> = membres
                    .iter()
                    .zip(ensemble)
                    .map(|(m, (_, w))| (*m, (*w as f32).to_bits()))
                    .collect();
                a.sort_unstable();
                b.sort_unstable();
                if a != b {
                    return Err(FormationNativeError::SlotDivergent(id));
                }
                true
            } else {
                let poids: Vec<f32> = ensemble.iter().map(|(_, w)| *w as f32).collect();
                natif
                    .writer()
                    .set_engram_state(slot, membres.clone(), poids)
                    .map_err(|e| FormationNativeError::Persistance(e.to_string()))?;
                false
            };
            for n in &membres {
                natif
                    .writer()
                    .ensure_engram_bit(*n, slot)
                    .map_err(|e| FormationNativeError::Persistance(e.to_string()))?;
            }
            incarnation::attester_pour(&natif, id.0, &observation_id.0)
                .map_err(FormationNativeError::Persistance)?;
            // Une incarnation préexistante d'un autre propriétaire n'est jamais
            // adoptée (réparation d'un slot conforme comprise).
            if incarnation::proprietaire(&natif, id.0).map_err(FormationNativeError::Incoherent)?
                != Some(observation_id.0)
            {
                return Err(FormationNativeError::AdoptionRefusee(id));
            }
            if store.get(id).is_none() {
                store.installer_en_cache(Engram::new(id, ensemble.to_vec()));
            }
            Ok(if reparation {
                Activation::Reparee
            } else {
                Activation::Activee
            })
        }
    }
}

/// Réhydrate, en LECTURE SEULE, le cache d'un manager qui REJOUE une formation
/// confirmée : lit l'incarnation vivante de CETTE observation et son slot, et
/// installe l'engramme dans le cache s'il y manque (état RÉVISÉ du slot).
///
/// Structurellement incapable d'écrire : elle n'appelle ni `activer`, ni aucune
/// primitive d'écriture du substrat, du registre ou de l'incarnation. Rend
/// `Ok(true)` si la projection a été installée ICI (et seulement dans ce cas
/// l'appelant peut la retirer), `Ok(false)` si le cache l'avait déjà.
pub(crate) fn rehydrater(
    store: &EngramStore,
    id: EngramId,
    observation_id: ObservationId,
) -> Result<bool, FormationNativeError> {
    let natif = store.natif().ok_or(FormationNativeError::NonNatif)?;
    let slot = slot_u16(id)?;
    // La liaison doit être VIVANTE ; le propriétaire est relu ensuite par
    // `proprietaire`, qui re-résout la liaison (aucun NodeId n'est conservé ici).
    match incarnation::lier(&natif, id.0) {
        Liaison::Vivante(_) => {}
        Liaison::Retiree(_) => return Err(FormationNativeError::Retiree(id)),
        Liaison::Absente => {
            return Err(FormationNativeError::Incoherent(format!(
                "incarnation de {id} absente"
            )));
        }
        Liaison::Ambigue => {
            return Err(FormationNativeError::Incoherent(
                "liaison d'incarnation ambiguë".to_string(),
            ));
        }
        Liaison::Illisible(e) => {
            return Err(FormationNativeError::Incoherent(format!(
                "liaison d'incarnation illisible : {e}"
            )));
        }
    }
    let proprietaire =
        incarnation::proprietaire(&natif, id.0).map_err(FormationNativeError::Incoherent)?;
    if proprietaire != Some(observation_id.0) {
        return Err(FormationNativeError::AdoptionRefusee(id));
    }
    let lu = natif
        .writer()
        .read_engram_state(slot)
        .map_err(|e| FormationNativeError::Persistance(e.to_string()))?;
    let Some((membres, poids)) = lu.filter(|(m, _)| !m.is_empty()) else {
        return Err(FormationNativeError::Incoherent(format!(
            "incarnation de {id} vivante mais slot vide"
        )));
    };
    if store.get(id).is_some() {
        return Ok(false);
    }
    let poids = poids.unwrap_or_default();
    let reconstruit: Vec<(NodeId, f64)> = membres
        .iter()
        .enumerate()
        .map(|(i, &m)| {
            (
                NodeId(u64::from(m)),
                poids.get(i).copied().map_or(1.0, f64::from),
            )
        })
        .collect();
    store.installer_en_cache(Engram::new(id, reconstruit));
    Ok(true)
}

/// Un état enregistré en [`FormationNativeEtat`] → identifiant.
pub(crate) fn id_de(etat: FormationNativeEtat) -> EngramId {
    match etat {
        FormationNativeEtat::Reservee(id) | FormationNativeEtat::Confirmee(id) => id,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engram::manager::{EngramManager, EngramManagerConfig};
    use crate::engram::observation::{
        AtomicEventLedger, CognitiveObservationAdapter, FormationNativeIssue,
        FormationNativeLecture, InMemoryAtomicEventLedger, ObservationOutcome, ResolvedState,
        SourceRevision,
    };
    use crate::engram::observation_substrate::SubstrateAtomicEventLedger;
    use crate::engram::traits::{InMemoryVectorIndex, VectorIndex};
    use obrain_common::types::Value;
    use obrain_core::graph::traits::GraphStoreMut;

    fn obs(n: u128) -> ObservationId {
        ObservationId::from_u128(0xF100_0000_0000_0000 + n)
    }

    fn magasin(nb: usize) -> Arc<SubstrateStore> {
        let store = Arc::new(SubstrateStore::open_memory().unwrap());
        for _ in 0..nb {
            store.create_node(&["membre"]);
        }
        store
    }

    fn manager_natif(store: &Arc<SubstrateStore>) -> EngramManager {
        let m = EngramManager::new(
            EngramManagerConfig::default(),
            Arc::new(InMemoryVectorIndex::new()),
        );
        m.attach_substrate_natif(store.clone());
        m
    }

    fn adapter(
        store: &Arc<SubstrateStore>,
    ) -> CognitiveObservationAdapter<SubstrateAtomicEventLedger> {
        CognitiveObservationAdapter::new(SubstrateAtomicEventLedger::new(store.clone()))
    }

    fn def(nodes: &[NodeId]) -> ObservationDefinition {
        ObservationDefinition::new(nodes, 0.0).unwrap()
    }

    /// Réserve un identifiant natif et enregistre l'effet `NATIF_PENDING` (la
    /// formation est interrompue avant toute activation).
    fn reserver(store: &Arc<SubstrateStore>, o: ObservationId, nodes: &[NodeId]) -> EngramId {
        let id = EngramId(u64::from(store.reserve_engram_id().unwrap()));
        let issue = adapter(store)
            .apply_formation_native(o, &ressource_formation(o), &def(nodes), id)
            .unwrap();
        assert_eq!(issue, FormationNativeIssue::Reservee);
        id
    }

    fn slot_de(store: &SubstrateStore, id: EngramId) -> Option<(Vec<u32>, Option<Vec<f32>>)> {
        store.writer().read_engram_state(id.0 as u16).unwrap()
    }

    fn nb_incarnations(store: &SubstrateStore) -> usize {
        store
            .nodes_by_label_balayage("__engram_incarnation__")
            .len()
    }

    /// Une formation NATIVE n'est ni lue comme faite par le décodage historique,
    /// ni acquittée par l'ACK historique, ni tenue pour Applied par la projection
    /// historique `resolve` ; elle se reprend après interruption.
    #[test]
    fn lecture_et_ack_historiques_ne_valident_pas_une_formation_native() {
        let store = magasin(3);
        let m = manager_natif(&store);
        let a = adapter(&store);
        let n = [NodeId(1), NodeId(2)];
        let id = reserver(&store, obs(1), &n);

        assert_eq!(
            a.apply_formation(obs(1), &ressource_formation(obs(1)), &def(&n))
                .unwrap(),
            ObservationOutcome::Indeterminate,
            "décodage historique : jamais « déjà formée »"
        );
        assert!(
            !a.complete_formation(obs(1)).unwrap(),
            "ACK historique sans effet"
        );
        // Projection historique : indéterminée tant que non confirmée.
        assert!(matches!(
            a.resolve(obs(1)).unwrap(),
            ResolvedState::Indeterminate { .. }
        ));
        assert_eq!(
            a.lire_formation_native(obs(1)).unwrap(),
            FormationNativeLecture::Native(FormationNativeEtat::Reservee(id))
        );
        assert!(
            !a.complete_formation_native(obs(1), id).unwrap(),
            "pas d'acquittement sans incarnation ni slot"
        );
        assert!(
            !a.complete_formation_native(obs(1), EngramId(id.0 + 1))
                .unwrap()
        );

        // Reprise : activation puis ACK natif.
        assert_eq!(
            m.form_native(obs(1), &n).unwrap(),
            FormationNative::Recovered { engram_id: id }
        );
        assert!(matches!(
            a.resolve(obs(1)).unwrap(),
            ResolvedState::Applied { .. }
        ));
        assert_eq!(
            a.lire_formation_native(obs(1)).unwrap(),
            FormationNativeLecture::Native(FormationNativeEtat::Confirmee(id))
        );
        assert!(
            !a.complete_formation_native(obs(1), id).unwrap(),
            "déjà confirmée"
        );

        // Les anciens PENDING à un octet restent Applied (non régressif).
        let ancien =
            CognitiveObservationAdapter::new(SubstrateAtomicEventLedger::new(store.clone()));
        assert_eq!(
            ancien
                .apply_formation(obs(2), &ressource_formation(obs(2)), &def(&n))
                .unwrap(),
            ObservationOutcome::Formed
        );
        assert!(matches!(
            ancien.resolve(obs(2)).unwrap(),
            ResolvedState::Applied { .. }
        ));
        assert!(ancien.complete_formation(obs(2)).unwrap());
    }

    /// État incomplet (slot écrit, jamais attesté) : réparé SANS réécriture s'il
    /// est conforme (membres ET poids) ; slot divergent (poids, membres) refusé,
    /// jamais écrasé, aucune incarnation.
    #[test]
    fn etat_incomplet_repare_et_slot_divergent_refuse() {
        let ecrire_slot = |store: &Arc<SubstrateStore>, id: EngramId, ens: Vec<(NodeId, f64)>| {
            let hist = EngramManager::new(
                EngramManagerConfig::default(),
                Arc::new(InMemoryVectorIndex::new()),
            );
            hist.attach_substrate(store.writer_arc());
            hist.store().insert(Engram::new(id, ens));
        };
        let n = [NodeId(1), NodeId(2)];

        // Conforme : réparé, slot non réécrit.
        let store = magasin(3);
        let m = manager_natif(&store);
        let id = reserver(&store, obs(10), &n);
        ecrire_slot(&store, id, vec![(NodeId(1), 1.0), (NodeId(2), 1.0)]);
        let avant = slot_de(&store, id);
        assert_eq!(nb_incarnations(&store), 0);
        assert_eq!(
            m.form_native(obs(10), &n).unwrap(),
            FormationNative::Recovered { engram_id: id }
        );
        assert_eq!(slot_de(&store, id), avant, "slot conforme non réécrit");
        assert_eq!(nb_incarnations(&store), 1);

        // Poids divergents.
        let store = magasin(3);
        let m = manager_natif(&store);
        let id = reserver(&store, obs(11), &n);
        ecrire_slot(&store, id, vec![(NodeId(1), 1.0), (NodeId(2), 0.5)]);
        let avant = slot_de(&store, id);
        assert_eq!(
            m.form_native(obs(11), &n).unwrap_err(),
            FormationNativeError::SlotDivergent(id)
        );
        assert_eq!(slot_de(&store, id), avant, "slot divergent non écrasé");
        assert_eq!(nb_incarnations(&store), 0);
        assert_eq!(
            m.formation_native_de(obs(11)).unwrap(),
            Some(FormationNativeEtat::Reservee(id)),
            "jamais confirmée"
        );

        // Membres divergents.
        let store = magasin(3);
        let m = manager_natif(&store);
        let id = reserver(&store, obs(12), &n);
        ecrire_slot(&store, id, vec![(NodeId(1), 1.0), (NodeId(3), 1.0)]);
        assert_eq!(
            m.form_native(obs(12), &n).unwrap_err(),
            FormationNativeError::SlotDivergent(id)
        );
        assert_eq!(nb_incarnations(&store), 0);
    }

    /// RÉPÉTITEUR RETARDÉ : B a lu PENDING ; entre-temps A reprend et une
    /// révision réussit ; B retombe sur « déjà attesté » — slot et révision
    /// inchangés, aucune réécriture de la version initiale.
    #[test]
    fn repetiteur_retarde_ne_reecrit_pas_un_slot_deja_revise() {
        let store = magasin(4);
        let m = manager_natif(&store);
        let n = [NodeId(1), NodeId(2)];
        let id = reserver(&store, obs(20), &n);

        let r = m
            .form_native_avec(
                obs(20),
                &n,
                || {
                    // A : reprise complète, puis révision réussie.
                    assert_eq!(
                        m.form_native(obs(20), &n).unwrap(),
                        FormationNative::Recovered { engram_id: id }
                    );
                    let (issue, _) = m
                        .revise_with_id(obs(120), id, &[NodeId(3)], 0.5, SourceRevision(0))
                        .unwrap();
                    assert!(
                        matches!(issue, ObservationOutcome::Applied { .. }),
                        "{issue:?}"
                    );
                },
                || {},
            )
            .unwrap();
        assert_eq!(r, FormationNative::Recovered { engram_id: id });
        let revise = m.store().get(id).unwrap();
        assert_eq!(revise.revision, 1, "la révision de A est conservée");
        assert!(
            revise.ensemble.iter().any(|(x, _)| *x == NodeId(3)),
            "membre révisé conservé"
        );
        let (membres, _) = slot_de(&store, id).unwrap();
        assert!(
            membres.contains(&3),
            "le slot révisé n'a pas été remis à zéro"
        );
        assert_eq!(nb_incarnations(&store), 1);
    }

    /// RETRAIT entre la lecture et l'activation : pas de résurrection.
    #[test]
    fn retrait_avant_activation_ne_ressuscite_pas() {
        let store = magasin(3);
        let m = manager_natif(&store);
        let n = [NodeId(1), NodeId(2)];
        let id = reserver(&store, obs(30), &n);
        let r = m.form_native_avec(
            obs(30),
            &n,
            || {
                m.form_native(obs(30), &n).unwrap();
                m.store().remove(id).expect("retrait");
            },
            || {},
        );
        assert_eq!(r.unwrap_err(), FormationNativeError::Retiree(id));
        assert!(
            slot_de(&store, id).is_none_or(|(m, _)| m.is_empty()),
            "slot resté vide"
        );
        assert_eq!(m.store().count(), 0);
    }

    /// RETRAIT entre l'activation et l'acquittement : jamais confirmée ni
    /// ressuscitée, y compris au rejeu.
    #[test]
    fn retrait_avant_acquittement_ni_confirme_ni_ressuscite() {
        let store = magasin(3);
        let m = manager_natif(&store);
        let n = [NodeId(1), NodeId(2)];
        let r = m.form_native_avec(
            obs(31),
            &n,
            || {},
            || {
                let id = EngramId(1);
                m.store().remove(id).expect("retrait");
            },
        );
        let id = EngramId(1);
        assert_eq!(r.unwrap_err(), FormationNativeError::Retiree(id));
        assert_eq!(
            m.formation_native_de(obs(31)).unwrap(),
            Some(FormationNativeEtat::Reservee(id)),
            "jamais confirmée"
        );
        assert_eq!(
            m.form_native(obs(31), &n).unwrap_err(),
            FormationNativeError::Retiree(id)
        );
        assert_eq!(m.store().count(), 0);
        assert!(slot_de(&store, id).is_none_or(|(m, _)| m.is_empty()));
    }

    /// PROVENANCE : un autre K ne peut pas adopter le slot vivant de K1, ni celui
    /// d'un engramme formé hors formation native.
    #[test]
    fn un_autre_k_n_adopte_pas_un_slot_vivant() {
        let store = magasin(4);
        let m = manager_natif(&store);
        let n = [NodeId(1), NodeId(2)];
        let FormationNative::Formed { engram_id: x } = m.form_native(obs(40), &n).unwrap() else {
            panic!("Formed attendu");
        };
        // Registre altéré : K2 enregistré avec l'identifiant de K1.
        let issue = adapter(&store)
            .apply_formation_native(obs(41), &ressource_formation(obs(41)), &def(&n), x)
            .unwrap();
        assert_eq!(issue, FormationNativeIssue::Reservee);
        let avant = slot_de(&store, x);
        assert_eq!(
            m.form_native(obs(41), &n).unwrap_err(),
            FormationNativeError::AdoptionRefusee(x)
        );
        assert_eq!(slot_de(&store, x), avant, "slot de K1 intact");
        assert_eq!(
            m.formation_native_de(obs(41)).unwrap(),
            Some(FormationNativeEtat::Reservee(x)),
            "K2 jamais confirmée"
        );
        // L'ACK du registre refuse lui aussi : l'incarnation n'est pas à K2.
        assert!(
            !adapter(&store)
                .complete_formation_native(obs(41), x)
                .unwrap()
        );

        // Engramme formé HORS formation native : pas d'adoption non plus.
        let hors = m.store().form(&[NodeId(3), NodeId(4)]).unwrap();
        let issue = adapter(&store)
            .apply_formation_native(
                obs(42),
                &ressource_formation(obs(42)),
                &def(&[NodeId(3), NodeId(4)]),
                hors,
            )
            .unwrap();
        assert_eq!(issue, FormationNativeIssue::Reservee);
        assert_eq!(
            m.form_native(obs(42), &[NodeId(3), NodeId(4)]).unwrap_err(),
            FormationNativeError::AdoptionRefusee(hors)
        );
    }

    /// Les verrous d'un même (domaine, engramme) sont PARTAGÉS entre managers.
    #[test]
    fn le_verrou_d_engramme_est_partage_entre_managers() {
        let store = magasin(1);
        let (a, b) = (manager_natif(&store), manager_natif(&store));
        let _ = (&a, &b);
        let d = store.domaine_id();
        assert!(Arc::ptr_eq(
            &verrou_partage(d, EngramId(5)),
            &verrou_partage(d, EngramId(5))
        ));
        assert!(!Arc::ptr_eq(
            &verrou_partage(d, EngramId(5)),
            &verrou_partage(d, EngramId(6))
        ));
        assert!(!Arc::ptr_eq(
            &verrou_partage(d, EngramId(5)),
            &verrou_partage(d + 1, EngramId(5))
        ));
    }

    /// Le registre MÉMOIRE sait lui aussi réserver, lire et confirmer une
    /// formation native, avec l'identifiant ENREGISTRÉ pour un rejeu.
    #[test]
    fn registre_memoire_formation_native() {
        let a = CognitiveObservationAdapter::new(InMemoryAtomicEventLedger::new());
        let d = def(&[NodeId(1)]);
        let autre = def(&[NodeId(2)]);
        let o = obs(50);
        let r = ressource_formation(o);
        assert_eq!(
            a.lire_formation_native(o).unwrap(),
            FormationNativeLecture::Absente
        );
        assert_eq!(
            a.apply_formation_native(o, &r, &d, EngramId(7)).unwrap(),
            FormationNativeIssue::Reservee
        );
        assert!(matches!(
            a.resolve(o).unwrap(),
            ResolvedState::Indeterminate { .. }
        ));
        assert_eq!(
            a.apply_formation_native(o, &r, &d, EngramId(9)).unwrap(),
            FormationNativeIssue::Enregistree(FormationNativeEtat::Reservee(EngramId(7)))
        );
        assert!(matches!(
            a.apply_formation_native(o, &r, &autre, EngramId(7))
                .unwrap(),
            FormationNativeIssue::IdentityConflict { .. }
        ));
        assert!(!a.complete_formation_native(o, EngramId(9)).unwrap());
        assert!(a.complete_formation_native(o, EngramId(7)).unwrap());
        assert_eq!(
            a.lire_formation_native(o).unwrap(),
            FormationNativeLecture::Native(FormationNativeEtat::Confirmee(EngramId(7)))
        );
        assert!(matches!(
            a.resolve(o).unwrap(),
            ResolvedState::Applied { .. }
        ));
        // Une identité de formation native n'est jamais lue comme une RÉVISION :
        // `apply` sur la même identité (même définition) reste indéterminé.
        let revision = crate::engram::observation::ResultingState {
            ensemble: Vec::new(),
            strength: 0.5,
            recall_count: 0,
        };
        assert_eq!(
            a.apply(o, EngramId(7), b"E:", &d, SourceRevision(0), &revision, 1)
                .unwrap(),
            ObservationOutcome::Indeterminate
        );
        // Registre sans ack natif (méthode par défaut du trait) : refus nommé.
        struct SansAck;
        impl AtomicEventLedger for SansAck {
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
            ) -> Result<crate::engram::observation::LedgerOutcome, String> {
                Err("x".into())
            }
            fn resolve(&self, _: &[u8; 16]) -> Result<ResolvedState, String> {
                Err("x".into())
            }
            fn abandon(
                &self,
                _: &[u8; 16],
            ) -> Result<crate::engram::observation::AbandonOutcome, String> {
                Err("x".into())
            }
            fn complete_formation(&self, _: &[u8; 16]) -> Result<bool, String> {
                Ok(false)
            }
        }
        assert!(SansAck.complete_formation_native(&o.0, 7).is_err());
    }

    fn store_natif(store: &Arc<SubstrateStore>) -> EngramStore {
        let es = EngramStore::new(None);
        es.attach_substrate_store(store.clone());
        es
    }

    fn incarnation_factice(store: &SubstrateStore, id: Value) {
        let n = store.create_node(&["__engram_incarnation__"]);
        store.set_node_property(n, "_engram_id", id);
    }

    /// `activer` refuse, sans écrire, les états incohérents : incarnation vivante
    /// au slot vide ; liaison ambiguë ; liaison illisible.
    #[test]
    fn activer_refuse_les_etats_incoherents() {
        let n = [NodeId(1), NodeId(2)];
        let ens: Vec<(NodeId, f64)> = n.iter().map(|&x| (x, 1.0)).collect();

        // Vivante mais slot vide.
        let store = magasin(3);
        let m = manager_natif(&store);
        let FormationNative::Formed { engram_id: id } = m.form_native(obs(60), &n).unwrap() else {
            panic!("Formed attendu");
        };
        store
            .writer()
            .set_engram_state(id.0 as u16, Vec::new(), Vec::new())
            .unwrap();
        let e = activer(m.store(), id, &ens, obs(60)).unwrap_err();
        assert!(
            matches!(&e, FormationNativeError::Incoherent(c) if c.contains("slot vide")),
            "{e:?}"
        );

        // Liaison ambiguë : deux nœuds revendiquent l'identifiant.
        let store = magasin(3);
        incarnation_factice(&store, Value::from(3i64));
        incarnation_factice(&store, Value::from(3i64));
        let e = activer(&store_natif(&store), EngramId(3), &ens, obs(61)).unwrap_err();
        assert!(
            matches!(&e, FormationNativeError::Incoherent(c) if c.contains("ambiguë")),
            "{e:?}"
        );

        // Liaison illisible : identité mal typée.
        let store = magasin(3);
        incarnation_factice(&store, Value::from("trois"));
        let e = activer(&store_natif(&store), EngramId(4), &ens, obs(62)).unwrap_err();
        assert!(
            matches!(&e, FormationNativeError::Incoherent(c) if c.contains("illisible")),
            "{e:?}"
        );
        assert!(slot_de(&store, EngramId(4)).is_none_or(|(m, _)| m.is_empty()));
    }

    /// Un slot qui n'a pas de zone de poids n'est PAS la définition : refusé,
    /// jamais attesté ni écrasé.
    #[test]
    fn slot_sans_poids_est_divergent() {
        let store = magasin(3);
        let m = manager_natif(&store);
        let n = [NodeId(1), NodeId(2)];
        let id = reserver(&store, obs(63), &n);
        store
            .writer()
            .set_engram_members(id.0 as u16, vec![1, 2])
            .unwrap();
        let avant = slot_de(&store, id);
        assert_eq!(
            m.form_native(obs(63), &n).unwrap_err(),
            FormationNativeError::SlotDivergent(id)
        );
        assert_eq!(slot_de(&store, id), avant, "slot non écrasé");
        assert_eq!(nb_incarnations(&store), 0, "aucune attestation");
    }

    /// Un identifiant ENREGISTRÉ hors de l'espace natif (registre altéré) est
    /// refusé : aucun slot, aucune incarnation.
    #[test]
    fn un_identifiant_enregistre_hors_de_l_espace_natif_est_refuse() {
        let store = magasin(3);
        let m = manager_natif(&store);
        let n = [NodeId(1), NodeId(2)];
        let issue = adapter(&store)
            .apply_formation_native(
                obs(64),
                &ressource_formation(obs(64)),
                &def(&n),
                EngramId(70_000),
            )
            .unwrap();
        assert_eq!(issue, FormationNativeIssue::Reservee);
        let e = m.form_native(obs(64), &n).unwrap_err();
        assert!(
            matches!(&e, FormationNativeError::Incoherent(c) if c.contains("hors de l'espace")),
            "{e:?}"
        );
        assert_eq!(nb_incarnations(&store), 0);
        assert_eq!(m.store().count(), 0);
    }

    /// REPRISE par un second manager dont le cache ignore l'engramme : elle
    /// reconstruit le cache depuis le SLOT (état déjà révisé), pas depuis la
    /// définition initiale ; aucune écriture.
    #[test]
    fn la_reprise_reconstruit_le_cache_depuis_le_slot() {
        let store = magasin(4);
        let (a, b) = (manager_natif(&store), manager_natif(&store));
        let n = [NodeId(1), NodeId(2)];
        let id = reserver(&store, obs(65), &n);
        // A active (état attesté) mais ne confirme pas ; une révision réussit.
        let ens: Vec<(NodeId, f64)> = n.iter().map(|&x| (x, 1.0)).collect();
        assert_eq!(
            activer(a.store(), id, &ens, obs(65)).unwrap(),
            Activation::Activee
        );
        a.revise_with_id(obs(165), id, &[NodeId(3)], 0.5, SourceRevision(0))
            .unwrap();
        let avant = slot_de(&store, id);
        assert!(
            b.store().get(id).is_none(),
            "le cache de B ignore l'engramme"
        );

        assert_eq!(
            b.form_native(obs(65), &n).unwrap(),
            FormationNative::Recovered { engram_id: id }
        );
        assert_eq!(slot_de(&store, id), avant, "aucune écriture du slot");
        let recharge = b.store().get(id).expect("cache reconstruit");
        assert!(
            recharge.ensemble.iter().any(|(x, _)| *x == NodeId(3)),
            "l'état RÉVISÉ du slot, pas la définition initiale : {:?}",
            recharge.ensemble
        );
    }

    /// Un acquittement natif pour une identité inconnue n'acquitte rien.
    #[test]
    fn acquittement_d_une_identite_inconnue_refuse() {
        let store = magasin(1);
        assert!(
            !adapter(&store)
                .complete_formation_native(obs(66), EngramId(1))
                .unwrap()
        );
    }

    fn manager_avec_index(
        store: &Arc<SubstrateStore>,
    ) -> (EngramManager, Arc<InMemoryVectorIndex>) {
        let index = Arc::new(InMemoryVectorIndex::new());
        let m = EngramManager::new(EngramManagerConfig::default(), index.clone());
        m.attach_substrate_natif(store.clone());
        (m, index)
    }

    fn dans_l_index(index: &InMemoryVectorIndex, requete: &[f64], id: EngramId) -> bool {
        index
            .nearest(requete, 10)
            .iter()
            .any(|(k, _)| *k == id.to_string())
    }

    /// RETRAIT observé ENTRE l'installation de la projection et le recontrôle
    /// final : refus nommé, et la SEULE projection installée (cache + index) est
    /// retirée. Aucun effet durable : registre, incarnation (toujours éteinte) et
    /// slot (resté vide) ne sont pas modifiés par le rejeu.
    #[test]
    fn rejeu_avec_retrait_avant_le_recontrole_ne_laisse_aucune_projection() {
        let store = magasin(3);
        let (a, _) = manager_avec_index(&store);
        let (b, index_b) = manager_avec_index(&store);
        let n = [NodeId(1), NodeId(2)];
        let FormationNative::Formed { engram_id: id } = a.form_native(obs(70), &n).unwrap() else {
            panic!("Formed attendu");
        };
        let requete = a.store().get(id).unwrap().spectral_signature;
        assert_ne!(requete.len(), 0, "signature spectrale non vide");
        assert!(
            b.store().get(id).is_none(),
            "le cache de B ignore l'engramme"
        );
        let incarnations = nb_incarnations(&store);

        let r = b.form_native_complet(
            obs(70),
            &n,
            || {},
            || {},
            || {
                a.store().remove(id).expect("retrait pendant le rejeu");
            },
        );
        assert_eq!(r.unwrap_err(), FormationNativeError::Retiree(id));

        // Aucune projection obsolète.
        assert!(b.store().get(id).is_none(), "cache de B nettoyé");
        assert!(!dans_l_index(&index_b, &requete, id), "index de B nettoyé");
        // Aucun effet durable du rejeu.
        assert!(slot_de(&store, id).is_none_or(|(m, _)| m.is_empty()));
        assert_eq!(nb_incarnations(&store), incarnations);
        assert!(matches!(
            incarnation::lier(&store, id.0),
            Liaison::Retiree(_)
        ));
        assert_eq!(
            b.formation_native_de(obs(70)).unwrap(),
            Some(FormationNativeEtat::Confirmee(id)),
            "le registre n'est pas modifié par le rejeu"
        );
    }

    /// Un rejeu qui réussit projette bien (cache + index). Un retrait POSTÉRIEUR à
    /// son dernier point de validation n'est pas observé par ce rejeu — et le
    /// retrait n'invalide pas les caches des autres managers (limite connue) —
    /// mais le rejeu SUIVANT est jugé sur l'état courant : refus nommé.
    #[test]
    fn un_retrait_posterieur_au_dernier_point_de_validation_est_juge_au_rejeu_suivant() {
        let store = magasin(3);
        let (a, _) = manager_avec_index(&store);
        let (b, index_b) = manager_avec_index(&store);
        let n = [NodeId(1), NodeId(2)];
        let FormationNative::Formed { engram_id: id } = a.form_native(obs(71), &n).unwrap() else {
            panic!("Formed attendu");
        };
        let requete = a.store().get(id).unwrap().spectral_signature;

        assert_eq!(
            b.form_native(obs(71), &n).unwrap(),
            FormationNative::Replayed { engram_id: id }
        );
        assert!(b.store().get(id).is_some(), "projection installée dans B");
        assert!(dans_l_index(&index_b, &requete, id), "index de B alimenté");

        // Retrait APRÈS le dernier point de validation.
        a.store().remove(id).expect("retrait");
        assert!(
            b.store().get(id).is_some(),
            "limite connue : le retrait n'invalide pas le cache d'un autre manager"
        );
        assert_eq!(
            b.form_native(obs(71), &n).unwrap_err(),
            FormationNativeError::Retiree(id),
            "le rejeu suivant est jugé sur l'état courant"
        );
    }

    /// `rehydrater` refuse sans JAMAIS écrire : incarnation absente, ambiguë,
    /// d'un autre propriétaire, ou au slot vide.
    #[test]
    fn rehydrater_refuse_sans_ecrire() {
        let store = magasin(3);
        let m = manager_natif(&store);
        let n = [NodeId(1), NodeId(2)];
        let FormationNative::Formed { engram_id: id } = m.form_native(obs(72), &n).unwrap() else {
            panic!("Formed attendu");
        };
        let es = store_natif(&store);
        let (slot_avant, incarnations) = (slot_de(&store, id), nb_incarnations(&store));

        // Autre propriétaire : jamais adopté.
        assert_eq!(
            rehydrater(&es, id, obs(73)).unwrap_err(),
            FormationNativeError::AdoptionRefusee(id)
        );
        // Incarnation absente.
        let e = rehydrater(&es, EngramId(60), obs(72)).unwrap_err();
        assert!(
            matches!(&e, FormationNativeError::Incoherent(c) if c.contains("absente")),
            "{e:?}"
        );
        // Slot vide : vivante mais sans état.
        store
            .writer()
            .set_engram_state(id.0 as u16, Vec::new(), Vec::new())
            .unwrap();
        let e = rehydrater(&es, id, obs(72)).unwrap_err();
        assert!(
            matches!(&e, FormationNativeError::Incoherent(c) if c.contains("slot vide")),
            "{e:?}"
        );
        // Ambiguë.
        incarnation_factice(&store, Value::from(id.0 as i64));
        let e = rehydrater(&es, id, obs(72)).unwrap_err();
        assert!(
            matches!(&e, FormationNativeError::Incoherent(c) if c.contains("ambiguë")),
            "{e:?}"
        );

        // Aucune écriture par `rehydrater` (le slot a été vidé par le test lui-même).
        assert!(slot_avant.is_some());
        assert_eq!(
            nb_incarnations(&store),
            incarnations + 1,
            "seule l'incarnation factice du test"
        );
    }

    /// Le recontrôle final observe un état INCOHÉRENT (slot vidé, liaison
    /// devenue ambiguë) : refus nommé, et la SEULE projection installée par ce
    /// rejeu est retirée. Un rejeu qui n'a RIEN installé n'éteint pas une
    /// projection préexistante.
    #[test]
    fn rejeu_dont_le_recontrole_observe_un_etat_incoherent_nettoie_sa_projection() {
        let n = [NodeId(1), NodeId(2)];

        // (a) Slot vidé entre l'installation et le recontrôle, incarnation vivante.
        let store = magasin(3);
        let (a, _) = manager_avec_index(&store);
        let (b, index_b) = manager_avec_index(&store);
        let FormationNative::Formed { engram_id: id } = a.form_native(obs(74), &n).unwrap() else {
            panic!("Formed attendu");
        };
        let requete = a.store().get(id).unwrap().spectral_signature;
        let e = b
            .form_native_complet(
                obs(74),
                &n,
                || {},
                || {},
                || {
                    store
                        .writer()
                        .set_engram_state(id.0 as u16, Vec::new(), Vec::new())
                        .unwrap();
                },
            )
            .unwrap_err();
        assert!(
            matches!(&e, FormationNativeError::Incoherent(c) if c.contains("slot vide")),
            "{e:?}"
        );
        assert!(b.store().get(id).is_none(), "cache de B nettoyé");
        assert!(!dans_l_index(&index_b, &requete, id), "index de B nettoyé");

        // (b) Liaison devenue ambiguë entre l'installation et le recontrôle.
        let store = magasin(3);
        let (a, _) = manager_avec_index(&store);
        let (b, index_b) = manager_avec_index(&store);
        let FormationNative::Formed { engram_id: id } = a.form_native(obs(75), &n).unwrap() else {
            panic!("Formed attendu");
        };
        let requete = a.store().get(id).unwrap().spectral_signature;
        let e = b
            .form_native_complet(
                obs(75),
                &n,
                || {},
                || {},
                || incarnation_factice(&store, Value::from(id.0 as i64)),
            )
            .unwrap_err();
        assert!(
            matches!(&e, FormationNativeError::Incoherent(c) if c.contains("ambiguë")),
            "{e:?}"
        );
        assert!(b.store().get(id).is_none(), "cache de B nettoyé");
        assert!(!dans_l_index(&index_b, &requete, id), "index de B nettoyé");

        // (c) Rien installé par CE rejeu (B a déjà rejoué une fois et possède
        //     l'engramme) : un retrait observé au recontrôle refuse, mais
        //     n'éteint pas la projection préexistante, qui n'est pas celle de ce
        //     rejeu (limite connue : le retrait n'invalide pas le cache de B).
        let store = magasin(3);
        let (a, _) = manager_avec_index(&store);
        let (b, index_b) = manager_avec_index(&store);
        let FormationNative::Formed { engram_id: id } = a.form_native(obs(76), &n).unwrap() else {
            panic!("Formed attendu");
        };
        let requete = a.store().get(id).unwrap().spectral_signature;
        assert_eq!(
            b.form_native(obs(76), &n).unwrap(),
            FormationNative::Replayed { engram_id: id }
        );
        let e = b
            .form_native_complet(
                obs(76),
                &n,
                || {},
                || {},
                || {
                    a.store().remove(id).expect("retrait pendant le rejeu");
                },
            )
            .unwrap_err();
        assert_eq!(e, FormationNativeError::Retiree(id));
        assert!(
            b.store().get(id).is_some(),
            "la projection préexistante de B n'est pas celle de ce rejeu"
        );
        assert!(dans_l_index(&index_b, &requete, id));
    }

    /// INTERCALATION DANS le recontrôle : un autre manager pose SEULEMENT le
    /// marqueur de retrait (le slot reste occupé, pas encore effacé) après la
    /// lecture du slot par le recontrôle. Sans la revalidation de la liaison, le
    /// rejeu répondrait `Replayed` en laissant la projection réhydratée.
    #[test]
    fn rejeu_dont_le_marqueur_est_pose_dans_la_fenetre_du_recontrole_refuse_sans_projection() {
        let store = magasin(3);
        let (a, _) = manager_avec_index(&store);
        let (b, index_b) = manager_avec_index(&store);
        let n = [NodeId(1), NodeId(2)];
        let FormationNative::Formed { engram_id: id } = a.form_native(obs(79), &n).unwrap() else {
            panic!("Formed attendu");
        };
        let requete = a.store().get(id).unwrap().spectral_signature;

        let r = b.form_native_fenetre(
            obs(79),
            &n,
            || {},
            || {},
            || {},
            || incarnation::retirer(&store, id.0).expect("marqueur seul"),
        );
        assert_eq!(r.unwrap_err(), FormationNativeError::Retiree(id));

        // Aucune projection résiduelle.
        assert!(b.store().get(id).is_none(), "cache de B nettoyé");
        assert!(!dans_l_index(&index_b, &requete, id), "index de B nettoyé");
        // Seul le marqueur a été posé : le slot est INTACT (pas d'effacement), et
        // le rejeu n'a rien écrit.
        assert!(
            slot_de(&store, id).is_some_and(|(m, _)| !m.is_empty()),
            "slot encore occupé : seul le marqueur est posé"
        );
        assert!(matches!(
            incarnation::lier(&store, id.0),
            Liaison::Retiree(_)
        ));
        assert_eq!(
            b.formation_native_de(obs(79)).unwrap(),
            Some(FormationNativeEtat::Confirmee(id))
        );
    }

    /// La revalidation de `slot_vivant_occupe_apres` : marqueur posé, doublon
    /// apparu, vie mal typée dans la fenêtre ; et le cas sans intercalation.
    #[test]
    fn slot_vivant_occupe_revalide_la_liaison_apres_la_lecture() {
        let n = [NodeId(1), NodeId(2)];
        let former = |o: u128| {
            let store = magasin(3);
            let m = manager_natif(&store);
            let FormationNative::Formed { engram_id } = m.form_native(obs(o), &n).unwrap() else {
                panic!("Formed attendu");
            };
            (store, engram_id)
        };

        // Sans intercalation : vivante et occupée.
        let (store, id) = former(80);
        assert_eq!(
            slot_vivant_occupe_apres(&store, id.0, Some(&obs(80).0), || {}),
            Ok(true)
        );
        // Marqueur posé dans la fenêtre : plus vivante.
        assert_eq!(
            slot_vivant_occupe_apres(&store, id.0, Some(&obs(80).0), || {
                incarnation::retirer(&store, id.0).unwrap();
            }),
            Ok(false)
        );

        // Doublon apparu dans la fenêtre : ambiguë.
        let (store, id) = former(81);
        let e = slot_vivant_occupe_apres(&store, id.0, Some(&obs(81).0), || {
            incarnation_factice(&store, Value::from(id.0 as i64));
        })
        .unwrap_err();
        assert!(e.contains("ambiguë"), "{e}");

        // Identité mal typée apparue dans la fenêtre : illisible.
        let (store, id) = former(82);
        let e = slot_vivant_occupe_apres(&store, id.0, Some(&obs(82).0), || {
            incarnation_factice(&store, Value::from("sept"));
        })
        .unwrap_err();
        assert!(e.contains("illisible"), "{e}");
    }

    /// `rehydrater` refuse une incarnation RETIRÉE et une liaison ILLISIBLE.
    #[test]
    fn rehydrater_refuse_une_incarnation_retiree_ou_illisible() {
        let n = [NodeId(1), NodeId(2)];
        let store = magasin(3);
        let m = manager_natif(&store);
        let FormationNative::Formed { engram_id: id } = m.form_native(obs(77), &n).unwrap() else {
            panic!("Formed attendu");
        };
        let es = store_natif(&store);

        incarnation_factice(&store, Value::from("sept"));
        let e = rehydrater(&es, id, obs(77)).unwrap_err();
        assert!(
            matches!(&e, FormationNativeError::Incoherent(c) if c.contains("illisible")),
            "{e:?}"
        );

        let store = magasin(3);
        let m = manager_natif(&store);
        let FormationNative::Formed { engram_id: id } = m.form_native(obs(78), &n).unwrap() else {
            panic!("Formed attendu");
        };
        m.store().remove(id).expect("retrait");
        assert_eq!(
            rehydrater(&store_natif(&store), id, obs(78)).unwrap_err(),
            FormationNativeError::Retiree(id)
        );
    }
}
