//! Observateur de mutations substrate → `MutationBus` (câblage cognitif, 2026-11-12).
//!
//! ## Le trou que ce fichier bouche
//!
//! Le moteur cognitif (énergie, synapses, fabric, kernel…) est construit par
//! `with_substrate_store` et `with_config`, et ses listeners sont enregistrés
//! sur un `Scheduler` abonné à un `MutationBus`. Mais **personne ne publiait
//! sur ce bus** : le `post_commit_hook` de `Session` (prévu pour drainer un
//! `InstrumentedStore`) n'avait aucun appelant, et le store substrat n'était
//! jamais enveloppé. Mesuré avant ce correctif : énergie 0, synapses 0 après
//! n'importe quelle mutation GQL par l'API publique, alors qu'un câblage
//! manuel (`InstrumentedStore` + `drain_pending` + `publish`) faisait monter
//! l'énergie et apparaître des synapses — le moteur marchait, le fil manquait.
//!
//! ## Pourquoi un observateur substrat et pas `InstrumentedStore`
//!
//! Depuis T17 le substrat est l'unique backend, et il expose déjà
//! [`StoreMutationObserver`](obrain_substrate::StoreMutationObserver) — le
//! point par lequel passent le CDC (`CdcObserver`) et la persistance des index
//! vectoriels. S'y brancher couvre **toutes** les origines d'écriture (sessions
//! GQL, `graph_store_mut()` direct, import) sans envelopper les 143 méthodes du
//! trait `GraphStoreMut`. La base inscrit cet adaptateur parmi les observateurs
//! de mutations validées. Les écritures transactionnelles attendent leur
//! scellement avant d'alimenter le bus et leurs annulations restent muettes.
//!
//! ## Ce que l'événement porte
//!
//! Des instantanés **minimaux** : identifiants seulement (ni étiquettes ni
//! propriétés). Tous les listeners du moteur (`EnergyListener`,
//! `SynapseListener`, `FabricListener`, `KernelListener`, `CoChangeDetector`)
//! n'extraient que les ids et `src`/`dst` ; hydrater les propriétés à chaque
//! mutation coûterait une lecture par événement sur le plan chaud pour rien.
//!
//! ## Plan chaud jamais bloqué
//!
//! `MutationBus::publish` est un `broadcast::send` : non bloquant, borné par
//! la capacité du canal. Le dispatch aux listeners se fait dans la tâche du
//! `Scheduler` (asynchrone, par lots). Si le scheduler prend du retard au-delà
//! de la capacité, les événements les plus anciens sont **perdus** (`Lagged`),
//! comptés par `Scheduler::events_lost` — jamais une attente côté écrivain.
//!
//! ## Référence faible
//!
//! Même raison que `CdcObserver` : l'observateur est posé sur le store, qui
//! vit aussi longtemps que la base ; tenir le bus en `Arc` fort ne crée pas de
//! cycle ici (le bus ne référence pas le store), mais un `Weak` garantit qu'un
//! store survivant à sa base (handle externe) ne publie pas dans le vide.

use std::sync::{Arc, Weak};

use obrain_common::types::{EdgeId, NodeId};
use obrain_reactive::{EdgeSnapshot, MutationBatch, MutationBus, MutationEvent, NodeSnapshot};
use parking_lot::Mutex;

/// Au-delà de cette taille, le tampon est publié sans attendre le tic.
const TAMPON_MAX: usize = 4096;

/// Adaptateur : `SubstrateStore::StoreMutationObserver` → `MutationBus`.
///
/// Deux modes. **Direct** (`new`) : chaque mutation est un `publish` — un
/// lot d'un événement sur le canal broadcast. **Tamponné** (`tamponne`) :
/// les événements s'accumulent dans un `Vec` sous mutex et partent en un
/// seul `publish_batch` toutes les `periode` (tâche de vidage) ou dès
/// `TAMPON_MAX`. MESURÉ à l'import du graphe PO (855 827 événements en
/// 12 s) : en direct, le canal de 16 384 lots débordait et 42 % (mode
/// `edges`) à 93 % (mode `batch`) des événements étaient perdus ; tamponné,
/// un lot porte des milliers d'événements et la capacité n'est plus la
/// limite.
pub struct CognitiveObserver {
    bus: Weak<MutationBus>,
    /// `None` en mode direct. En mode tamponné, la garde contient `None`
    /// lorsque l'observateur a publié son dernier lot à la fermeture.
    tampon: Option<Mutex<Option<Vec<MutationEvent>>>>,
}

impl CognitiveObserver {
    /// Observateur en mode direct (un `publish` par mutation).
    #[must_use]
    pub fn new(bus: &Arc<MutationBus>) -> Self {
        Self {
            bus: Arc::downgrade(bus),
            tampon: None,
        }
    }

    /// Observateur tamponné, avec sa tâche de vidage périodique sur
    /// `handle`. Sans runtime (`handle = None`), retombe en mode direct :
    /// un tampon que personne ne vide perdrait la queue de chaque import.
    #[cfg(not(target_arch = "wasm32"))]
    #[must_use]
    pub fn tamponne(
        bus: &Arc<MutationBus>,
        handle: Option<tokio::runtime::Handle>,
        periode: std::time::Duration,
    ) -> (Arc<Self>, Option<tokio::task::JoinHandle<()>>) {
        let Some(handle) = handle else {
            return (Arc::new(Self::new(bus)), None);
        };
        let obs = Arc::new(Self {
            bus: Arc::downgrade(bus),
            tampon: Some(Mutex::new(Some(Vec::new()))),
        });
        let pour_tache = Arc::downgrade(&obs);
        let tache = handle.spawn(async move {
            loop {
                tokio::time::sleep(periode).await;
                let Some(obs) = pour_tache.upgrade() else {
                    break;
                };
                obs.vider();
            }
        });
        (obs, Some(tache))
    }

    /// Nombre d'événements en attente dans le tampon (0 en mode direct).
    #[must_use]
    pub fn en_attente(&self) -> usize {
        self.tampon
            .as_ref()
            .map_or(0, |t| t.lock().as_ref().map_or(0, Vec::len))
    }

    /// Publie tout de suite ce que le tampon contient (sans effet en mode
    /// direct). Appelé par la tâche de vidage et par `cognitive_quiesce`.
    pub fn vider(&self) {
        let Some(tampon) = &self.tampon else { return };
        let mut garde = tampon.lock();
        if let Some(evenements) = garde.as_mut() {
            self.publier_lot(std::mem::take(evenements));
        }
    }

    /// Ferme le tampon après avoir publié son dernier lot. Le verrou évite
    /// qu'un vidage périodique publie un lot après le signal d'arrêt.
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn fermer(&self) {
        let Some(tampon) = &self.tampon else { return };
        let mut garde = tampon.lock();
        if let Some(lot) = garde.take() {
            self.publier_lot(lot);
        }
    }

    fn publier_lot(&self, lot: Vec<MutationEvent>) {
        if lot.is_empty() {
            return;
        }
        if let Some(bus) = self.bus.upgrade() {
            // `false` = aucun abonné (moteur sans listener) : chemin zéro coût.
            let _ = bus.publish_batch(MutationBatch::new(lot));
        }
    }

    fn publier(&self, event: MutationEvent) {
        match &self.tampon {
            None => {
                if let Some(bus) = self.bus.upgrade() {
                    let _ = bus.publish(event);
                }
            }
            Some(tampon) => {
                let mut garde = tampon.lock();
                if let Some(evenements) = garde.as_mut() {
                    evenements.push(event);
                    if evenements.len() >= TAMPON_MAX {
                        self.publier_lot(std::mem::take(evenements));
                    }
                }
            }
        }
    }

    fn noeud(id: NodeId) -> NodeSnapshot {
        NodeSnapshot {
            id,
            labels: Default::default(),
            properties: Vec::new(),
        }
    }

    fn arete(id: EdgeId, src: NodeId, dst: NodeId) -> EdgeSnapshot {
        EdgeSnapshot {
            id,
            src,
            dst,
            edge_type: Default::default(),
            properties: Vec::new(),
        }
    }
}

impl std::fmt::Debug for CognitiveObserver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CognitiveObserver")
            .field("bus_vivant", &(self.bus.strong_count() > 0))
            .field("tamponne", &self.tampon.is_some())
            .field("en_attente", &self.en_attente())
            .finish()
    }
}

/// Ce que la cognition écrit ELLE-MÊME ne doit jamais la relancer.
///
/// Les stores cognitifs persistent par des arêtes `SYNAPSE` et des
/// propriétés `_cog_*`, `_kernel_embedding`, `_hilbert_features`,
/// `_st_embedding`… Si ces écritures publiaient des événements, chaque
/// renforcement Hebbien créerait une arête, donc un événement, donc un
/// nouveau renforcement : une boucle sans fin (vue à l'import : la
/// quiescence n'arrivait jamais). Convention retenue : toute propriété dont
/// la clé commence par `_` et toute arête de type `SYNAPSE` (ou commençant
/// par `_`) sont de la maintenance interne, pas une mutation du graphe
/// de l'utilisateur.
fn est_interne_propriete(key: &str) -> bool {
    key.starts_with('_')
}

fn est_interne_arete(edge_type: &str) -> bool {
    edge_type == obrain_cognitive::synapse::SYNAPSE_EDGE_TYPE || edge_type.starts_with('_')
}

impl obrain_substrate::StoreMutationObserver for CognitiveObserver {
    fn node_created(&self, id: NodeId, _epoch: u64) {
        self.publier(MutationEvent::NodeCreated {
            node: Self::noeud(id),
        });
    }

    /// Sans le type, impossible d'écarter les arêtes internes : on attend
    /// `edge_created_typed`, notifié juste après.
    fn edge_created(&self, _id: EdgeId, _src: NodeId, _dst: NodeId, _epoch: u64) {}

    fn edge_created_typed(
        &self,
        id: EdgeId,
        src: NodeId,
        dst: NodeId,
        edge_type: &str,
        _epoch: u64,
    ) {
        if est_interne_arete(edge_type) {
            return;
        }
        self.publier(MutationEvent::EdgeCreated {
            edge: Self::arete(id, src, dst),
        });
    }

    fn node_deleted(&self, id: NodeId) {
        self.publier(MutationEvent::NodeDeleted {
            node: Self::noeud(id),
        });
    }

    fn node_property_set(&self, id: NodeId, key: &str) {
        if est_interne_propriete(key) {
            return;
        }
        self.publier(MutationEvent::NodeUpdated {
            before: Self::noeud(id),
            after: Self::noeud(id),
        });
    }

    fn node_property_removed(&self, id: NodeId, key: &str) {
        if est_interne_propriete(key) {
            return;
        }
        self.publier(MutationEvent::NodeUpdated {
            before: Self::noeud(id),
            after: Self::noeud(id),
        });
    }

    fn edge_deleted(&self, id: EdgeId, src: NodeId, dst: NodeId, edge_type: &str) {
        if est_interne_arete(edge_type) {
            return;
        }
        self.publier(MutationEvent::EdgeDeleted {
            edge: Self::arete(id, src, dst),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn les_ecritures_internes_de_la_cognition_ne_sont_pas_des_mutations() {
        assert!(est_interne_arete("SYNAPSE"));
        assert!(est_interne_arete("_engram"));
        assert!(!est_interne_arete("LINKS_TO"));
        assert!(est_interne_propriete("_cog_energy"));
        assert!(est_interne_propriete("_kernel_embedding"));
        assert!(!est_interne_propriete("name"));
    }

    /// Sans runtime, `tamponne` retombe en mode direct : aucun tampon, aucune
    /// tâche, et chaque mutation part tout de suite sur le bus. C'est le repli
    /// documenté (« un tampon que personne ne vide perdrait la queue »).
    #[test]
    fn sans_runtime_l_observateur_tamponne_retombe_en_mode_direct() {
        use obrain_substrate::StoreMutationObserver as _;

        let bus = Arc::new(MutationBus::with_capacity(16));
        let _abonne = bus.subscribe();
        let (obs, tache) =
            CognitiveObserver::tamponne(&bus, None, std::time::Duration::from_secs(3600));

        assert!(tache.is_none(), "pas de runtime, pas de tâche de vidage");
        assert_eq!(obs.en_attente(), 0, "mode direct : jamais d'attente");
        assert!(format!("{obs:?}").contains("tamponne: false"));

        obs.node_created(NodeId::new(1), 0);
        assert_eq!(obs.en_attente(), 0);
        assert_eq!(
            bus.total_events_published(),
            1,
            "un événement publié sur-le-champ"
        );
        // `vider` n'a rien à faire en mode direct, et ne publie rien de plus.
        obs.vider();
        assert_eq!(bus.total_events_published(), 1);
    }

    /// Le tampon retient ses événements jusqu'au vidage, part tout seul à
    /// `TAMPON_MAX` en UN lot, et ne publie plus rien une fois fermé.
    #[test]
    fn le_tampon_compte_ses_evenements_part_au_seuil_et_se_tait_une_fois_ferme() {
        use obrain_substrate::StoreMutationObserver as _;

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("runtime de test");
        let bus = Arc::new(MutationBus::with_capacity(16));
        let mut abonne = bus.subscribe();
        // Période d'une heure : seul le seuil, `vider` et `fermer` publient.
        let (obs, tache) = CognitiveObserver::tamponne(
            &bus,
            Some(runtime.handle().clone()),
            std::time::Duration::from_secs(3600),
        );
        assert!(tache.is_some(), "une tâche de vidage périodique");
        assert!(format!("{obs:?}").contains("tamponne: true"));

        // 1. Trois événements : retenus, rien sur le bus.
        for i in 0..3 {
            obs.node_created(NodeId::new(i), 0);
        }
        assert_eq!(obs.en_attente(), 3);
        assert!(format!("{obs:?}").contains("en_attente: 3"));
        assert_eq!(bus.total_events_published(), 0, "rien avant le vidage");

        // 2. `vider` publie le tout en un lot de 3 et remet le compteur à zéro.
        obs.vider();
        assert_eq!(obs.en_attente(), 0);
        assert_eq!(bus.total_events_published(), 3);
        assert_eq!(abonne.try_recv().expect("premier lot").len(), 3);

        // 3. `TAMPON_MAX` événements : le dernier déclenche l'envoi, en UN lot,
        //    sans aucun `vider` — l'attente retombe à zéro.
        for i in 0..TAMPON_MAX as u64 {
            obs.node_created(NodeId::new(i), 0);
        }
        assert_eq!(obs.en_attente(), 0, "le seuil vide le tampon");
        assert_eq!(bus.total_events_published(), 3 + TAMPON_MAX as u64);
        assert_eq!(
            abonne.try_recv().expect("lot du seuil").len(),
            TAMPON_MAX,
            "un seul lot, de la taille du seuil"
        );

        // 4. Un reste, puis la fermeture le publie ; après elle, plus rien.
        obs.node_created(NodeId::new(7), 0);
        assert_eq!(obs.en_attente(), 1);
        obs.fermer();
        assert_eq!(obs.en_attente(), 0);
        let publies = bus.total_events_published();
        assert_eq!(publies, 3 + TAMPON_MAX as u64 + 1, "le reste est publié");
        obs.node_created(NodeId::new(8), 0);
        assert_eq!(obs.en_attente(), 0, "fermé : aucun événement retenu");
        assert_eq!(bus.total_events_published(), publies, "ni publié");

        if let Some(tache) = tache {
            tache.abort();
        }
    }

    /// Après la fermeture, `vider` (la tâche périodique peut encore tirer) et
    /// une seconde `fermer` (fermeture répétée de la base) ne publient RIEN :
    /// le dernier lot est déjà parti, il n'y a plus de tampon à vider.
    #[test]
    fn apres_fermeture_ni_vider_ni_refermer_ne_publient() {
        use obrain_substrate::StoreMutationObserver as _;

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("runtime de test");
        let bus = Arc::new(MutationBus::with_capacity(16));
        let mut abonne = bus.subscribe();
        let (obs, tache) = CognitiveObserver::tamponne(
            &bus,
            Some(runtime.handle().clone()),
            std::time::Duration::from_secs(3600),
        );

        obs.node_created(NodeId::new(1), 0);
        obs.fermer();
        assert_eq!(
            bus.total_events_published(),
            1,
            "le reste part à la fermeture"
        );
        assert_eq!(abonne.try_recv().expect("lot de fermeture").len(), 1);

        obs.vider();
        obs.fermer();
        assert_eq!(
            bus.total_events_published(),
            1,
            "ni vider ni une seconde fermeture ne publient après la fermeture"
        );
        assert!(abonne.try_recv().is_err(), "aucun lot de plus sur le bus");
        assert_eq!(obs.en_attente(), 0);

        if let Some(tache) = tache {
            tache.abort();
        }
    }
}
