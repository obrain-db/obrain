//! ── CE QUE LES AUTRES PROCESSUS N'ONT PAS VALIDÉ (obrain#648) ───────────────
//!
//! Un écrivain partagé écrit en place, dans des zones que ses pairs et les lecteurs
//! projettent aussi. Avant de changer une entité qu'il n'a pas créée, il déclare au
//! WAL ce qu'elle était (`TxPairPropriete`, `TxPairEtiquettes`, `TxPairSuppression`).
//! Ce module lit ces déclarations et les inscrit au registre des attentes
//! ([`crate::attente`]) : la vue d'une session cache alors les écritures des pairs
//! comme celles des autres sessions ([`crate::vue_validee`]).
//!
//! ## Pourquoi c'est exact
//!
//! C'est l'ordre de `suivi_lecteur` : l'écrivain publie sa déclaration PUIS écrit la
//! zone, le lecteur lit la zone PUIS le WAL. S'il a pu voir l'écriture, il lit la
//! déclaration avant de rendre quoi que ce soit.
//!
//! ## Une transaction dont le processus est mort
//!
//! `TxPairDebut` dit quel processus tient la transaction. S'il meurt, elle reste
//! inscrite, donc cachée, jusqu'à ce qu'un écrivain la défasse : à son
//! ouverture ou à son checkpoint (`SubstrateStore::annuler_proprietes_en_vol`).
//!
//! ## Deux processus qui écrivent la même entité
//!
//! Le premier la tient (`TxPairTient`, obrain#721) : l'autre reçoit un conflit.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use obrain_common::types::{EdgeId, NodeId, PropertyKey, TransactionId};
use obrain_common::utils::hash::{FxHashMap, FxHashSet};
use parking_lot::Mutex;

use crate::attente::{Entite, Origine};
use crate::etiquettes::Etiquettes;
use crate::index_informes::{ADire, Ecrit, IndexInformes, Quoi};
use crate::registres_partages::Espace;
use crate::store::{EntityKind, SubstrateStore};
use crate::suivi_lecteur::CurseurWal;
use crate::wal::WalPayload;

/// Ce qu'il faut savoir d'une transaction d'un pair jusqu'à sa clôture.
#[derive(Default)]
struct Ouverte {
    /// Le processus qui la tient.
    auteur: Option<u64>,
    /// Les index tenus ici sont à compléter.
    ecrits: Vec<Ecrit>,
    /// Relations qu'elle crée ou supprime, à reprendre dans les chaînes entrantes d'ici.
    aretes: Vec<EdgeId>,
    /// Ce qu'elle a écrit et que les index d'égalité d'ici ne savent pas encore.
    a_apprendre: Vec<Ecrit>,
    /// Relations qu'elle crée, que les têtes entrantes d'ici n'ont pas encore prises.
    a_chainer: Vec<EdgeId>,
    /// Relations qu'elle crée, dont les extrémités ne sont pas encore dans `bouts`.
    a_situer: Vec<EdgeId>,
    /// Les nœuds que ces relations touchent.
    bouts: FxHashSet<u32>,
}

pub(crate) struct SuiviPairs {
    curseur: Arc<CurseurWal>,
    seul: Mutex<()>,
    /// Un lecteur tait déjà les créations en attente (`suivi_lecteur`).
    creations: bool,
    ouvertes: Mutex<FxHashMap<u64, Ouverte>>,
    /// Un pair a changé des nœuds ou des relations depuis que les compteurs de ce
    /// processus ont été faits : l'instant où sa dernière trame a été lue.
    derange: Mutex<Option<Instant>>,
    /// Un pair a changé des relations depuis notre ouverture : les colonnes de degrés
    /// d'ici ne connaissent ni ses écritures ni les types qu'il a créés (obrain#657).
    degres_incertains: AtomicBool,
    /// Des relations de pairs ont pu être créées sans que les têtes entrantes d'ici les
    /// aient prises.
    tetes_incertaines: AtomicBool,
    /// Combien de fois les pairs ont ajouté au WAL, vu d'ici, et quand pour la dernière.
    ajouts: AtomicU64,
    dernier_ajout: Mutex<Option<Instant>>,
    /// Ce que les index du moteur ont à apprendre.
    index: IndexInformes,
    /// Où finissait le WAL à notre ouverture. Ce qui précède est dans les colonnes.
    fin_a_l_ouverture: u64,
}

/// Hors transaction, la trame précède l'écriture de la zone sans que rien n'annonce la
/// fin : un décompte attend que la dernière lue soit posée.
pub(crate) const POSE: Duration = Duration::from_millis(20);

fn relire_les_etiquettes(store: &SubstrateStore, ecrits: &[Ecrit]) {
    for (id, quoi) in ecrits {
        if !matches!(quoi, Quoi::Propriete(_)) {
            store.writer().relire_etiquettes(*id);
        }
    }
}

impl SuiviPairs {
    pub(crate) fn nouveau(wal: PathBuf, borne: &std::path::Path, creations: bool) -> Self {
        let curseur = CurseurWal::nouveau(wal, borne);
        Self {
            degres_incertains: AtomicBool::new(false),
            tetes_incertaines: AtomicBool::new(false),
            index: IndexInformes::default(),
            ajouts: AtomicU64::new(0),
            dernier_ajout: Mutex::new(Some(Instant::now())),
            fin_a_l_ouverture: curseur.fin_publiee().unwrap_or(0),
            curseur: Arc::new(curseur),
            seul: Mutex::new(()),
            creations,
            ouvertes: Mutex::default(),
            // Des pairs ont pu écrire pendant l'ouverture.
            derange: Mutex::new(Some(Instant::now())),
        }
    }

    pub(crate) fn curseur(&self) -> Arc<CurseurWal> {
        Arc::clone(&self.curseur)
    }

    pub(crate) fn comptes_a_jour(&self) -> bool {
        self.derange.lock().is_none()
    }

    #[inline]
    pub(crate) fn degres_incertains(&self) -> bool {
        self.degres_incertains.load(Ordering::Acquire)
    }

    /// Les degrés se comptent en parcourant, jusqu'à la fermeture.
    pub(crate) fn douter_des_degres(&self) {
        self.degres_incertains.store(true, Ordering::Release);
    }

    /// Vrai une fois : à qui le demande de les reprendre toutes.
    #[inline]
    pub(crate) fn tetes_a_reprendre(&self) -> bool {
        self.tetes_incertaines.load(Ordering::Acquire)
            && self.tetes_incertaines.swap(false, Ordering::AcqRel)
    }

    /// Avance avec chaque ajout des pairs, et ne revient jamais à une valeur déjà vue,
    /// contrairement à la taille du WAL.
    pub(crate) fn ajouts(&self) -> u64 {
        self.ajouts.load(Ordering::Acquire)
    }

    /// Ce que ces ajouts annoncent est-il dans les zones ? Une trame peut précéder son
    /// écriture.
    pub(crate) fn ajouts_poses(&self) -> bool {
        (self.dernier_ajout.lock()).is_none_or(|quand| quand.elapsed() >= POSE)
    }

    pub(crate) fn comptes_perimes(&self) {
        *self.derange.lock() = Some(Instant::now());
    }

    /// Les compteurs viennent d'être faits et personne d'autre n'écrivait.
    pub(crate) fn comptes_faits(&self) {
        *self.derange.lock() = None;
    }

    /// À appeler avant de recompter : ce qui arrive pendant le décompte le périme.
    /// `false` : trop tôt.
    pub(crate) fn recompter_commence(&self) -> bool {
        let mut derange = self.derange.lock();
        let pret = derange.is_none_or(|quand| quand.elapsed() >= POSE);
        if pret {
            *derange = None;
        }
        pret
    }

    /// La fin du WAL, tous écrivains compris.
    pub(crate) fn fin_publiee(&self) -> Option<u64> {
        self.curseur.fin_publiee()
    }

    /// Une transaction, d'ici ou d'ailleurs, est-elle annoncée et pas close ?
    pub(crate) fn une_ouverte(&self) -> bool {
        !self.ouvertes.lock().is_empty()
    }

    /// Notre transaction est close : sa dernière trame ne nous sera pas relue si nous
    /// étions à jour en l'écrivant ([`CurseurWal::passer_les_notres`]).
    pub(crate) fn close_ici(&self, tx: u64) {
        self.ouvertes.lock().remove(&tx);
    }

    /// Le processus qui tenait cette transaction est-il mort ?
    pub(crate) fn orpheline(&self, tx: u64) -> bool {
        let auteur = self.ouvertes.lock().get(&tx).and_then(|o| o.auteur);
        auteur.is_some_and(crate::borne_allocation::processus_mort)
    }

    pub(crate) fn a_des_orphelines(&self) -> bool {
        let auteurs: Vec<u64> = (self.ouvertes.lock().values().filter_map(|o| o.auteur)).collect();
        auteurs
            .into_iter()
            .any(crate::borne_allocation::processus_mort)
    }

    /// Les index d'égalité et les têtes entrantes d'ici apprennent ce que les pairs ont écrit
    /// sans l'avoir validé.
    ///
    /// Une trame précède son écriture : à n'appeler qu'en étant seul à « vérifier puis
    /// écrire », sinon une valeur à peine annoncée serait lue trop tôt.
    pub(crate) fn apprendre_les_attentes(&self, store: &SubstrateStore) {
        let mut ouvertes = self.ouvertes.lock();
        let ecrits: Vec<Ecrit> = (ouvertes.values_mut())
            .flat_map(|o| std::mem::take(&mut o.a_apprendre))
            .collect();
        for o in ouvertes.values_mut().filter(|o| !o.a_chainer.is_empty()) {
            // Annoncée, pas encore posée : elle repassera.
            let (posees, attendues) = (std::mem::take(&mut o.a_chainer).into_iter())
                .partition(|arete| store.bouts_poses(*arete).is_some());
            o.a_chainer = attendues;
            store.reprendre_les_tetes(&posees);
        }
        drop(ouvertes);
        store.apprendre_les_valeurs(&ecrits);
        relire_les_etiquettes(store, &ecrits);
    }

    /// Un pair a-t-il créé, sans l'avoir validée, une relation sur ce nœud ?
    pub(crate) fn relie_en_attente(&self, store: &SubstrateStore, id: NodeId) -> bool {
        let mut ouvertes = self.ouvertes.lock();
        ouvertes.values_mut().any(|o| {
            // Annoncée, pas encore posée : elle repassera.
            o.a_situer.retain(|arete| match store.bouts_poses(*arete) {
                Some(bouts) => {
                    o.bouts.extend(bouts);
                    false
                }
                None => true,
            });
            u32::try_from(id.0).is_ok_and(|id| o.bouts.contains(&id))
        })
    }

    #[inline]
    pub(crate) fn a_jour(&self) -> bool {
        self.curseur.a_jour()
    }

    pub(crate) fn index(&self) -> &IndexInformes {
        &self.index
    }

    /// Dit aux index du moteur ce que les pairs ont validé.
    pub(crate) fn informer_les_index(&self, dire: impl FnOnce(ADire)) {
        self.index.dire(POSE, dire);
    }

    #[cold]
    pub(crate) fn lire(&self, store: &SubstrateStore) {
        let _seul = self.seul.lock();
        let Some(suite) = self.curseur.lire() else {
            return;
        };
        if suite.neuf {
            store.attentes().clore_les_pairs(store);
            self.ouvertes.lock().clear();
            // Ce que portait la fin de l'ancien segment n'a peut-être pas été lu.
            store.oublier_les_index_batis();
            store.writer().oublier_l_index_des_etiquettes();
            self.index.tout_retenir();
            self.degres_incertains.store(true, Ordering::Release);
            self.tetes_incertaines.store(true, Ordering::Release);
            if self.creations {
                store.apprendre_tous_les_noms();
            }
            store.reprendre_les_colonnes();
            self.comptes_perimes();
        }
        // Avant les trames : leur application lit des nœuds et des relations. Et un index
        // se bâtit en parcourant la zone de propriétés telle que projetée.
        store.reprojeter_si_zone_agrandie();
        if self.creations {
            store.suivre_les_bornes();
        }
        let nouvelle = suite.neuf || suite.fin > self.fin_a_l_ouverture;
        for trame in suite.lecteur.iter_from(0) {
            let Ok((rec, _, _)) = trame else { break };
            if nouvelle
                && let WalPayload::EdgeInsert { .. }
                | WalPayload::EdgeUpdate { .. }
                | WalPayload::EdgeDelete { .. } = &rec.payload
            {
                self.degres_incertains.store(true, Ordering::Release);
            }
            store.suivre_une_colonne(&rec.payload, nouvelle);
            self.appliquer(store, rec.payload);
        }
        *self.dernier_ajout.lock() = Some(Instant::now());
        self.ajouts.fetch_add(1, Ordering::AcqRel);
        self.curseur.avancer(suite.generation, suite.fin);
    }

    fn appliquer(&self, store: &SubstrateStore, trame: WalPayload) {
        use Origine::Pair;
        let attentes = store.attentes();
        // Nos propres trames, tant que notre transaction est ouverte. Close, elle a
        // toutes les siennes dans la même lecture : elle entre et sort aussitôt.
        let a_nous = |tx: u64| attentes.lire().d_ici(tx);
        let noter = |tx: u64, quoi: &dyn Fn(&mut Ouverte)| {
            quoi(self.ouvertes.lock().entry(tx).or_default());
        };
        match &trame {
            WalPayload::NodeInsert {
                node_id,
                label_bitset,
            }
            | WalPayload::NodeInsertV3 {
                node_id,
                label_bitset,
                ..
            }
            | WalPayload::NodeUpdate {
                node_id,
                label_bitset,
                ..
            }
            | WalPayload::NodeUpdateV3 {
                node_id,
                label_bitset,
                ..
            } => store.writer().annoncer_etiquettes(
                *node_id,
                Etiquettes {
                    bits: *label_bitset,
                    ensemble: 0,
                },
            ),
            WalPayload::EnsembleNoeud { node_id, ensemble } => store.writer().annoncer_etiquettes(
                *node_id,
                Etiquettes {
                    bits: 0,
                    ensemble: *ensemble,
                },
            ),
            _ => {}
        }
        match &trame {
            WalPayload::NodeInsert { node_id, .. }
            | WalPayload::NodeInsertV3 { node_id, .. }
            | WalPayload::NodeUpdate { node_id, .. }
            | WalPayload::NodeUpdateV3 { node_id, .. }
            | WalPayload::NodeDelete { node_id } => {
                self.comptes_perimes();
                // Ce qu'une transaction ouverte écrit se dit à sa clôture.
                let id = u64::from(*node_id);
                if attentes.pairs_sur(EntityKind::Node, id).is_empty() {
                    self.index.retenir_hors_transaction(NodeId(id), POSE);
                }
            }
            WalPayload::EdgeInsert { .. }
            | WalPayload::EdgeUpdate { .. }
            | WalPayload::EdgeDelete { .. } => self.comptes_perimes(),
            WalPayload::LabelIntern { label_id, name } if self.creations => {
                store.apprendre_un_nom(Espace::Labels, *label_id, name);
            }
            WalPayload::EdgeTypeIntern { type_id, name } if self.creations => {
                store.apprendre_un_nom(Espace::Types, *type_id, name);
            }
            WalPayload::KeyIntern { key_id, name } if self.creations => {
                store.apprendre_un_nom(Espace::Cles, *key_id, name);
            }
            WalPayload::TxPairDebut { tx, auteur } => {
                noter(*tx, &|o| o.auteur = Some(*auteur));
            }
            WalPayload::TxCommit { tx } | WalPayload::TxAnnulee { tx } => {
                let close = self.ouvertes.lock().remove(tx).unwrap_or_default();
                // Une entrée en trop est sans effet : les candidats sont revérifiés.
                store.apprendre_les_valeurs(&close.ecrits);
                relire_les_etiquettes(store, &close.ecrits);
                self.index.retenir(&close.ecrits);
                store.reprendre_les_tetes(&close.aretes);
            }
            // Un lecteur les suit déjà.
            WalPayload::TxAreteEnAttente { tx, edge_id: id } if self.creations && !a_nous(*tx) => {
                noter(*tx, &|o| {
                    o.aretes.push(EdgeId(*id));
                    o.a_situer.push(EdgeId(*id));
                    o.a_chainer.push(EdgeId(*id));
                });
            }
            WalPayload::TxPairSuppression {
                tx,
                entity_kind,
                id,
            } if !a_nous(*tx) => {
                // Annulée, l'entité revient, sans avoir été vue des index d'ici.
                if *entity_kind == EntityKind::Edge as u8 {
                    noter(*tx, &|o| o.aretes.push(EdgeId(*id)));
                } else {
                    noter(*tx, &|o| o.ecrits.push((NodeId(*id), Quoi::Tout)));
                }
            }
            WalPayload::TxPairEtiquettes { tx, node_id, .. }
            | WalPayload::TxPairEnsemble { tx, node_id, .. }
                if !a_nous(*tx) =>
            {
                let id = NodeId(u64::from(*node_id));
                noter(*tx, &|o| o.ecrits.push((id, Quoi::Etiquettes)));
            }
            WalPayload::TxNoeudEnAttente { tx, node_id } if !a_nous(*tx) => {
                let id = NodeId(u64::from(*node_id));
                noter(*tx, &|o| {
                    o.ecrits.push((id, Quoi::Tout));
                    o.a_apprendre.push((id, Quoi::Tout));
                });
            }
            WalPayload::TxPairPropriete {
                tx,
                entity_kind,
                id,
                key,
                ..
            }
            | WalPayload::TxProprieteAvant {
                tx,
                entity_kind,
                id,
                key,
                ..
            } if *entity_kind == EntityKind::Node as u8 && !a_nous(*tx) => {
                let ecrit = (NodeId(*id), Quoi::Propriete(PropertyKey::new(key.as_str())));
                if *tx == TransactionId::SYSTEM.0 {
                    store.apprendre_les_valeurs(std::slice::from_ref(&ecrit));
                    self.index.retenir(&[ecrit]);
                } else {
                    noter(*tx, &|o| {
                        o.ecrits.push(ecrit.clone());
                        o.a_apprendre.push(ecrit.clone());
                    });
                }
            }
            _ => {}
        }
        match trame {
            // Un lecteur cache déjà ce qui n'est pas validé (`suivi_lecteur`), mais il le montre
            // dès sa validation, à une requête commencée avant aussi.
            WalPayload::TxNoeudEnAttente { tx, node_id } if !a_nous(tx) => {
                attentes.noeud_cree(Pair, tx, NodeId(u64::from(node_id)));
            }
            WalPayload::TxAreteEnAttente { tx, edge_id } if !a_nous(tx) => {
                attentes.arete_creee(Pair, tx, EdgeId(edge_id));
            }
            WalPayload::TxPairPropriete {
                tx,
                entity_kind,
                id,
                key,
                ..
            } if tx == TransactionId::SYSTEM.0 => {
                if let Some(entite) = Entite::de(entity_kind, id) {
                    attentes.validee_hors_transaction(entite);
                }
                store.relire_hors_transaction(entity_kind, id, &PropertyKey::new(key.as_str()));
            }
            WalPayload::TxPairTient {
                tx,
                entity_kind,
                id,
            } if !a_nous(tx) => {
                // Déjà tenue : elle vient d'être réécrite ([`SubstrateStore::reecrit`]).
                if let Some(entite) = Entite::de(entity_kind, id)
                    && !attentes.tenue(Pair, tx, entite)
                    && entity_kind == EntityKind::Node as u8
                {
                    noter(tx, &|o| o.a_apprendre.push((NodeId(id), Quoi::Tout)));
                }
            }
            WalPayload::TxPairPropriete {
                tx,
                entity_kind,
                id,
                key,
                avant,
                ..
            } if !a_nous(tx) => {
                let cle = PropertyKey::new(key.as_str());
                let avant = || SubstrateStore::valeur_declaree(avant.as_deref(), tx, &key);
                if entity_kind == EntityKind::Node as u8 {
                    attentes.propriete_noeud(Pair, tx, NodeId(id), &cle, avant);
                } else {
                    attentes.propriete_arete(Pair, tx, EdgeId(id), &cle, avant);
                }
            }
            WalPayload::TxPairEtiquettes {
                tx, node_id, avant, ..
            } if !a_nous(tx) => {
                attentes.etiquettes(Pair, tx, NodeId(u64::from(node_id)), || {
                    store.noms_des_etiquettes(Etiquettes {
                        bits: avant,
                        ensemble: 0,
                    })
                });
            }
            WalPayload::TxPairEnsemble {
                tx,
                node_id,
                avant,
                ensemble,
            } if !a_nous(tx) => {
                attentes.etiquettes(Pair, tx, NodeId(u64::from(node_id)), || {
                    store.noms_des_etiquettes(Etiquettes {
                        bits: avant,
                        ensemble,
                    })
                });
            }
            WalPayload::TxPairSuppression {
                tx,
                entity_kind,
                id,
                ..
            } if !a_nous(tx) => {
                if entity_kind == EntityKind::Node as u8 {
                    let id = NodeId(id);
                    attentes.noeud_supprime(Pair, tx, id, || store.noeud_meme_supprime(id));
                } else {
                    let id = EdgeId(id);
                    attentes.arete_supprimee(Pair, tx, id, || store.arete_meme_supprimee(id));
                }
            }
            WalPayload::TxCommit { tx } if attentes.d_un_pair(tx) => {
                attentes.clore(tx, true, store);
            }
            WalPayload::TxAnnulee { tx } if attentes.d_un_pair(tx) => {
                attentes.clore(tx, false, store);
            }
            _ => {}
        }
    }
}
