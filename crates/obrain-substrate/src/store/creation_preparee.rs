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
//! ## Séquence et ordre durable
//!
//! Préparation (aucun verrou conservé au retour) :
//! 1. refus AVANT toute allocation : lecture seule, régime d'écriture partagée,
//!    domaine nul, zéro écriture, clé répétée, `Value::Vector` ;
//! 2. dénominations (labels, clés) rendues durables par un append FALLIBLE
//!    (l'internement existant ignore ou journalise sans erreur ces appends) ;
//! 3. slot alloué et déclaré « en vol » (`TxNoeudEnAttente` + `NodeInsertV3`, SANS
//!    `ALLOCATED`) — le chemin de la naissance en vol de #438 ;
//! 4. UNE estampille `(auteur, HLC)` pour tous les effets, entrées
//!    `PropertyEntry::new_stamped` dans une chaîne privée détachée (le cœur de
//!    `preparer_transformation`, avec une tête d'origine nulle).
//!
//! Publication (verrou de nœud + verrou PARTAGÉ de domaine, comme
//! `publier_si_precondition_intacte`) :
//! 1. revalidation : incarnation, domaine PERSISTANT relu sous la garde, slot
//!    toujours pendant et vierge ;
//! 2. `PropsZone::flush` (heap puis props) : le CONTENU de la chaîne est durable
//!    avant tout record qui le désigne ;
//! 3. `Writer::update_node_first_prop_off` : `NodePropHeadUpdate` puis tête mmap ;
//! 4. record relu (une copie antérieure écraserait la tête) puis
//!    `Writer::sceller_noeud` : `TxCommit` + `NodeUpdateV3` dans un seul append.
//!
//! Dans le WAL, la tête précède donc `TxCommit`, qui précède `ALLOCATED`. Un
//! préfixe qui contient `TxCommit` contient la tête, et la tête désigne des pages
//! déjà synchronisées : il ne peut pas rendre un nœud nu.
//!
//! ## Bornes honnêtes
//!
//! * La tête WAL est un POINTEUR. Elle ne restaure ni les pages de propriétés
//!   ni le tas : leur durabilité repose sur le `flush` de l'étape 2, pas sur le
//!   rejeu. Une simulation de préfixe ne prouve pas ce `flush`.
//! * Abandon certain = `Writer::tombstone_node` (`NodeDelete`), reconnu par le
//!   rejeu ET par la borne de checkpoint. `TxAnnulee` ne convient pas : le
//!   rejeu (`transactions_en_vol`) l'ignore.
//! * Les pages d'une préparation abandonnée restent orphelines (même limite que
//!   [`TransformationPrete`]).
//! * Après un append de publication dont l'issue est inconnue, AUCUN nettoyage
//!   automatique : l'état engagé pourrait être supprimé. La préparation passe en
//!   [`EchecCreation::Incertain`] et `Drop` ne touche plus à rien.

use super::*;

/// État de la préparation, lu par `Drop`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Etat {
    /// Rien de la publication n'est journalisé : `Drop` peut abandonner.
    Armee,
    /// Un append de publication a été tenté, ou un abandon a échoué : l'issue
    /// est inconnue, `Drop` ne nettoie JAMAIS.
    Incertaine,
    /// Publiée ou abandonnée : plus rien à faire.
    Close,
}

/// Échec d'une publication. Énumération LOCALE : aucune variante n'est ajoutée à
/// [`SubstrateError`].
#[derive(Debug)]
pub enum EchecCreation {
    /// Aucun record de publication n'a été écrit. La préparation est abandonnée
    /// au mieux (`tombstone_node`) en sortant, SAUF si le slot n'avait pas l'état
    /// attendu : il n'est alors pas touché.
    Certain(SubstrateError),
    /// Un append de publication a été tenté : la tête, le scellement ou les deux
    /// ont pu atteindre le WAL. Rien n'est nettoyé. Résoudre la référence
    /// conservée par l'hôte pour savoir ce qu'il en est.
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

    /// Abandon EXPLICITE et faillible. `Ok` : `NodeDelete` journalisé et slot
    /// tombstoné ; le rejeu comme la borne de checkpoint le reconnaissent. `Err` :
    /// l'issue de l'append est inconnue, la préparation passe en incertain et
    /// `Drop` ne retentera rien.
    ///
    /// # Errors
    /// Rend l'erreur d'append du WAL.
    pub fn abandonner(mut self) -> SubstrateResult<()> {
        if self.etat != Etat::Armee {
            return Err(SubstrateError::Internal(
                "abandonner : préparation déjà engagée ou close".to_string(),
            ));
        }
        match self.store.writer.tombstone_node(self.slot) {
            Ok(()) => {
                self.etat = Etat::Close;
                Ok(())
            }
            Err(e) => {
                self.etat = Etat::Incertaine;
                Err(e)
            }
        }
    }

    /// Publie : la cible devient vivante, complète et estampillée, ou rien
    /// n'est publié. Consomme la préparation. Voir la documentation du module pour
    /// l'ordre durable.
    ///
    /// # Errors
    /// [`EchecCreation::Certain`] si rien de la publication n'est journalisé,
    /// [`EchecCreation::Incertain`] dès qu'un append de publication a été tenté.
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
        let _un_ecrivain = s.verrou_ecriture_noeud(id).lock();
        let (est_memoire, chemin_domaine) = {
            let sub = s.substrate.lock();
            (sub.is_memory(), sub.path().to_path_buf())
        };
        let _verrou_partage: Option<Box<dyn crate::es::FichierVerrou>> =
            if self.domaine != 0 && !est_memoire {
                Some(
                    crate::domaine_id::verrouiller_domaine_partage(&chemin_domaine)
                        .map_err(EchecCreation::Certain)?,
                )
            } else {
                None
            };
        // Relecture du domaine PERSISTANT, sous la garde : le cache d'un store
        // ouvert ne voit pas le fork d'un pair.
        let courant = if est_memoire {
            s.domaine_id()
        } else {
            match crate::domaine_id::lire(&chemin_domaine).map_err(EchecCreation::Certain)? {
                Some(d) => d,
                None => s.domaine_id(),
            }
        };
        if courant != self.domaine {
            return Err(EchecCreation::Certain(SubstrateError::DomaineForke {
                prepare_sous: self.domaine,
                courant,
            }));
        }
        // Le slot est-il encore PENDANT, propre à cette préparation et vierge ?
        let rec = s
            .writer
            .read_node(self.slot)
            .map_err(EchecCreation::Certain)?
            .ok_or_else(|| {
                EchecCreation::Certain(SubstrateError::Internal(
                    "publier : record du slot absent".to_string(),
                ))
            })?;
        if rec.flags & crate::record::node_flags::ALLOCATED != 0
            || rec.is_tombstoned()
            || rec.label_bitset != self.bitset
            || rec.first_prop_off.to_u64() != 0
        {
            // État du slot INCONNU de cette préparation : ne jamais le tombstoner
            // au Drop (ce pourrait être un nœud vivant). Rien n'est journalisé.
            self.etat = Etat::Incertaine;
            return Err(EchecCreation::Certain(SubstrateError::Internal(
                "publier : le slot n'est plus la naissance en vol de cette préparation".to_string(),
            )));
        }
        // Contenu durable AVANT le record qui le désigne : heap puis props.
        pz_lock.read().flush().map_err(EchecCreation::Certain)?;

        // ── À PARTIR D'ICI un append de publication est tenté : issue possiblement
        // inconnue, plus aucun nettoyage automatique. ──
        self.etat = Etat::Incertaine;
        s.writer
            .update_node_first_prop_off(self.slot, crate::record::U48::from_u64(self.tete_privee))
            .map_err(EchecCreation::Incertain)?;
        // Relire : `NodeUpdateV3` ne porte pas `first_prop_off`, et une copie
        // antérieure à la tête l'écraserait au scellement.
        let rec = s
            .writer
            .read_node(self.slot)
            .map_err(EchecCreation::Incertain)?
            .ok_or_else(|| {
                EchecCreation::Incertain(SubstrateError::Internal(
                    "publier : record du slot absent après la tête".to_string(),
                ))
            })?;
        if rec.first_prop_off.to_u64() != self.tete_privee {
            return Err(EchecCreation::Incertain(SubstrateError::Internal(
                "publier : la tête n'a pas atteint le record (slot non matérialisé)".to_string(),
            )));
        }
        s.writer
            .sceller_noeud(self.slot, SubstrateStore::tx_creation_auto(id), rec)
            .map_err(EchecCreation::Incertain)?;
        self.etat = Etat::Close;

        // Après le scellement seulement : compteurs, index, observateurs.
        s.finaliser_noeud_compteurs(id, self.bitset);
        // Les entrées sont écrites directement en PropsZone, sans
        // `prop_index_insert` : l'index d'égalité ne borne plus les porteurs.
        s.index_batis_depuis_v2.clear();
        s.egalite_couverte.clear();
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
        // Best effort, jamais de panique. Si l'append échoue, la déclaration reste
        // en vol : le rejeu écarte le nœud (jamais vivant), mais la borne de
        // checkpoint reste retenue à cette déclaration.
        let store = self.store;
        let slot = self.slot;
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            store.writer.tombstone_node(slot)
        }));
        match r {
            Ok(Ok(())) => {}
            Ok(Err(e)) => tracing::warn!(slot, error = %e,
                "création préparée non abandonnée au Drop : déclaration laissée en vol"),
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
    /// Lecture seule, régime d'écriture partagée, domaine nul, aucune écriture,
    /// clé répétée, `Value::Vector`, dépassement de registre, ou échec d'écriture
    /// d'un record. Tous les refus de validation précèdent l'allocation du slot.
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
        if domaine == 0 {
            return Err(SubstrateError::Internal(format!(
                "{OP} : domaine non valide (0) : la référence ne serait pas attribuable"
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
            // Issue de la déclaration inconnue : un NodeDelete est sûr dans les
            // deux cas (le rejeu retire la déclaration et tombstone le slot).
            let _ = self.writer.tombstone_node(slot);
            return Err(e);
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
                let _ = self.writer.tombstone_node(slot);
                return Err(e);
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
            mode,
            etat: Etat::Armee,
        })
    }
}
