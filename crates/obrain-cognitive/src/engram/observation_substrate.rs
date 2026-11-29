//! Ledger d'observation DURABLE, adossé à l'autorité conditionnelle native du
//! substrat (`capturer_precondition` / `preparer_transformation` /
//! `publier_si_precondition_intacte` / `resoudre_reference`).
//!
//! # Autorité canonique GLOBALE (correction du défaut 52406858)
//!
//! L'`ObservationId` a une identité CANONIQUE dans son domaine d'autorité :
//! le même K ne doit JAMAIS autoriser deux définitions incompatibles, et la
//! ressource n'est PAS implicitement une partie de K. Le registre précédent
//! écrivait `obs:<hex>` comme propriété DU NŒUD ressource
//! (`capturer_precondition` mono-cible) : le même K appliqué sur A puis sur B
//! produisait DEUX enregistrements indépendants (portée PAR-RESSOURCE), alors
//! que le registre MÉMOIRE (`InMemoryAtomicEventLedger`) déduplique
//! GLOBALEMENT. Ce fichier corrige l'implémentation durable pour respecter la
//! portée GLOBALE.
//!
//! # L'autorité canonique est UN nœud substrat dédié
//!
//! Un nœud unique, découvert/créé sous le label réservé `__obs_autorite__`,
//! porte TOUS les enregistrements d'identité `obs:<hex>`. Comme
//! `capturer_precondition` est MONO-CIBLE, c'est ce nœud unique — et non la
//! ressource — qui est le domaine d'autorité de l'identité : la déduplication
//! y est GLOBALE par construction. Il n'y a PAS de second registre : ce nœud
//! est bâti SUR la même autorité transactionnelle native. Le nœud ressource,
//! lui, continue de porter la RÉVISION (`obs:revision`) et l'EFFET (`obs:effect`)
//! de la ressource — c'est la PROJECTION par ressource, pas l'autorité.
//!
//! # Frontière d'engagement (PAS d'atomicité multi-ressources)
//!
//! Une application de RÉVISION engage DEUX nœuds : le nœud autorité (identité)
//! et le nœud ressource (effet + révision). `capturer_precondition` étant
//! mono-cible, ces deux engagements NE SONT PAS atomiques. L'ordre est :
//!
//! 1. **Pré-vérification** (lecture seule) : la précondition de révision est
//!    contrôlée AVANT tout engagement — une révision périmée est refusée sans
//!    rien écrire.
//! 2. **Préparation de la matérialisation** (nœud ressource, invisible) : la
//!    transformation est préparée AVANT le commit d'identité pour produire sa
//!    `ReferenceTentative` — rien n'est publié (chaîne privée).
//! 3. **Commit d'identité** (nœud autorité, atomique) : `obs:<hex>` est écrit
//!    `APPLIQUE` (identité + définition + ressource + effet + révision + la
//!    RÉFÉRENCE de matérialisation PERSÉVÉRÉE). C'est le point de sérialisation
//!    GLOBAL de l'identité : deux tentatives concurrentes du même K n'en
//!    laissent qu'UNE.
//! 4. **Matérialisation de l'effet** (nœud ressource, atomique) : check-and-set
//!    de la précondition, écriture de `obs:revision` + `obs:effect`.
//!
//! Un arrêt entre 3 et 4 laisse l'identité COMMISE mais l'effet NON matérialisé
//! sur la ressource — état `ResolvedState::Indeterminate` (la preuve historique
//! est absente : jamais engagé OU preuve compactée, indistinguable ; l'effet
//! enregistré reste récupérable). `resolve` / `resolve_on` tranchent par la
//! PREUVE TRANSACTIONNELLE HISTORIQUE (référence persévérée +
//! `resoudre_reference` + `verdict_effet`), jamais par la projection courante :
//! l'effet est déclaré `Applied` dès qu'il a été ENGAGÉ historiquement (même
//! supplanté par un effet plus récent) ; « effet supplanté » ≠ « jamais
//! matérialisé ». L'autorité canonique porte l'effet : un rejeu
//! (`AlreadyApplied`) répare la matérialisation via le manager. Une compensation
//! n'est PAS une transaction atomique : cette frontière est RÉELLE et qualifiée,
//! jamais devinée.
//!
//! # Formations (démarrage à froid)
//!
//! Une formation cible une ressource SYNTHÉTIQUE (`b"F:<16 octets>"`), PAS un
//! `NodeId` de 8 octets : aucune ressource cognitive n'existe encore. Le
//! registre la porte ENTIÈREMENT sur le nœud autorité (une seule écriture
//! canonique, atomique) : `APPLIQUE` + effet `FORMATION_PENDING` (0x03), que
//! `complete_formation` fait passer à `FORMATION_DONE` (0x02). Aucun nœud
//! ressource n'est exigé.
//!
//! # Contrat manquant (nommé, pas contourné)
//!
//! L'atomicité RÉELLE (une seule bascule couvrant les deux nœuds) n'existe pas
//! dans le substrat : `capturer_precondition`/`publier_si_precondition_intacte`
//! sont MONO-CIBLE. La primitive manquante est une **transaction multi-nœuds**
//! (capture + publication atomiques sur un ENSEMBLE de nœuds). Ce registre ne
//! la simule pas : il rend les frontières explicites et récupérables, et nomme
//! la primitive pour le secondaire.

use std::fmt::Write;
use std::sync::{Arc, Mutex};

use obrain_common::types::{NodeId, Value};
use obrain_core::graph::traits::GraphStoreMut;
use obrain_substrate::{
    EtatPropriete, IntegriteTentative, IssuePublication, ModePublication, ReferenceTentative,
    SubstrateStore, VerdictEffet,
};

use super::incarnation::{self, Liaison};
use super::observation::{
    AbandonOutcome, AtomicEventLedger, EFFECT_FORMATION_DONE, EFFECT_FORMATION_NATIF_DONE,
    EFFECT_FORMATION_PENDING, LedgerOutcome, ResolvedState, decoder_formation_natif,
    effet_formation_natif, est_ressource_engramme,
};

/// Clé de la révision courante d'une ressource.
const CLE_REVISION: &str = "obs:revision";
/// Clé du dernier effet appliqué (état résultant sérialisé, préfixé).
const CLE_EFFET: &str = "obs:effect";
/// Préfixe de clé d'un enregistrement par identité d'observation.
const CLE_EVENEMENT_PREFIXE: &str = "obs:";

/// Label RÉSERVÉ du nœud d'autorité canonique des observations.
const LABEL_AUTORITE: &str = "__obs_autorite__";

/// Préfixe d'enregistrement : APPLIQUÉE (révision confirmée OU formation).
const RECORD_APPLIQUE: u8 = 0x01;
/// Préfixe d'enregistrement : ABANDONNÉE (jamais appliquée, ne le sera pas).
const RECORD_ABANDONNE: u8 = 0x02;

/// Nombre maximal de ré-évaluations en cas de `ConflitPrecondition`.
const NB_REESSAIS: usize = 8;

/// Registre d'observations DURABLE : autorité canonique globale (un nœud) +
/// projection par ressource (révision + effet).
pub struct SubstrateAtomicEventLedger {
    store: Arc<SubstrateStore>,
    /// Cache du nœud d'autorité (découvert/créé paresseusement). Réinitialisé
    /// à la construction : après réouverture, le label est re-balayé.
    autorite: Mutex<Option<NodeId>>,
    /// Crochet de suspension d'engagement (test-only, PAR LEDGER) : suspend le
    /// fil APRÈS le commit d'identité et AVANT la matérialisation — la fenêtre
    /// exacte de la frontière d'engagement. Permet un entrelacement
    /// DÉTERMINISTE de deux K concurrents sur la même révision.
    /// État du crochet (arme / suspendu / reprendre).
    #[cfg(test)]
    suspension_etat: Mutex<EtatSuspension>,
    /// Condvar du crochet (test-only), HORS du mutex d'état.
    #[cfg(test)]
    suspension_cv: std::sync::Condvar,
}

/// Contenu d'un enregistrement d'identité (hors préfixe).
#[derive(Debug, Clone, PartialEq, Eq)]
struct PayloadEnregistrement {
    resource: Vec<u8>,
    definition: Vec<u8>,
    effet: Vec<u8>,
    revision: u64,
    /// Référence de matérialisation persévérée AVEC l'identité (produite à la
    /// préparation de la matérialisation, écrite au commit d'identité) : un
    /// arrêt entre les deux la laisse durable, `resolve` peut la retrouver.
    /// `None` pour une formation (aucune matérialisation sur nœud ressource).
    reference: Option<ReferenceTentative>,
}

/// Décode un `resource_id` opaque en `NodeId` : 8 octets big-endian. Toute
/// autre longueur est refusée par un nom précis (les formations, elles, portent
/// une ressource synthétique et ne passent PAS par ce décodeur).
fn decoder_cible(resource_id: &[u8]) -> Result<NodeId, String> {
    if resource_id.len() != 8 {
        return Err(format!(
            "resource_id de {} octet(s) : le registre durable exige un NodeId big-endian de 8 octets",
            resource_id.len()
        ));
    }
    let mut octets = [0u8; 8];
    octets.copy_from_slice(resource_id);
    Ok(NodeId(u64::from_be_bytes(octets)))
}

/// Clé de propriété d'un événement : `obs:<32 hex>`.
fn cle_evenement(event_id: &[u8; 16]) -> String {
    let mut s = String::with_capacity(CLE_EVENEMENT_PREFIXE.len() + 32);
    s.push_str(CLE_EVENEMENT_PREFIXE);
    for b in event_id {
        let _ = write!(s, "{b:02x}");
    }
    s
}

fn pousse_champ(out: &mut Vec<u8>, octets: &[u8]) {
    out.extend_from_slice(&(octets.len() as u32).to_le_bytes());
    out.extend_from_slice(octets);
}

/// Encode un enregistrement d'identité.
/// Format : préfixe | ressource(len+octets) | définition(len+octets) |
/// effet(len+octets) | révision u64 LE | référence(len+octets, vide = absente).
fn encode_record(
    prefixe: u8,
    resource: &[u8],
    definition: &[u8],
    effet: &[u8],
    revision: u64,
    reference: Option<&ReferenceTentative>,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(
        1 + 4
            + resource.len()
            + 4
            + definition.len()
            + 4
            + effet.len()
            + 8
            + 4
            + reference.map_or(0, |r| r.to_bytes().len()),
    );
    out.push(prefixe);
    pousse_champ(&mut out, resource);
    pousse_champ(&mut out, definition);
    pousse_champ(&mut out, effet);
    out.extend_from_slice(&revision.to_le_bytes());
    match reference {
        Some(r) => pousse_champ(&mut out, &r.to_bytes()),
        None => pousse_champ(&mut out, b""),
    }
    out
}

/// Décode un enregistrement d'identité. Refus nommé, jamais de panique.
fn decode_record(record: &[u8]) -> Result<(u8, Option<PayloadEnregistrement>), String> {
    let Some((&prefixe, reste)) = record.split_first() else {
        return Err("enregistrement d'événement vide".to_string());
    };
    match prefixe {
        RECORD_ABANDONNE => return Ok((prefixe, None)),
        RECORD_APPLIQUE => {}
        _ => {
            return Err(format!(
                "enregistrement d'événement invalide (préfixe {prefixe:#04x})"
            ));
        }
    }
    let mut pos = 0usize;
    let prend_champ = |reste: &[u8], pos: &mut usize| -> Result<Vec<u8>, String> {
        if reste.len() < *pos + 4 {
            return Err("enregistrement d'événement tronqué (longueur)".to_string());
        }
        let len = u32::from_le_bytes(reste[*pos..*pos + 4].try_into().unwrap()) as usize;
        *pos += 4;
        if reste.len() < *pos + len {
            return Err("enregistrement d'événement tronqué (corps)".to_string());
        }
        let v = reste[*pos..*pos + len].to_vec();
        *pos += len;
        Ok(v)
    };
    let resource = prend_champ(reste, &mut pos)?;
    let definition = prend_champ(reste, &mut pos)?;
    let effet = prend_champ(reste, &mut pos)?;
    if reste.len() < pos + 8 {
        return Err("enregistrement d'événement tronqué (révision)".to_string());
    }
    let revision = u64::from_le_bytes(reste[pos..pos + 8].try_into().unwrap());
    pos += 8;
    // Référence de matérialisation optionnelle : absente sur les anciens
    // enregistrements et sur les formations (champ vide).
    let reference = if pos < reste.len() {
        let octets = prend_champ(reste, &mut pos)?;
        if octets.is_empty() {
            None
        } else {
            Some(
                ReferenceTentative::from_bytes(&octets)
                    .map_err(|e| format!("référence de tentative invalide : {e}"))?,
            )
        }
    } else {
        None
    };
    Ok((
        prefixe,
        Some(PayloadEnregistrement {
            resource,
            definition,
            effet,
            revision,
            reference,
        }),
    ))
}

fn err_substrat(e: obrain_substrate::SubstrateError) -> String {
    e.to_string()
}

/// Refus SÛR : une ressource d'engramme TYPÉE (`E:`) sans incarnation durable
/// attestée n'a pas de cible canonique. Jamais de correspondance numérique ni
/// d'héritage d'effet par égalité de slot.
fn err_ressource_engramme_sans_incarnation() -> String {
    "ressource d'engramme sans incarnation durable : refus sûr (cible canonique non attestée)"
        .to_string()
}

fn err_incarnation_eteinte() -> String {
    "incarnation d'engramme éteinte : observation obsolète refusée".to_string()
}

fn err_liaison_refusee(l: &Liaison) -> String {
    match l {
        Liaison::Absente => err_ressource_engramme_sans_incarnation(),
        Liaison::Ambigue => {
            "incarnation d'engramme ambiguë (plusieurs liaisons) : refus sûr".to_string()
        }
        Liaison::Illisible(e) => format!("incarnation d'engramme illisible : refus sûr ({e})"),
        Liaison::Vivante(_) | Liaison::Retiree(_) => String::new(),
    }
}

/// Identifiant d'engramme d'une ressource `E:<id>` (longueur déjà vérifiée).
fn id_engramme(resource_id: &[u8]) -> u64 {
    let mut octets = [0u8; 8];
    octets.copy_from_slice(&resource_id[resource_id.len() - 8..]);
    u64::from_be_bytes(octets)
}

/// Crochet de suspension d'engagement (test-only, PAR LEDGER — jamais global) :
/// une suspension sur un ledger n'affecte jamais un autre ledger ni un autre
/// test du même processus.
#[cfg(test)]
struct EtatSuspension {
    arme: bool,
    suspendu: bool,
    reprendre: bool,
}

#[cfg(test)]
impl EtatSuspension {
    fn nouvelle() -> Self {
        Self {
            arme: false,
            suspendu: false,
            reprendre: false,
        }
    }
}

impl SubstrateAtomicEventLedger {
    /// Construit le registre au-dessus d'un `SubstrateStore` partagé.
    pub fn new(store: Arc<SubstrateStore>) -> Self {
        Self {
            store,
            autorite: Mutex::new(None),
            #[cfg(test)]
            suspension_etat: Mutex::new(EtatSuspension::nouvelle()),
            #[cfg(test)]
            suspension_cv: std::sync::Condvar::new(),
        }
    }

    /// Accès au store sous-jacent (tests, diagnostics).
    pub fn store(&self) -> &SubstrateStore {
        &self.store
    }

    /// Le nœud d'autorité canonique : découvert par label, créé paresseusement.
    /// Ce nœud UNIQUE est le domaine d'autorité GLOBALE des identités.
    fn autorite_canonique(&self) -> Result<NodeId, String> {
        let mut cache = self.autorite.lock().unwrap();
        if let Some(id) = *cache {
            return Ok(id);
        }
        let noeuds = self.store.nodes_by_label_balayage(LABEL_AUTORITE);
        let id = match noeuds.first() {
            Some(&id) => id,
            None => self.store.create_node(&[LABEL_AUTORITE]),
        };
        *cache = Some(id);
        Ok(id)
    }

    /// Cible substrat d'une ressource de révision, pour ÉCRIRE.
    ///
    /// * `NodeId` big-endian (8 octets) : le nœud lui-même.
    /// * `E:<id>` : le nœud d'INCARNATION VIVANTE attesté de l'engramme (liaison
    ///   durable écrite après publication de l'état natif). Sans liaison
    ///   (legacy, réservation orpheline), éteinte, ambiguë ou illisible : refus
    ///   NOMMÉ, jamais de correspondance numérique avec un nœud de même numéro.
    fn cible(&self, resource_id: &[u8]) -> Result<NodeId, String> {
        if !est_ressource_engramme(resource_id) {
            return decoder_cible(resource_id);
        }
        match incarnation::lier(&self.store, id_engramme(resource_id)) {
            Liaison::Vivante(n) => Ok(n),
            Liaison::Retiree(_) => Err(err_incarnation_eteinte()),
            autre => Err(err_liaison_refusee(&autre)),
        }
    }

    /// Cible substrat pour LIRE LA PREUVE HISTORIQUE (résolution, classement) :
    /// comme [`Self::cible`] mais une incarnation ÉTEINTE reste lisible — le
    /// droit d'écrire s'éteint avec l'engramme, la preuve de ce qui a été
    /// engagé, non.
    fn cible_historique(&self, resource_id: &[u8]) -> Result<NodeId, String> {
        if !est_ressource_engramme(resource_id) {
            return decoder_cible(resource_id);
        }
        match incarnation::lier(&self.store, id_engramme(resource_id)) {
            Liaison::Vivante(n) | Liaison::Retiree(n) => Ok(n),
            autre => Err(err_liaison_refusee(&autre)),
        }
    }

    /// Lit et décode l'enregistrement canonique d'une identité, s'il existe.
    fn lire_record(
        &self,
        event_id: &[u8; 16],
    ) -> Result<Option<(u8, Option<PayloadEnregistrement>)>, String> {
        let autorite = self.autorite_canonique()?;
        let cle_ev = cle_evenement(event_id);
        match self
            .store
            .lire_etat_propriete(autorite, &cle_ev)
            .map_err(err_substrat)?
        {
            EtatPropriete::Presente { valeur, .. } => {
                let record = valeur
                    .as_bytes()
                    .ok_or("enregistrement d'événement non-binaire")?;
                decode_record(record).map(Some)
            }
            _ => Ok(None),
        }
    }

    /// Applique un événement et rend, en plus de l'issue, la `ReferenceTentative`
    /// NATIVE de la tentative (si une publication a eu lieu). Pour une révision,
    /// c'est la référence de l'écriture sur le NŒUD RESSOURCE ; pour une
    /// formation, celle de l'écriture sur le nœud autorité.
    #[allow(clippy::too_many_arguments)]
    pub fn apply_avec_reference(
        &self,
        event_id: &[u8; 16],
        resource_id: &[u8],
        definition: &[u8],
        precondition_revision: u64,
        resulting_state: &[u8],
        resulting_revision: u64,
    ) -> Result<(LedgerOutcome, Option<ReferenceTentative>), String> {
        // Routage par la FORME de la ressource : une révision vise un nœud
        // substrat (NodeId big-endian 8 octets) ; une formation vise une
        // ressource SYNTHÉTIQUE (b"F:<16 octets>"), sans nœud substrat.
        // Une ressource d'engramme TYPÉE est TOUJOURS une révision : son refus
        // (sans incarnation, éteinte, ambiguë) est PROPAGÉ, jamais rabattu sur
        // le chemin « formation ».
        if est_ressource_engramme(resource_id) {
            let cible = self.cible(resource_id)?;
            return self.apply_revision_durable(
                cible,
                event_id,
                resource_id,
                definition,
                precondition_revision,
                resulting_state,
                resulting_revision,
            );
        }
        match decoder_cible(resource_id) {
            Ok(cible) => self.apply_revision_durable(
                cible,
                event_id,
                resource_id,
                definition,
                precondition_revision,
                resulting_state,
                resulting_revision,
            ),
            Err(_) => self.apply_formation_durable(
                event_id,
                resource_id,
                definition,
                resulting_state,
                resulting_revision,
            ),
        }
    }

    /// FORMATION : une seule écriture canonique (la ressource est synthétique,
    /// aucune ressource cognitive n'existe encore). Le préfixe d'enregistrement
    /// est APPLIQUE directement ; le statut pending/done est porté par l'effet.
    fn apply_formation_durable(
        &self,
        event_id: &[u8; 16],
        resource_id: &[u8],
        definition: &[u8],
        resulting_state: &[u8],
        resulting_revision: u64,
    ) -> Result<(LedgerOutcome, Option<ReferenceTentative>), String> {
        let autorite = self.autorite_canonique()?;
        let cle_ev = cle_evenement(event_id);
        // Effet enregistré : celui d'une formation NATIVE (identifiant réservé,
        // `NATIF_PENDING(id)`) tel que transmis ; sinon l'effet HISTORIQUE à un
        // octet, comme avant.
        let effet: Vec<u8> = match decoder_formation_natif(resulting_state) {
            Some((false, _)) => resulting_state.to_vec(),
            _ => vec![EFFECT_FORMATION_PENDING],
        };
        for _ in 0..NB_REESSAIS {
            let pre = self
                .store
                .capturer_precondition(autorite, &[cle_ev.as_str()])
                .map_err(err_substrat)?;
            if let Some(valeur) = pre.valeur_capturee(&cle_ev) {
                let record = valeur
                    .as_bytes()
                    .ok_or("enregistrement d'événement non-binaire")?;
                let (prefixe, payload) = decode_record(record)?;
                return match prefixe {
                    RECORD_APPLIQUE => {
                        let Some(p) = payload else {
                            return Err("enregistrement d'événement sans charge".to_string());
                        };
                        if p.definition == definition {
                            Ok((
                                LedgerOutcome::AlreadyApplied {
                                    state: p.effet,
                                    revision: p.revision,
                                },
                                None,
                            ))
                        } else {
                            Ok((
                                LedgerOutcome::IdentityConflict {
                                    recorded_definition: p.definition,
                                },
                                None,
                            ))
                        }
                    }
                    RECORD_ABANDONNE => Ok((LedgerOutcome::Abandoned, None)),
                    _ => Err("enregistrement d'événement invalide (préfixe inconnu)".to_string()),
                };
            }
            let record = encode_record(
                RECORD_APPLIQUE,
                resource_id,
                definition,
                &effet,
                resulting_revision,
                None,
            );
            let nouvelles = [(cle_ev.as_str(), Value::from(record))];
            let prep = self
                .store
                .preparer_transformation(autorite, &nouvelles, &pre, ModePublication::Strict)
                .map_err(err_substrat)?;
            let reference = prep.reference_tentative();
            match self
                .store
                .publier_si_precondition_intacte(prep)
                .map_err(err_substrat)?
            {
                IssuePublication::PublieIntegrale => {
                    return Ok((LedgerOutcome::Applied, Some(reference)));
                }
                IssuePublication::PubliePartielle => {
                    return Ok((LedgerOutcome::Indeterminate, Some(reference)));
                }
                IssuePublication::ConflitPrecondition => continue,
            }
        }
        Ok((LedgerOutcome::Indeterminate, None))
    }

    /// RÉVISION : commit d'identité canonique (déduplication GLOBALE) puis
    /// matérialisation de l'effet sur le nœud ressource. Frontières explicites,
    /// jamais d'atomicité multi-nœuds prétendue.
    #[allow(clippy::too_many_arguments)]
    fn apply_revision_durable(
        &self,
        cible: NodeId,
        event_id: &[u8; 16],
        resource_id: &[u8],
        definition: &[u8],
        precondition_revision: u64,
        resulting_state: &[u8],
        resulting_revision: u64,
    ) -> Result<(LedgerOutcome, Option<ReferenceTentative>), String> {
        // Ressource inexistante : refus NOMÉ (le registre durable exige un nœud
        // substrat par ressource de RÉVISION), pas un état fantôme.
        if matches!(
            self.store
                .lire_etat_propriete(cible, CLE_REVISION)
                .map_err(err_substrat)?,
            EtatPropriete::RessourceInexistante
        ) {
            return Err(format!(
                "ressource {cible:?} inexistante : le registre durable exige un nœud substrat par ressource"
            ));
        }
        let autorite = self.autorite_canonique()?;
        let cle_ev = cle_evenement(event_id);
        // Révision d'ENGRAMME : identité et vie de l'incarnation entrent dans la
        // précondition stricte de la matérialisation.
        let engramme = est_ressource_engramme(resource_id).then(|| id_engramme(resource_id));

        for _ in 0..NB_REESSAIS {
            // ── Étape A : déduplication GLOBALE (nœud autorité). ──
            let pre_canon = self
                .store
                .capturer_precondition(autorite, &[cle_ev.as_str()])
                .map_err(err_substrat)?;
            if let Some(valeur) = pre_canon.valeur_capturee(&cle_ev) {
                let record = valeur
                    .as_bytes()
                    .ok_or("enregistrement d'événement non-binaire")?;
                let (prefixe, payload) = decode_record(record)?;
                return match prefixe {
                    RECORD_APPLIQUE => {
                        let Some(p) = payload else {
                            return Err("enregistrement d'événement sans charge".to_string());
                        };
                        // Dès qu'UNE des deux ressources est un engramme typé, une
                        // identité enregistrée pour une AUTRE ressource n'est ni
                        // rejouée ni classée : sinon le cache de l'engramme
                        // pourrait être « réparé » d'un effet légitimement engagé
                        // sur un vrai nœud sans rapport (NodeId→E: et inverse).
                        // Node→Node garde la déduplication globale historique.
                        if (engramme.is_some() || est_ressource_engramme(&p.resource))
                            && p.resource != resource_id
                        {
                            return Err(
                                "identité d'observation enregistrée pour une autre ressource : rejeu refusé (engramme typé)"
                                    .to_string(),
                            );
                        }
                        if p.definition == definition {
                            // Un record d'identité SEUL (arrêt entre l'étape
                            // d'identité et la matérialisation) n'est PAS une
                            // preuve d'effet pour un engramme : on ne rend
                            // `AlreadyApplied` (donc `Replayed`, qui répare) que
                            // si l'effet est historiquement CLASSÉ appliqué ;
                            // sinon `Indeterminate`, sans réparation sur une
                            // fausse preuve.
                            if engramme.is_some() || est_ressource_engramme(&p.resource) {
                                return match self.classifier_revision(&p)? {
                                    ResolvedState::Applied { .. } => Ok((
                                        LedgerOutcome::AlreadyApplied {
                                            state: p.effet,
                                            revision: p.revision,
                                        },
                                        None,
                                    )),
                                    _ => Ok((LedgerOutcome::Indeterminate, None)),
                                };
                            }
                            Ok((
                                LedgerOutcome::AlreadyApplied {
                                    state: p.effet,
                                    revision: p.revision,
                                },
                                None,
                            ))
                        } else {
                            Ok((
                                LedgerOutcome::IdentityConflict {
                                    recorded_definition: p.definition,
                                },
                                None,
                            ))
                        }
                    }
                    RECORD_ABANDONNE => Ok((LedgerOutcome::Abandoned, None)),
                    _ => Err("enregistrement d'événement invalide (préfixe inconnu)".to_string()),
                };
            }

            // ── Étape 0 : pré-vérification (lecture seule) — refuse une
            //    révision périmée SANS commettre d'identité. ──
            let courant = self.resource_revision(resource_id)?;
            if courant != precondition_revision {
                return Ok((
                    LedgerOutcome::PreconditionFailed {
                        current_revision: courant,
                    },
                    None,
                ));
            }

            // ── Étape 1 : PRÉPARATION de la matérialisation — la référence de
            //    l'écriture sur le nœud ressource est produite AVANT le commit
            //    d'identité pour pouvoir y être persévérée. Rien n'est publié
            //    ici (chaîne privée invisible). ──
            let cles_res: &[&str] = if engramme.is_some() {
                &[
                    CLE_REVISION,
                    CLE_EFFET,
                    incarnation::CLES_IDENTITE_VIE[0],
                    incarnation::CLES_IDENTITE_VIE[1],
                ]
            } else {
                &[CLE_REVISION, CLE_EFFET]
            };
            let pre_res = self
                .store
                .capturer_precondition(cible, cles_res)
                .map_err(err_substrat)?;
            // Identité ET vie lues dans la MÊME capture que la précondition
            // stricte : un retrait postérieur invalide la publication. Refus
            // AVANT tout commit d'identité.
            if let Some(eid) = engramme {
                incarnation::verifier_capture(
                    pre_res.valeur_capturee(incarnation::CLES_IDENTITE_VIE[0]),
                    pre_res.valeur_capturee(incarnation::CLES_IDENTITE_VIE[1]),
                    eid,
                )?;
            }
            let courant = pre_res
                .valeur_capturee(CLE_REVISION)
                .and_then(|v| v.as_int64())
                .map_or(0, |v| v as u64);
            if courant != precondition_revision {
                // Course AVANT tout engagement : refus SANS commettre d'identité.
                return Ok((
                    LedgerOutcome::PreconditionFailed {
                        current_revision: courant,
                    },
                    None,
                ));
            }
            let nouvelles = [
                (CLE_REVISION, Value::from(resulting_revision as i64)),
                (CLE_EFFET, Value::from(resulting_state.to_vec())),
            ];
            let prep_res = self
                .store
                .preparer_transformation(cible, &nouvelles, &pre_res, ModePublication::Strict)
                .map_err(err_substrat)?;
            let reference = prep_res.reference_tentative();

            // ── Étape 2 : COMMIT d'identité (APPLIQUE) — point de sérialisation
            //    GLOBAL, avec la référence de matérialisation PERSÉVÉRÉE dans
            //    l'enregistrement d'identité (un arrêt entre 2 et 3 ne la perd
            //    pas : `resolve` la retrouve via l'enregistrement). ──
            let record = encode_record(
                RECORD_APPLIQUE,
                resource_id,
                definition,
                resulting_state,
                resulting_revision,
                Some(&reference),
            );
            let prep_ident = self
                .store
                .preparer_transformation(
                    autorite,
                    &[(cle_ev.as_str(), Value::from(record))],
                    &pre_canon,
                    ModePublication::Strict,
                )
                .map_err(err_substrat)?;
            match self
                .store
                .publier_si_precondition_intacte(prep_ident)
                .map_err(err_substrat)?
            {
                IssuePublication::PublieIntegrale => {}
                IssuePublication::PubliePartielle => {
                    return Ok((LedgerOutcome::Indeterminate, None));
                }
                IssuePublication::ConflitPrecondition => continue,
            }

            // ── Étape 3 : matérialisation de l'effet (publication de la
            //    transformation préparée à l'étape 1) — précondition re-vérifiée
            //    sous le verrou du nœud ressource. ──
            #[cfg(test)]
            self.suspendre_apres_commit_identite();
            match self
                .store
                .publier_si_precondition_intacte(prep_res)
                .map_err(err_substrat)?
            {
                IssuePublication::PublieIntegrale => {
                    return Ok((LedgerOutcome::Applied, Some(reference)));
                }
                IssuePublication::PubliePartielle => {
                    return Ok((LedgerOutcome::Indeterminate, Some(reference)));
                }
                IssuePublication::ConflitPrecondition => {
                    // Retrait concurrent : la vie de l'incarnation a changé entre
                    // la capture et la publication. L'identité est commise mais
                    // l'effet NE l'est PAS : « engagé non matérialisé », jamais
                    // présenté comme une simple révision périmée.
                    if let Some(eid) = engramme
                        && !matches!(incarnation::lier(&self.store, eid), Liaison::Vivante(n) if n == cible)
                    {
                        return Err(format!(
                            "{} (identité commise, effet non matérialisé)",
                            err_incarnation_eteinte()
                        ));
                    }
                    // Course : la révision a avancé entre la préparation et la
                    // publication. L'identité est DÉJÀ commise AVEC la référence :
                    // « engagé non matérialisé », récupérable. Un rejeu réparera.
                    let courant = self.resource_revision(resource_id)?;
                    return Ok((
                        LedgerOutcome::PreconditionFailed {
                            current_revision: courant,
                        },
                        None,
                    ));
                }
            }
        }
        Ok((LedgerOutcome::Indeterminate, None))
    }

    /// Résolution SCOPÉE par ressource : l'identité appartient-elle à CETTE
    /// ressource ? (substitution incompatible → NotApplied, jamais devinée).
    ///
    /// Classe par la PREUVE TRANSACTIONNELLE HISTORIQUE (référence persévérée +
    /// `resoudre_reference` + `verdict_effet`), jamais par la projection
    /// courante : `Applied` si l'effet a été engagé historiquement (même
    /// supplanté), `Indeterminate` si la preuve est absente (jamais engagé OU
    /// compacté — indistinguable).
    pub fn resolve_on(
        &self,
        resource_id: &[u8],
        event_id: &[u8; 16],
    ) -> Result<ResolvedState, String> {
        self.cible_historique(resource_id)?;
        let Some((prefixe, payload)) = self.lire_record(event_id)? else {
            return Ok(ResolvedState::NotApplied);
        };
        match prefixe {
            RECORD_ABANDONNE => Ok(ResolvedState::Abandoned),
            RECORD_APPLIQUE => {
                let Some(p) = payload else {
                    return Err("enregistrement d'événement sans charge".to_string());
                };
                if p.resource != resource_id {
                    // L'identité est enregistrée pour une AUTRE ressource : elle
                    // ne migre pas vers celle-ci.
                    return Ok(ResolvedState::NotApplied);
                }
                self.classifier_revision(&p)
            }
            _ => Err("enregistrement d'événement invalide (préfixe inconnu)".to_string()),
        }
    }

    /// Classe un enregistrement d'identité de RÉVISION (ressource déjà décodée
    /// en NodeId) par la PREUVE TRANSACTIONNELLE HISTORIQUE, jamais par la
    /// projection courante : la référence de matérialisation persévérée avec
    /// l'identité est résolue (`resoudre_reference`) et son verdict natif
    /// (`verdict_effet`) tranche l'engagement.
    ///
    /// - `Engage*` (effet engagé historiquement, qu'il soit courant ou supplanté
    ///   par un effet plus récent) → `Applied`. « Effet supplanté » ≠ « jamais
    ///   matérialisé ».
    /// - `Indetermine` (aucune preuve native positive : jamais engagé, refusé,
    ///   ou preuve compactée) → `Indeterminate`, JAMAIS « non-engagé ».
    ///
    /// L'engagement n'est JAMAIS déduit de la révision courante de la ressource.
    fn classifier_revision(
        &self,
        payload: &PayloadEnregistrement,
    ) -> Result<ResolvedState, String> {
        // État indéterminé standard : preuve historique absente ou incohérente,
        // JAMAIS un faux « non-engagé » déduit de la projection courante.
        let indetermine = || ResolvedState::Indeterminate {
            definition: payload.definition.clone(),
            state: payload.effet.clone(),
            revision: payload.revision,
        };

        let Some(reference) = &payload.reference else {
            // Enregistrement de révision SANS référence persévérée (ancien
            // format) : la preuve historique est indisponible.
            return Ok(indetermine());
        };

        // ── Correspondance référence ↔ payload (jamais un Applied sur une
        //    référence incohérente ou étrangère) ──

        // CIBLE : la référence doit viser le nœud ressource du payload.
        let Ok(cible_payload) = self.cible_historique(&payload.resource) else {
            return Ok(indetermine()); // ressource non-NodeId : incohérente
        };
        if reference.cible() != cible_payload {
            return Ok(indetermine()); // la référence vise une AUTRE ressource
        }

        // ORIGINE : une référence d'un AUTRE domaine est ÉTRANGÈRE — refus
        // NOMÉ, jamais un Applied croisé (faux positif #334). domaine == 0
        // = référence v1 (legacy), sans domaine : conservée, l'indétermination
        // reste tranchée par la résolution.
        if reference.domaine() != 0 && reference.domaine() != self.store.domaine_id() {
            return Err(format!(
                "référence étrangère : domaine {} ≠ domaine du registre {}",
                reference.domaine(),
                self.store.domaine_id()
            ));
        }

        // UNE SEULE résolution : garde de domaine incluse, multi-effets
        // cohérent sous un seul verrou de nœud (jamais deux résolutions).
        let resolution = self
            .store
            .resoudre_reference(reference)
            .map_err(err_substrat)?;

        // LIAISON : repérer CLE_EFFET et CLE_REVISION par leurs CLÉS dans la
        // MÊME résolution (parcours nb_effets() + effet(i).cle()), jamais
        // par position implicite. Un doublon (ambigu) ou une clé hors de la
        // liaison d'une révision est une référence incohérente.
        let mut i_revision: Option<usize> = None;
        let mut i_effet: Option<usize> = None;
        for i in 0..resolution.nb_effets() {
            let cle = resolution.effet(i).cle();
            if cle == CLE_REVISION {
                if i_revision.is_some() {
                    return Ok(indetermine()); // doublon : référence ambiguë
                }
                i_revision = Some(i);
            } else if cle == CLE_EFFET {
                if i_effet.is_some() {
                    return Ok(indetermine()); // doublon : référence ambiguë
                }
                i_effet = Some(i);
            } else {
                return Ok(indetermine()); // clé hors liaison : référence incohérente
            }
        }
        let (Some(i_revision), Some(i_effet)) = (i_revision, i_effet) else {
            return Ok(indetermine()); // un effet requis est absent de la référence
        };

        // INTÉGRITÉ : TOUS les effets (les deux clés de projection) doivent
        // être engagés historiquement. Partielle ou indéterminée → jamais un
        // Applied.
        if resolution.integrite() != IntegriteTentative::Integrale {
            return Ok(indetermine());
        }

        // VERDICTS : les DEUX effets nécessaires (CLE_REVISION et CLE_EFFET)
        // doivent être historiquement engagés — EngageEtCourant,
        // EngagePuisSupplante ou EngagePuisSupprime. Un effet engagé puis
        // supplanté RESTE engagé historiquement. Tout autre verdict →
        // Indeterminate.
        match (
            resolution.verdict_effet(i_revision),
            resolution.verdict_effet(i_effet),
        ) {
            (
                VerdictEffet::EngageEtCourant
                | VerdictEffet::EngagePuisSupplante
                | VerdictEffet::EngagePuisSupprime,
                VerdictEffet::EngageEtCourant
                | VerdictEffet::EngagePuisSupplante
                | VerdictEffet::EngagePuisSupprime,
            ) => Ok(ResolvedState::Applied {
                definition: payload.definition.clone(),
                state: payload.effet.clone(),
                revision: payload.revision,
            }),
            _ => Ok(indetermine()),
        }
    }

    /// Abandon conditionnel SCOPÉ par ressource (refusé si déjà appliquée).
    pub fn abandon_on(
        &self,
        resource_id: &[u8],
        event_id: &[u8; 16],
    ) -> Result<AbandonOutcome, String> {
        // La ressource doit être un NodeId (refus nommé sinon) ; l'abandon,
        // lui, s'opère sur le nœud autorité (l'identité y est globale).
        let _cible = self.cible_historique(resource_id)?;
        let autorite = self.autorite_canonique()?;
        let cle_ev = cle_evenement(event_id);
        for _ in 0..NB_REESSAIS {
            let pre = self
                .store
                .capturer_precondition(autorite, &[cle_ev.as_str()])
                .map_err(err_substrat)?;
            match pre.valeur_capturee(&cle_ev) {
                Some(valeur) => {
                    let record = valeur
                        .as_bytes()
                        .ok_or("enregistrement d'événement non-binaire")?;
                    let (prefixe, payload) = decode_record(record)?;
                    match prefixe {
                        RECORD_APPLIQUE => {
                            let revision = payload.map_or(0, |p| p.revision);
                            return Ok(AbandonOutcome::AlreadyApplied { revision });
                        }
                        RECORD_ABANDONNE => return Ok(AbandonOutcome::Abandoned),
                        _ => {
                            return Err(
                                "enregistrement d'événement invalide (préfixe inconnu)".to_string()
                            );
                        }
                    }
                }
                None => {
                    let nouvelles = [(cle_ev.as_str(), Value::from(vec![RECORD_ABANDONNE]))];
                    let prep = self
                        .store
                        .preparer_transformation(
                            autorite,
                            &nouvelles,
                            &pre,
                            ModePublication::Strict,
                        )
                        .map_err(err_substrat)?;
                    match self
                        .store
                        .publier_si_precondition_intacte(prep)
                        .map_err(err_substrat)?
                    {
                        IssuePublication::PublieIntegrale => return Ok(AbandonOutcome::Abandoned),
                        IssuePublication::PubliePartielle => {
                            return Err(
                                "abandon : publication partielle (inattendu en mode strict)"
                                    .to_string(),
                            );
                        }
                        IssuePublication::ConflitPrecondition => continue,
                    }
                }
            }
        }
        Err("abandon : conflit persistant (résoudre au lieu de rejouer)".to_string())
    }
}

#[cfg(test)]
impl SubstrateAtomicEventLedger {
    /// Arme la suspension : le PROCHAIN commit d'identité suspendra le fil
    /// juste après, avant la matérialisation (no-op si jamais armé).
    fn armer_suspension_engagement(&self) {
        let mut s = self.suspension_etat.lock().unwrap();
        s.arme = true;
        s.suspendu = false;
        s.reprendre = false;
    }

    /// Bloque jusqu'à ce qu'un fil soit suspendu sur la frontière d'engagement.
    fn attendre_suspension_engagement(&self) {
        let mut s = self.suspension_etat.lock().unwrap();
        while !s.suspendu {
            s = self.suspension_cv.wait(s).unwrap();
        }
    }

    /// Relâche le fil suspendu sur la frontière d'engagement.
    fn relacher_suspension_engagement(&self) {
        let mut s = self.suspension_etat.lock().unwrap();
        s.reprendre = true;
        self.suspension_cv.notify_all();
    }

    /// Point d'interleaving DÉTERMINISTE (test-only) : appelé APRÈS le commit
    /// d'identité et AVANT la publication de la matérialisation.
    fn suspendre_apres_commit_identite(&self) {
        let mut s = self.suspension_etat.lock().unwrap();
        if !s.arme {
            return; // non armé : no-op (application normale)
        }
        // One-shot : la suspension est CONSOMMÉE par la première application qui
        // atteint la frontière — les applications suivantes passent sans attendre.
        s.arme = false;
        s.suspendu = true;
        self.suspension_cv.notify_all();
        while !s.reprendre {
            s = self.suspension_cv.wait(s).unwrap();
        }
    }
}

impl AtomicEventLedger for SubstrateAtomicEventLedger {
    fn domaine_substrat(&self) -> Option<u128> {
        Some(self.store.domaine_id())
    }

    fn resource_revision(&self, resource_id: &[u8]) -> Result<u64, String> {
        let cible = self.cible(resource_id)?;
        match self
            .store
            .lire_etat_propriete(cible, CLE_REVISION)
            .map_err(err_substrat)?
        {
            EtatPropriete::Presente { valeur, .. } => Ok(valeur.as_int64().map_or(0, |v| v as u64)),
            _ => Ok(0),
        }
    }

    fn resource_state(&self, resource_id: &[u8]) -> Result<Option<(Vec<u8>, u64)>, String> {
        let cible = self.cible(resource_id)?;
        let effet = match self
            .store
            .lire_etat_propriete(cible, CLE_EFFET)
            .map_err(err_substrat)?
        {
            EtatPropriete::Presente { valeur, .. } => valeur.as_bytes().map(|b| b.to_vec()),
            _ => None,
        };
        let Some(effet) = effet else {
            return Ok(None);
        };
        let revision = match self
            .store
            .lire_etat_propriete(cible, CLE_REVISION)
            .map_err(err_substrat)?
        {
            EtatPropriete::Presente { valeur, .. } => valeur.as_int64().map_or(0, |v| v as u64),
            _ => 0,
        };
        Ok(Some((effet, revision)))
    }

    fn apply_event(
        &self,
        event_id: &[u8; 16],
        resource_id: &[u8],
        definition: &[u8],
        precondition_revision: u64,
        resulting_state: &[u8],
        resulting_revision: u64,
    ) -> Result<LedgerOutcome, String> {
        self.apply_avec_reference(
            event_id,
            resource_id,
            definition,
            precondition_revision,
            resulting_state,
            resulting_revision,
        )
        .map(|(issue, _)| issue)
    }

    /// Résolution depuis l'identité SEULE : l'enregistrement canonique porte le
    /// lien vers la ressource (projection reconstructible, pas un index séparé).
    ///
    /// Distingue la frontière d'engagement : une FORMATION (ressource
    /// synthétique) est `Applied` dès le commit — son effet est ENTIÈREMENT
    /// porté par l'identité (une seule écriture canonique) ; une RÉVISION est
    /// classée par la preuve transactionnelle historique : `Applied` si l'effet
    /// a été engagé (même supplanté), `Indeterminate` si la preuve est absente.
    fn resolve(&self, event_id: &[u8; 16]) -> Result<ResolvedState, String> {
        let Some((prefixe, payload)) = self.lire_record(event_id)? else {
            return Ok(ResolvedState::NotApplied);
        };
        match prefixe {
            RECORD_ABANDONNE => Ok(ResolvedState::Abandoned),
            RECORD_APPLIQUE => {
                let Some(p) = payload else {
                    return Err("enregistrement d'événement sans charge".to_string());
                };
                // Ressource TYPÉE d'engramme (`E:`) sans incarnation durable
                // attestée : JAMAIS confirmée (indéterminé) — un enregistrement
                // non attesté ne peut pas être résolu en `Applied`.
                // Avec incarnation ATTESTÉE et vivante, la révision est classée
                // par la preuve transactionnelle historique, comme toute
                // révision de nœud ; éteinte, ambiguë ou absente → indéterminé.
                if est_ressource_engramme(&p.resource) {
                    if self.cible_historique(&p.resource).is_err() {
                        return Ok(ResolvedState::Indeterminate {
                            definition: p.definition,
                            state: p.effet,
                            revision: p.revision,
                        });
                    }
                    return self.classifier_revision(&p);
                }
                // Formation (ressource synthétique non-NodeId, non-`E:`) : pas
                // de projection ressource à comparer — l'effet est entièrement
                // porté par l'identité (une seule écriture canonique).
                if decoder_cible(&p.resource).is_err() {
                    // Formation NATIVE réservée : la projection historique ne la
                    // tient PAS pour acquittée (indéterminée) ; l'état natif se
                    // lit par `lire_formation_native`. Les anciens PENDING à un
                    // octet restent `Applied`.
                    if matches!(decoder_formation_natif(&p.effet), Some((false, _))) {
                        return Ok(ResolvedState::Indeterminate {
                            definition: p.definition,
                            state: p.effet,
                            revision: p.revision,
                        });
                    }
                    return Ok(ResolvedState::Applied {
                        definition: p.definition,
                        state: p.effet,
                        revision: p.revision,
                    });
                }
                self.classifier_revision(&p)
            }
            _ => Err("enregistrement d'événement invalide (préfixe inconnu)".to_string()),
        }
    }

    /// Abandon conditionnel depuis l'identité seule (refusé si déjà appliquée).
    fn abandon(&self, event_id: &[u8; 16]) -> Result<AbandonOutcome, String> {
        let autorite = self.autorite_canonique()?;
        let cle_ev = cle_evenement(event_id);
        for _ in 0..NB_REESSAIS {
            let pre = self
                .store
                .capturer_precondition(autorite, &[cle_ev.as_str()])
                .map_err(err_substrat)?;
            match pre.valeur_capturee(&cle_ev) {
                Some(valeur) => {
                    let record = valeur
                        .as_bytes()
                        .ok_or("enregistrement d'événement non-binaire")?;
                    let (prefixe, payload) = decode_record(record)?;
                    match prefixe {
                        RECORD_APPLIQUE => {
                            let revision = payload.map_or(0, |p| p.revision);
                            return Ok(AbandonOutcome::AlreadyApplied { revision });
                        }
                        RECORD_ABANDONNE => return Ok(AbandonOutcome::Abandoned),
                        _ => {
                            return Err(
                                "enregistrement d'événement invalide (préfixe inconnu)".to_string()
                            );
                        }
                    }
                }
                None => {
                    let nouvelles = [(cle_ev.as_str(), Value::from(vec![RECORD_ABANDONNE]))];
                    let prep = self
                        .store
                        .preparer_transformation(
                            autorite,
                            &nouvelles,
                            &pre,
                            ModePublication::Strict,
                        )
                        .map_err(err_substrat)?;
                    match self
                        .store
                        .publier_si_precondition_intacte(prep)
                        .map_err(err_substrat)?
                    {
                        IssuePublication::PublieIntegrale => return Ok(AbandonOutcome::Abandoned),
                        IssuePublication::PubliePartielle => {
                            return Err(
                                "abandon : publication partielle (inattendu en mode strict)"
                                    .to_string(),
                            );
                        }
                        IssuePublication::ConflitPrecondition => continue,
                    }
                }
            }
        }
        Err("abandon : conflit persistant (résoudre au lieu de rejouer)".to_string())
    }

    /// Confirme une formation réservée (effet FORMATION_PENDING → DONE).
    fn complete_formation(&self, event_id: &[u8; 16]) -> Result<bool, String> {
        let autorite = self.autorite_canonique()?;
        let cle_ev = cle_evenement(event_id);
        for _ in 0..NB_REESSAIS {
            let pre = self
                .store
                .capturer_precondition(autorite, &[cle_ev.as_str()])
                .map_err(err_substrat)?;
            let Some(valeur) = pre.valeur_capturee(&cle_ev) else {
                return Ok(false);
            };
            let record = valeur
                .as_bytes()
                .ok_or("enregistrement d'événement non-binaire")?;
            let (prefixe, payload) = decode_record(record)?;
            if prefixe != RECORD_APPLIQUE {
                return Ok(false);
            }
            let Some(p) = payload else {
                return Ok(false);
            };
            if p.effet.first() != Some(&EFFECT_FORMATION_PENDING) {
                // Déjà DONE (0x02) ou révision (0x01) : pas de transition.
                return Ok(false);
            }
            let nouvel = encode_record(
                RECORD_APPLIQUE,
                &p.resource,
                &p.definition,
                &[EFFECT_FORMATION_DONE],
                p.revision,
                p.reference.as_ref(),
            );
            let nouvelles = [(cle_ev.as_str(), Value::from(nouvel))];
            let prep = self
                .store
                .preparer_transformation(autorite, &nouvelles, &pre, ModePublication::Strict)
                .map_err(err_substrat)?;
            match self
                .store
                .publier_si_precondition_intacte(prep)
                .map_err(err_substrat)?
            {
                IssuePublication::PublieIntegrale => return Ok(true),
                IssuePublication::PubliePartielle => {
                    return Err(
                        "complete_formation : publication partielle (inattendu en mode strict)"
                            .to_string(),
                    );
                }
                IssuePublication::ConflitPrecondition => continue,
            }
        }
        Err("complete_formation : conflit persistant".to_string())
    }

    /// Confirmation d'une formation NATIVE : `NATIF_PENDING(id)` → `NATIF_DONE(id)`
    /// SEULEMENT si l'incarnation de `id` est vivante ET son slot occupé
    /// (revérifié ici, pas supposé) ; sinon `false` sans écrire.
    fn complete_formation_native(
        &self,
        event_id: &[u8; 16],
        engram_id: u64,
    ) -> Result<bool, String> {
        let autorite = self.autorite_canonique()?;
        let cle_ev = cle_evenement(event_id);
        for _ in 0..NB_REESSAIS {
            let pre = self
                .store
                .capturer_precondition(autorite, &[cle_ev.as_str()])
                .map_err(err_substrat)?;
            let Some(valeur) = pre.valeur_capturee(&cle_ev) else {
                return Ok(false);
            };
            let record = valeur
                .as_bytes()
                .ok_or("enregistrement d'événement non-binaire")?;
            let (prefixe, payload) = decode_record(record)?;
            let Some(p) = payload else {
                return Ok(false);
            };
            if prefixe != RECORD_APPLIQUE
                || decoder_formation_natif(&p.effet)
                    != Some((false, super::types::EngramId(engram_id)))
            {
                // Inconnue, historique, autre identifiant, ou déjà confirmée.
                return Ok(false);
            }
            // Pas d'acquittement sans incarnation vivante et slot occupé.
            if !super::formation_native::slot_vivant_occupe(&self.store, engram_id, Some(event_id))?
            {
                return Ok(false);
            }
            let nouvel = encode_record(
                RECORD_APPLIQUE,
                &p.resource,
                &p.definition,
                &effet_formation_natif(
                    EFFECT_FORMATION_NATIF_DONE,
                    super::types::EngramId(engram_id),
                ),
                p.revision,
                p.reference.as_ref(),
            );
            let nouvelles = [(cle_ev.as_str(), Value::from(nouvel))];
            let prep = self
                .store
                .preparer_transformation(autorite, &nouvelles, &pre, ModePublication::Strict)
                .map_err(err_substrat)?;
            match self
                .store
                .publier_si_precondition_intacte(prep)
                .map_err(err_substrat)?
            {
                IssuePublication::PublieIntegrale => return Ok(true),
                IssuePublication::PubliePartielle => {
                    return Err(
                        "complete_formation_native : publication partielle (inattendu en mode strict)"
                            .to_string(),
                    );
                }
                IssuePublication::ConflitPrecondition => continue,
            }
        }
        Err("complete_formation_native : conflit persistant".to_string())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use obrain_core::graph::traits::GraphStoreMut;
    use obrain_substrate::IntegriteTentative;

    fn ressource_bytes(id: NodeId) -> Vec<u8> {
        id.0.to_be_bytes().to_vec()
    }

    fn ledger_memoire() -> (SubstrateAtomicEventLedger, NodeId) {
        let store = Arc::new(SubstrateStore::open_memory().unwrap());
        let id = store.create_node(&["ressource"]);
        (SubstrateAtomicEventLedger::new(store), id)
    }

    fn oid(n: u128) -> [u8; 16] {
        n.to_be_bytes()
    }

    fn effet_revision(cible: NodeId, marqueur: u8) -> Vec<u8> {
        // EFFECT_REVISION(0x01) | cible u64 | octets de test
        let mut e = Vec::new();
        e.push(0x01);
        e.extend_from_slice(&cible.0.to_be_bytes());
        e.push(marqueur);
        e
    }

    /// Ressource SYNTHÉTIQUE d'une formation (pas un NodeId) : `b"F:" + 16 octets`.
    fn ressource_formation(n: u128) -> Vec<u8> {
        let mut r = b"F:".to_vec();
        r.extend_from_slice(&n.to_be_bytes());
        r
    }

    // 1) première application : Applied, révision 1, état enregistré.
    #[test]
    fn premiere_application() {
        let (ledger, id) = ledger_memoire();
        let rid = ressource_bytes(id);
        let def = b"def-1".to_vec();
        let eff = effet_revision(id, 7);
        let out = ledger.apply_event(&oid(1), &rid, &def, 0, &eff, 1).unwrap();
        assert_eq!(out, LedgerOutcome::Applied);
        assert_eq!(ledger.resource_revision(&rid).unwrap(), 1);
        assert_eq!(ledger.resource_state(&rid).unwrap(), Some((eff.clone(), 1)));
    }

    // 2) rejeu identique : AlreadyApplied, AUCUNE re-mutation.
    #[test]
    fn rejeu_identique_ne_remute_pas() {
        let (ledger, id) = ledger_memoire();
        let rid = ressource_bytes(id);
        let def = b"def-1".to_vec();
        let eff = effet_revision(id, 7);
        ledger.apply_event(&oid(1), &rid, &def, 0, &eff, 1).unwrap();
        let replay = ledger.apply_event(&oid(1), &rid, &def, 0, &eff, 1).unwrap();
        assert_eq!(
            replay,
            LedgerOutcome::AlreadyApplied {
                state: eff.clone(),
                revision: 1
            }
        );
        assert_eq!(
            ledger.resource_revision(&rid).unwrap(),
            1,
            "pas de double application"
        );
    }

    // 3) même identité, contenu incompatible : refus nommé.
    #[test]
    fn meme_identite_contenu_incompatible() {
        let (ledger, id) = ledger_memoire();
        let rid = ressource_bytes(id);
        ledger
            .apply_event(&oid(1), &rid, b"def-a", 0, &effet_revision(id, 7), 1)
            .unwrap();
        let out = ledger
            .apply_event(&oid(1), &rid, b"def-b", 0, &effet_revision(id, 7), 1)
            .unwrap();
        assert_eq!(
            out,
            LedgerOutcome::IdentityConflict {
                recorded_definition: b"def-a".to_vec()
            }
        );
        assert_eq!(
            ledger.resource_revision(&rid).unwrap(),
            1,
            "conflit sans effet"
        );
    }

    // 4) révision devenue obsolète : PreconditionFailed.
    #[test]
    fn revision_obsolete() {
        let (ledger, id) = ledger_memoire();
        let rid = ressource_bytes(id);
        ledger
            .apply_event(&oid(1), &rid, b"def-a", 0, &effet_revision(id, 7), 1)
            .unwrap();
        let out = ledger
            .apply_event(&oid(2), &rid, b"def-b", 0, &effet_revision(id, 8), 2)
            .unwrap();
        assert_eq!(
            out,
            LedgerOutcome::PreconditionFailed {
                current_revision: 1
            }
        );
        // Recalcul depuis la révision courante : applique.
        let recomputed = ledger
            .apply_event(&oid(2), &rid, b"def-b", 1, &effet_revision(id, 8), 2)
            .unwrap();
        assert_eq!(recomputed, LedgerOutcome::Applied);
        assert_eq!(ledger.resource_revision(&rid).unwrap(), 2);
    }

    // 5) réponse perdue : ré-application du même identifiant, idempotent.
    #[test]
    fn reponse_perdue_reapplication_idempotente() {
        let (ledger, id) = ledger_memoire();
        let rid = ressource_bytes(id);
        let def = b"def-1".to_vec();
        let eff = effet_revision(id, 7);
        let first = ledger.apply_event(&oid(1), &rid, &def, 0, &eff, 1).unwrap();
        assert_eq!(first, LedgerOutcome::Applied);
        // La réponse est perdue : on renvoie la MÊME tentative.
        let resend = ledger.apply_event(&oid(1), &rid, &def, 0, &eff, 1).unwrap();
        match resend {
            LedgerOutcome::AlreadyApplied { state, revision } => {
                assert_eq!(state, eff);
                assert_eq!(revision, 1);
            }
            other => panic!("attendu AlreadyApplied, reçu {other:?}"),
        }
        assert_eq!(ledger.resource_revision(&rid).unwrap(), 1);
    }

    // 6) interruption après engagement + récupération après redémarrage :
    //    l'engagement survit à une réouverture du store, sans double application.
    #[test]
    fn interruption_apres_engagement_et_redemarrage() {
        let td = tempfile::tempdir().unwrap();
        let chemin = td.path().join("kb");
        let id = {
            let store = Arc::new(SubstrateStore::create(&chemin).unwrap());
            let id = store.create_node(&["ressource"]);
            let ledger = SubstrateAtomicEventLedger::new(store.clone());
            let rid = ressource_bytes(id);
            let def = b"def-1".to_vec();
            let eff = effet_revision(id, 7);
            let out = ledger.apply_event(&oid(1), &rid, &def, 0, &eff, 1).unwrap();
            assert_eq!(out, LedgerOutcome::Applied);
            store.close().unwrap();
            id
        };
        // Réouverture : l'état est présent, et le rejeu n'applique pas deux fois.
        let store = Arc::new(SubstrateStore::open(&chemin).unwrap());
        let ledger = SubstrateAtomicEventLedger::new(store);
        let rid = ressource_bytes(id);
        assert_eq!(
            ledger.resource_revision(&rid).unwrap(),
            1,
            "révision survivante"
        );
        let eff_attendu = effet_revision(id, 7);
        assert_eq!(
            ledger.resource_state(&rid).unwrap(),
            Some((eff_attendu.clone(), 1)),
            "état survivant"
        );
        let replay = ledger
            .apply_event(&oid(1), &rid, b"def-1", 0, &eff_attendu, 1)
            .unwrap();
        assert_eq!(
            replay,
            LedgerOutcome::AlreadyApplied {
                state: eff_attendu,
                revision: 1
            },
            "rejeu après redémarrage : aucune double application"
        );
    }

    // 7) résolution par identité après redémarrage (resolve_on).
    #[test]
    fn resolution_par_identite_apres_redemarrage() {
        let td = tempfile::tempdir().unwrap();
        let chemin = td.path().join("kb");
        let (id, def) = {
            let store = Arc::new(SubstrateStore::create(&chemin).unwrap());
            let id = store.create_node(&["ressource"]);
            let ledger = SubstrateAtomicEventLedger::new(store.clone());
            let def = b"def-1".to_vec();
            ledger
                .apply_event(
                    &oid(9),
                    &ressource_bytes(id),
                    &def,
                    0,
                    &effet_revision(id, 3),
                    1,
                )
                .unwrap();
            store.close().unwrap();
            (id, def)
        };
        let store = Arc::new(SubstrateStore::open(&chemin).unwrap());
        let ledger = SubstrateAtomicEventLedger::new(store);
        match ledger.resolve_on(&ressource_bytes(id), &oid(9)).unwrap() {
            ResolvedState::Applied {
                definition,
                state,
                revision,
            } => {
                assert_eq!(definition, def);
                assert_eq!(state, effet_revision(id, 3));
                assert_eq!(revision, 1);
            }
            other => panic!("attendu Applied, reçu {other:?}"),
        }
    }

    // 8) réparation de projection : resource_state rend l'effet ENREGISTRÉ,
    //    qu'un store en retard peut re-matérialiser sans repartir de zéro.
    #[test]
    fn reparation_de_projection_depuis_etat_enregistre() {
        let (ledger, id) = ledger_memoire();
        let rid = ressource_bytes(id);
        let eff = effet_revision(id, 7);
        ledger
            .apply_event(&oid(1), &rid, b"def-1", 0, &eff, 1)
            .unwrap();
        // Le store (projection) est supposé en retard : l'état enregistré au
        // registre porte l'effet canonique à re-matérialiser.
        let (etat, rev) = ledger
            .resource_state(&rid)
            .unwrap()
            .expect("état enregistré");
        assert_eq!(rev, 1);
        assert_eq!(etat.first(), Some(&0x01), "préfixe d'effet révision");
        assert_eq!(&etat[1..9], &id.0.to_be_bytes(), "cible dans l'effet");
        assert_eq!(etat[9], 7, "marqueur d'état résultant conservé");
    }

    // 9) absence de double application : deux identités distinctes avancent la
    //    révision, un rejeu ne l'avance pas.
    #[test]
    fn absence_de_double_application() {
        let (ledger, id) = ledger_memoire();
        let rid = ressource_bytes(id);
        ledger
            .apply_event(&oid(1), &rid, b"d1", 0, &effet_revision(id, 1), 1)
            .unwrap();
        ledger
            .apply_event(&oid(2), &rid, b"d2", 1, &effet_revision(id, 2), 2)
            .unwrap();
        assert_eq!(ledger.resource_revision(&rid).unwrap(), 2);
        // Rejeu des deux : la révision ne bouge pas.
        ledger
            .apply_event(&oid(1), &rid, b"d1", 0, &effet_revision(id, 1), 1)
            .unwrap();
        ledger
            .apply_event(&oid(2), &rid, b"d2", 1, &effet_revision(id, 2), 2)
            .unwrap();
        assert_eq!(
            ledger.resource_revision(&rid).unwrap(),
            2,
            "aucune avancée au rejeu"
        );
    }

    // 10) réponse perdue résolue par la RÉFÉRENCE native (resoudre_reference),
    //     sans rejouer : l'engagement est attesté après réouverture.
    #[test]
    fn reponse_perdue_resolue_par_reference_native() {
        let td = tempfile::tempdir().unwrap();
        let chemin = td.path().join("kb");
        let (id, reference) = {
            let store = Arc::new(SubstrateStore::create(&chemin).unwrap());
            let id = store.create_node(&["ressource"]);
            let ledger = SubstrateAtomicEventLedger::new(store.clone());
            let (out, reference) = ledger
                .apply_avec_reference(
                    &oid(1),
                    &ressource_bytes(id),
                    b"def-1",
                    0,
                    &effet_revision(id, 7),
                    1,
                )
                .unwrap();
            assert_eq!(out, LedgerOutcome::Applied);
            let reference = reference.expect("référence de tentative présente");
            store.close().unwrap();
            (id, reference)
        };
        let store = Arc::new(SubstrateStore::open(&chemin).unwrap());
        let resolution = store.resoudre_reference(&reference).unwrap();
        assert_eq!(resolution.integrite(), IntegriteTentative::Integrale);
        assert_eq!(resolution.cible(), id);
    }

    // 11) abandon d'une appliquée : refusé (une appliquée reste appliquée).
    #[test]
    fn abandon_d_une_appliquee_refuse() {
        let (ledger, id) = ledger_memoire();
        let rid = ressource_bytes(id);
        ledger
            .apply_event(&oid(1), &rid, b"d1", 0, &effet_revision(id, 1), 1)
            .unwrap();
        assert_eq!(
            ledger.abandon_on(&rid, &oid(1)).unwrap(),
            AbandonOutcome::AlreadyApplied { revision: 1 }
        );
    }

    // 12) abandon d'une identité neuve : accepté, le rejeu rend Abandoned.
    #[test]
    fn abandon_d_une_identite_neuve_accepte() {
        let (ledger, id) = ledger_memoire();
        let rid = ressource_bytes(id);
        assert_eq!(
            ledger.abandon_on(&rid, &oid(5)).unwrap(),
            AbandonOutcome::Abandoned
        );
        assert_eq!(
            ledger
                .apply_event(&oid(5), &rid, b"d5", 0, &effet_revision(id, 5), 1)
                .unwrap(),
            LedgerOutcome::Abandoned,
            "une identité abandonnée n'est jamais appliquée"
        );
        assert_eq!(
            ledger.resource_revision(&rid).unwrap(),
            0,
            "l'abandon n'a rien écrit"
        );
    }

    // 13) resource_id de longueur non-8 : refus nommé.
    #[test]
    fn resource_id_non_octets_refuse() {
        let (ledger, _id) = ledger_memoire();
        let err = ledger.resource_revision(b"trop-court").unwrap_err();
        assert!(err.contains("NodeId big-endian de 8 octets"), "vu : {err}");
    }

    // 14) résolution depuis l'identité SEULE (sans ressource) : opérationnelle.
    #[test]
    fn resolution_depuis_identite_seule() {
        let (ledger, id) = ledger_memoire();
        let rid = ressource_bytes(id);
        let def = b"def-1".to_vec();
        let eff = effet_revision(id, 7);
        ledger.apply_event(&oid(1), &rid, &def, 0, &eff, 1).unwrap();
        match ledger.resolve(&oid(1)).unwrap() {
            ResolvedState::Applied {
                definition,
                state,
                revision,
            } => {
                assert_eq!(definition, def);
                assert_eq!(state, eff);
                assert_eq!(revision, 1);
            }
            other => panic!("attendu Applied, reçu {other:?}"),
        }
        // Identité inconnue : NotApplied (une absence n'est pas une erreur).
        assert_eq!(
            ledger.resolve(&oid(999)).unwrap(),
            ResolvedState::NotApplied
        );
    }

    // 15) abandon depuis l'identité SEULE (sans ressource) : opérationnel.
    #[test]
    fn abandon_depuis_identite_seule() {
        let (ledger, id) = ledger_memoire();
        let rid = ressource_bytes(id);
        // Abandon d'une identité neuve : accepté.
        assert_eq!(ledger.abandon(&oid(7)).unwrap(), AbandonOutcome::Abandoned);
        // Rejeu d'une identité abandonnée : Abandoned.
        assert_eq!(
            ledger
                .apply_event(&oid(7), &rid, b"d7", 0, &effet_revision(id, 7), 1)
                .unwrap(),
            LedgerOutcome::Abandoned
        );
        // Abandon d'une appliquée : refusé (une appliquée reste appliquée).
        ledger
            .apply_event(&oid(8), &rid, b"d8", 0, &effet_revision(id, 8), 1)
            .unwrap();
        assert_eq!(
            ledger.abandon(&oid(8)).unwrap(),
            AbandonOutcome::AlreadyApplied { revision: 1 }
        );
    }

    // 16) complete_formation opérationnelle : PENDING → DONE, puis idempotente.
    #[test]
    fn complete_formation_operationnelle() {
        let (ledger, _id) = ledger_memoire();
        let k = oid(100);
        let res = ressource_formation(100);
        let def = b"def-F".to_vec();
        let out = ledger
            .apply_event(&k, &res, &def, 0, &[EFFECT_FORMATION_PENDING], 1)
            .unwrap();
        assert_eq!(out, LedgerOutcome::Applied);
        assert!(ledger.complete_formation(&k).unwrap(), "PENDING → DONE");
        match ledger.resolve(&k).unwrap() {
            ResolvedState::Applied { state, .. } => {
                assert_eq!(state, vec![EFFECT_FORMATION_DONE]);
            }
            other => panic!("attendu Applied, reçu {other:?}"),
        }
        assert!(
            !ledger.complete_formation(&k).unwrap(),
            "déjà DONE : pas de transition"
        );
        assert!(
            !ledger.complete_formation(&oid(101)).unwrap(),
            "identité inconnue : pas de transition"
        );
    }

    // 17) formation : rejeu idempotent + conflit d'identité, aucune création double.
    #[test]
    fn formation_rejeu_idempotent() {
        let (ledger, _id) = ledger_memoire();
        let k = oid(102);
        let res = ressource_formation(102);
        let def = b"def-F".to_vec();
        assert_eq!(
            ledger
                .apply_event(&k, &res, &def, 0, &[EFFECT_FORMATION_PENDING], 1)
                .unwrap(),
            LedgerOutcome::Applied
        );
        match ledger
            .apply_event(&k, &res, &def, 0, &[EFFECT_FORMATION_PENDING], 1)
            .unwrap()
        {
            LedgerOutcome::AlreadyApplied { state, .. } => {
                assert_eq!(state, vec![EFFECT_FORMATION_PENDING]);
            }
            other => panic!("attendu AlreadyApplied, reçu {other:?}"),
        }
        match ledger
            .apply_event(&k, &res, b"def-AUTRE", 0, &[EFFECT_FORMATION_PENDING], 1)
            .unwrap()
        {
            LedgerOutcome::IdentityConflict {
                recorded_definition,
            } => assert_eq!(recorded_definition, def),
            other => panic!("attendu IdentityConflict, reçu {other:?}"),
        }
    }

    // 18) formation : redémarrage — la réservation canonique survit.
    #[test]
    fn formation_redemarrage() {
        let td = tempfile::tempdir().unwrap();
        let chemin = td.path().join("kb");
        let k = oid(103);
        let res = ressource_formation(103);
        let def = b"def-F".to_vec();
        {
            let store = Arc::new(SubstrateStore::create(&chemin).unwrap());
            let ledger = SubstrateAtomicEventLedger::new(store.clone());
            ledger
                .apply_event(&k, &res, &def, 0, &[EFFECT_FORMATION_PENDING], 1)
                .unwrap();
            ledger.complete_formation(&k).unwrap();
            store.close().unwrap();
        }
        let store = Arc::new(SubstrateStore::open(&chemin).unwrap());
        let ledger = SubstrateAtomicEventLedger::new(store);
        match ledger.resolve(&k).unwrap() {
            ResolvedState::Applied {
                definition,
                state,
                revision,
            } => {
                assert_eq!(definition, def);
                assert_eq!(state, vec![EFFECT_FORMATION_DONE]);
                assert_eq!(revision, 1);
            }
            other => panic!("attendu Applied, reçu {other:?}"),
        }
    }

    // 19) formation : interruption avant confirmation — reste PENDING, le rejeu
    //     réactive (jamais « déjà fait » alors que l'apprentissage est absent).
    #[test]
    fn formation_interruption_avant_confirmation() {
        let (ledger, _id) = ledger_memoire();
        let k = oid(104);
        let res = ressource_formation(104);
        let def = b"def-F".to_vec();
        ledger
            .apply_event(&k, &res, &def, 0, &[EFFECT_FORMATION_PENDING], 1)
            .unwrap();
        // complete_formation jamais appelé : resolve rend PENDING.
        match ledger.resolve(&k).unwrap() {
            ResolvedState::Applied { state, .. } => {
                assert_eq!(state, vec![EFFECT_FORMATION_PENDING]);
            }
            other => panic!("attendu Applied, reçu {other:?}"),
        }
        match ledger
            .apply_event(&k, &res, &def, 0, &[EFFECT_FORMATION_PENDING], 1)
            .unwrap()
        {
            LedgerOutcome::AlreadyApplied { state, .. } => {
                assert_eq!(state, vec![EFFECT_FORMATION_PENDING]);
            }
            other => panic!("attendu AlreadyApplied, reçu {other:?}"),
        }
    }

    // 20) formation : abandon d'une identité neuve bloque la formation.
    #[test]
    fn formation_abandon() {
        let (ledger, _id) = ledger_memoire();
        let k = oid(105);
        let res = ressource_formation(105);
        assert_eq!(ledger.abandon(&k).unwrap(), AbandonOutcome::Abandoned);
        assert_eq!(
            ledger
                .apply_event(&k, &res, b"def-F", 0, &[EFFECT_FORMATION_PENDING], 1)
                .unwrap(),
            LedgerOutcome::Abandoned
        );
    }

    // 21) formation : concurrence — une seule réservation canonique.
    #[test]
    fn formation_concurrente() {
        let (ledger, _id) = ledger_memoire();
        let ledger = Arc::new(ledger);
        let k = oid(106);
        let res = ressource_formation(106);
        let def = b"def-F".to_vec();
        let t1 = {
            let ledger = Arc::clone(&ledger);
            let res = res.clone();
            let def = def.clone();
            std::thread::spawn(move || {
                ledger
                    .apply_event(&k, &res, &def, 0, &[EFFECT_FORMATION_PENDING], 1)
                    .unwrap()
            })
        };
        let t2 = {
            let ledger = Arc::clone(&ledger);
            let res = res.clone();
            let def = def.clone();
            std::thread::spawn(move || {
                ledger
                    .apply_event(&k, &res, &def, 0, &[EFFECT_FORMATION_PENDING], 1)
                    .unwrap()
            })
        };
        let out1 = t1.join().unwrap();
        let out2 = t2.join().unwrap();
        let n_applied = [&out1, &out2]
            .iter()
            .filter(|o| matches!(o, LedgerOutcome::Applied))
            .count();
        let n_rejoues = [&out1, &out2]
            .iter()
            .filter(|o| matches!(o, LedgerOutcome::AlreadyApplied { .. }))
            .count();
        assert_eq!(
            n_applied, 1,
            "exactement une application (out1={out1:?} out2={out2:?})"
        );
        assert_eq!(n_rejoues, 1, "l'autre est un rejeu");
    }

    // 22) déduplication GLOBALE inter-ressources (miroir unitaire du scénario S1).
    #[test]
    fn deduplication_globale_inter_ressources() {
        let store = Arc::new(SubstrateStore::open_memory().unwrap());
        let a = store.create_node(&["ressource"]);
        let b = store.create_node(&["ressource"]);
        let ledger = SubstrateAtomicEventLedger::new(store);
        let k = oid(107);
        let def = b"def-D".to_vec();
        let out_a = ledger
            .apply_event(&k, &ressource_bytes(a), &def, 0, b"eff-A", 1)
            .unwrap();
        let out_b = ledger
            .apply_event(&k, &ressource_bytes(b), &def, 0, b"eff-B", 1)
            .unwrap();
        assert_eq!(out_a, LedgerOutcome::Applied);
        // Même K + même définition sur une AUTRE ressource : rejeu (l'effet
        // enregistré est celui de A), PAS une seconde application.
        assert_eq!(
            out_b,
            LedgerOutcome::AlreadyApplied {
                state: b"eff-A".to_vec(),
                revision: 1
            }
        );
        assert_eq!(ledger.resource_revision(&ressource_bytes(a)).unwrap(), 1);
        assert_eq!(
            ledger.resource_revision(&ressource_bytes(b)).unwrap(),
            0,
            "B jamais écrite"
        );
    }

    // 22bis) EFFET SUPPLANTÉ ≠ JAMAIS MATÉRIALISÉ (défaut corrigé) : K1
    //     appliquée à la révision 1 puis SUPPLANTÉE par K2 à la révision 2 —
    //     `resolve(K1)` rend `Applied` (l'effet a été ENGAGÉ historiquement),
    //     jamais `CommittedNotMaterialized` (désormais `Indeterminate`).
    #[test]
    fn effet_supplante_resout_applied() {
        let (ledger, id) = ledger_memoire();
        let rid = ressource_bytes(id);
        let def1 = b"def-K1".to_vec();
        let eff1 = effet_revision(id, 1);
        let def2 = b"def-K2".to_vec();
        let eff2 = effet_revision(id, 2);
        // K1 appliquée (révision 0 -> 1).
        assert_eq!(
            ledger
                .apply_event(&oid(1), &rid, &def1, 0, &eff1, 1)
                .unwrap(),
            LedgerOutcome::Applied
        );
        // K2 supplante K1 (révision 1 -> 2).
        assert_eq!(
            ledger
                .apply_event(&oid(2), &rid, &def2, 1, &eff2, 2)
                .unwrap(),
            LedgerOutcome::Applied
        );
        // La projection courante ne porte QUE K2 (K1 est supplantée) ...
        assert_eq!(ledger.resource_revision(&rid).unwrap(), 2);
        assert_eq!(
            ledger.resource_state(&rid).unwrap(),
            Some((eff2.clone(), 2))
        );
        // ... mais K1 a ÉTÉ ENGAGÉE historiquement : resolve(K1) = Applied.
        match ledger.resolve(&oid(1)).unwrap() {
            ResolvedState::Applied {
                definition,
                state,
                revision,
            } => {
                assert_eq!(definition, def1);
                assert_eq!(state, eff1);
                assert_eq!(revision, 1);
            }
            other => panic!("K1 supplantée attendue Applied, reçu {other:?}"),
        }
        // resolve_on a la MÊME classification.
        assert!(matches!(
            ledger.resolve_on(&rid, &oid(1)).unwrap(),
            ResolvedState::Applied { revision: 1, .. }
        ));
    }

    // 23) FRONTIÈRE D'ENGAGEMENT — entrelacement DÉTERMINISTE réel : deux K
    //     distincts sur la MÊME révision. K2 commet son identité puis SUSPEND
    //     (crochet test-only) ; K1 matérialise pendant la suspension ; K2 bute
    //     sur la révision → resolve(K2) = Indeterminate (jamais
    //     Applied), la ressource ne porte QUE l'effet de K1.
    #[test]
    fn entrelacement_deterministe_deux_k_meme_revision() {
        let (ledger, id) = ledger_memoire();
        let ledger = Arc::new(ledger);
        let rid = ressource_bytes(id);
        let def1 = b"def-K1".to_vec();
        let eff1 = effet_revision(id, 1);
        let def2 = b"def-K2".to_vec();
        let eff2 = effet_revision(id, 2);

        // K2 s'engage en arrière-plan : elle commettra son identité puis
        // SUSPENDRA juste avant la matérialisation.
        ledger.armer_suspension_engagement();
        let t2 = {
            let ledger = Arc::clone(&ledger);
            let rid = rid.clone();
            let def2 = def2.clone();
            let eff2 = eff2.clone();
            std::thread::spawn(move || {
                ledger
                    .apply_event(&oid(2), &rid, &def2, 0, &eff2, 1)
                    .unwrap()
            })
        };

        // Attendre que K2 ait COMMIT son identité (suspendue à la frontière).
        ledger.attendre_suspension_engagement();

        // K1 matérialise DÉTERMINISTEMENT pendant la suspension de K2.
        let out1 = ledger
            .apply_event(&oid(1), &rid, &def1, 0, &eff1, 1)
            .unwrap();
        assert_eq!(out1, LedgerOutcome::Applied);

        // Relâcher K2 : sa matérialisation échoue (révision avancée), mais son
        // identité est déjà COMMISE.
        ledger.relacher_suspension_engagement();
        let out2 = t2.join().unwrap();
        assert_eq!(
            out2,
            LedgerOutcome::PreconditionFailed {
                current_revision: 1
            }
        );

        // NORME : K2 = INDÉTERMINÉE (identité commise, effet jamais matérialisé
        // — la preuve historique est absente, PAS une attestation de
        // non-engagement), JAMAIS Applied.
        match ledger.resolve(&oid(2)).unwrap() {
            ResolvedState::Indeterminate {
                definition,
                state,
                revision,
            } => {
                assert_eq!(definition, def2);
                assert_eq!(state, eff2);
                assert_eq!(revision, 1);
            }
            other => panic!("K2 attendue Indeterminate, reçu {other:?}"),
        }
        // resolve_on a la MÊME classification.
        assert!(matches!(
            ledger.resolve_on(&rid, &oid(2)).unwrap(),
            ResolvedState::Indeterminate { .. }
        ));

        // La ressource ne porte QUE l'effet de K1.
        assert_eq!(ledger.resource_revision(&rid).unwrap(), 1);
        assert_eq!(ledger.resource_state(&rid).unwrap(), Some((eff1, 1)));

        // K1 reste Matérialisée.
        assert!(matches!(
            ledger.resolve(&oid(1)).unwrap(),
            ResolvedState::Applied { revision: 1, .. }
        ));
    }

    // 24) RÉFÉRENCE DE MATÉRIALISATION PERSÉVÉRÉE avec l'identité : un arrêt
    //     entre commit d'identité et matérialisation ne la perd pas — elle est
    //     relue dans l'enregistrement canonique.
    #[test]
    fn reference_materialisation_perseveree_avec_identite() {
        let (ledger, id) = ledger_memoire();
        let rid = ressource_bytes(id);
        // K1 matérialisée (révision 0 -> 1).
        ledger
            .apply_event(&oid(1), &rid, b"def-K1", 0, &effet_revision(id, 1), 1)
            .unwrap();
        // K2 : identité commise (révision résultante 2) — on simule l'arrêt
        // entre le commit d'identité et la matérialisation en remettant la
        // projection ressource à l'état post-K1.
        ledger
            .apply_event(&oid(2), &rid, b"def-K2", 1, &effet_revision(id, 2), 2)
            .unwrap();
        ledger
            .store()
            .set_node_property(id, "obs:revision", Value::from(1i64));
        ledger
            .store()
            .set_node_property(id, "obs:effect", Value::from(effet_revision(id, 1)));

        // L'enregistrement d'identité de K2 porte la référence de matérialisation.
        let (prefixe, payload) = ledger.lire_record(&oid(2)).unwrap().unwrap();
        assert_eq!(prefixe, RECORD_APPLIQUE);
        let reference = payload
            .expect("charge présente")
            .reference
            .expect("référence persévérée avec l'identité");
        // La référence pointe le nœud ressource et les deux clés de projection.
        assert_eq!(reference.cible(), id);
        assert_eq!(
            reference.effets(),
            &[CLE_REVISION.to_string(), CLE_EFFET.to_string()]
        );
    }

    // 25) INDÉTERMINÉ (jamais matérialisé, reproduit DÉTERMINISTEMENT) :
    //     l'identité est commise (révision 2) mais l'effet n'est JAMAIS publié
    //     (arrêt entre commit d'identité et matérialisation, via le crochet de
    //     suspension). `resolve` restitue l'effet enregistré en `Indeterminate`
    //     — PAS une attestation de non-engagement — et le rejeu n'applique
    //     JAMAIS deux fois.
    #[test]
    fn indetermine_jamais_materialise_et_rejeu_sans_double_application() {
        let (ledger, id) = ledger_memoire();
        let ledger = Arc::new(ledger);
        let rid = ressource_bytes(id);
        let def1 = b"def-K1".to_vec();
        let eff1 = effet_revision(id, 1);
        let def2 = b"def-K2".to_vec();
        let eff2 = effet_revision(id, 2);
        ledger
            .apply_event(&oid(1), &rid, &def1, 0, &eff1, 1)
            .unwrap();

        // K2 : identité commise (révision résultante 2) puis SUSPENSION avant
        // matérialisation.
        ledger.armer_suspension_engagement();
        let t2 = {
            let ledger = Arc::clone(&ledger);
            let rid = rid.clone();
            let def2 = def2.clone();
            let eff2 = eff2.clone();
            std::thread::spawn(move || {
                ledger
                    .apply_event(&oid(2), &rid, &def2, 1, &eff2, 2)
                    .unwrap()
            })
        };
        ledger.attendre_suspension_engagement();

        // Pendant la suspension, la révision AVANCE (écriture concurrente) : à
        // la reprise K2 bute sur la révision et ne matérialise JAMAIS son effet.
        ledger
            .store()
            .set_node_property(id, "obs:revision", Value::from(2i64));
        ledger
            .store()
            .set_node_property(id, "obs:effect", Value::from(effet_revision(id, 2)));
        ledger.relacher_suspension_engagement();
        assert_eq!(
            t2.join().unwrap(),
            LedgerOutcome::PreconditionFailed {
                current_revision: 2
            }
        );

        // K2 = INDÉTERMINÉE : effet enregistré restitué, jamais « non-engagé ».
        match ledger.resolve(&oid(2)).unwrap() {
            ResolvedState::Indeterminate {
                state, revision, ..
            } => {
                assert_eq!(state, eff2);
                assert_eq!(revision, 2);
            }
            other => panic!("attendu Indeterminate, reçu {other:?}"),
        }

        // Rejeu : AlreadyApplied, AUCUNE matérialisation supplémentaire.
        let rejeu = ledger
            .apply_event(&oid(2), &rid, &def2, 1, &eff2, 2)
            .unwrap();
        assert!(matches!(
            rejeu,
            LedgerOutcome::AlreadyApplied { revision: 2, .. }
        ));
    }

    /// Encode une référence v2 « à la main » (magic OBRT, version 2, domaine
    /// big-endian) — le format documenté. Un attaquant ferait exactement cela.
    fn encoder_v2(
        auteur: u64,
        horloge: u64,
        cible: NodeId,
        domaine: u128,
        cles: &[&str],
    ) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"OBRT");
        out.push(2);
        out.extend_from_slice(&auteur.to_le_bytes());
        out.extend_from_slice(&horloge.to_le_bytes());
        out.extend_from_slice(&cible.0.to_le_bytes());
        out.extend_from_slice(&domaine.to_be_bytes());
        out.extend_from_slice(&(cles.len() as u32).to_le_bytes());
        for c in cles {
            out.extend_from_slice(&(c.len() as u32).to_le_bytes());
            out.extend_from_slice(c.as_bytes());
        }
        out
    }

    /// Payload de révision ad-hoc, pour éprouver classifier_revision sans passer
    /// par le chemin complet d'application.
    fn payload_revision(
        id: NodeId,
        definition: &[u8],
        effet: Vec<u8>,
        revision: u64,
        reference: Option<ReferenceTentative>,
    ) -> PayloadEnregistrement {
        PayloadEnregistrement {
            resource: ressource_bytes(id),
            definition: definition.to_vec(),
            effet,
            revision,
            reference,
        }
    }

    // 26) CLE_EFFET engagé + CLE_REVISION indéterminé → Indeterminate (PAS
    //     Applied) : la confirmation exige l'engagement des DEUX effets.
    #[test]
    fn classifier_revision_effet_engage_revision_indetermine() {
        let (ledger, id) = ledger_memoire();
        let store = ledger.store();
        // Engage CLE_EFFET seulement (CLE_REVISION jamais écrit).
        let pre = store.capturer_precondition(id, &[CLE_EFFET]).unwrap();
        let prep = store
            .preparer_transformation(
                id,
                &[(CLE_EFFET, Value::from(effet_revision(id, 7)))],
                &pre,
                ModePublication::Strict,
            )
            .unwrap();
        let ref_effet = prep.reference_tentative();
        store.publier_si_precondition_intacte(prep).unwrap();

        // Forge une référence qui prétend lier CLE_REVISION + CLE_EFFET avec la
        // MÊME estampille : CLE_EFFET engagé, CLE_REVISION indéterminé.
        let forgee = ReferenceTentative::from_bytes(&encoder_v2(
            ref_effet.auteur(),
            ref_effet.horloge(),
            id,
            store.domaine_id(),
            &[CLE_REVISION, CLE_EFFET],
        ))
        .unwrap();
        let payload = payload_revision(id, b"def", effet_revision(id, 7), 1, Some(forgee));
        assert!(matches!(
            ledger.classifier_revision(&payload).unwrap(),
            ResolvedState::Indeterminate { .. }
        ));
    }

    // 27) CLE_REVISION engagé + CLE_EFFET indéterminé → Indeterminate.
    #[test]
    fn classifier_revision_revision_engagee_effet_indetermine() {
        let (ledger, id) = ledger_memoire();
        let store = ledger.store();
        let pre = store.capturer_precondition(id, &[CLE_REVISION]).unwrap();
        let prep = store
            .preparer_transformation(
                id,
                &[(CLE_REVISION, Value::from(1i64))],
                &pre,
                ModePublication::Strict,
            )
            .unwrap();
        let ref_rev = prep.reference_tentative();
        store.publier_si_precondition_intacte(prep).unwrap();

        let forgee = ReferenceTentative::from_bytes(&encoder_v2(
            ref_rev.auteur(),
            ref_rev.horloge(),
            id,
            store.domaine_id(),
            &[CLE_REVISION, CLE_EFFET],
        ))
        .unwrap();
        let payload = payload_revision(id, b"def", effet_revision(id, 7), 1, Some(forgee));
        assert!(matches!(
            ledger.classifier_revision(&payload).unwrap(),
            ResolvedState::Indeterminate { .. }
        ));
    }

    // 28) Référence ÉTRANGÈRE avec collision auteur/horloge/contenu → refus
    //     NOMÉ (Err), jamais un Applied croisé entre deux bases (#334).
    #[test]
    fn classifier_revision_reference_etrangere_refus_nomme() {
        let (ledger, id) = ledger_memoire();
        let store = ledger.store();
        // Engagement RÉEL des deux clés (la référence légitime).
        let pre = store
            .capturer_precondition(id, &[CLE_REVISION, CLE_EFFET])
            .unwrap();
        let prep = store
            .preparer_transformation(
                id,
                &[
                    (CLE_REVISION, Value::from(1i64)),
                    (CLE_EFFET, Value::from(effet_revision(id, 7))),
                ],
                &pre,
                ModePublication::Strict,
            )
            .unwrap();
        let legitime = prep.reference_tentative();
        store.publier_si_precondition_intacte(prep).unwrap();

        // Même auteur, même horloge, même cible, mêmes effets — mais un AUTRE
        // domaine : la collision est réelle, la garde de domaine doit refuser.
        let domaine_etranger = store.domaine_id().wrapping_add(1).max(1);
        let etrangere = ReferenceTentative::from_bytes(&encoder_v2(
            legitime.auteur(),
            legitime.horloge(),
            id,
            domaine_etranger,
            &[CLE_REVISION, CLE_EFFET],
        ))
        .unwrap();
        let payload = payload_revision(id, b"def", effet_revision(id, 7), 1, Some(etrangere));
        match ledger.classifier_revision(&payload) {
            Err(raison) => assert!(
                raison.contains("étrangère"),
                "refus nommé attendu, reçu : {raison}"
            ),
            Ok(autre) => panic!("référence étrangère attendue refus NOMÉ, reçu {autre:?}"),
        }
    }

    // 29) Deux effets ENGAGÉS puis SUPPLANTÉS → Applied (l'engagement
    //     historique survit à la supplantation).
    #[test]
    fn classifier_revision_deux_effets_supplantes_applied() {
        let (ledger, id) = ledger_memoire();
        let rid = ressource_bytes(id);
        // K1 (révision 0 -> 1), puis K2 (révision 1 -> 2) supplante K1.
        ledger
            .apply_event(&oid(1), &rid, b"def-K1", 0, &effet_revision(id, 1), 1)
            .unwrap();
        ledger
            .apply_event(&oid(2), &rid, b"def-K2", 1, &effet_revision(id, 2), 2)
            .unwrap();
        // L'enregistrement d'identité de K1 porte sa référence (auteur, h1) :
        // ses deux effets ont été engagés puis supplantés par K2.
        let (_, payload_opt) = ledger.lire_record(&oid(1)).unwrap().unwrap();
        let payload = payload_opt.expect("charge présente");
        match ledger.classifier_revision(&payload).unwrap() {
            ResolvedState::Applied { revision, .. } => assert_eq!(revision, 1),
            other => panic!("deux effets supplantés attendus Applied, reçu {other:?}"),
        }
    }

    // 30) Référence ABSENTE ou INCOHÉRENTE (cible étrangère) → Indeterminate.
    #[test]
    fn classifier_revision_absente_ou_incoherente_indetermine() {
        let (ledger, id) = ledger_memoire();
        let store = ledger.store();

        // Absente : aucune référence persévérée.
        let sans_ref = payload_revision(id, b"def", effet_revision(id, 7), 1, None);
        assert!(matches!(
            ledger.classifier_revision(&sans_ref).unwrap(),
            ResolvedState::Indeterminate { .. }
        ));

        // Incohérente (cible) : la référence vise un AUTRE nœud que la ressource.
        let pre = store
            .capturer_precondition(id, &[CLE_REVISION, CLE_EFFET])
            .unwrap();
        let prep = store
            .preparer_transformation(
                id,
                &[
                    (CLE_REVISION, Value::from(1i64)),
                    (CLE_EFFET, Value::from(effet_revision(id, 7))),
                ],
                &pre,
                ModePublication::Strict,
            )
            .unwrap();
        let legitime = prep.reference_tentative();
        store.publier_si_precondition_intacte(prep).unwrap();
        let autre = store.create_node(&["autre"]);
        let incoherente = ReferenceTentative::from_bytes(&encoder_v2(
            legitime.auteur(),
            legitime.horloge(),
            autre,
            store.domaine_id(),
            &[CLE_REVISION, CLE_EFFET],
        ))
        .unwrap();
        let payload = payload_revision(id, b"def", effet_revision(id, 7), 1, Some(incoherente));
        assert!(matches!(
            ledger.classifier_revision(&payload).unwrap(),
            ResolvedState::Indeterminate { .. }
        ));
    }

    // 26) RÉSOLUTION d'une ressource d'engramme TYPÉE (E:, longueur exacte) :
    //     JAMAIS confirmée (Indeterminate) — un enregistrement non attesté ne
    //     peut pas être résolu en `Applied`, contrairement à une formation.
    #[test]
    fn resolve_ressource_engramme_non_attestee_indetermine() {
        let (ledger, _id) = ledger_memoire();
        let ev = oid(260);
        // Ressource TYPÉE d'engramme sans incarnation : `E:` + u64 (10 octets).
        let mut ressource = Vec::new();
        ressource.extend_from_slice(b"E:");
        ressource.extend_from_slice(&2u64.to_be_bytes());
        assert!(est_ressource_engramme(&ressource));
        // Écrit MANUELLEMENT un enregistrement APPLIQUE avec cette ressource
        // (simule un store étranger/ancien ayant engagé une ressource sans
        // incarnation attestée).
        let record = encode_record(RECORD_APPLIQUE, &ressource, b"def", b"eff", 1, None);
        let autorite = ledger.autorite_canonique().unwrap();
        ledger
            .store()
            .set_node_property(autorite, &cle_evenement(&ev), Value::from(record));
        // resolve : Indeterminate, jamais Applied.
        assert!(matches!(
            ledger.resolve(&ev).unwrap(),
            ResolvedState::Indeterminate { .. }
        ));
    }

    // ── Incarnation d'engramme : retrait concurrent, preuve historique ───────

    fn ressource_e(id: u64) -> Vec<u8> {
        let mut r = b"E:".to_vec();
        r.extend_from_slice(&id.to_be_bytes());
        r
    }

    fn ledger_incarne(id: u64) -> (Arc<SubstrateAtomicEventLedger>, NodeId, Vec<u8>) {
        let store = Arc::new(SubstrateStore::open_memory().unwrap());
        let noeud = incarnation::attester(&store, id).unwrap();
        (
            Arc::new(SubstrateAtomicEventLedger::new(store)),
            noeud,
            ressource_e(id),
        )
    }

    // 27) RETRAIT CONCURRENT : l'incarnation est éteinte ENTRE le commit
    //     d'identité et la matérialisation. La vie est dans la précondition
    //     stricte : la publication échoue, l'effet n'est JAMAIS écrit, l'erreur
    //     dit « éteinte » (pas une simple révision périmée), et la résolution
    //     reste indéterminée (jamais Applied).
    #[test]
    fn retrait_concurrent_entre_identite_et_materialisation() {
        let (ledger, noeud, rid) = ledger_incarne(5);
        let eff = effet_revision(noeud, 1);
        ledger.armer_suspension_engagement();
        let t = {
            let ledger = Arc::clone(&ledger);
            let rid = rid.clone();
            let eff = eff.clone();
            std::thread::spawn(move || ledger.apply_event(&oid(1), &rid, b"def", 0, &eff, 1))
        };
        ledger.attendre_suspension_engagement();
        // Retrait pendant la suspension (identité commise, effet pas encore).
        incarnation::retirer(ledger.store(), 5).expect("retrait de l'incarnation");
        ledger.relacher_suspension_engagement();
        let err = t.join().unwrap().expect_err("retrait concurrent");
        assert!(
            err.contains("éteinte") && err.contains("non matérialisé"),
            "{err}"
        );
        // L'effet n'a PAS été écrit sur le nœud d'incarnation.
        for cle in [CLE_REVISION, CLE_EFFET] {
            assert!(matches!(
                ledger.store().lire_etat_propriete(noeud, cle).unwrap(),
                EtatPropriete::Absente
            ));
        }
        // Résolution : jamais Applied (preuve d'effet absente), identique des
        // deux façons.
        assert!(matches!(
            ledger.resolve(&oid(1)).unwrap(),
            ResolvedState::Indeterminate { .. }
        ));
        assert!(matches!(
            ledger.resolve_on(&rid, &oid(1)).unwrap(),
            ResolvedState::Indeterminate { .. }
        ));
        // Un rejeu après retrait reste refusé (droit d'écrire éteint).
        assert!(
            ledger
                .apply_event(&oid(1), &rid, b"def", 0, &eff, 1)
                .is_err()
        );
    }

    // 28) PREUVE HISTORIQUE ≠ DROIT D'ÉCRIRE : un effet engagé avant le retrait
    //     reste `Applied` à la résolution (même domaine/référence), alors que
    //     toute nouvelle écriture est refusée.
    #[test]
    fn resolution_garde_l_engagement_historique_d_une_cible_retiree() {
        let (ledger, noeud, rid) = ledger_incarne(6);
        let eff = effet_revision(noeud, 1);
        assert_eq!(
            ledger
                .apply_event(&oid(1), &rid, b"def", 0, &eff, 1)
                .unwrap(),
            LedgerOutcome::Applied
        );
        incarnation::retirer(ledger.store(), 6).expect("retrait de l'incarnation");
        assert!(matches!(
            ledger.resolve(&oid(1)).unwrap(),
            ResolvedState::Applied { .. }
        ));
        assert!(matches!(
            ledger.resolve_on(&rid, &oid(1)).unwrap(),
            ResolvedState::Applied { .. }
        ));
        // Nouvelle écriture : refusée.
        assert!(
            ledger
                .apply_event(&oid(2), &rid, b"def2", 1, &effet_revision(noeud, 2), 2)
                .is_err()
        );
    }

    // 29) RECORD D'IDENTITÉ SEUL (K2 commise puis supplantée par K1 avant sa
    //     matérialisation) : pour un engramme, le rejeu de K2 ne rend PAS
    //     AlreadyApplied (donc pas de réparation sur une fausse preuve) mais
    //     Indeterminate.
    #[test]
    fn record_seul_d_engramme_ne_donne_pas_already_applied() {
        let (ledger, noeud, rid) = ledger_incarne(7);
        let eff1 = effet_revision(noeud, 1);
        let eff2 = effet_revision(noeud, 2);
        ledger.armer_suspension_engagement();
        let t2 = {
            let ledger = Arc::clone(&ledger);
            let rid = rid.clone();
            let eff2 = eff2.clone();
            std::thread::spawn(move || ledger.apply_event(&oid(2), &rid, b"def-K2", 0, &eff2, 1))
        };
        ledger.attendre_suspension_engagement();
        assert_eq!(
            ledger
                .apply_event(&oid(1), &rid, b"def-K1", 0, &eff1, 1)
                .unwrap(),
            LedgerOutcome::Applied
        );
        ledger.relacher_suspension_engagement();
        assert!(matches!(
            t2.join().unwrap().unwrap(),
            LedgerOutcome::PreconditionFailed { .. }
        ));
        // Rejeu de K2 (même définition) : record seul, effet jamais engagé.
        assert_eq!(
            ledger
                .apply_event(&oid(2), &rid, b"def-K2", 1, &eff2, 2)
                .unwrap(),
            LedgerOutcome::Indeterminate,
            "un record seul ne vaut pas AlreadyApplied pour un engramme"
        );
        // K1, elle, est bien engagée : son rejeu est reconnu.
        assert!(matches!(
            ledger
                .apply_event(&oid(1), &rid, b"def-K1", 0, &eff1, 1)
                .unwrap(),
            LedgerOutcome::AlreadyApplied { .. }
        ));
    }

    // 30) VIE ILLISIBLE / MAL TYPÉE : refus, jamais lue comme « vivante ».
    #[test]
    fn vie_mal_typee_ou_identite_illisible_refusees() {
        let (ledger, noeud, rid) = ledger_incarne(8);
        let store = ledger.store();
        store.set_node_property(noeud, "_retiree", Value::from(1i64));
        let err = ledger
            .apply_event(&oid(1), &rid, b"def", 0, &effet_revision(noeud, 1), 1)
            .expect_err("vie mal typée");
        assert!(
            err.contains("illisible") || err.contains("mal typée"),
            "{err}"
        );
        assert!(ledger.resource_revision(&rid).is_err());
        // La preuve historique est elle aussi refusée : une vie illisible ne
        // se lit jamais comme « vivante » ni comme « éteinte ».
        assert!(ledger.resolve_on(&rid, &oid(1)).is_err());

        // Nœud d'incarnation à identité MAL TYPÉE : toute lecture est refusée
        // (on ne devine pas à qui il appartient).
        let (ledger2, _n2, rid2) = ledger_incarne(9);
        let intrus = ledger2.store().create_node(&["__engram_incarnation__"]);
        ledger2
            .store()
            .set_node_property(intrus, "_engram_id", Value::from("neuf"));
        assert!(ledger2.resource_revision(&rid2).is_err());
        // Un nœud ORPHELIN (sans identité) n'empoisonne pas.
        let (ledger3, _n3, rid3) = ledger_incarne(10);
        ledger3.store().create_node(&["__engram_incarnation__"]);
        assert_eq!(ledger3.resource_revision(&rid3).unwrap(), 0);
    }

    // 31) REJEU SUR UNE AUTRE RESSOURCE : dès qu'une des deux ressources est un
    //     engramme typé, l'identité enregistrée ailleurs n'est ni rejouée ni
    //     classée (NodeId→E: et E:→NodeId). Node→Node garde la déduplication
    //     globale historique.
    #[test]
    fn rejeu_sur_une_autre_ressource_refuse_pour_engramme() {
        let (ledger, noeud_e, rid_e) = ledger_incarne(11);
        let store = ledger.store();
        let vrai = store.create_node(&["ressource"]);
        let rid_n = ressource_bytes(vrai);

        // NodeId → E:
        assert_eq!(
            ledger
                .apply_event(&oid(1), &rid_n, b"def", 0, &effet_revision(vrai, 1), 1)
                .unwrap(),
            LedgerOutcome::Applied
        );
        let err = ledger
            .apply_event(&oid(1), &rid_e, b"def", 0, &effet_revision(noeud_e, 1), 1)
            .expect_err("Node→E: refusé");
        assert!(err.contains("autre ressource"), "{err}");
        // L'engramme n'a reçu aucun effet.
        assert_eq!(ledger.resource_revision(&rid_e).unwrap(), 0);

        // E: → NodeId
        assert_eq!(
            ledger
                .apply_event(&oid(2), &rid_e, b"def", 0, &effet_revision(noeud_e, 2), 1)
                .unwrap(),
            LedgerOutcome::Applied
        );
        let err = ledger
            .apply_event(&oid(2), &rid_n, b"def", 1, &effet_revision(vrai, 2), 2)
            .expect_err("E:→Node refusé");
        assert!(err.contains("autre ressource"), "{err}");

        // Node→Node (autre nœud) : déduplication globale HISTORIQUE préservée.
        let autre = store.create_node(&["ressource"]);
        assert!(matches!(
            ledger
                .apply_event(
                    &oid(1),
                    &ressource_bytes(autre),
                    b"def",
                    0,
                    &effet_revision(autre, 1),
                    1
                )
                .unwrap(),
            LedgerOutcome::AlreadyApplied { .. }
        ));
    }
}
