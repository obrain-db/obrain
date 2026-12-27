//! ── L'INDEX VECTORIEL SURVIT AU PROCESSUS (O-VEC C3) ────────────────────────
//!
//! Jusqu'ici, `create_vector_index` bâtissait le cascade L0/L1/L2 **en RAM par
//! processus** (`substrate_vector_indexes`) ; une base rouverte le rebâtissait
//! à la première recherche (`rebatir_index_declare`), par un balayage complet
//! du label et une reprojection de chaque vecteur — O(N) payé par chaque
//! ouverture, prohibitif au million.
//!
//! ── CE QUI EST PERSISTÉ ────────────────────────────────────────────────────
//! Les trois paliers et la projection apprise de chaque index, dans des zones
//! NOMMÉES par (label, propriété) :
//! `substrate.tier{0,1,2}.<label>.<prop>` et `substrate.vecproj.<label>.<prop>`
//! (`SubstrateTieredIndex::persister_nomme`). Chaque palier porte une
//! **empreinte** du store (offset du WAL + nœuds vivants) et l'epoch de
//! repermutation des slots.
//!
//! ── CE QUI DÉCIDE DE LA VALIDITÉ ───────────────────────────────────────────
//! À la réouverture, l'index n'est chargé que si son empreinte décrit encore
//! le store (`SubstrateTieredIndex::charger_nomme`). L'empreinte est
//! conservatrice : toute mutation la change — y compris une écriture de
//! vecteur, grâce au marqueur WAL `VecColumnWrite` (sans lui, réécrire le
//! vecteur d'un nœud existant ne déplaçait pas l'offset et validait un index
//! périmé). Sinon : reconstruction depuis la colonne, puis réécriture.
//!
//! ── QUAND ON PERSISTE ──────────────────────────────────────────────────────
//! À la création (`create_vector_index`) et à la FERMETURE, après le flush,
//! à l'état exact où la base s'arrête. À la fermeture, un index n'est
//! réécrit que s'il a VU chaque écriture de vecteur :
//!
//! * base en écriture exclusive : le compteur du store
//!   (`nb_ecritures_vectorielles_noeuds`, incrémenté à chaque écriture routée
//!   vers une colonne) est égal au compteur miroir du moteur
//!   (`ecritures_vectorielles_vues`, incrémenté par chaque chemin d'API qui
//!   entretient les index). Une écriture qui échappe à l'observateur
//!   rend les compteurs inégaux ⇒ les zones sont SUPPRIMÉES
//!   et la réouverture reconstruit — le comportement d'avant, jamais un index
//!   périmé ;
//! * base en écriture PARTAGÉE : un pair a pu écrire sans que ce processus le
//!   voie ; règle des index texte — l'offset du WAL doit être inchangé depuis
//!   la dernière synchronisation de l'index.
//!
//! Reconstruire reste toujours possible et correct : c'est le filet.

#[cfg(feature = "vector-index")]
use std::sync::Arc;

#[cfg(feature = "vector-index")]
use obrain_common::types::{EdgeId, NodeId, PropertyKey, Value};
#[cfg(feature = "vector-index")]
use obrain_substrate::retrieval::EmpreinteStore;
#[cfg(feature = "vector-index")]
use obrain_substrate::{SubstrateTieredIndex, VectorIndex as _};

#[cfg(feature = "vector-index")]
use super::constructions::Constructions;

/// Ce que le store était quand un index l'a lu. Voir [`super::ObrainDB::date_du_store`].
#[cfg(feature = "vector-index")]
#[derive(Clone, Copy)]
pub(super) struct DateDuStore {
    empreinte: EmpreinteStore,
    temoin: u64,
}

impl super::ObrainDB {
    /// Porte le WAL au disque avant d'y écrire un index daté de sa fin. Une coupure de courant
    /// en jetterait sinon la queue, et d'autres écritures reprendraient sa numérotation sous un
    /// index qui, lui, est resté.
    #[cfg(any(feature = "vector-index", feature = "text-index"))]
    pub(super) fn journal_sur_le_disque(&self) {
        if let Some(ref store) = self.substrate_store
            && let Err(e) = store.writer().fsync_wal()
        {
            tracing::warn!(erreur = %e, "WAL non synchronisé avant d'écrire un index");
        }
    }

    /// L'empreinte de l'état du store, la même que celle des index texte : la fin du journal
    /// et le nombre de nœuds vivants. La fin du journal, et non la position dans le fichier du
    /// WAL : un checkpoint le tronque, et la position repasse par celle d'une fermeture
    /// d'avant. L'index de ce temps-là passait alors pour à jour (obrain#684).
    #[cfg(feature = "vector-index")]
    fn empreinte_store_vectorielle(&self) -> EmpreinteStore {
        EmpreinteStore {
            fin_du_journal: (self.substrate_store.as_ref()).map_or(0, |s| s.fin_du_journal()),
            noeuds_vivants: self.data_store().node_ids().len() as u64,
        }
    }

    /// Notre position dans le WAL, et combien de fois les autres processus y ont ajouté :
    /// ce qu'ils écrivent ne bouge pas la première.
    #[cfg(feature = "vector-index")]
    fn temoin_du_wal(&self) -> u64 {
        (self.substrate_store.as_ref()).map_or(0, |s| {
            (s.fin_du_journal()).wrapping_add(s.ajouts_des_pairs() << 40)
        })
    }

    /// L'état du store, à prendre AVANT de lire ce qu'on y range : une écriture survenue entre
    /// les deux fait refuser l'index à la réouverture, au lieu de le faire croire à jour.
    #[cfg(feature = "vector-index")]
    pub(super) fn date_du_store(&self) -> DateDuStore {
        DateDuStore {
            empreinte: self.empreinte_store_vectorielle(),
            temoin: self.temoin_du_wal(),
        }
    }

    /// Persiste un index dans ses zones nommées, estampillé de la date de ce
    /// qu'il contient. Sans effet sur une base en mémoire (rien de durable à
    /// écrire). Un échec est journalisé : l'index sera reconstruit à la
    /// prochaine ouverture, jamais lu faux.
    #[cfg(feature = "vector-index")]
    pub(super) fn persister_index_vectoriel(
        &self,
        label: &str,
        property: &str,
        index: &SubstrateTieredIndex,
        date: DateDuStore,
    ) {
        let Some(ref sub) = self.substrate_store else {
            return;
        };
        if self.config.path.is_none() {
            return; // base en mémoire : rien à persister, et c'est honnête
        }
        self.journal_sur_le_disque();
        let cle = crate::database::cle_index::cle_index(label, property);
        match sub.avec_substrate(|s| index.persister_nomme(s, label, property, date.empreinte)) {
            Ok(()) => {
                self.index_vectoriel_empreintes
                    .write()
                    .insert(cle, date.temoin);
                self.index_vectoriel_persistes
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            Err(e) => {
                tracing::warn!(
                    erreur = %e, label, property,
                    "index vectoriel NON persiste — il sera reconstruit a la prochaine ouverture"
                );
                self.index_vectoriel_empreintes.write().remove(&cle);
            }
        }
    }

    /// Charge un index persisté si ses zones décrivent encore le store
    /// (empreinte, epoch de remap, CRC, projection). `None` ⇒ reconstruire.
    #[cfg(feature = "vector-index")]
    pub(super) fn charger_index_vectoriel(
        &self,
        label: &str,
        property: &str,
        dim_native: usize,
    ) -> Option<Arc<SubstrateTieredIndex>> {
        let sub = self.substrate_store.as_ref()?;
        self.config.path.as_ref()?;
        let empreinte = self.empreinte_store_vectorielle();
        let charge = match sub.avec_substrate(|s| {
            SubstrateTieredIndex::charger_nomme(s, label, property, dim_native, empreinte)
        }) {
            Ok(Some(i)) => i,
            Ok(None) => return None,
            Err(e) => {
                tracing::info!(
                    erreur = %e, label, property,
                    "zones d'index vectoriel illisibles — reconstruction"
                );
                return None;
            }
        };
        // Le rerank exact relit les vecteurs natifs dans la colonne (C4).
        charge.definir_source_native(self.source_native_vectorielle(property));
        self.index_vectoriel_empreintes.write().insert(
            crate::database::cle_index::cle_index(label, property),
            self.temoin_du_wal(),
        );
        self.index_vectoriel_charges
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        tracing::info!(
            label,
            property,
            vecteurs = charge.len(),
            "index vectoriel CHARGE depuis ses zones (pas de reconstruction)"
        );
        Some(Arc::new(charge))
    }

    /// Retire les zones persistées d'un index (suppression, ou index jugé
    /// périmé à la fermeture).
    #[cfg(feature = "vector-index")]
    pub(super) fn supprimer_zones_index_vectoriel(&self, label: &str, property: &str) {
        let Some(ref sub) = self.substrate_store else {
            return;
        };
        if let Err(e) =
            sub.avec_substrate(|s| SubstrateTieredIndex::supprimer_nomme(s, label, property))
        {
            tracing::warn!(erreur = %e, label, property, "zones d'index vectoriel non supprimees");
        }
        self.index_vectoriel_empreintes
            .write()
            .remove(&crate::database::cle_index::cle_index(label, property));
    }

    /// À la fermeture, après le flush : réécrit les index qui ont vu chaque
    /// écriture, supprime les zones des autres (voir l'en-tête du module).
    #[cfg(feature = "vector-index")]
    pub(super) fn repersister_index_vectoriels(&self) {
        let Some(ref sub) = self.substrate_store else {
            return;
        };
        if self.config.path.is_none() || self.read_only {
            return;
        }
        let entrees: Vec<(String, Arc<SubstrateTieredIndex>)> = self
            .substrate_vector_indexes
            .read()
            .iter()
            .map(|(cle, (_, idx))| (cle.clone(), Arc::clone(idx)))
            .collect();
        if entrees.is_empty() {
            return;
        }
        let offset_courant = self.temoin_du_wal();
        let ecritures_store = sub.nb_ecritures_vectorielles_noeuds();
        let ecritures_vues = self
            .ecritures_vectorielles_vues
            .load(std::sync::atomic::Ordering::Acquire);
        for (cle, idx) in entrees {
            let Some((label, property)) = super::cle_index::lire_cle(&cle) else {
                continue;
            };
            let label = label.as_ref();
            let a_tout_vu = if self.ecriture_partagee {
                // Un pair a pu écrire : seul un WAL immobile depuis la dernière
                // synchronisation prouve que l'index n'a rien manqué.
                self.index_vectoriel_empreintes
                    .read()
                    .get(&cle)
                    .is_some_and(|o| *o == offset_courant)
            } else {
                ecritures_store == ecritures_vues
            };
            if a_tout_vu {
                self.persister_index_vectoriel(label, property, &idx, self.date_du_store());
            } else {
                tracing::info!(
                    label,
                    property,
                    ecritures_store,
                    ecritures_vues,
                    partage = self.ecriture_partagee,
                    "index vectoriel non persiste a la fermeture : des ecritures lui ont echappe"
                );
                self.supprimer_zones_index_vectoriel(label, property);
            }
        }
    }

    /// `true` si la base est ouverte en écriture PARTAGÉE
    /// (`open_shared_write`) : un pair peut écrire sans que ce processus le
    /// voie, ce qui durcit les règles de persistance des index.
    #[must_use]
    pub fn est_en_ecriture_partagee(&self) -> bool {
        self.ecriture_partagee
    }

    /// Nombre d'index vectoriels CHARGÉS depuis leurs zones (sans
    /// reconstruction) depuis l'ouverture.
    #[must_use]
    pub fn nb_index_vectoriel_charges(&self) -> usize {
        self.index_vectoriel_charges
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Nombre d'index vectoriels RECONSTRUITS depuis la colonne (déclaration
    /// présente, zones absentes ou périmées) depuis l'ouverture.
    #[must_use]
    pub fn nb_index_vectoriel_reconstruits(&self) -> usize {
        self.index_vectoriel_reconstruits
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Nombre de persistances d'index vectoriel réussies depuis l'ouverture.
    #[must_use]
    pub fn nb_index_vectoriel_persistes(&self) -> usize {
        self.index_vectoriel_persistes
            .load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// ── L'OBSERVATEUR D'INDEX VECTORIELS (T5) ───────────────────────────────────
///
/// Installé sur le store à l'ouverture (`add_mutation_observer`). Le store le
/// prévient depuis ses points UNIQUES d'écriture, donc TOUS les chemins — API Rust, GQL `SET` /
/// `CREATE` / `MERGE` — entretiennent les index, sans crochet dans les opérateurs.
///
/// Il ne détient qu'un `Weak` du store (le store le détient déjà : un `Arc`
/// ferait un cycle) et partage le registre et le compteur du moteur.
///
/// Vecteur ou autre valeur, étiquette posée ou retirée, nœud supprimé ou rendu par une
/// annulation : l'état du nœud se relit, et l'index s'y conforme (obrain#697).
///
/// Le compteur `ecritures_vectorielles_vues` s'incrémente ICI, à chaque
/// écriture vue : il égale donc le compteur du store par construction, et la
/// règle de persistance à la fermeture ne rejette plus que les index qui ont
/// réellement manqué une écriture.
#[cfg(feature = "vector-index")]
pub(super) struct ObservateurIndexVectoriel {
    pub(super) registre: Arc<RegistreVectoriel>,
    pub(super) constructions: Arc<Constructions>,
    pub(super) compteur: Arc<std::sync::atomic::AtomicU64>,
    pub(super) store: std::sync::Weak<obrain_substrate::SubstrateStore>,
}

/// Les index vectoriels d'une base, par `étiquette:propriété`, avec leur dimension native.
#[cfg(feature = "vector-index")]
pub(super) type RegistreVectoriel =
    parking_lot::RwLock<std::collections::HashMap<String, (usize, Arc<SubstrateTieredIndex>)>>;

/// Met l'entrée de `id` au niveau du store : porte-t-il l'étiquette, et un vecteur de la bonne
/// dimension ? Une base peut porter plusieurs modèles sur la même propriété : un embedding d'une
/// autre largeur est ignoré.
#[cfg(feature = "vector-index")]
pub(super) fn relire(
    constructions: &Constructions,
    store: &obrain_substrate::SubstrateStore,
    (dimension, index): (usize, &SubstrateTieredIndex),
    id: NodeId,
    (label, propriete): (&str, &str),
) {
    use obrain_core::graph::traits::GraphStore as _;
    let _entree = constructions.entree(id);
    let porte = store.node_has_label(id, label).unwrap_or(false);
    let valeur = porte.then(|| store.get_node_property(id, &PropertyKey::new(propriete)));
    match valeur.flatten() {
        Some(Value::Vector(v)) if v.len() == dimension => {
            index.mettre_a_jour(id.0 as u32, &v);
        }
        _ => index.delete(id.0 as u32),
    }
}

#[cfg(feature = "vector-index")]
impl ObservateurIndexVectoriel {
    /// `id` a pu changer pour les index dont la clé répond à `concerne`.
    fn rafraichir(&self, id: NodeId, concerne: impl Fn(&str) -> bool) {
        // Un index qui se bâtit retient `id` d'abord : prêt entre-temps, il est au registre.
        self.constructions.retenir(id, &concerne);
        let concernes: Vec<(String, (usize, Arc<SubstrateTieredIndex>))> =
            (self.registre.read().iter())
                .filter(|(cle, _)| concerne(cle))
                .map(|(cle, index)| (cle.clone(), index.clone()))
                .collect();
        if concernes.is_empty() {
            return;
        }
        let Some(store) = self.store.upgrade() else {
            return;
        };
        for (cle, (dimension, index)) in concernes {
            if let Some((label, propriete)) = super::cle_index::lire_cle(&cle) {
                let dedans = (dimension, &*index);
                relire(&self.constructions, &store, dedans, id, (&label, propriete));
            }
        }
    }

    /// Le store compte ce qui passe par ses colonnes de vecteurs ; un compte égal ici dit, à la
    /// fermeture, que les index ont tout vu.
    fn compter(&self) {
        self.compteur
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    }
}

#[cfg(feature = "vector-index")]
impl obrain_substrate::StoreMutationObserver for ObservateurIndexVectoriel {
    fn node_created(&self, _id: NodeId, _epoch: u64) {}

    fn edge_created(&self, _id: EdgeId, _src: NodeId, _dst: NodeId, _epoch: u64) {}

    /// `node_property_set` suit : c'est lui qui met l'index à jour.
    fn vector_written(&self, _id: NodeId, _key: &str, _vector: &[f32]) {
        self.compter();
    }

    fn vector_erased(&self, _id: NodeId, _key: &str) {
        self.compter();
    }

    fn node_property_set(&self, id: NodeId, key: &str) {
        self.rafraichir(id, |cle| super::cle_index::porte_sur(cle, key));
    }

    fn node_property_removed(&self, id: NodeId, key: &str) {
        self.rafraichir(id, |cle| super::cle_index::porte_sur(cle, key));
    }

    fn node_deleted(&self, id: NodeId) {
        self.rafraichir(id, |_| true);
    }

    fn node_revived(&self, id: NodeId) {
        self.rafraichir(id, |_| true);
    }

    fn node_label_added(&self, id: NodeId, label: &str) {
        let prefixe = super::cle_index::cle_index(label, "");
        self.rafraichir(id, |cle| cle.starts_with(&prefixe));
    }

    fn node_label_removed(&self, id: NodeId, label: &str) {
        self.node_label_added(id, label);
    }

    fn node_changed_by_peer(&self, id: NodeId, key: Option<&str>) {
        self.rafraichir(id, |cle| {
            key.is_none_or(|key| super::cle_index::porte_sur(cle, key))
        });
    }

    fn any_node_changed_by_peer(&self) {
        use obrain_core::graph::traits::GraphStore as _;
        let Some(store) = self.store.upgrade() else {
            return;
        };
        // Ce qui se bâtit a pu lire un nœud avant qu'il change.
        let _tour = self.constructions.tour();
        let index: Vec<(String, (usize, Arc<SubstrateTieredIndex>))> = (self.registre.read())
            .iter()
            .map(|(cle, index)| (cle.clone(), index.clone()))
            .collect();
        for (cle, (dimension, index)) in index {
            let Some((label, propriete)) = super::cle_index::lire_cle(&cle) else {
                continue;
            };
            let mut noeuds = store.nodes_by_label(&label);
            noeuds.extend(index.noeuds().into_iter().map(|n| NodeId(u64::from(n))));
            noeuds.sort_unstable();
            noeuds.dedup();
            for id in noeuds {
                let dedans = (dimension, &*index);
                relire(&self.constructions, &store, dedans, id, (&label, propriete));
            }
        }
    }
}
