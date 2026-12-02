//! Liaison durable ENGRAMME → incarnation (nœud substrat).
//!
//! Un identifiant d'engramme (`EngramId`, slot `u16`) n'identifie rien par
//! lui-même : l'ancien compteur local pouvait le réutiliser après suppression
//! et réouverture. Seul l'allocateur NATIF du substrat (monotone, persisté,
//! borne partagée) ne rend jamais deux fois le même identifiant. Cette liaison
//! en porte la PREUVE : à l'allocation native, un nœud `__engram_incarnation__`
//! est créé avec la propriété `_engram_id`. La ressource d'observation
//! `E:<id>` n'est alors acceptée par le registre durable que si ce nœud existe ;
//! les révisions et effets vivent sur ce nœud, comme sur tout nœud ressource.
//!
//! * Pas de nœud (engramme legacy, formé par le compteur local) → refus sûr :
//!   aucune provenance, jamais de correspondance numérique.
//! * Nœud RETIRÉ (engramme supprimé) → refus nommé : une observation obsolète
//!   ne s'applique pas à une incarnation éteinte.
//!
//! L'attestation n'est écrite qu'APRÈS la publication vérifiée de l'état natif
//! de l'engramme (membres + bitset) : une réservation d'identifiant seule, ou
//! un échec de miroir, ne laisse AUCUNE incarnation lisible comme vivante. Une
//! vie illisible ou mal typée (`_retiree` non booléen, `_engram_id` non entier)
//! est REFUSÉE (fail-closed), jamais lue comme « vivante ».
//!
//! Deux nœuds portant le même `_engram_id` (course de création, rejeu) sont
//! interdits par construction de [`attester`] (recherche avant création) ;
//! s'il en existe plusieurs malgré tout, [`lier`] REFUSE (ambiguïté) plutôt que
//! de choisir.

use obrain_common::types::{NodeId, Value};
use obrain_core::graph::traits::GraphStoreMut;
use obrain_substrate::{EtatPropriete, IssuePublication, ModePublication, SubstrateStore};

/// Label RÉSERVÉ du nœud d'incarnation.
pub(crate) const LABEL_INCARNATION: &str = "__engram_incarnation__";
/// Identifiant d'engramme porté par le nœud.
const CLE_ID: &str = "_engram_id";
/// Marque d'extinction (engramme supprimé).
const CLE_RETIREE: &str = "_retiree";

/// État de la liaison d'un engramme.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Liaison {
    /// Aucune incarnation attestée (legacy, réservation orpheline, jamais formé
    /// nativement).
    Absente,
    /// Incarnation vivante, portée par ce nœud.
    Vivante(NodeId),
    /// Incarnation éteinte (engramme supprimé).
    Retiree(NodeId),
    /// Plusieurs nœuds revendiquent l'identifiant : refus, jamais de choix.
    Ambigue,
    /// Vie ou identité illisible / mal typée : refus (fail-closed).
    Illisible(String),
}

/// Interprète la valeur CAPTURÉE de `_retiree` : absente ou `false` = vivante,
/// `true` = éteinte ; tout autre type est illisible (refus).
pub(crate) fn vie_depuis(valeur: Option<&Value>) -> Result<bool, String> {
    match valeur {
        None => Ok(true),
        Some(v) => match v.as_bool() {
            Some(retiree) => Ok(!retiree),
            None => Err("vie d'incarnation mal typée (`_retiree` non booléen) : refus".to_string()),
        },
    }
}

/// Clés à capturer dans la précondition STRICTE d'une publication sur le nœud
/// d'incarnation : identité et vie.
pub(crate) const CLES_IDENTITE_VIE: [&str; 2] = [CLE_ID, CLE_RETIREE];

/// Vérifie, sur les valeurs CAPTURÉES, que le nœud est bien l'incarnation
/// VIVANTE de `engram_id`. Rend `Err` (refus nommé) sinon.
pub(crate) fn verifier_capture(
    id_capture: Option<&Value>,
    retiree_capture: Option<&Value>,
    engram_id: u64,
) -> Result<(), String> {
    match id_capture.and_then(Value::as_int64) {
        Some(v) if v as u64 == engram_id => {}
        _ => {
            return Err(
                "identité d'incarnation absente, mal typée ou différente : refus sûr".to_string(),
            );
        }
    }
    if vie_depuis(retiree_capture)? {
        Ok(())
    } else {
        Err("incarnation d'engramme éteinte : observation obsolète refusée".to_string())
    }
}

/// `Ok(None)` : nœud ORPHELIN (créé, arrêt avant l'écriture de `_engram_id`) —
/// il ne revendique aucun engramme et n'empoisonne pas la lecture.
fn id_du_noeud(store: &SubstrateStore, n: NodeId) -> Result<Option<u64>, String> {
    match store.lire_etat_propriete(n, CLE_ID) {
        Ok(EtatPropriete::Presente { valeur, .. }) => valeur
            .as_int64()
            .map(|v| Some(v as u64))
            .ok_or_else(|| "`_engram_id` mal typé".to_string()),
        Ok(_) => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

fn vie_du_noeud(store: &SubstrateStore, n: NodeId) -> Result<bool, String> {
    match store.lire_etat_propriete(n, CLE_RETIREE) {
        Ok(EtatPropriete::Presente { valeur, .. }) => vie_depuis(Some(&valeur)),
        // Un nœud d'incarnation qui n'existe plus n'est PAS « vivant ».
        Ok(EtatPropriete::RessourceInexistante) => {
            Err("nœud d'incarnation inexistant : vie illisible".to_string())
        }
        Ok(_) => Ok(true),
        Err(e) => Err(e.to_string()),
    }
}

/// Lit la liaison d'un engramme. Tout nœud d'incarnation à identité illisible
/// rend la lecture entière ILLISIBLE : on ne devine pas à quel engramme il
/// appartient.
pub(crate) fn lier(store: &SubstrateStore, engram_id: u64) -> Liaison {
    let mut trouves: Vec<NodeId> = Vec::new();
    for n in store.nodes_by_label_balayage(LABEL_INCARNATION) {
        match id_du_noeud(store, n) {
            Ok(Some(id)) if id == engram_id => trouves.push(n),
            Ok(_) => {}
            Err(e) => return Liaison::Illisible(format!("nœud d'incarnation {n:?} : {e}")),
        }
    }
    match trouves.as_slice() {
        [] => Liaison::Absente,
        [n] => match vie_du_noeud(store, *n) {
            Ok(true) => Liaison::Vivante(*n),
            Ok(false) => Liaison::Retiree(*n),
            Err(e) => Liaison::Illisible(e),
        },
        _ => Liaison::Ambigue,
    }
}

/// Ensemble des identifiants d'engrammes dont l'incarnation est ÉTEINTE, en UN
/// balayage. Un nœud illisible est ignoré ici (il n'éteint rien) ; la lecture
/// individuelle ([`lier`]) reste la seule autorité pour écrire.
pub(crate) fn retirees(store: &SubstrateStore) -> std::collections::HashSet<u64> {
    store
        .nodes_by_label_balayage(LABEL_INCARNATION)
        .into_iter()
        .filter_map(|n| match (id_du_noeud(store, n), vie_du_noeud(store, n)) {
            (Ok(Some(id)), Ok(false)) => Some(id),
            _ => None,
        })
        .collect()
}

/// Nombre maximal de ré-évaluations d'une publication en conflit.
const NB_REESSAIS: usize = 8;

/// Publie `cle = valeur` sur `n` par le chemin CANONIQUE faillible : capture de
/// précondition, transformation préparée en mode strict, publication
/// conditionnée. Seul un résultat `PublieIntegrale` est un succès ; un conflit
/// est ré-évalué (borné), toute autre issue est une ERREUR — jamais le repli
/// silencieux d'une écriture non persistée.
///
/// `garde` reçoit les valeurs capturées de la précondition (relues dans la même
/// capture que la publication) et peut refuser.
fn publier_strict(
    store: &SubstrateStore,
    n: NodeId,
    cle: &str,
    valeur: Value,
    cles_gardees: &[&str],
    garde: impl Fn(&obrain_substrate::Precondition) -> Result<(), String>,
) -> Result<(), String> {
    let mut cles: Vec<&str> = vec![cle];
    cles.extend(cles_gardees.iter().copied().filter(|c| *c != cle));
    for _ in 0..NB_REESSAIS {
        let pre = store
            .capturer_precondition(n, &cles)
            .map_err(|e| e.to_string())?;
        garde(&pre)?;
        let prep = store
            .preparer_transformation(n, &[(cle, valeur.clone())], &pre, ModePublication::Strict)
            .map_err(|e| e.to_string())?;
        match store
            .publier_si_precondition_intacte(prep)
            .map_err(|e| e.to_string())?
        {
            IssuePublication::PublieIntegrale => return Ok(()),
            IssuePublication::PubliePartielle => {
                return Err(format!(
                    "publication partielle de `{cle}` sur {n:?} : état non attesté"
                ));
            }
            IssuePublication::ConflitPrecondition => continue,
        }
    }
    Err(format!(
        "`{cle}` sur {n:?} : conflits de précondition répétés"
    ))
}

/// Attestation IDEMPOTENTE : rend le nœud d'incarnation de `engram_id`, en le
/// créant s'il manque. À n'appeler QU'APRÈS la publication vérifiée de l'état
/// natif de l'engramme, pour un identifiant rendu par l'allocateur natif. Refuse
/// (sans créer) si la liaison existante est ambiguë ou illisible.
///
/// L'identité est publiée par le chemin canonique faillible : si elle ne l'est
/// pas intégralement, l'attestation ÉCHOUE (le nœud créé reste un orphelin sans
/// identité, ignoré par [`lier`]) et l'appelant garde sa réservation à retenter.
pub(crate) fn attester(store: &SubstrateStore, engram_id: u64) -> Result<NodeId, String> {
    match lier(store, engram_id) {
        Liaison::Vivante(n) | Liaison::Retiree(n) => Ok(n),
        Liaison::Absente => {
            let n = store.create_node(&[LABEL_INCARNATION]);
            publier_strict(store, n, CLE_ID, Value::from(engram_id as i64), &[], |_| {
                Ok(())
            })?;
            Ok(n)
        }
        Liaison::Ambigue => Err("liaison d'incarnation ambiguë : attestation refusée".to_string()),
        Liaison::Illisible(e) => Err(format!("liaison d'incarnation illisible : {e}")),
    }
}

/// Propriété d'une incarnation créée par une FORMATION NATIVE : l'identité de
/// l'observation (16 octets) qui l'a réservée. Écrite AVANT l'identité
/// d'engramme : un arrêt entre les deux laisse un nœud orphelin, ignoré par
/// [`lier`], jamais une incarnation sans propriétaire.
const CLE_FORMATION: &str = "_formation";

/// Attestation d'une incarnation POSSÉDÉE par une observation de formation.
/// Idempotente ; ne change jamais le propriétaire d'une incarnation existante.
pub(crate) fn attester_pour(
    store: &SubstrateStore,
    engram_id: u64,
    proprietaire: &[u8; 16],
) -> Result<NodeId, String> {
    match lier(store, engram_id) {
        Liaison::Vivante(n) | Liaison::Retiree(n) => Ok(n),
        Liaison::Absente => {
            let n = store.create_node(&[LABEL_INCARNATION]);
            publier_strict(
                store,
                n,
                CLE_FORMATION,
                Value::from(proprietaire.to_vec()),
                &[],
                |_| Ok(()),
            )?;
            publier_strict(store, n, CLE_ID, Value::from(engram_id as i64), &[], |_| {
                Ok(())
            })?;
            Ok(n)
        }
        Liaison::Ambigue => Err("liaison d'incarnation ambiguë : attestation refusée".to_string()),
        Liaison::Illisible(e) => Err(format!("liaison d'incarnation illisible : {e}")),
    }
}

/// Observation propriétaire de l'incarnation de `engram_id` (`None` : incarnation
/// absente, ou créée hors formation native). Erreur si la liaison est ambiguë ou
/// illisible, ou si la propriété est mal typée.
pub(crate) fn proprietaire(
    store: &SubstrateStore,
    engram_id: u64,
) -> Result<Option<[u8; 16]>, String> {
    let n = match lier(store, engram_id) {
        Liaison::Vivante(n) | Liaison::Retiree(n) => n,
        Liaison::Absente => return Ok(None),
        Liaison::Ambigue => return Err("liaison d'incarnation ambiguë".to_string()),
        Liaison::Illisible(e) => return Err(format!("liaison d'incarnation illisible : {e}")),
    };
    proprietaire_du_noeud(store, n)
}

/// Observation propriétaire d'un nœud d'incarnation DÉJÀ résolu : ne re-résout
/// pas la liaison (aucune fenêtre entre la résolution et cette lecture). Le
/// propriétaire est écrit à la création du nœud et n'est jamais modifié.
pub(crate) fn proprietaire_du_noeud(
    store: &SubstrateStore,
    n: NodeId,
) -> Result<Option<[u8; 16]>, String> {
    match store.lire_etat_propriete(n, CLE_FORMATION) {
        Ok(EtatPropriete::Presente { valeur, .. }) => valeur
            .as_bytes()
            .and_then(|b| <[u8; 16]>::try_from(b).ok())
            .map(Some)
            .ok_or_else(|| "propriétaire d'incarnation mal typé".to_string()),
        Ok(_) => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

/// Éteint l'incarnation (engramme supprimé) par le chemin canonique faillible,
/// la précondition portant l'identité ET la vie. Idempotent si déjà éteinte ou
/// jamais attestée (legacy). ÉCHOUE — sans rien avoir écrit — si la liaison est
/// ambiguë/illisible ou si l'écriture canonique n'est pas intégrale : l'appelant
/// ne doit alors PAS vider l'état de l'engramme.
pub(crate) fn retirer(store: &SubstrateStore, engram_id: u64) -> Result<(), String> {
    match lier(store, engram_id) {
        Liaison::Absente | Liaison::Retiree(_) => Ok(()),
        Liaison::Ambigue => Err("liaison d'incarnation ambiguë : retrait refusé".to_string()),
        Liaison::Illisible(e) => Err(format!(
            "liaison d'incarnation illisible : retrait refusé ({e})"
        )),
        Liaison::Vivante(n) => {
            publier_strict(store, n, CLE_RETIREE, Value::from(true), &[CLE_ID], |pre| {
                verifier_capture(
                    pre.valeur_capturee(CLE_ID),
                    pre.valeur_capturee(CLE_RETIREE),
                    engram_id,
                )
            })
            .or_else(|e| {
                // Éteinte par un concurrent : l'objectif est atteint.
                if matches!(lier(store, engram_id), Liaison::Retiree(_)) {
                    Ok(())
                } else {
                    Err(e)
                }
            })
        }
    }
}

// ── LECTURE NATIVE EN LECTURE SEULE d'un engramme VIVANT ────────────────────

/// État natif d'un engramme VIVANT : membres (slots `u32` de nœuds) et poids,
/// tels que lus par `Writer::read_engram_state` (même forme).
#[derive(Debug, Clone, PartialEq)]
pub struct EtatNatifVivant {
    /// Membres de l'engramme (slots de nœuds).
    pub membres: Vec<u32>,
    /// Poids parallèles aux membres ; `None` pour une base legacy sans zone de
    /// poids.
    pub poids: Option<Vec<f32>>,
}

/// Refus de la lecture native d'un engramme (jamais confondu avec « rien à lire »).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ErreurLectureNative {
    /// Plusieurs nœuds d'incarnation revendiquent l'identifiant.
    LiaisonAmbigue,
    /// Vie ou identité d'incarnation illisible / mal typée (cause jointe).
    LiaisonIllisible(String),
    /// Échec de lecture du slot natif (cause jointe).
    Lecture(String),
    /// L'incarnation a été éteinte ou modifiée PENDANT la lecture : le
    /// snapshot lu n'est pas publié comme vivant.
    ExtinctionPendantLecture,
}

impl std::fmt::Display for ErreurLectureNative {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::LiaisonAmbigue => f.write_str("incarnation d'engramme ambiguë : lecture refusée"),
            Self::LiaisonIllisible(e) => {
                write!(
                    f,
                    "incarnation d'engramme illisible : lecture refusée ({e})"
                )
            }
            Self::Lecture(e) => write!(f, "lecture du slot natif impossible : {e}"),
            Self::ExtinctionPendantLecture => f.write_str(
                "incarnation éteinte pendant la lecture : snapshot non publié comme vivant",
            ),
        }
    }
}

impl std::error::Error for ErreurLectureNative {}

/// Lit, en LECTURE SEULE, le slot natif d'un engramme dont l'incarnation durable
/// est VIVANTE.
///
/// * `Ok(None)` : rien à publier — incarnation absente (legacy, jamais attestée),
///   éteinte (engramme retiré, y compris si son slot est encore occupé après un
///   retrait interrompu), identifiant hors espace natif, ou slot vide.
/// * `Err(..)` : liaison ambiguë ou illisible ; lecture impossible ; incarnation
///   éteinte pendant la lecture (le snapshot n'est alors PAS publié).
/// * `Ok(Some(..))` : membres et poids lus d'un seul tenant, PUIS l'incarnation
///   (identité et vie) revalidée : le snapshot appartient bien à la même
///   incarnation vivante.
///
/// N'écrit rien, ne charge rien, ne répare rien, ne crée aucune incarnation ni
/// aucun fichier de zone d'engramme absent (une zone absente vaut `None`, y
/// compris sur un store ouvert en écriture). À n'appeler que pour les slots que
/// l'appelant a déjà sélectionnés : chaque appel relit les nœuds d'incarnation, il
/// ne balaie pas la table des slots.
pub fn lire_etat_natif_vivant(
    store: &SubstrateStore,
    engram_id: u64,
) -> Result<Option<EtatNatifVivant>, ErreurLectureNative> {
    lire_etat_natif_vivant_avec(store, engram_id, || {})
}

/// Corps de [`lire_etat_natif_vivant`] ; `apres_lecture` s'exécute entre la
/// lecture du snapshot et la revalidation de l'incarnation (point d'entrelacement
/// déterministe pour les tests ; no-op en production).
pub(crate) fn lire_etat_natif_vivant_avec(
    store: &SubstrateStore,
    engram_id: u64,
    apres_lecture: impl FnOnce(),
) -> Result<Option<EtatNatifVivant>, ErreurLectureNative> {
    lire_etat_natif_vivant_fenetre(store, engram_id, apres_lecture, || {})
}

/// Corps complet : `apres_revalidation` s'exécute APRÈS la revalidation de la
/// liaison et AVANT la capture finale de l'identité et de la vie (second point
/// d'entrelacement déterministe pour les tests ; no-op en production).
pub(crate) fn lire_etat_natif_vivant_fenetre(
    store: &SubstrateStore,
    engram_id: u64,
    apres_lecture: impl FnOnce(),
    apres_revalidation: impl FnOnce(),
) -> Result<Option<EtatNatifVivant>, ErreurLectureNative> {
    let noeud = match lier(store, engram_id) {
        Liaison::Vivante(n) => n,
        Liaison::Absente | Liaison::Retiree(_) => return Ok(None),
        Liaison::Ambigue => return Err(ErreurLectureNative::LiaisonAmbigue),
        Liaison::Illisible(e) => return Err(ErreurLectureNative::LiaisonIllisible(e)),
    };
    let Ok(slot) = u16::try_from(engram_id) else {
        return Ok(None);
    };
    let lu = store
        .writer()
        .read_engram_state(slot)
        .map_err(|e| ErreurLectureNative::Lecture(e.to_string()))?;
    apres_lecture();
    // REVALIDATION OPTIMISTE de la MÊME incarnation, par slot (pas une
    // transaction multi-slots) :
    // 1. la liaison est relue via `lier` APRÈS le snapshot et doit désigner
    //    exactement le même nœud, vivant : un doublon apparu (ambigu), un label
    //    retiré ou une incarnation éteinte ne laissent pas publier le slot ;
    match lier(store, engram_id) {
        Liaison::Vivante(n) if n == noeud => {}
        Liaison::Ambigue => return Err(ErreurLectureNative::LiaisonAmbigue),
        Liaison::Illisible(e) => return Err(ErreurLectureNative::LiaisonIllisible(e)),
        Liaison::Absente | Liaison::Retiree(_) | Liaison::Vivante(_) => {
            return Err(ErreurLectureNative::ExtinctionPendantLecture);
        }
    }
    apres_revalidation();
    // 2. identité ET vie du nœud sont capturées ENSEMBLE (même capture, sans
    //    écriture : valable sur un store en lecture seule) puis vérifiées.
    let pre = store
        .capturer_precondition(noeud, &CLES_IDENTITE_VIE)
        .map_err(|e| ErreurLectureNative::Lecture(e.to_string()))?;
    let identite_ok = matches!(
        pre.valeur_capturee(CLE_ID).and_then(Value::as_int64),
        Some(v) if v as u64 == engram_id
    );
    match vie_depuis(pre.valeur_capturee(CLE_RETIREE)) {
        Ok(true) if identite_ok => {}
        Err(e) => return Err(ErreurLectureNative::LiaisonIllisible(e)),
        Ok(_) => return Err(ErreurLectureNative::ExtinctionPendantLecture),
    }
    Ok(lu.and_then(|(membres, poids)| {
        (!membres.is_empty()).then_some(EtatNatifVivant { membres, poids })
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engram::store::EngramStore;
    use crate::engram::types::{Engram, EngramId};
    use std::sync::Arc;

    fn natif_disque(chemin: &std::path::Path, creer: bool) -> (Arc<SubstrateStore>, EngramStore) {
        let st = Arc::new(if creer {
            SubstrateStore::create(chemin).unwrap()
        } else {
            SubstrateStore::open(chemin).unwrap()
        });
        let es = EngramStore::new(None);
        es.attach_substrate_store(st.clone());
        (st, es)
    }

    fn fermer(st: Arc<SubstrateStore>) {
        st.flush().unwrap();
        st.close().unwrap();
    }

    /// COUPURE entre le marqueur de retrait et l'effacement du slot : à la
    /// réouverture, le slot éteint ne redevient PAS un engramme (le retrait est
    /// achevé), l'id reste réservé, et c'est stable à la réouverture suivante.
    #[test]
    fn coupure_entre_marqueur_et_effacement_du_slot() {
        let td = tempfile::tempdir().unwrap();
        let chemin = td.path().join("kb");
        let a = {
            let (st, es) = natif_disque(&chemin, true);
            for _ in 0..3 {
                st.create_node(&["membre"]);
            }
            let a = es.form(&[NodeId(1), NodeId(2)]).unwrap();
            assert!(matches!(lier(&st, a.0), Liaison::Vivante(_)));
            // Marqueur écrit par le chemin canonique, puis « coupure » : le slot
            // n'est PAS vidé.
            retirer(&st, a.0).unwrap();
            assert!(matches!(lier(&st, a.0), Liaison::Retiree(_)));
            assert!(st.writer().read_engram_state(a.0 as u16).unwrap().is_some());
            fermer(st);
            a
        };
        let slot_vide = |st: &SubstrateStore, id: EngramId| {
            st.writer()
                .read_engram_state(id.0 as u16)
                .unwrap()
                .is_none_or(|(membres, _)| membres.is_empty())
        };
        // Passe 0 : le retrait interrompu est ACHEVÉ ; A ne revient pas.
        let b = {
            let (st, es) = natif_disque(&chemin, false);
            let rapport = es.load_from_substrate();
            assert_eq!(rapport.retraits_acheves, vec![a], "retrait réparé");
            assert_eq!(rapport.coherent, 0);
            assert!(es.get(a).is_none(), "passe 0 : A absent du cache");
            assert!(slot_vide(&st, a), "passe 0 : slot de A vide");
            assert_eq!(es.count(), 0);
            // L'id éteint n'est jamais réattribué ; B est un engramme VIVANT.
            let b = es.form(&[NodeId(1), NodeId(3)]).unwrap();
            assert!(b.0 > a.0, "B ({b}) > A ({a})");
            assert!(matches!(lier(&st, b.0), Liaison::Vivante(_)));
            fermer(st);
            b
        };
        // Passe 1 : A reste absent, rien à réparer, B est présent et UNIQUE.
        let (st, es) = natif_disque(&chemin, false);
        let rapport = es.load_from_substrate();
        assert!(rapport.retraits_acheves.is_empty(), "plus rien à réparer");
        assert!(es.get(a).is_none(), "passe 1 : A absent du cache");
        assert!(slot_vide(&st, a), "passe 1 : slot de A vide");
        assert!(es.get(b).is_some(), "passe 1 : B présent");
        assert_eq!(es.count(), 1, "passe 1 : B seul (A n'est pas revenu)");
        assert_eq!(rapport.coherent, 1);
    }

    /// ÉCHEC du chemin canonique de retrait (liaison ambiguë) : le retrait est
    /// REFUSÉ avant de vider quoi que ce soit — cache, slot et réservation
    /// restent ; la réouverture retrouve l'engramme.
    #[test]
    fn retrait_refuse_conserve_cache_et_slot() {
        let td = tempfile::tempdir().unwrap();
        let chemin = td.path().join("kb");
        let a = {
            let (st, es) = natif_disque(&chemin, true);
            for _ in 0..3 {
                st.create_node(&["membre"]);
            }
            let a = es.form(&[NodeId(1), NodeId(2)]).unwrap();
            // Faute : un second nœud revendique la même identité.
            let intrus = st.create_node(&[LABEL_INCARNATION]);
            publier_strict(
                &st,
                intrus,
                CLE_ID,
                Value::from(a.0 as i64),
                &[],
                |_| Ok(()),
            )
            .unwrap();
            assert!(matches!(lier(&st, a.0), Liaison::Ambigue));
            assert!(es.try_remove(a).is_err(), "retrait refusé");
            assert!(es.remove(a).is_none(), "remove ne vide rien");
            assert!(es.get(a).is_some(), "cache conservé");
            assert!(
                st.writer()
                    .read_engram_state(a.0 as u16)
                    .unwrap()
                    .is_some_and(|(m, _)| !m.is_empty()),
                "slot conservé"
            );
            fermer(st);
            a
        };
        let (_st, es) = natif_disque(&chemin, false);
        let r = es.load_from_substrate();
        assert_eq!(r.coherent, 1, "{r:?}");
        assert!(es.get(a).is_some());
    }

    /// Attestation : l'identité est publiée par le chemin strict ; un nœud
    /// ORPHELIN (créé sans identité) n'est pas une incarnation et n'empoisonne
    /// pas la lecture ; la seconde attestation est idempotente.
    #[test]
    fn attestation_stricte_idempotente_et_orphelin_ignore() {
        let st = SubstrateStore::open_memory().unwrap();
        st.create_node(&[LABEL_INCARNATION]); // orphelin
        assert!(matches!(lier(&st, 3), Liaison::Absente));
        let n = attester(&st, 3).unwrap();
        assert_eq!(attester(&st, 3).unwrap(), n);
        assert!(matches!(lier(&st, 3), Liaison::Vivante(m) if m == n));
        retirer(&st, 3).unwrap();
        retirer(&st, 3).unwrap(); // idempotent
        assert!(matches!(lier(&st, 3), Liaison::Retiree(_)));
    }

    #[test]
    fn retrait_en_lecture_seule_laisse_l_incarnation_vivante() {
        let dossier = tempfile::tempdir().unwrap();
        let chemin = dossier.path().join("base");
        let mutateur = SubstrateStore::create(&chemin).unwrap();
        let noeud = attester(&mutateur, 1).unwrap();
        mutateur.flush().unwrap();
        mutateur.close().unwrap();

        let lecteur = SubstrateStore::open_read_only(&chemin).unwrap();
        assert!(matches!(lier(&lecteur, 1), Liaison::Vivante(n) if n == noeud));
        assert!(retirer(&lecteur, 1).is_err());
        assert!(matches!(lier(&lecteur, 1), Liaison::Vivante(n) if n == noeud));
    }

    fn noeud_incarnation(st: &SubstrateStore, id: Value) -> NodeId {
        let n = st.create_node(&[LABEL_INCARNATION]);
        st.set_node_property(n, CLE_ID, id);
        n
    }

    /// Garde sur les valeurs CAPTURÉES : identité absente / mal typée /
    /// différente, vie éteinte, vie mal typée.
    #[test]
    fn verifier_capture_refuse_identite_et_vie_invalides() {
        let cinq = Value::from(5i64);
        assert!(verifier_capture(Some(&cinq), None, 5).is_ok());
        assert!(verifier_capture(Some(&cinq), Some(&Value::from(false)), 5).is_ok());
        assert!(verifier_capture(None, None, 5).is_err(), "identité absente");
        assert!(verifier_capture(Some(&Value::from(6i64)), None, 5).is_err());
        assert!(verifier_capture(Some(&Value::from("cinq")), None, 5).is_err());
        let eteinte = verifier_capture(Some(&cinq), Some(&Value::from(true)), 5).unwrap_err();
        assert!(eteinte.contains("éteinte"), "{eteinte}");
        let mal = verifier_capture(Some(&cinq), Some(&Value::from(1i64)), 5).unwrap_err();
        assert!(mal.contains("mal typée"), "{mal}");
    }

    /// Attestation et retrait REFUSÉS (sans rien écrire) sur une liaison
    /// ambiguë ou illisible.
    #[test]
    fn attestation_et_retrait_refuses_sur_liaison_ambigue_ou_illisible() {
        let st = SubstrateStore::open_memory().unwrap();
        // Ambiguë : deux nœuds revendiquent l'identifiant 4.
        noeud_incarnation(&st, Value::from(4i64));
        noeud_incarnation(&st, Value::from(4i64));
        assert!(matches!(lier(&st, 4), Liaison::Ambigue));
        assert!(attester(&st, 4).unwrap_err().contains("ambiguë"));
        assert!(retirer(&st, 4).unwrap_err().contains("ambiguë"));
        // Illisible : un nœud d'incarnation à identité mal typée rend la
        // lecture de TOUT identifiant illisible (on ne devine pas son titulaire).
        noeud_incarnation(&st, Value::from("sept"));
        assert!(matches!(lier(&st, 9), Liaison::Illisible(_)));
        assert!(attester(&st, 9).unwrap_err().contains("illisible"));
        assert!(retirer(&st, 9).unwrap_err().contains("illisible"));
    }

    /// Publication stricte : un conflit de précondition est RÉÉVALUÉ puis
    /// réussit ; des conflits répétés échouent (borné) ; une garde qui refuse
    /// ou un nœud inexistant échouent.
    #[test]
    fn publication_stricte_reevalue_un_conflit_puis_echoue_si_repete() {
        let st = SubstrateStore::open_memory().unwrap();
        let n = st.create_node(&["x"]);

        // Un conflit (la clé change entre capture et publication), puis succès.
        let essais = std::cell::Cell::new(0u32);
        publier_strict(&st, n, "k", Value::from(100i64), &[], |_| {
            if essais.get() == 0 {
                st.set_node_property(n, "k", Value::from(1i64));
            }
            essais.set(essais.get() + 1);
            Ok(())
        })
        .unwrap();
        assert_eq!(essais.get(), 2, "un conflit puis la réévaluation");

        // Conflits RÉPÉTÉS : échec borné par NB_REESSAIS.
        let compteur = std::cell::Cell::new(10i64);
        let e = publier_strict(&st, n, "k2", Value::from(0i64), &[], |_| {
            compteur.set(compteur.get() + 1);
            st.set_node_property(n, "k2", Value::from(compteur.get()));
            Ok(())
        })
        .unwrap_err();
        assert!(e.contains("conflits"), "{e}");
        assert_eq!(compteur.get() - 10, NB_REESSAIS as i64);

        // Garde qui refuse : rien n'est publié.
        let refus = publier_strict(&st, n, "k3", Value::from(1i64), &[], |_| {
            Err("refus de la garde".to_string())
        })
        .unwrap_err();
        assert_eq!(refus, "refus de la garde");

        // Nœud inexistant : erreur, jamais une publication fantôme.
        assert!(
            publier_strict(
                &st,
                NodeId(987_654),
                "k",
                Value::from(1i64),
                &[],
                |_| Ok(())
            )
            .is_err()
        );
    }

    fn slot_occupe(st: &SubstrateStore, id: u64) -> bool {
        st.writer()
            .read_engram_state(id as u16)
            .unwrap()
            .is_some_and(|(membres, _)| !membres.is_empty())
    }

    fn nb_incarnations(st: &SubstrateStore) -> usize {
        st.nodes_by_label_balayage(LABEL_INCARNATION).len()
    }

    /// Engramme attesté lu d'un tenant ; absent, hors espace natif et legacy
    /// (slot occupé SANS incarnation) : rien.
    #[test]
    fn lecture_native_attestee_absente_legacy() {
        let td = tempfile::tempdir().unwrap();
        let (st, es) = natif_disque(&td.path().join("kb"), true);
        for _ in 0..3 {
            st.create_node(&["membre"]);
        }
        let a = es.form(&[NodeId(1), NodeId(2)]).unwrap();

        let etat = lire_etat_natif_vivant(&st, a.0).unwrap().expect("vivant");
        let mut membres = etat.membres.clone();
        membres.sort_unstable();
        assert_eq!(membres, vec![1, 2]);
        assert_eq!(etat.poids.as_ref().map(Vec::len), Some(2));

        assert_eq!(lire_etat_natif_vivant(&st, 999).unwrap(), None, "absent");

        // Registre vivant mais identité impossible à représenter dans la table des slots.
        let hors_espace = 70_000;
        noeud_incarnation(&st, Value::from(hors_espace as i64));
        assert!(matches!(lier(&st, hors_espace), Liaison::Vivante(_)));
        assert_eq!(lire_etat_natif_vivant(&st, hors_espace).unwrap(), None);

        // Legacy : slot occupé par l'écrivain seul, aucune incarnation.
        let legacy = EngramStore::new(None);
        legacy.attach_substrate(st.writer_arc());
        legacy.insert(Engram::new(
            EngramId(7),
            vec![(NodeId(1), 1.0), (NodeId(3), 1.0)],
        ));
        assert!(slot_occupe(&st, 7));
        assert_eq!(lire_etat_natif_vivant(&st, 7).unwrap(), None, "legacy");
    }

    /// Retrait INTERROMPU (marqueur écrit, slot encore occupé), après
    /// réouverture en LECTURE SEULE : rien n'est proposé, et la lecture ne
    /// répare, n'écrit et ne crée rien.
    #[test]
    fn lecture_native_ignore_un_engramme_retire_au_slot_occupe_apres_reouverture() {
        let td = tempfile::tempdir().unwrap();
        let chemin = td.path().join("kb");
        let a = {
            let (st, es) = natif_disque(&chemin, true);
            for _ in 0..3 {
                st.create_node(&["membre"]);
            }
            let a = es.form(&[NodeId(1), NodeId(2)]).unwrap();
            retirer(&st, a.0).unwrap();
            fermer(st);
            a
        };
        let st = SubstrateStore::open_read_only(&chemin).unwrap();
        assert!(slot_occupe(&st, a.0), "le slot est encore occupé");
        let incarnations = nb_incarnations(&st);
        assert_eq!(lire_etat_natif_vivant(&st, a.0).unwrap(), None);
        assert!(slot_occupe(&st, a.0), "aucune réparation par la lecture");
        assert_eq!(
            nb_incarnations(&st),
            incarnations,
            "aucune incarnation créée"
        );
    }

    /// Liaison ambiguë, identité illisible, vie mal typée : REFUS (jamais « rien »).
    #[test]
    fn lecture_native_refuse_liaison_ambigue_ou_illisible() {
        let st = SubstrateStore::open_memory().unwrap();
        noeud_incarnation(&st, Value::from(4i64));
        noeud_incarnation(&st, Value::from(4i64));
        let erreur = lire_etat_natif_vivant(&st, 4).unwrap_err();
        assert_eq!(erreur, ErreurLectureNative::LiaisonAmbigue);
        assert!(erreur.to_string().contains("ambiguë"));
        noeud_incarnation(&st, Value::from("sept"));
        assert!(matches!(
            lire_etat_natif_vivant(&st, 9),
            Err(ErreurLectureNative::LiaisonIllisible(_))
        ));

        // Vie mal typée sur un store sain.
        let st = SubstrateStore::open_memory().unwrap();
        let n = attester(&st, 7).unwrap();
        st.set_node_property(n, CLE_RETIREE, Value::from(1i64));
        let e = lire_etat_natif_vivant(&st, 7).unwrap_err();
        assert!(matches!(e, ErreurLectureNative::LiaisonIllisible(_)), "{e}");
        assert!(e.to_string().contains("illisible"));
    }

    /// Extinction commencée APRÈS la lecture du snapshot : le snapshot n'est
    /// pas publié comme vivant (erreur), puis l'engramme est « rien ».
    #[test]
    fn lecture_native_refuse_une_extinction_pendant_la_lecture() {
        let td = tempfile::tempdir().unwrap();
        let (st, es) = natif_disque(&td.path().join("kb"), true);
        for _ in 0..3 {
            st.create_node(&["membre"]);
        }
        let a = es.form(&[NodeId(1), NodeId(2)]).unwrap();
        let r = lire_etat_natif_vivant_avec(&st, a.0, || retirer(&st, a.0).unwrap());
        assert_eq!(r, Err(ErreurLectureNative::ExtinctionPendantLecture));
        assert!(
            r.unwrap_err()
                .to_string()
                .contains("éteinte pendant la lecture")
        );
        assert_eq!(lire_etat_natif_vivant(&st, a.0).unwrap(), None);
        // Lecture refusée : l'erreur de lecture est elle aussi une erreur nommée.
        let lecture = ErreurLectureNative::Lecture("zone".into());
        assert!(lecture.to_string().contains("zone"));
    }

    #[test]
    fn lecture_native_refuse_une_vie_illisible_apres_le_snapshot() {
        let td = tempfile::tempdir().unwrap();
        let (st, es) = natif_disque(&td.path().join("kb"), true);
        for _ in 0..2 {
            st.create_node(&["membre"]);
        }
        let engramme = es.form(&[NodeId(1), NodeId(2)]).unwrap();
        let Liaison::Vivante(noeud) = lier(&st, engramme.0) else {
            panic!("l'engramme doit être vivant avant le snapshot");
        };

        let lecture = lire_etat_natif_vivant_avec(&st, engramme.0, || {
            st.set_node_property(noeud, CLE_RETIREE, Value::from(1i64));
        });
        assert!(matches!(
            lecture,
            Err(ErreurLectureNative::LiaisonIllisible(_))
        ));
        assert!(slot_occupe(&st, engramme.0));
    }

    /// Entre le snapshot du slot et la validation : un DOUBLON apparaît (ambigu)
    /// ou le label du nœud retenu DISPARAÎT — le slot n'est pas publié. Un nœud
    /// d'incarnation inexistant n'est pas « vivant ».
    #[test]
    fn lecture_native_refuse_un_doublon_ou_une_disparition_entre_snapshot_et_validation() {
        let td = tempfile::tempdir().unwrap();
        let (st, es) = natif_disque(&td.path().join("kb"), true);
        for _ in 0..4 {
            st.create_node(&["membre"]);
        }
        let a = es.form(&[NodeId(1), NodeId(2)]).unwrap();
        let b = es.form(&[NodeId(3), NodeId(4)]).unwrap();

        // Doublon apparu APRÈS le snapshot.
        let r = lire_etat_natif_vivant_avec(&st, a.0, || {
            noeud_incarnation(&st, Value::from(a.0 as i64));
        });
        assert_eq!(r, Err(ErreurLectureNative::LiaisonAmbigue));

        // Disparition (label retiré) du nœud retenu pour B, après le snapshot.
        let Liaison::Vivante(nb) = lier(&st, b.0) else {
            panic!("B doit être vivant");
        };
        let r = lire_etat_natif_vivant_avec(&st, b.0, || {
            assert!(st.remove_label(nb, LABEL_INCARNATION));
        });
        assert_eq!(r, Err(ErreurLectureNative::ExtinctionPendantLecture));

        // Un nœud inexistant n'a pas de vie lisible.
        assert!(vie_du_noeud(&st, NodeId(987_654)).is_err());
    }

    /// Le slot lu est INCOHÉRENT (membres mutés seuls : l'empreinte des poids ne
    /// correspond plus) : `read_engram_state` refuse, le lecteur natif rend une
    /// erreur de lecture nommée, la liaison reste vivante et rien n'est réparé.
    #[test]
    fn lecture_native_refuse_un_couple_membres_poids_incoherent() {
        let td = tempfile::tempdir().unwrap();
        let (st, es) = natif_disque(&td.path().join("kb"), true);
        for _ in 0..2 {
            st.create_node(&["membre"]);
        }
        let a = es.form(&[NodeId(1), NodeId(2)]).unwrap();
        let slot = a.0 as u16;
        assert!(matches!(lier(&st, a.0), Liaison::Vivante(_)));
        assert!(matches!(
            st.writer().read_engram_state(slot),
            Ok(Some((_, Some(_))))
        ));

        // Mutation des membres SEULE (ancien moteur) : empreinte divergente.
        st.writer()
            .set_engram_members(slot, vec![1, 2, 99])
            .unwrap();
        assert!(st.writer().read_engram_state(slot).is_err());

        match lire_etat_natif_vivant(&st, a.0) {
            Err(ErreurLectureNative::Lecture(m)) => assert_ne!(m.len(), 0),
            autre => panic!("Lecture attendue : {autre:?}"),
        }
        assert!(matches!(lier(&st, a.0), Liaison::Vivante(_)));
    }

    /// Entre la revalidation de la liaison et la capture finale : vie mal typée
    /// (illisible), incarnation éteinte, identité d'un autre engramme — chaque
    /// cas est refusé par la capture finale, jamais publié.
    #[test]
    fn lecture_native_refuse_ce_que_la_capture_finale_observe() {
        let former = || {
            let td = tempfile::tempdir().unwrap();
            let (st, es) = natif_disque(&td.path().join("kb"), true);
            for _ in 0..2 {
                st.create_node(&["membre"]);
            }
            let a = es.form(&[NodeId(1), NodeId(2)]).unwrap();
            let Liaison::Vivante(noeud) = lier(&st, a.0) else {
                panic!("vivante attendue");
            };
            (td, st, a, noeud)
        };

        // Sans intercalation : lecture publiée.
        let (_td, st, a, _) = former();
        assert!(
            lire_etat_natif_vivant_fenetre(&st, a.0, || {}, || {})
                .unwrap()
                .is_some()
        );

        // Vie mal typée dans la fenêtre : illisible.
        let (_td, st, a, noeud) = former();
        let r = lire_etat_natif_vivant_fenetre(
            &st,
            a.0,
            || {},
            || st.set_node_property(noeud, CLE_RETIREE, Value::from(1i64)),
        );
        assert!(matches!(r, Err(ErreurLectureNative::LiaisonIllisible(_))));
        assert!(slot_occupe(&st, a.0), "rien n'est réparé");

        // Incarnation éteinte dans la fenêtre.
        let (_td, st, a, _) = former();
        let r = lire_etat_natif_vivant_fenetre(&st, a.0, || {}, || retirer(&st, a.0).unwrap());
        assert_eq!(r, Err(ErreurLectureNative::ExtinctionPendantLecture));
        assert!(slot_occupe(&st, a.0), "rien n'est réparé");

        // Identité réécrite pour un autre engramme dans la fenêtre.
        let (_td, st, a, noeud) = former();
        let r = lire_etat_natif_vivant_fenetre(
            &st,
            a.0,
            || {},
            || st.set_node_property(noeud, CLE_ID, Value::from(a.0 as i64 + 1)),
        );
        assert_eq!(r, Err(ErreurLectureNative::ExtinctionPendantLecture));
    }
}
