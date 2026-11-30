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
//!    gardes ; puis relâchement EXPLICITE des deux gardes ;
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
//!   nettoyée (`NodeDelete`) si le slot est reconnu comme propre. Si ce nettoyage
//!   échoue, l'erreur le DIT, et la déclaration reste en vol : la borne de
//!   checkpoint reste retenue (`CheckpointDiffere`) jusqu'à son abandon ou au
//!   rejeu.
//! * À partir de `sceller_noeud`, aucun nettoyage automatique : l'état engagé
//!   pourrait être supprimé.
//!
//! ## Identité du slot et repermutation de Hilbert
//!
//! `repermuter_par_hilbert` classe tout slot non vivant comme « tombstoné » et le
//! permute ; sa garde (`require_empty_replay_window`) compare une baseline EN
//! MÉMOIRE qui ignore les déclarations en vol. Une préparation peut donc survivre
//! à un remap, et son slot n'est alors plus le sien. Ce module ne CORRIGE PAS le
//! remap : il détecte le changement (la permutation mémorisée par le writer est
//! comparée par identité de pointeur à celle capturée AVANT l'allocation) et,
//! s'il a eu lieu, ne touche plus au slot — ni publication, ni `NodeDelete`. Le
//! nœud pendant déplacé reste alors en vol (invisible) ; c'est une fuite assumée,
//! pas un effacement d'un autre nœud. La correction de fond est dans la
//! proposition jointe au candidat, pas ici.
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
    /// Aucun `TxCommit` n'a été tenté. Le nettoyage (`NodeDelete`) a été essayé si
    /// le slot était reconnu ; s'il a échoué, l'erreur le dit.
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
    bitset: u64,
    remap: &Remap,
    tetes_admises: &[u64],
) -> SubstrateResult<()> {
    if !meme_remap(remap, &store.writer.derniere_permutation_remap()) {
        return Err(SubstrateError::Internal(
            "une repermutation de slots est intervenue : l'identité du slot n'est plus \
             établie, rien n'est touché"
                .to_string(),
        ));
    }
    let rec = store.writer.read_node(slot)?.ok_or_else(|| {
        SubstrateError::Internal(format!("slot {slot} : record absent, rien n'est touché"))
    })?;
    if rec.flags & crate::record::node_flags::ALLOCATED != 0
        || rec.is_tombstoned()
        || rec.label_bitset != bitset
        || !tetes_admises.contains(&rec.first_prop_off.to_u64())
    {
        return Err(SubstrateError::Internal(format!(
            "slot {slot} : n'est plus la naissance en vol de cette préparation, rien n'est touché"
        )));
    }
    Ok(())
}

/// `NodeDelete` du slot, après vérification d'identité, SANS prendre le verrou de
/// nœud (l'appelant le tient déjà).
fn nettoyer_sous_verrou(
    store: &SubstrateStore,
    slot: u32,
    bitset: u64,
    remap: &Remap,
    tetes_admises: &[u64],
) -> SubstrateResult<()> {
    verifier_slot_propre(store, slot, bitset, remap, tetes_admises)?;
    store.writer.tombstone_node(slot)
}

/// Comme [`nettoyer_sous_verrou`], en prenant le verrou de nœud.
fn nettoyer(
    store: &SubstrateStore,
    slot: u32,
    bitset: u64,
    remap: &Remap,
    tetes_admises: &[u64],
) -> SubstrateResult<()> {
    let _garde = store.verrou_ecriture_noeud(NodeId(u64::from(slot))).lock();
    nettoyer_sous_verrou(store, slot, bitset, remap, tetes_admises)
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
    bitset: u64,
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
        let r = nettoyer(self.store, self.slot, self.bitset, &self.remap, &[0]);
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
            .map_err(EchecCreation::Certain)?;
        // Domaine PERSISTANT relu sous la garde. Son absence est un refus : le
        // cache d'un store ouvert ne prouve rien (il ne voit pas le fork d'un pair).
        let Some(courant) =
            crate::domaine_id::lire(&chemin_domaine).map_err(EchecCreation::Certain)?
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
        if let Err(e) = verifier_slot_propre(s, self.slot, self.bitset, &self.remap, &[0]) {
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
                    nettoyer_sous_verrou(s, self.slot, self.bitset, &self.remap, &tete_admise);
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

        // Cohérence mémoire, SOUS les gardes : compteurs, cache de naissance,
        // marqueurs d'index d'égalité (les entrées sont écrites directement en
        // PropsZone, sans `prop_index_insert`). Le corps de
        // `finaliser_noeud_compteurs`, moins `notify_node_created`.
        s.total_live_nodes.fetch_add(1, Ordering::Relaxed);
        s.incr_label_counts(self.bitset, 1);
        s.incr_first_label_count(self.bitset, 1);
        s.note_naissance_noeud(id);
        s.index_batis_depuis_v2.clear();
        s.egalite_couverte.clear();

        // Un observateur peut résoudre la référence (verrou de nœud non
        // réentrant) : les gardes sont relâchées AVANT tout callback.
        drop(garde_domaine);
        drop(garde_noeud);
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
        let (store, slot, bitset) = (self.store, self.slot, self.bitset);
        let remap = &self.remap;
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            nettoyer(store, slot, bitset, remap, &[0, self.tete_privee])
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

        // Dénominations : internement existant, puis append FALLIBLE de chaque
        // nom. Un doublon est idempotent au rejeu (même id, même nom).
        let bitset = self.intern_labels_to_bitset(labels)?;
        let mut ids_cles: Vec<u16> = Vec::with_capacity(ecritures.len());
        for (cle, _) in ecritures {
            ids_cles.push(self.interner_cle_journalisee(cle)?);
        }
        for l in labels {
            let bit =
                self.labels.read().bit_for(l).ok_or_else(|| {
                    SubstrateError::Internal(format!("{OP} : label {l} non interné"))
                })?;
            self.writer.append_payload(WalPayload::LabelIntern {
                label_id: u16::from(bit),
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
        // « inconnue » (fuite), jamais « propre » à tort.
        let remap: Remap = self.writer.derniere_permutation_remap();

        // Naissance en vol : déclaration + NodeInsertV3 SANS ALLOCATED.
        let id = self.allocate_node_id();
        let slot = id.0 as u32;
        let rec = NodeRecord {
            label_bitset: bitset,
            ..Default::default()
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
            Ok(tete)
        })();
        let tete_privee = match chaine {
            Ok(t) => t,
            Err(e) => {
                let nettoyage = nettoyer(self, slot, bitset, &remap, &[0]);
                return Err(combiner(e, &nettoyage));
            }
        };

        Ok(CreationPreparee {
            store: self,
            incarnation: self.incarnation,
            slot,
            bitset,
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
        })
    }
}

/// Témoins de panne : ils réutilisent les points d'injection `cfg(test)` du crate
/// (aucun nouveau format, aucune énumération publique).
#[cfg(test)]
mod tests {
    use super::*;
    use crate::wal_io::{WalReader, plus_ancienne_declaration_en_vol};
    use obrain_core::graph::GraphStore;
    use std::path::PathBuf;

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
            .err()
            .expect("checkpoint doit être différé");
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
}
