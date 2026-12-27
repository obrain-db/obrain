//! ── L'INDEX VECTORIEL SURVIT AU PROCESSUS (O-VEC C3) ────────────────────────
//!
//! Jusqu'ici, `create_vector_index` bâtissait le cascade L0/L1/L2 **en RAM par
//! processus** (`substrate_vector_indexes`) ; une base rouverte le rebâtissait
//! à la première recherche (`ouvrir_index_vectoriel`), par un balayage complet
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
//! À la réouverture, les nœuds écrits depuis cette empreinte sont relus un par un
//! (`SubstrateStore::noeuds_ecrits_depuis`). Si on ne les connaît pas tous, ou si les places ont
//! été permutées : reconstruction depuis la colonne, puis réécriture.
//!
//! ── QUAND ON PERSISTE ──────────────────────────────────────────────────────
//! À la création (`create_vector_index`) et à la FERMETURE, après le flush, à l'état exact où
//! la base s'arrête : [`super::ObrainDB::repersister_les_index`]. Un index que rien n'a changé
//! depuis ses zones n'est que redaté ; il les garde si presque rien n'a changé.
//!
//! Garde : le compteur du store (`nb_ecritures_vectorielles_noeuds`) est égal au compteur
//! miroir du moteur (`ecritures_vectorielles_vues`). Une écriture qui échapperait à
//! l'observateur les rendrait inégaux : les zones sont alors SUPPRIMÉES et la réouverture
//! reconstruit.
//!
//! Reconstruire reste toujours possible et correct : c'est le filet.

#[cfg(feature = "vector-index")]
use std::sync::Arc;

#[cfg(feature = "vector-index")]
use obrain_common::types::{EdgeId, NodeId, PropertyKey, Value};
#[cfg(feature = "vector-index")]
use obrain_substrate::retrieval::EmpreinteStore;
#[cfg(feature = "vector-index")]
use obrain_substrate::{SubstrateFile, SubstrateTieredIndex, VectorIndex as _};

#[cfg(feature = "vector-index")]
use super::constructions::Constructions;
#[cfg(feature = "vector-index")]
use super::index_gardes::{Empreinte, ce_qui_manque, journal_sur_le_disque, peu_de_choses};

/// Ce que portent les zones d'un index tenu en mémoire.
#[cfg(feature = "vector-index")]
#[derive(Clone, Copy)]
pub(super) struct ZonesVectorielles {
    /// [`SubstrateTieredIndex::revision`] de ce qu'elles contiennent.
    revision: u64,
    empreinte: EmpreinteStore,
}

impl super::ObrainDB {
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
        empreinte: Empreinte,
    ) {
        let Some(ref sub) = self.substrate_store else {
            return;
        };
        if self.config.path.is_none() {
            return; // base en mémoire : rien à persister, et c'est honnête
        }
        journal_sur_le_disque(sub);
        let cle = crate::database::cle_index::cle_index(label, property);
        // Avant d'écrire : ce qui change pendant ce temps refera écrire l'index.
        let zones = ZonesVectorielles {
            revision: index.revision(),
            empreinte: en_zones(empreinte),
        };
        match sub.avec_substrate(|s| index.persister_nomme(s, label, property, zones.empreinte)) {
            Ok(()) => {
                self.index_vectoriel_zones.write().insert(cle, zones);
                self.index_vectoriel_persistes
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            Err(e) => {
                tracing::warn!(
                    erreur = %e, label, property,
                    "index vectoriel NON persiste — il sera reconstruit a la prochaine ouverture"
                );
                self.index_vectoriel_zones.write().remove(&cle);
            }
        }
    }

    /// Charge un index persisté (epoch de remap, CRC, projection), relit les nœuds écrits
    /// depuis lui, et l'installe. `false` ⇒ reconstruire.
    #[cfg(feature = "vector-index")]
    pub(super) fn charger_index_vectoriel(
        &self,
        label: &str,
        property: &str,
        dim_native: usize,
    ) -> bool {
        let (Some(sub), Some(_)) = (&self.substrate_store, &self.config.path) else {
            return false;
        };
        let cle = crate::database::cle_index::cle_index(label, property);
        let _tour = self.constructions_vectorielles.tour();
        if self.substrate_vector_indexes.read().contains_key(&cle) {
            return true; // une autre recherche l'attendait aussi
        }
        // Avant de chercher ce qui manque : ce qui s'écrit ensuite est retenu.
        let construction = self.constructions_vectorielles.commencer(&cle);
        let nommee = |s: &SubstrateFile| SubstrateTieredIndex::empreinte_nommee(s, label, property);
        let Some(porte) = sub.avec_substrate(nommee) else {
            return false;
        };
        let Some(a_relire) = ce_qui_manque(sub, label, de_zones(porte)) else {
            return false;
        };
        let charge = match sub.avec_substrate(|s| {
            SubstrateTieredIndex::charger_nomme(s, label, property, dim_native, porte)
        }) {
            Ok(Some(i)) => Arc::new(i),
            Ok(None) => return false,
            Err(e) => {
                tracing::info!(
                    erreur = %e, label, property,
                    "zones d'index vectoriel illisibles — reconstruction"
                );
                return false;
            }
        };
        // Le rerank exact relit les vecteurs natifs dans la colonne (C4).
        charge.definir_source_native(self.source_native_vectorielle(property));
        self.index_vectoriel_zones.write().insert(
            cle.clone(),
            ZonesVectorielles {
                revision: charge.revision(),
                empreinte: porte,
            },
        );
        let relire_tous = |noeuds: &mut dyn Iterator<Item = NodeId>| {
            for noeud in noeuds {
                let dedans = (dim_native, &*charge);
                relire(
                    &self.constructions_vectorielles,
                    sub,
                    dedans,
                    noeud,
                    (label, property),
                );
            }
        };
        relire_tous(&mut a_relire.into_iter());
        (self.substrate_vector_indexes.write()).insert(cle, (dim_native, Arc::clone(&charge)));
        while let Some(ecrits) = construction.prendre() {
            relire_tous(&mut ecrits.into_iter());
        }
        self.index_vectoriel_charges
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        tracing::info!(
            label,
            property,
            vecteurs = charge.len(),
            "index vectoriel CHARGE depuis ses zones (pas de reconstruction)"
        );
        true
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
        self.index_vectoriel_zones
            .write()
            .remove(&crate::database::cle_index::cle_index(label, property));
    }

    /// La part de [`Self::repersister_les_index`] qui touche les index vectoriels.
    #[cfg(feature = "vector-index")]
    pub(super) fn repersister_index_vectoriels(&self, empreinte: Empreinte) {
        let Some(ref sub) = self.substrate_store else {
            return;
        };
        let entrees: Vec<(String, Arc<SubstrateTieredIndex>)> = self
            .substrate_vector_indexes
            .read()
            .iter()
            .map(|(cle, (_, idx))| (cle.clone(), Arc::clone(idx)))
            .collect();
        let ecritures_store = sub.nb_ecritures_vectorielles_noeuds();
        let ecritures_vues = self
            .ecritures_vectorielles_vues
            .load(std::sync::atomic::Ordering::Acquire);
        for (cle, idx) in entrees {
            let Some((label, property)) = super::cle_index::lire_cle(&cle) else {
                continue;
            };
            let label = label.as_ref();
            if ecritures_store != ecritures_vues {
                tracing::info!(
                    label,
                    property,
                    ecritures_store,
                    ecritures_vues,
                    "index vectoriel non persiste a la fermeture : des ecritures lui ont echappe"
                );
                self.supprimer_zones_index_vectoriel(label, property);
            } else if !self.redater_index_vectoriel(&cle, &idx, empreinte) {
                self.persister_index_vectoriel(label, property, &idx, empreinte);
            }
        }
    }

    /// Redate les zones d'un index si elles contiennent ce qu'il contient, ou les laisse
    /// ([`peu_de_choses`]). `false` : il est à écrire en entier.
    #[cfg(feature = "vector-index")]
    fn redater_index_vectoriel(
        &self,
        cle: &str,
        index: &SubstrateTieredIndex,
        empreinte: Empreinte,
    ) -> bool {
        let mut toutes = self.index_vectoriel_zones.write();
        let (Some(zones), Some((label, property)), Some(sub)) = (
            toutes.get_mut(cle),
            super::cle_index::lire_cle(cle),
            &self.substrate_store,
        ) else {
            return false;
        };
        if peu_de_choses(
            (de_zones(zones.empreinte), zones.revision),
            (empreinte, index.revision()),
        ) {
            return true;
        }
        if zones.revision != index.revision() {
            return false;
        }
        let a = en_zones(empreinte);
        let redatees = sub.avec_substrate(|s| {
            SubstrateTieredIndex::redater_nomme(s, &label, property, zones.empreinte, a)
        });
        let redatees = redatees.unwrap_or(false);
        if redatees {
            zones.empreinte = a;
        }
        redatees
    }

    /// `true` si la base est ouverte en écriture PARTAGÉE
    /// (`open_shared_write`) : d'autres processus peuvent y écrire.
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

/// L'empreinte, telle que les zones la portent.
#[cfg(feature = "vector-index")]
fn en_zones((fin_du_journal, noeuds_vivants): Empreinte) -> EmpreinteStore {
    EmpreinteStore {
        fin_du_journal,
        noeuds_vivants,
    }
}

#[cfg(feature = "vector-index")]
fn de_zones(empreinte: EmpreinteStore) -> Empreinte {
    (empreinte.fin_du_journal, empreinte.noeuds_vivants)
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
