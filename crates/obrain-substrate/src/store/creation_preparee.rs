//! Création ANONYME préparée, inscrivable : une cible NEUVE, invisible, dont la
//! référence native [`ReferenceTentative`] est connue AVANT publication.
//!
//! PROTOTYPE ADDITIF. Aucun format, aucune variante d'énumération publique,
//! aucun index de réservation : une cible anonyme nouvellement allouée n'a pas
//! de clé canonique à départager. Le substrat n'appelle jamais l'hôte et ne tient
//! AUCUN verrou entre [`SubstrateStore::preparer_creation_anonyme`] et
//! [`CreationPreparee::publier`] : c'est dans cet intervalle que l'hôte écrit
//! ses octets (la référence).
//!
//! ## Séquence
//!
//! Préparation (aucun verrou conservé au retour) :
//! 1. refus AVANT toute allocation : lecture seule, régime d'écriture partagée,
//!    domaine nul ou ÉPHÉMÈRE (RAM, base héritée sans `domaine.id`), zéro
//!    écriture, clé répétée, `Value::Vector` ;
//! 2. dénominations (labels, clés) rendues durables par un append FALLIBLE
//!    (l'internement existant ignore ou journalise sans erreur ces appends) ;
//! 3. slot alloué et déclaré « en vol » (`TxNoeudEnAttente` + `NodeInsertV3`, SANS
//!    `ALLOCATED`) — le chemin de la naissance en vol de #438 ;
//! 4. UNE estampille `(auteur, HLC)` pour tous les effets, entrées
//!    `PropertyEntry::new_stamped` dans une chaîne privée détachée (le cœur de
//!    `preparer_transformation`, avec une tête d'origine nulle).
//!
//! Publication (verrou de nœud puis verrou PARTAGÉ de domaine, comme
//! `publier_si_precondition_intacte`) :
//! 1. revalidation : incarnation, domaine PERSISTANT relu sous la garde (son
//!    absence est un refus, jamais un repli sur le cache), identité du slot ;
//! 2. `PropsZone::flush` (tas puis propriétés) : le CONTENU de la chaîne est
//!    durable avant tout record qui le désigne ;
//! 3. `Writer::update_node_first_prop_off` : `NodePropHeadUpdate` puis tête mmap,
//!    puis relecture du record (une copie antérieure écraserait la tête) ;
//! 4. index ordonné et trigrammes nourris (additif, faux positifs seulement) ;
//! 5. `Writer::sceller_noeud` : voir « Ordre réel du scellement » ;
//! 6. compteurs, cache de naissance et marqueurs d'index d'égalité, SOUS les
//!    gardes ; puis relâchement EXPLICITE des trois gardes (domaine, nœud, barrière) ;
//! 7. seulement alors, notifications aux observateurs.
//!
//! ## Ordre réel du scellement (à ne pas confondre)
//!
//! Dans le WAL : `NodePropHeadUpdate` < `TxCommit` < `NodeUpdateV3`. Un préfixe
//! qui contient `TxCommit` contient donc la tête, et la tête désigne des pages
//! déjà synchronisées.
//!
//! En mmap, c'est l'inverse pour la visibilité : `sceller_noeud` pose `ALLOCATED`
//! AVANT d'appender le lot `[TxCommit, NodeUpdateV3]` (writer.rs). Un `Err` de
//! scellement peut donc survenir APRÈS que le nœud est devenu visible en mmap ;
//! `sceller_noeud` le rend alors invisible par un tombstone mémoire (au mieux).
//! C'est pourquoi toute erreur de scellement est [`EchecCreation::Incertain`] et
//! n'est JAMAIS compensée.
//!
//! ## Frontière d'incertitude
//!
//! * Avant `sceller_noeud` (flush, tête, relecture) aucun `TxCommit` n'a été
//!   tenté : l'échec est [`EchecCreation::Certain`] et la déclaration est
//!   nettoyée (`NodeDelete`) si le slot est reconnu comme propre. Le nettoyage
//!   est fait INLINE pour la branche de la tête (et, s'il échoue, l'erreur le
//!   DIT, via `combiner`) ; pour les sorties plus précoces (store en mémoire,
//!   verrou de domaine inouvrable, domaine absent ou forké, échec de `flush`),
//!   il est confié au `Drop` (best effort, journalisé en `warn` si le nettoyage
//!   échoue) — l'erreur rendue ne porte alors PAS l'échec de nettoyage. Le cas
//!   « slot non propre » est distinct : la préparation est DÉSARMÉE, rien n'est
//!   nettoyé ni journalisé (le slot n'est plus reconnu comme nôtre). Dans tous
//!   les cas où le nettoyage n'a pas abouti, la
//!   déclaration peut rester en vol : la borne de checkpoint reste retenue
//!   (`CheckpointDiffere`) jusqu'à son abandon ou au rejeu.
//! * À partir de `sceller_noeud`, aucun nettoyage automatique : l'état engagé
//!   pourrait être supprimé.
//!
//! ## Remap de slots : coordination native par répertoire, jamais de garde pendant le journal hôte
//!
//! `repermuter_par_hilbert` classe tout slot non vivant comme « tombstoné » et le
//! permute. Sa garde propre (`require_empty_replay_window`) compare une baseline
//! EN MÉMOIRE qui ignore les déclarations en vol : un slot pendant serait déplacé,
//! et `abandonner`/`Drop` tombstonerait l'ancien slot, désormais celui d'un autre
//! nœud. Ce n'est PAS un comportement acceptable pour le contrat, et il n'est pas
//! toléré ici : il est EMPÊCHÉ par construction.
//!
//! La coordination (`crate::file::CoordinationSlots`) vit dans `VerrouRepertoire`,
//! l'unique objet que DEUX `open` du même répertoire canonique partagent dans un
//! processus (chacun a pourtant son `Writer`, son store et sa barrière : une barrière
//! par store ne coordonnerait rien). Elle porte :
//!
//! * une BARRIÈRE (`RwLock`). `repermuter_par_hilbert` la prend en ÉCRITURE de son
//!   premier geste à la fin de son dernier `flush`. Les sections locales `preparer`
//!   (de l'internement à la déclaration et à la chaîne), `publier`, `abandonner` et
//!   `Drop` la prennent en LECTURE, en tête de l'ordre des verrous : barrière, nœud,
//!   domaine, zones. Aucune création ne peut donc déclarer un slot entre le balayage
//!   du WAL et la permutation.
//! * un COMPTE D'ÉCRIVAINS. Une poignée écrivaine (`open`, `create`,
//!   `open_shared_write`) est comptée à son ouverture et retirée à sa destruction.
//!   `preparer` n'est admis que s'il y a EXACTEMENT une poignée écrivaine : sinon refus
//!   propre, avant toute allocation. Une autre poignée pourrait remapper le slot de la
//!   préparation, sans que son `Arc` de permutation, propre à son `Writer`, ne change.
//! * un COMPTE D'ACTIVITÉS : les créations préparées vivantes, de l'admission à la fin
//!   de `publier` (callbacks et retour compris), à l'abandon ou au `Drop`. Une
//!   NOUVELLE ouverture écrivaine pendant qu'il est non nul est refusée avant toute
//!   projection mmap, donc avant tout rejeu de la déclaration de la préparation. Et
//!   `repermuter_par_hilbert` REFUSE tant qu'il est non nul. C'est ce qui couvre la
//!   fenêtre entre `TxCommit` et le retour : la déclaration est alors scellée, le
//!   balayage du WAL ne la voit plus, mais le nœud et sa référence ne doivent pas
//!   bouger avant d'avoir été rendus.
//!
//!   L'admission d'écrivain et l'admission d'activité sont deux décisions croisées,
//!   rendues atomiques par un petit mutex d'admission, jamais tenu pendant une E/S.
//!
//! Entre `preparer` et `publier` (le rendez-vous journal hôte) AUCUNE garde n'est
//! tenue : ce qui interdit alors le remap, c'est le compte d'activités et, en second
//! rideau, la déclaration `TxNoeudEnAttente` déjà au WAL (le remap refuse tant que
//! `plus_ancienne_declaration_en_vol` rend `Some`, le même balayage que le refus MP-8 du
//! checkpoint). Aucune garde n'est tenue pendant les callbacks d'observateurs : un
//! observateur peut résoudre la référence, et un remap lancé depuis un callback est
//! refusé aussitôt, sans attente.
//!
//! Portée. Seul `repermuter_par_hilbert` (seul point d'entrée supporté, appelé
//! notamment par le Warden) est couvert. `Writer::bulk_sort_by_hilbert` et
//! `Writer::compact_community`, publics mais non supportés hors tests, le contournent :
//! `bulk_sort_by_hilbert` publie même sa permutation AVANT sa propre garde. La
//! comparaison de pointeur de permutation faite ici n'est donc qu'un FILET non
//! destructif (« en cas de doute, ne rien toucher ») : elle ne prouve pas qu'un remap
//! a abouti, seulement qu'une permutation a été publiée. Elle est inatteignable par
//! le chemin supporté ; si elle tire, c'est une violation d'invariant, pas une issue
//! de contrat.
//!
//! Les créations ORDINAIRES (`create_node`, transactions explicites) ne tiennent pas
//! la barrière et ne comptent pas comme activité. Une naissance ATOMIQUE ordinaire
//! (`creer_noeud_atomique`, donc AVEC propriétés) déclare un `TxNoeudEnAttente` ;
//! tant qu'il est non scellé au WAL, `repermuter_par_hilbert` REFUSE (le balayage
//! `declaration_en_vol_non_scellee` ci-dessus). C'est un balayage À L'ENTRÉE, pas
//! une exclusion : deux fenêtres subsistent (allocation → append de la déclaration,
//! et balayage → `bulk_sort_by_hilbert`), couvertes par l'ancien prérequis de
//! quiescence, non renforcé. Une transaction explicite ouverte (son
//! `TxNoeudEnAttente` non scellé) est également refusée, et `creer_noeud_scelle`
//! avec propriétés est protégé comme `creer_noeud_atomique`. Une création SANS
//! déclaration (bare `create_node`, ou sans propriétés) reste à l'ancien prérequis.
//!
//! Un remap qui ABOUTIT (aucune activité, aucune déclaration en vol) déplace les
//! nœuds vivants. Une [`ReferenceTentative`] porte `cible` = slot, et
//! `resoudre_reference` la lit SANS translation : après un déplacement, l'ancien OBRT
//! désigne un autre slot et se résout `Indetermine`, jamais `Engage` pour un autre nœud
//! (l'estampille `(auteur, horloge)` est introuvable ailleurs). Limite préexistante du
//! codec de référence, bornée ici et non corrigée ; T11b force un déplacement et le
//! constate.
//!
//! ## Bornes honnêtes
//!
//! * La tête WAL est un POINTEUR. Elle ne restaure ni les pages de propriétés
//!   ni le tas : leur durabilité repose sur le `flush` de l'étape 2.
//! * Abandon certain = `Writer::tombstone_node` (`NodeDelete`), reconnu par le
//!   rejeu ET par la borne de checkpoint. `TxAnnulee` ne convient pas : le
//!   rejeu (`transactions_en_vol`) l'ignore.
//! * Les pages d'une préparation abandonnée restent orphelines (même limite que
//!   [`TransformationPrete`]).

use super::*;
use crate::etiquettes::Etiquettes;
use std::sync::Arc;

/// Permutation de slots mémorisée par le writer, capturée avant l'allocation.
type Remap = Option<Arc<Vec<u32>>>;

/// État de la préparation, lu par `Drop`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Etat {
    /// Rien de la publication n'est journalisé : `Drop` peut abandonner, sous
    /// réserve que le slot soit reconnu comme propre.
    Armee,
    /// Plus aucun nettoyage automatique : un scellement a été tenté, un abandon a
    /// échoué, ou le slot n'est plus reconnu.
    Desarmee,
    /// Publiée ou abandonnée : plus rien à faire.
    Close,
}

/// Échec d'une publication. Énumération LOCALE : aucune variante n'est ajoutée à
/// [`SubstrateError`].
#[derive(Debug)]
pub enum EchecCreation {
    /// Aucun `TxCommit` n'a été tenté. Le nettoyage (`NodeDelete`) a été tenté
    /// INLINE si le slot était reconnu comme propre — cas de la branche de la
    /// tête, où, s'il échoue, l'erreur le dit (via `combiner`). Pour les sorties
    /// plus précoces (mémoire, verrou/domaine, échec de `flush`), le nettoyage est
    /// confié au `Drop` (best effort, `warn`) et l'erreur rendue ne porte pas son
    /// échec ; le cas « slot non propre » désarme sans rien nettoyer.
    Certain(SubstrateError),
    /// `sceller_noeud` a été appelé : le nœud a pu devenir visible en mmap et le
    /// lot WAL a pu atteindre le fichier. Rien n'est nettoyé. Résoudre la
    /// référence conservée par l'hôte pour savoir ce qu'il en est.
    Incertain(SubstrateError),
}

impl EchecCreation {
    /// L'erreur sous-jacente.
    #[must_use]
    pub fn erreur(&self) -> &SubstrateError {
        match self {
            Self::Certain(e) | Self::Incertain(e) => e,
        }
    }

    /// `true` si l'issue de la publication est inconnue.
    #[must_use]
    pub fn est_incertain(&self) -> bool {
        matches!(self, Self::Incertain(_))
    }
}

/// Même permutation, par IDENTITÉ de pointeur : chaque remap en installe une
/// nouvelle, et la nôtre reste vivante tant qu'elle est capturée (aucune réutilisation
/// d'adresse possible).
fn meme_remap(a: &Remap, b: &Remap) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => Arc::ptr_eq(x, y),
        _ => false,
    }
}

/// Vérifie que `slot` est encore LA naissance en vol de cette préparation, sans
/// prendre de verrou (l'appelant le tient ou non). Refus nommé sinon.
///
/// * aucune repermutation de slots n'est intervenue depuis la capture ;
/// * le record n'est ni `ALLOCATED` ni tombstoné et porte nos labels ;
/// * sa tête de propriétés est l'une des têtes admises.
fn verifier_slot_propre(
    store: &SubstrateStore,
    slot: u32,
    etiquettes: Etiquettes,
    remap: &Remap,
    tetes_admises: &[u64],
) -> SubstrateResult<()> {
    if !meme_remap(remap, &store.writer.derniere_permutation_remap()) {
        return Err(SubstrateError::Internal(
            "invariant violé : une permutation de slots a été publiée par le writer depuis la \
             préparation (remap éventuellement inachevé, hors `repermuter_par_hilbert`) : \
             l'identité du slot n'est plus établie, rien n'est touché"
                .to_string(),
        ));
    }
    let rec = store.writer.read_node(slot)?.ok_or_else(|| {
        SubstrateError::Internal(format!("slot {slot} : record absent, rien n'est touché"))
    })?;
    if rec.flags & crate::record::node_flags::ALLOCATED != 0
        || rec.is_tombstoned()
        || rec.etiquettes() != etiquettes
        || !tetes_admises.contains(&rec.first_prop_off.to_u64())
    {
        return Err(SubstrateError::Internal(format!(
            "slot {slot} : n'est plus la naissance en vol de cette préparation, rien n'est touché"
        )));
    }
    Ok(())
}

/// `NodeDelete` du slot, après vérification d'identité, SANS prendre aucun verrou :
/// l'appelant tient la barrière des slots (lecture) ET le verrou de nœud.
fn nettoyer_sous_verrou(
    store: &SubstrateStore,
    slot: u32,
    etiquettes: Etiquettes,
    remap: &Remap,
    tetes_admises: &[u64],
) -> SubstrateResult<()> {
    verifier_slot_propre(store, slot, etiquettes, remap, tetes_admises)?;
    store.writer.tombstone_node(slot)
}

/// Comme [`nettoyer_sous_verrou`], en prenant le verrou de nœud. L'appelant tient
/// DÉJÀ la barrière en lecture (section de `preparer`) : la reprendre ici, sur le
/// même fil, bloquerait derrière un remap en attente.
fn nettoyer_sous_barriere(
    store: &SubstrateStore,
    slot: u32,
    etiquettes: Etiquettes,
    remap: &Remap,
    tetes_admises: &[u64],
) -> SubstrateResult<()> {
    let _garde = store.verrou_ecriture_noeud(NodeId(u64::from(slot))).lock();
    nettoyer_sous_verrou(store, slot, etiquettes, remap, tetes_admises)
}

/// Comme [`nettoyer_sous_barriere`], en prenant d'abord la barrière (lecture) :
/// pour `abandonner` et `Drop`, qui n'en tiennent aucune.
fn nettoyer(
    store: &SubstrateStore,
    slot: u32,
    etiquettes: Etiquettes,
    remap: &Remap,
    tetes_admises: &[u64],
) -> SubstrateResult<()> {
    let _barriere = store.coordination.lire();
    nettoyer_sous_barriere(store, slot, etiquettes, remap, tetes_admises)
}

/// Joint l'erreur d'origine et celle d'un nettoyage raté : le diagnostic n'est
/// jamais avalé, et la rétention de la borne de checkpoint est dite.
fn combiner(erreur: SubstrateError, nettoyage: &SubstrateResult<()>) -> SubstrateError {
    match nettoyage {
        Ok(()) => erreur,
        Err(c) => SubstrateError::Internal(format!(
            "{erreur} ; nettoyage en échec ({c}) : la déclaration reste en vol et la borne de \
             checkpoint reste retenue (CheckpointDiffere) jusqu'à son abandon ou au rejeu"
        )),
    }
}

/// Création anonyme préparée : cible neuve INVISIBLE, liée au store emprunté qui
/// l'a produite. Ni `Clone` ni `Copy` ; les champs sont privés. Consommée par
/// [`Self::publier`] ou [`Self::abandonner`].
#[must_use = "une création préparée non publiée ni abandonnée est abandonnée au Drop, au mieux"]
pub struct CreationPreparee<'s> {
    store: &'s SubstrateStore,
    incarnation: u64,
    slot: u32,
    etiquettes: Etiquettes,
    domaine: u128,
    auteur: u64,
    horloge: u64,
    tete_privee: u64,
    cles: Vec<String>,
    ids: Vec<u16>,
    valeurs: Vec<Value>,
    remap: Remap,
    mode: ModePublication,
    etat: Etat,
    /// Activité comptée : libérée APRÈS `publier` (callbacks et retour), l'abandon
    /// ou le `Drop`. Jamais lue : seule sa DURÉE DE VIE compte (d'où le préfixe `_`,
    /// qui n'en raccourcit aucune). Déclarée en dernier : elle est détruite après le
    /// `Drop` ci-dessous.
    _activite: crate::file::Activite,
}

impl std::fmt::Debug for CreationPreparee<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CreationPreparee")
            .field("slot", &self.slot)
            .field("etat", &self.etat)
            .finish_non_exhaustive()
    }
}

impl CreationPreparee<'_> {
    /// Cible de la création. NON vivante tant que [`Self::publier`] n'a pas réussi.
    #[must_use]
    pub fn cible(&self) -> NodeId {
        NodeId(u64::from(self.slot))
    }

    /// Mode demandé à la préparation, conservé tel quel. Il ne modifie pas la
    /// publication : la cible est invisible jusqu'au scellement, aucun écrivain
    /// concurrent ne peut masquer un effet, donc `Strict` et `Lww` rendent le
    /// même résultat.
    #[must_use]
    pub fn mode(&self) -> ModePublication {
        self.mode
    }

    /// Estampille `(auteur, horloge)` UNIQUE de tous les effets.
    #[must_use]
    pub fn estampille_effet(&self) -> (u64, u64) {
        (self.auteur, self.horloge)
    }

    /// Référence native de CETTE tentative, disponible avant publication. Ne
    /// consomme pas la préparation. Elle est calculée à la préparation et ne
    /// change plus : l'hôte peut en écrire les octets avant de publier.
    #[must_use]
    pub fn reference_tentative(&self) -> ReferenceTentative {
        ReferenceTentative {
            auteur: self.auteur,
            horloge: self.horloge,
            cible: self.cible(),
            domaine: self.domaine,
            effets: self.cles.clone(),
        }
    }

    /// Abandon EXPLICITE et faillible. Le slot est d'abord reconnu (aucune
    /// repermutation, record pendant et propre) : sinon `Err` et RIEN n'est
    /// touché. Puis `NodeDelete` journalisé et slot tombstoné ; le rejeu comme la
    /// borne de checkpoint le reconnaissent. Après un `Err`, `Drop` ne retentera
    /// rien.
    ///
    /// # Errors
    /// Identité du slot non établie, ou erreur d'append du WAL.
    pub fn abandonner(mut self) -> SubstrateResult<()> {
        if self.etat != Etat::Armee {
            return Err(SubstrateError::Internal(
                "abandonner : préparation déjà engagée ou close".to_string(),
            ));
        }
        let r = nettoyer(self.store, self.slot, self.etiquettes, &self.remap, &[0]);
        self.etat = if r.is_ok() {
            Etat::Close
        } else {
            Etat::Desarmee
        };
        r
    }

    /// Publie : la cible devient vivante, complète et estampillée, ou rien
    /// n'est publié. Consomme la préparation. Voir la documentation du module pour
    /// l'ordre, la frontière d'incertitude et l'identité du slot.
    ///
    /// Les observateurs sont notifiés APRÈS le relâchement des deux gardes : un
    /// observateur peut donc résoudre la référence authentique.
    ///
    /// # Errors
    /// [`EchecCreation::Certain`] tant qu'aucun scellement n'a été tenté,
    /// [`EchecCreation::Incertain`] dès que `sceller_noeud` a été appelé.
    pub fn publier(mut self) -> Result<NodeId, EchecCreation> {
        let s = self.store;
        let id = self.cible();
        if self.incarnation != s.incarnation {
            return Err(EchecCreation::Certain(SubstrateError::Internal(
                "publier : préparation d'un autre store".to_string(),
            )));
        }
        let Some(pz_lock) = s.props_zone.as_ref() else {
            return Err(EchecCreation::Certain(SubstrateError::Internal(
                "publier : pas de props_zone".to_string(),
            )));
        };
        // Aucun verrou n'a été tenu depuis la préparation : on les prend ICI, dans
        // l'ordre de `publier_si_precondition_intacte` (nœud, puis domaine).
        // Ordre des verrous : barrière des slots, puis nœud, puis domaine, puis zones.
        // La barrière interdit tout remap pendant cette section ; elle est relâchée
        // (comme les deux autres gardes) AVANT les callbacks.
        let barriere = s.coordination.lire();
        let garde_noeud = s.verrou_ecriture_noeud(id).lock();
        let (est_memoire, chemin_domaine) = {
            let sub = s.substrate.lock();
            (sub.is_memory(), sub.path().to_path_buf())
        };
        if est_memoire {
            return Err(EchecCreation::Certain(SubstrateError::Internal(
                "publier : store en mémoire, domaine éphémère".to_string(),
            )));
        }
        let garde_domaine = crate::domaine_id::verrouiller_domaine_partage(&chemin_domaine)
            .map_err(|e| EchecCreation::Certain(SubstrateError::from(e)))?;
        // Domaine PERSISTANT relu sous la garde. Son absence est un refus : le
        // cache d'un store ouvert ne prouve rien (il ne voit pas le fork d'un pair).
        let Some(courant) = crate::domaine_id::lire(&chemin_domaine)
            .map_err(|e| EchecCreation::Certain(SubstrateError::from(e)))?
        else {
            return Err(EchecCreation::Certain(SubstrateError::Internal(
                "publier : domaine persistant absent (base héritée ?), repli sur le cache interdit"
                    .to_string(),
            )));
        };
        if courant != self.domaine {
            return Err(EchecCreation::Certain(SubstrateError::DomaineForke {
                prepare_sous: self.domaine,
                courant,
            }));
        }
        // Le slot est-il encore LE nôtre ? Sinon on ne le touche plus du tout.
        if let Err(e) = verifier_slot_propre(s, self.slot, self.etiquettes, &self.remap, &[0]) {
            self.etat = Etat::Desarmee;
            return Err(EchecCreation::Certain(e));
        }
        // Contenu durable AVANT le record qui le désigne : heap puis props. Un
        // échec ici laisse `Armee` : `Drop` nettoie, slot reconnu.
        pz_lock.read().flush().map_err(EchecCreation::Certain)?;

        // Tête journalisée puis relue. Aucun `TxCommit` n'a été tenté : un échec
        // est CERTAIN, et la déclaration est nettoyée (diagnostic conservé).
        let tete_admise = [0, self.tete_privee];
        let pose: SubstrateResult<NodeRecord> = (|| {
            s.writer.update_node_first_prop_off(
                self.slot,
                crate::record::U48::from_u64(self.tete_privee),
            )?;
            // Relire : `NodeUpdateV3` ne porte pas `first_prop_off`, et une copie
            // antérieure à la tête l'écraserait au scellement.
            let rec = s.writer.read_node(self.slot)?.ok_or_else(|| {
                SubstrateError::Internal("publier : record du slot absent après la tête".into())
            })?;
            if rec.first_prop_off.to_u64() != self.tete_privee {
                return Err(SubstrateError::Internal(
                    "publier : la tête n'a pas atteint le record (slot non matérialisé)".into(),
                ));
            }
            Ok(rec)
        })();
        let rec = match pose {
            Ok(rec) => rec,
            Err(e) => {
                let nettoyage =
                    nettoyer_sous_verrou(s, self.slot, self.etiquettes, &self.remap, &tete_admise);
                if nettoyage.is_ok() {
                    self.etat = Etat::Close;
                }
                // Si le nettoyage a échoué, `Armee` demeure : `Drop` retentera une
                // fois, hors des gardes.
                return Err(EchecCreation::Certain(combiner(e, &nettoyage)));
            }
        };

        // Index ordonné et trigrammes : l'écriture privée contourne le chemin
        // d'append normal qui les nourrit. Additif, infaillible ; une entrée
        // d'avance pour un slot encore invisible n'est qu'un faux positif écarté
        // par la revérification.
        for ((cle, prop_key_id), valeur) in self.cles.iter().zip(&self.ids).zip(&self.valeurs) {
            s.noter_index_ordonne(*prop_key_id, cle, self.slot, valeur);
            s.noter_trigrammes(cle, self.slot, valeur);
        }

        // ── Premier geste de scellement : plus aucun nettoyage automatique. ──
        self.etat = Etat::Desarmee;
        s.writer
            .sceller_noeud(self.slot, SubstrateStore::tx_creation_auto(id), rec)
            .map_err(EchecCreation::Incertain)?;
        self.etat = Etat::Close;

        // Durabilité (décision produit 01/12) : `publier` n'acquitte qu'après un
        // fsync couvrant le TxCommit. `sceller_noeud` écrit ce TxCommit avec
        // `flags: 0` (durabilité reportée au `flush`/`close`, comme `creer_noeud`) ;
        // la publication PROMET la durabilité : `commit_durable` pose un NoOp
        // `FLAG_COMMIT | FLAG_SYNC_ATTENDU`, fsync immédiat sous `EveryCommit`
        // (défaut) ou avec le group commit armé. Sous `SyncMode::Group` SANS needle
        // armée, aucun fsync n'est émis (contrat « l'appelant possède le fsync »,
        // comme partout dans le store). Un échec ici est `Incertain`.
        s.writer
            .commit_durable()
            .map_err(EchecCreation::Incertain)?;

        // Cohérence mémoire, SOUS les gardes : compteurs, cache de naissance,
        // marqueurs d'index d'égalité (les entrées sont écrites directement en
        // PropsZone, sans `prop_index_insert`). Le corps de
        // `finaliser_noeud_compteurs`, moins `notify_node_created`.
        s.total_live_nodes.fetch_add(1, Ordering::Relaxed);
        s.incr_label_counts(self.etiquettes, 1);
        s.incr_first_label_count(self.etiquettes, 1);
        s.note_naissance_noeud(id);
        s.index_batis_depuis_v2.clear();
        s.egalite_couverte.clear();

        // Un observateur peut résoudre la référence (verrou de nœud non
        // réentrant) : les gardes sont relâchées AVANT tout callback.
        drop(garde_domaine);
        drop(garde_noeud);
        drop(barriere);
        s.notify_node_created(id);
        for cle in &self.cles {
            s.notify_node_property_set(id, cle);
        }
        Ok(id)
    }
}

impl Drop for CreationPreparee<'_> {
    fn drop(&mut self) {
        if self.etat != Etat::Armee {
            return;
        }
        // Best effort, jamais de panique, diagnostic conservé. Le slot doit être
        // reconnu comme propre : sinon rien n'est touché.
        let (store, slot, etiquettes) = (self.store, self.slot, self.etiquettes);
        let remap = &self.remap;
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            nettoyer(store, slot, etiquettes, remap, &[0, self.tete_privee])
        }));
        match r {
            Ok(Ok(())) => {}
            Ok(Err(e)) => tracing::warn!(slot, error = %e,
                "création préparée non abandonnée au Drop : déclaration laissée en vol, la \
                 borne de checkpoint reste retenue"),
            Err(_) => tracing::warn!(slot, "abandon au Drop interrompu par une panique"),
        }
    }
}

impl SubstrateStore {
    /// Prépare une création ANONYME : labels, écritures et mode. Rend une cible
    /// neuve invisible dont [`CreationPreparee::reference_tentative`] est connue
    /// avant publication. Aucun verrou n'est conservé au retour.
    ///
    /// Valeurs prises en charge : celles de `encode_value` qui produisent une
    /// entrée résoluble dans la chaîne de propriétés (scalaires, chaînes, octets,
    /// listes). `Value::Vector` est refusé : il n'a pas d'estampille.
    ///
    /// # Errors
    /// Lecture seule, régime d'écriture partagée, domaine nul ou éphémère, aucune
    /// écriture, clé répétée, `Value::Vector`, dépassement de registre, ou échec
    /// d'écriture d'un record. Tous les refus de validation précèdent
    /// l'allocation du slot. Un échec après allocation rend l'erreur d'origine
    /// ET celle du nettoyage s'il a échoué.
    pub fn preparer_creation_anonyme(
        &self,
        labels: &[&str],
        ecritures: &[(&str, Value)],
        mode: ModePublication,
    ) -> SubstrateResult<CreationPreparee<'_>> {
        const OP: &str = "preparer_creation_anonyme";
        self.exiger_ecriture(OP)?;
        if self.ecriture_partagee {
            return Err(SubstrateError::Internal(format!(
                "{OP} : régime d'écriture partagée non qualifié pour la création préparée"
            )));
        }
        let Some(pz_lock) = self.props_zone.as_ref() else {
            return Err(SubstrateError::Internal(format!(
                "{OP} : pas de props_zone"
            )));
        };
        let domaine = self.domaine_id();
        // Le contrat est celui d'une référence PERSISTANTE : un domaine éphémère
        // (RAM, base héritée sans `domaine.id`) ne survivrait pas à la réouverture.
        if domaine == 0 || self.domaine_est_ephemere() {
            return Err(SubstrateError::Internal(format!(
                "{OP} : domaine absent ou éphémère : la référence ne serait pas attribuable \
                 après réouverture"
            )));
        }
        if ecritures.is_empty() {
            return Err(SubstrateError::Internal(format!(
                "{OP} : aucune écriture, rien à référencer"
            )));
        }
        for (i, (cle, valeur)) in ecritures.iter().enumerate() {
            if ecritures[..i].iter().any(|(c, _)| c == cle) {
                return Err(SubstrateError::Internal(format!(
                    "{OP} : écriture répétée de {cle}"
                )));
            }
            if matches!(valeur, Value::Vector(_)) {
                return Err(SubstrateError::Internal(format!(
                    "{OP} : Value::Vector refusé ({cle}) : pas d'estampille résoluble"
                )));
            }
        }

        // BARRIÈRE (lecture) de l'internement à la fin de la chaîne : aucun remap ne
        // peut s'intercaler entre l'allocation du slot et sa déclaration au WAL.
        // Relâchée au RETOUR, donc jamais tenue pendant le journal hôte : ce qui
        // interdit alors le remap, c'est la déclaration déjà au WAL.
        let _barriere = self.coordination.lire();
        // ADMISSION : exactement une poignée écrivaine sur ce répertoire, sinon refus
        // propre AVANT toute allocation. L'activité est comptée jusqu'à la fin de
        // `publier`, de l'abandon ou du `Drop` de la préparation.
        let activite = crate::file::CoordinationSlots::admettre_activite(&self.coordination)?;

        // Dénominations : internement existant, puis append FALLIBLE de chaque
        // nom. Un doublon est idempotent au rejeu (même id, même nom).
        let etiquettes = self.interner_etiquettes(labels)?;
        let mut ids_cles: Vec<u16> = Vec::with_capacity(ecritures.len());
        for (cle, _) in ecritures {
            ids_cles.push(self.interner_cle_journalisee(cle)?);
        }
        for l in labels {
            let label_id =
                self.labels.read().id_de(l).ok_or_else(|| {
                    SubstrateError::Internal(format!("{OP} : label {l} non interné"))
                })?;
            self.writer.append_payload(WalPayload::LabelIntern {
                label_id,
                name: (*l).to_string(),
            })?;
        }
        for ((cle, _), id) in ecritures.iter().zip(&ids_cles) {
            self.writer.append_payload(WalPayload::KeyIntern {
                key_id: *id,
                name: (*cle).to_string(),
            })?;
        }

        // La permutation courante est capturée AVANT l'allocation : un remap
        // intervenu entre la capture et l'allocation rend la préparation
        // « inconnue » (le filet refuse de toucher), jamais « propre » à tort.
        let remap: Remap = self.writer.derniere_permutation_remap();

        // Naissance en vol : déclaration + NodeInsertV3 SANS ALLOCATED.
        let id = self.allocate_node_id();
        let slot = id.0 as u32;
        let rec = NodeRecord {
            ..NodeRecord::default().avec_etiquettes(etiquettes)
        };
        if let Err(e) = self.writer.write_node_precede_pending(
            slot,
            rec,
            WalPayload::TxNoeudEnAttente {
                tx: Self::tx_creation_auto(id),
                node_id: slot,
            },
        ) {
            // Issue de la déclaration inconnue (le record peut ne pas exister) :
            // un NodeDelete est sûr dans les deux cas, sous réserve de remap.
            let nettoyage = if meme_remap(&remap, &self.writer.derniere_permutation_remap()) {
                self.writer.tombstone_node(slot)
            } else {
                Err(SubstrateError::Internal(
                    "repermutation intervenue pendant la préparation".to_string(),
                ))
            };
            return Err(combiner(e, &nettoyage));
        }

        // Estampille UNIQUE pour tous les effets (le HLC de preparer_transformation).
        let auteur = self.writer_id;
        let millis = crate::horloge_hybride::horloge_murale_millis();
        let horloge = self.horloge.lock().maintenant(millis).pack();

        // Chaîne privée détachée : tête d'origine nulle, cible neuve.
        let chaine: SubstrateResult<u64> = (|| {
            let mut pz = pz_lock.write();
            let mut tete = 0u64;
            for (i, ((_, valeur), prop_key_id)) in ecritures.iter().zip(&ids_cles).enumerate() {
                let pv = encode_value(&mut pz, valeur)?;
                let entry = PropertyEntry::new_stamped(*prop_key_id, pv, auteur, horloge);
                tete = if i == 0 {
                    pz.preparer_page_privee(slot, crate::page::OwnerKind::Node, None, &entry)?
                } else {
                    pz.append_entree_sur_chainee(
                        slot,
                        crate::page::OwnerKind::Node,
                        Some(tete),
                        &entry,
                    )?
                };
            }
            self.journaliser_pages(&mut pz)?;
            Ok(tete)
        })();
        let tete_privee = match chaine {
            Ok(t) => t,
            Err(e) => {
                let nettoyage = nettoyer_sous_barriere(self, slot, etiquettes, &remap, &[0]);
                return Err(combiner(e, &nettoyage));
            }
        };

        Ok(CreationPreparee {
            store: self,
            incarnation: self.incarnation,
            slot,
            etiquettes,
            domaine,
            auteur,
            horloge,
            tete_privee,
            cles: ecritures.iter().map(|(c, _)| (*c).to_string()).collect(),
            ids: ids_cles,
            valeurs: ecritures.iter().map(|(_, v)| v.clone()).collect(),
            remap,
            mode,
            etat: Etat::Armee,
            _activite: activite,
        })
    }
}

/// Témoins de panne : ils réutilisent les points d'injection `cfg(test)` du crate
/// (aucun nouveau format, aucune énumération publique).
#[cfg(test)]
mod tests {
    use super::*;
    use crate::wal_io::{WalReader, plus_ancienne_declaration_en_vol};
    use obrain_core::graph::{GraphStore, GraphStoreMut};
    use std::path::PathBuf;
    use std::sync::Mutex as MutexStd;
    use std::time::Duration;

    fn ecritures() -> Vec<(&'static str, Value)> {
        vec![
            ("i", Value::Int64(42)),
            ("s", Value::String("bonjour".into())),
        ]
    }

    fn base() -> (tempfile::TempDir, PathBuf, SubstrateStore) {
        let td = tempfile::tempdir().unwrap();
        let chemin = td.path().join("base");
        let store = SubstrateStore::create(&chemin).unwrap();
        (td, chemin, store)
    }

    fn wal_de(chemin: &std::path::Path) -> PathBuf {
        chemin.join(crate::file::zone::WAL)
    }

    fn payloads(chemin: &std::path::Path) -> Vec<WalPayload> {
        let r = WalReader::open(wal_de(chemin)).expect("WalReader");
        let v: Vec<WalPayload> = r
            .iter_from(0)
            .map(|x| x.expect("décodage WAL").0.payload)
            .collect();
        v
    }

    fn a_node_delete(p: &[WalPayload], slot: u32) -> bool {
        p.iter()
            .any(|x| matches!(x, WalPayload::NodeDelete { node_id } if *node_id == slot))
    }

    fn a_tete(p: &[WalPayload], slot: u32) -> bool {
        p.iter().any(|x| {
            matches!(x, WalPayload::NodePropHeadUpdate { node_id, first_prop_off }
                if *node_id == slot && *first_prop_off != 0)
        })
    }

    fn arme_append(n: u32) {
        crate::wal_io::ECHECS_APPEND_INJECTES.with(|c| c.set(n));
    }

    fn restant_append() -> u32 {
        crate::wal_io::ECHECS_APPEND_INJECTES.with(|c| c.get())
    }

    #[test]
    fn echec_de_la_tete_nettoie_et_rend_un_echec_certain() {
        let (_td, chemin, store) = base();
        let prep = store
            .preparer_creation_anonyme(&["T"], &ecritures(), ModePublication::Strict)
            .unwrap();
        let (cible, slot) = (prep.cible(), prep.slot);
        // Le premier append de la publication est `NodePropHeadUpdate`.
        arme_append(1);
        let e = prep.publier().expect_err("la tête doit échouer");
        assert_eq!(
            restant_append(),
            0,
            "l'injection n'a pas tiré (anti-vacuité)"
        );
        assert!(matches!(e, EchecCreation::Certain(_)), "{e:?}");
        assert!(
            !e.erreur().to_string().contains("nettoyage en échec"),
            "{e:?}"
        );

        assert!(store.get_node(cible).is_none());
        let p = payloads(&chemin);
        assert!(!a_tete(&p, slot), "la tête refusée ne doit pas être au WAL");
        assert!(
            a_node_delete(&p, slot),
            "le nettoyage doit écrire NodeDelete"
        );
        assert_eq!(
            plus_ancienne_declaration_en_vol(&wal_de(&chemin), 0).unwrap(),
            None
        );
    }

    #[test]
    fn echec_de_la_tete_et_du_nettoyage_retient_la_borne_et_le_dit() {
        let (_td, chemin, store) = base();
        let prep = store
            .preparer_creation_anonyme(&["T"], &ecritures(), ModePublication::Strict)
            .unwrap();
        let (cible, slot) = (prep.cible(), prep.slot);
        // 1 : la tête ; 2 : le nettoyage de `publier` ; 3 : la nouvelle tentative du Drop.
        arme_append(3);
        let e = prep.publier().expect_err("la tête doit échouer");
        assert_eq!(restant_append(), 0, "l'injection n'a pas tiré trois fois");
        assert!(matches!(e, EchecCreation::Certain(_)), "{e:?}");
        let msg = e.erreur().to_string();
        assert!(
            msg.contains("nettoyage en échec"),
            "diagnostic perdu : {msg}"
        );
        assert!(
            msg.contains("CheckpointDiffere"),
            "rétention non dite : {msg}"
        );

        assert!(store.get_node(cible).is_none());
        assert!(!a_node_delete(&payloads(&chemin), slot));
        // La rétention est réelle, pas seulement annoncée.
        assert!(
            plus_ancienne_declaration_en_vol(&wal_de(&chemin), 0)
                .unwrap()
                .is_some()
        );
        let c = store
            .checkpoint()
            .expect_err("checkpoint doit être différé");
        assert!(
            matches!(c, SubstrateError::CheckpointDiffere { .. }),
            "{c:?}"
        );
    }

    #[test]
    fn echec_du_msync_du_flush_nettoie_et_rend_un_echec_certain() {
        let (_td, chemin, store) = base();
        let prep = store
            .preparer_creation_anonyme(&["T"], &ecritures(), ModePublication::Strict)
            .unwrap();
        let (cible, slot) = (prep.cible(), prep.slot);
        crate::writer::armer_echec_msync("substrate.props.heap.v2");
        let e = prep.publier().expect_err("le flush doit échouer");
        assert!(
            crate::writer::echec_msync_a_tire(),
            "l'injection n'a pas tiré"
        );
        assert!(matches!(e, EchecCreation::Certain(_)), "{e:?}");

        // Le Drop (armé) a nettoyé : rien de vivant, aucune tête au WAL.
        assert!(store.get_node(cible).is_none());
        let p = payloads(&chemin);
        assert!(!a_tete(&p, slot));
        assert!(a_node_delete(&p, slot));
        assert_eq!(
            plus_ancienne_declaration_en_vol(&wal_de(&chemin), 0).unwrap(),
            None
        );
    }

    #[test]
    fn echec_de_l_append_du_scellement_n_est_pas_compense() {
        let (_td, chemin, store) = base();
        let prep = store
            .preparer_creation_anonyme(&["T"], &ecritures(), ModePublication::Strict)
            .unwrap();
        let (cible, slot) = (prep.cible(), prep.slot);
        crate::writer::armer_echec_append_scellement(true);
        let e = prep.publier().expect_err("le scellement doit échouer");
        assert!(matches!(e, EchecCreation::Incertain(_)), "{e:?}");

        let p = payloads(&chemin);
        assert!(
            a_tete(&p, slot),
            "la tête précède le scellement et doit rester"
        );
        assert!(
            !a_node_delete(&p, slot),
            "aucune compensation après un append incertain"
        );
        assert!(
            !p.iter()
                .any(|x| matches!(x, WalPayload::TxCommit { tx } if *tx == (1u64 << 63) | cible.0)),
            "le lot de scellement ne devait pas atteindre le WAL"
        );
        // Le writer a rendu le nœud invisible (rollback mémoire existant).
        assert!(store.get_node(cible).is_none());
        // La déclaration reste en vol : état préservé, pas effacé.
        assert!(
            plus_ancienne_declaration_en_vol(&wal_de(&chemin), 0)
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn echec_du_mmap_du_scellement_est_incertain_et_non_compense() {
        let (_td, chemin, store) = base();
        let prep = store
            .preparer_creation_anonyme(&["T"], &ecritures(), ModePublication::Strict)
            .unwrap();
        let (cible, slot) = (prep.cible(), prep.slot);
        crate::writer::armer_echec_mmap_scellement(true);
        let e = prep.publier().expect_err("le scellement doit échouer");
        assert!(matches!(e, EchecCreation::Incertain(_)), "{e:?}");

        let p = payloads(&chemin);
        assert!(a_tete(&p, slot));
        assert!(
            !a_node_delete(&p, slot),
            "aucune compensation après un scellement tenté"
        );
        assert!(store.get_node(cible).is_none());
        assert!(
            plus_ancienne_declaration_en_vol(&wal_de(&chemin), 0)
                .unwrap()
                .is_some()
        );
    }

    // ── Coordination des slots : exclusion mutuelle, attente OBSERVÉE ──
    //
    // Un fil bloqué devant la barrière se déclare dans `en_attente` AVANT de
    // bloquer. Le témoin attend donc `en_attente == 1` : c'est la preuve que
    // l'opération a atteint la barrière et y est arrêtée, sans `sleep` ni délai de
    // « laisser le temps ». Le délai de 120 s n'est qu'une borne d'échec.

    fn attendre_un_fil_bloque<T>(
        store: &SubstrateStore,
        h: &std::thread::ScopedJoinHandle<'_, T>,
        sur: &str,
    ) {
        let debut = std::time::Instant::now();
        while store.coordination.en_attente() < 1 {
            assert!(
                !h.is_finished(),
                "{sur} : l'opération a terminé SANS attendre la barrière"
            );
            assert!(
                debut.elapsed() < Duration::from_secs(120),
                "{sur} : aucun fil n'est arrivé devant la barrière"
            );
            std::thread::yield_now();
        }
        assert!(
            !h.is_finished(),
            "{sur} : un fil attend mais l'opération a fini"
        );
    }

    /// Tient la barrière en ÉCRITURE (un remap en cours) : `op` doit s'y bloquer.
    fn bloque_sous_ecriture<R: Send>(
        store: &SubstrateStore,
        sur: &str,
        op: impl FnOnce() -> R + Send,
    ) -> R {
        std::thread::scope(|sc| {
            let garde = store.coordination.ecrire();
            assert!(
                store.coordination.try_lire().is_none(),
                "précondition : la lecture doit être refusée sous l'écriture"
            );
            let h = sc.spawn(op);
            attendre_un_fil_bloque(store, &h, sur);
            drop(garde);
            h.join().expect("fil de l'opération")
        })
    }

    /// Tient la barrière en LECTURE (une section locale en cours) : `op` (le remap)
    /// doit s'y bloquer.
    fn bloque_sous_lecture<R: Send>(
        store: &SubstrateStore,
        sur: &str,
        op: impl FnOnce() -> R + Send,
    ) -> R {
        std::thread::scope(|sc| {
            let garde = store.coordination.lire();
            assert!(
                store.coordination.try_ecrire().is_none(),
                "précondition : l'écriture doit être refusée sous la lecture"
            );
            let h = sc.spawn(op);
            attendre_un_fil_bloque(store, &h, sur);
            drop(garde);
            h.join().expect("fil de l'opération")
        })
    }

    #[test]
    fn la_barriere_exclut_preparer_publier_et_abandonner_d_un_remap_en_cours() {
        let (_td, _chemin, store) = base();
        let prep = bloque_sous_ecriture(&store, "preparer", || {
            store.preparer_creation_anonyme(&["T"], &ecritures(), ModePublication::Strict)
        })
        .expect("preparer après libération");
        let publiee = bloque_sous_ecriture(&store, "publier", move || prep.publier());
        publiee.expect("publier après libération");
        let prep2 = store
            .preparer_creation_anonyme(&["T"], &ecritures(), ModePublication::Strict)
            .expect("preparer 2");
        bloque_sous_ecriture(&store, "abandonner", move || prep2.abandonner())
            .expect("abandonner après libération");
    }

    #[test]
    fn la_barriere_en_lecture_bloque_le_remap() {
        let (_td, _chemin, store) = base();
        for i in 0..4_i64 {
            let n = store.create_node(&["L"]);
            store.set_node_property(n, "n", Value::Int64(i));
        }
        bloque_sous_lecture(&store, "remap", || store.repermuter_par_hilbert(6, 32))
            .expect("le remap doit aboutir une fois la section terminée");
    }

    #[test]
    fn aucune_garde_n_est_tenue_pendant_le_rendez_vous_hote() {
        let (_td, _chemin, store) = base();
        let prep = store
            .preparer_creation_anonyme(&["T"], &ecritures(), ModePublication::Strict)
            .unwrap();
        // Préparée, pas encore publiée : la barrière ET le verrou du nœud sont libres,
        // alors que l'activité, elle, est bien comptée.
        assert!(
            store.coordination.try_ecrire().is_some(),
            "la barrière est tenue pendant le rendez-vous hôte"
        );
        assert!(
            store
                .verrou_ecriture_noeud(prep.cible())
                .try_lock()
                .is_some(),
            "le verrou de nœud est tenu pendant le rendez-vous hôte"
        );
        assert_eq!(store.coordination.activites(), 1);
        prep.abandonner().unwrap();
        assert_eq!(store.coordination.activites(), 0);
    }

    /// (nom, barrière libre, verrou de nœud libre, activité comptée,
    /// issue d'un remap lancé DEPUIS le callback).
    type JournalGardes = Vec<(String, bool, bool, usize, Result<(), String>)>;

    struct ObsGardes {
        store: std::sync::OnceLock<Arc<SubstrateStore>>,
        journal: MutexStd<JournalGardes>,
    }

    impl ObsGardes {
        fn noter(&self, nom: &str, id: NodeId) {
            let s = self.store.get().expect("store");
            let barriere = s.coordination.try_ecrire().is_some();
            let noeud = s.verrou_ecriture_noeud(id).try_lock().is_some();
            let activites = s.coordination.activites();
            // Un remap lancé depuis le callback doit être refusé AUSSITÔT : la
            // barrière est libre, c'est l'activité comptée qui le refuse.
            let remap = s.repermuter_par_hilbert(6, 32).map_err(|e| e.to_string());
            self.journal
                .lock()
                .unwrap()
                .push((nom.to_string(), barriere, noeud, activites, remap));
        }
    }

    impl StoreMutationObserver for ObsGardes {
        fn node_created(&self, id: NodeId, _epoch: u64) {
            self.noter("node_created", id);
        }

        fn edge_created(
            &self,
            _id: obrain_common::types::EdgeId,
            _src: NodeId,
            _dst: NodeId,
            _epoch: u64,
        ) {
        }

        fn node_property_set(&self, id: NodeId, _key: &str) {
            self.noter("node_property_set", id);
        }
    }

    #[test]
    fn aucune_garde_pendant_les_callbacks_et_le_remap_y_est_refuse_sans_attente() {
        let td = tempfile::tempdir().unwrap();
        let store = Arc::new(SubstrateStore::create(td.path().join("base")).unwrap());
        let obs = Arc::new(ObsGardes {
            store: std::sync::OnceLock::new(),
            journal: MutexStd::new(Vec::new()),
        });
        obs.store.set(Arc::clone(&store)).ok();
        store.add_mutation_observer(Arc::clone(&obs) as Arc<dyn StoreMutationObserver>);
        let prep = store
            .preparer_creation_anonyme(&["T"], &ecritures(), ModePublication::Strict)
            .unwrap();
        assert_eq!(store.coordination.activites(), 1);

        // Garde-fou : un interblocage ferait pendre le test. Seul le DÉLAI d'échec est
        // borné ; la réussite est déterminée par la progression.
        let (fin, attente) = std::sync::mpsc::channel::<()>();
        std::thread::spawn(move || {
            if let Err(std::sync::mpsc::RecvTimeoutError::Timeout) =
                attente.recv_timeout(Duration::from_secs(120))
            {
                eprintln!("INTERBLOCAGE : publier() ou un remap depuis un callback n'a pas rendu");
                std::process::abort();
            }
        });
        prep.publier().expect("publier");
        fin.send(()).ok();

        // `publier` est fini : l'activité est libérée, la reprise est possible.
        assert_eq!(store.coordination.activites(), 0);
        let j = obs.journal.lock().unwrap();
        assert_eq!(
            j.len(),
            1 + ecritures().len(),
            "un callback par notification"
        );
        for (nom, barriere, noeud, activites, remap) in j.iter() {
            assert!(
                *barriere,
                "{nom} : la barrière est tenue pendant le callback"
            );
            assert!(
                *noeud,
                "{nom} : le verrou du nœud est tenu pendant le callback"
            );
            assert_eq!(
                *activites, 1,
                "{nom} : l'activité doit rester comptée jusqu'au retour"
            );
            let e = remap
                .as_ref()
                .expect_err("le remap depuis un callback doit être refusé");
            assert!(
                e.contains("REFUSÉE") && e.contains("création préparée"),
                "{nom} : {e}"
            );
        }
        drop(j);
        store
            .repermuter_par_hilbert(6, 32)
            .expect("après la fin de publier, le remap doit aboutir");

        // Une arête créée ensuite notifie `edge_created` : l'observateur la reçoit.
        let a = store.create_node(&["T"]);
        let b = store.create_node(&["T"]);
        store.create_edge(a, b, "E");
    }

    #[test]
    fn l_activite_suit_la_vie_de_la_preparation() {
        let (_td, _chemin, store) = base();
        assert_eq!(store.coordination.activites(), 0);
        let a = store
            .preparer_creation_anonyme(&["T"], &ecritures(), ModePublication::Strict)
            .unwrap();
        assert_eq!(store.coordination.activites(), 1);
        drop(a); // Drop : abandon au mieux, activité libérée.
        assert_eq!(store.coordination.activites(), 0);
        let b = store
            .preparer_creation_anonyme(&["T"], &ecritures(), ModePublication::Strict)
            .unwrap();
        b.publier().expect("publier");
        assert_eq!(store.coordination.activites(), 0);
        // Un refus de validation ne laisse aucune activité.
        let _ = store
            .preparer_creation_anonyme(&["T"], &[], ModePublication::Strict)
            .expect_err("vide");
        assert_eq!(store.coordination.activites(), 0);
    }

    // ── T10 : index CHAUFFÉS, fiables, nourris ET servis (champs privés) ──

    #[test]
    fn t10_index_chauffes_fiables_nourris_et_utilises() {
        let (_td, _chemin, store) = base();
        store.declarer_index_ordonne("i");
        let ancien = store.create_node(&["Old"]);
        store.set_node_property(ancien, "i", Value::Int64(1));
        store.set_node_property(ancien, "s", Value::String("bonjour ancien".into()));

        // Chauffer : une requête de plage et une requête de sous-chaîne.
        let plage = |s: &SubstrateStore| {
            s.find_nodes_in_range(
                "i",
                Some(&Value::Int64(0)),
                Some(&Value::Int64(100)),
                true,
                true,
            )
        };
        assert_eq!(plage(&store), vec![ancien]);
        // Les trigrammes se construisent à la DEUXIÈME demande (`trigrammes_des_la`
        // vaut 2) : la première balaie et rend `None` PAR CONSTRUCTION. On chauffe avec
        // les deux, puis on EXIGE la réponse de l'index et son contenu exact.
        let _balayage = store.find_nodes_by_property_contains("s", "bonjour");
        let chaud = store
            .find_nodes_by_property_contains("s", "bonjour")
            .expect("la 2e requête doit être servie par l'index de trigrammes");
        assert_eq!(chaud, vec![ancien], "contenu exact de l'index chauffé");

        let pk = store
            .prop_keys
            .read()
            .lookup("i")
            .expect("clé `i` internée");
        let affirme_chauffes = |quand: &str| {
            assert_eq!(
                store.assurer_index_ordonne("i"),
                Some(pk),
                "{quand} : l'index ordonné ne peut pas répondre (balayage)"
            );
            assert!(
                store.ordonne_complet_en_memoire.contains_key(&pk),
                "{quand} : l'index ordonné n'est pas complet en mémoire"
            );
            assert!(
                !store.ordonne_deborde.contains_key(&pk),
                "{quand} : l'index ordonné est marqué débordé"
            );
            assert!(
                store.trigrammes_construits.contains_key("s"),
                "{quand} : l'index de trigrammes n'est pas construit"
            );
        };
        affirme_chauffes("avant la publication");
        let avant = store.tampon_ordonne.lock().get(&pk).map_or(0, Vec::len);

        let prep = store
            .preparer_creation_anonyme(&["T"], &ecritures(), ModePublication::Strict)
            .unwrap();
        let cible = prep.cible();
        prep.publier().expect("publier");

        // Toujours chauffés et fiables : la publication ne les a ni invalidés ni
        // contournés ; elle les a NOURRIS (une entrée ordonnée pour la cible).
        affirme_chauffes("après la publication");
        let apres = store.tampon_ordonne.lock().get(&pk).map_or(0, Vec::len);
        assert_eq!(apres, avant + 1, "l'index ordonné n'a pas été nourri");
        // Et SERVIS : les deux index répondent, avec la cible, sans reconstruction.
        let mut p = plage(&store);
        p.sort_by_key(|n| n.0);
        assert_eq!(p, vec![ancien, cible]);
        let mut t = store
            .find_nodes_by_property_contains("s", "bonjour")
            .expect("trigrammes");
        t.sort_by_key(|n| n.0);
        assert_eq!(t, vec![ancien, cible]);
    }
}

/// Gardes de cohérence internes : exercées directement, sur l'état privé de la préparation.
/// L'API publique consomme `self` et ne peut pas atteindre ces branches ; elles restent
/// des refus défensifs, et chaque test vérifie qu'elles refusent pour la bonne raison.
#[cfg(test)]
mod gardes_internes {
    use super::*;
    use crate::wal::WalPayload;
    use obrain_common::types::Value;

    fn store_et_preparation(td: &tempfile::TempDir) -> SubstrateStore {
        let store = SubstrateStore::create(td.path().join("base")).unwrap();
        for i in 0..3_i64 {
            let n = store.create_node(&["G"]);
            store.set_node_property(n, "n", Value::Int64(i));
        }
        store
    }

    #[test]
    fn abandonner_refuse_une_preparation_deja_close() {
        let td = tempfile::tempdir().unwrap();
        let store = store_et_preparation(&td);
        let mut prep = store
            .preparer_creation_anonyme(&["G"], &[("i", Value::Int64(1))], ModePublication::Strict)
            .unwrap();
        prep.etat = Etat::Close;
        let erreur = prep
            .abandonner()
            .expect_err("une préparation close ne s'abandonne pas");
        assert!(
            erreur.to_string().contains("déjà engagée ou close"),
            "{erreur}"
        );
    }

    #[test]
    fn publier_refuse_une_preparation_d_un_autre_store() {
        let td = tempfile::tempdir().unwrap();
        let store = store_et_preparation(&td);
        let mut prep = store
            .preparer_creation_anonyme(&["G"], &[("i", Value::Int64(1))], ModePublication::Strict)
            .unwrap();
        prep.incarnation = prep.incarnation.wrapping_add(1);
        let echec = prep
            .publier()
            .expect_err("une préparation d'un autre store est refusée");
        assert!(
            !echec.est_incertain(),
            "refus avant toute écriture : {echec:?}"
        );
        assert!(
            echec.erreur().to_string().contains("d'un autre store"),
            "{echec:?}"
        );
    }

    #[test]
    fn publier_refuse_un_domaine_persistant_absent() {
        let td = tempfile::tempdir().unwrap();
        let store = store_et_preparation(&td);
        let prep = store
            .preparer_creation_anonyme(&["G"], &[("i", Value::Int64(1))], ModePublication::Strict)
            .unwrap();
        // Une base héritée n'a pas d'identité de domaine : le cache d'un store ouvert ne
        // prouve rien, la publication est refusée AVANT toute écriture.
        std::fs::remove_file(
            td.path()
                .join("base")
                .join(crate::domaine_id::FICHIER_DOMAINE_ID),
        )
        .expect("le domaine.id d'une base fraîche existe");
        let echec = prep
            .publier()
            .expect_err("sans domaine persistant, la publication est refusée");
        assert!(!echec.est_incertain(), "refus avant écriture : {echec:?}");
        assert!(
            echec
                .erreur()
                .to_string()
                .contains("domaine persistant absent"),
            "{echec:?}"
        );
    }

    #[test]
    fn publier_refuse_un_domaine_id_corrompu() {
        let td = tempfile::tempdir().unwrap();
        let store = store_et_preparation(&td);
        let prep = store
            .preparer_creation_anonyme(&["G"], &[("i", Value::Int64(1))], ModePublication::Strict)
            .unwrap();
        // Un `domaine.id` de longueur inattendue est un refus explicite, jamais une
        // régénération : la publication échoue AVANT toute écriture.
        std::fs::write(
            td.path()
                .join("base")
                .join(crate::domaine_id::FICHIER_DOMAINE_ID),
            b"xyz",
        )
        .unwrap();
        let echec = prep
            .publier()
            .expect_err("un domaine.id corrompu refuse la publication");
        assert!(!echec.est_incertain(), "refus avant écriture : {echec:?}");
    }

    #[test]
    fn publier_refuse_quand_le_verrou_de_domaine_est_inouvrable() {
        let td = tempfile::tempdir().unwrap();
        let store = store_et_preparation(&td);
        let prep = store
            .preparer_creation_anonyme(&["G"], &[("i", Value::Int64(1))], ModePublication::Strict)
            .unwrap();
        // Le fichier de verrou est remplacé par un RÉPERTOIRE : l'ouvrir échoue.
        let verrou = td
            .path()
            .join("base")
            .join(crate::domaine_id::FICHIER_DOMAINE_VERROU);
        let _ = std::fs::remove_file(&verrou);
        std::fs::create_dir(&verrou).unwrap();
        let echec = prep
            .publier()
            .expect_err("un verrou de domaine inouvrable refuse la publication");
        assert!(!echec.est_incertain(), "refus avant écriture : {echec:?}");
    }

    #[test]
    fn verifier_slot_refuse_un_remap_different_de_la_preparation() {
        let td = tempfile::tempdir().unwrap();
        let store = store_et_preparation(&td);
        let prep = store
            .preparer_creation_anonyme(&["G"], &[("i", Value::Int64(1))], ModePublication::Strict)
            .unwrap();
        // Le writer n'a publié aucune permutation : `None`. Un remap différent est refusé.
        let autre: Remap = Some(Arc::new(vec![0_u32]));
        let erreur = verifier_slot_propre(&store, prep.slot, prep.etiquettes, &autre, &[0])
            .expect_err("un remap différent de celui de la préparation est refusé");
        assert!(erreur.to_string().contains("invariant violé"), "{erreur}");
    }

    #[test]
    fn verifier_slot_refuse_un_bitset_d_etiquettes_different() {
        let td = tempfile::tempdir().unwrap();
        let store = store_et_preparation(&td);
        let prep = store
            .preparer_creation_anonyme(&["G"], &[("i", Value::Int64(1))], ModePublication::Strict)
            .unwrap();
        let autres = Etiquettes {
            bits: prep.etiquettes.bits ^ 1,
            ..prep.etiquettes
        };
        let erreur = verifier_slot_propre(&store, prep.slot, autres, &prep.remap, &[0])
            .expect_err("un slot dont les étiquettes ne sont pas les nôtres est refusé");
        assert!(
            erreur.to_string().contains("n'est plus la naissance"),
            "{erreur}"
        );
    }

    #[test]
    fn verifier_slot_refuse_un_slot_hors_des_enregistrements() {
        let td = tempfile::tempdir().unwrap();
        let store = store_et_preparation(&td);
        let prep = store
            .preparer_creation_anonyme(&["G"], &[("i", Value::Int64(1))], ModePublication::Strict)
            .unwrap();
        // Un slot bien au-delà de la fin : aucun record, rien n'est touché.
        let erreur = verifier_slot_propre(&store, 9_000_000, prep.etiquettes, &prep.remap, &[0])
            .expect_err("un slot sans record est refusé");
        assert!(erreur.to_string().contains("record absent"), "{erreur}");
    }

    #[test]
    fn repermuter_refuse_une_declaration_non_scellee_sans_creation_en_vol() {
        let td = tempfile::tempdir().unwrap();
        let store = store_et_preparation(&td);
        // Une déclaration de transaction restée ouverte, sans `CreationPreparee` vivante :
        // l'activité est nulle, donc c'est la garde de déclaration non scellée qui refuse.
        store
            .writer
            .append_payload(WalPayload::TxNoeudEnAttente {
                tx: 999,
                node_id: 7,
            })
            .unwrap();
        let erreur = store
            .repermuter_par_hilbert(6, 32)
            .expect_err("une déclaration non scellée interdit le remap");
        assert!(
            erreur
                .to_string()
                .contains("transaction en vol non scellée"),
            "{erreur}"
        );
    }

    /// Une panne pendant la préparation nettoie le slot déclaré et rend l'erreur d'origine :
    /// `ensure_room` des enregistrements de nœuds échoue à la déclaration du slot.
    #[test]
    fn preparer_nettoie_et_rend_l_erreur_quand_la_declaration_du_slot_echoue() {
        let td = tempfile::tempdir().unwrap();
        let store = store_et_preparation(&td);
        crate::writer::armer_echec_ensure_room("substrate.nodes", 0);
        let resultat = store.preparer_creation_anonyme(
            &["G"],
            &[("i", Value::Int64(1))],
            ModePublication::Strict,
        );
        assert!(
            crate::writer::echec_ensure_room_a_tire(),
            "l'injection n'a pas tiré : le test ne prouverait rien"
        );
        let erreur = resultat.expect_err("la préparation doit échouer");
        assert!(
            !erreur.to_string().is_empty(),
            "l'erreur d'origine est rendue"
        );
        assert_eq!(
            store.nodes_by_label("G").len(),
            3,
            "seuls les 3 nœuds de la fixture sont visibles : aucune naissance"
        );
        // Le slot déclaré a été nettoyé : un remap n'est plus refusé pour une déclaration en vol.
        store
            .repermuter_par_hilbert(6, 32)
            .expect("aucune déclaration ne doit rester en vol après le nettoyage");
    }

    /// Un store en mémoire ne prépare pas de création durable : refus avant toute allocation.
    #[test]
    fn preparer_refuse_un_store_en_memoire() {
        let store = SubstrateStore::open_memory().unwrap();
        let erreur = store
            .preparer_creation_anonyme(&["G"], &[("i", Value::Int64(1))], ModePublication::Strict)
            .expect_err("un store en mémoire ne prépare pas de création durable");
        assert!(!erreur.to_string().is_empty(), "{erreur}");
    }
}
