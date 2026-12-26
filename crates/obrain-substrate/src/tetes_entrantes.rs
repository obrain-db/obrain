//! Par où commencer pour lire les relations entrantes d'un nœud.
//!
//! La chaîne entrante d'un nœud vit dans les enregistrements (`next_to`), mais pas son
//! départ, tenu en mémoire et retrouvé en balayant la zone. Le retrouver par « la
//! relation vivante d'identifiant le plus haut » supposait UNE chaîne, rangée par
//! identifiant décroissant. Trois écritures ordinaires y contreviennent :
//!
//! * annuler la suppression d'une relation la remet EN TÊTE, devant de plus récentes ;
//! * deux écrivains partagés chaînent chacun depuis la tête qu'il connaît : le nœud a
//!   deux chaînes ;
//! * une synapse (`create_synapse_slot`) n'est dans aucune chaîne.
//!
//! Dans les trois cas, des relations bien vivantes ne se lisaient plus depuis leur
//! arrivée une fois la base rouverte. Un départ est donc une relation que nulle autre
//! ne désigne, et un nœud peut en avoir plusieurs : ensemble, leurs chaînes passent par
//! toutes les relations vivantes. L'écriture n'y change rien, une base déjà dans cet
//! état se relit entière.
//!
//! Les retrouver relit toutes les relations, à la première lecture entrante ou à la
//! première relation écrite de chaque ouverture. Les identifiants des nœuds se suivent
//! et presque tous ont une relation entrante : un tableau tient le départ principal de
//! chacun, et tous les fils le remplissent à la fois.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use dashmap::DashMap;
use obrain_common::types::{EdgeId, NodeId};
use obrain_common::utils::hash::FxBuildHasher;
use parking_lot::{Mutex, RwLock};
use smallvec::SmallVec;

use crate::record::{EdgeRecord, U48};

/// Une relation qui n'est peut-être dans aucune chaîne : une synapse sans suivante.
/// Une relation `:SYNAPSE` créée par une requête a le même enregistrement, mais la
/// chaîne sortante de son origine mène à elle.
pub(crate) fn hors_chaine_possible(rec: &EdgeRecord, synapse: Option<u16>) -> bool {
    synapse == Some(rec.edge_type) && rec.next_from == U48::ZERO && rec.next_to == U48::ZERO
}

/// Nœuds par tranche : 512 Kio.
const TRANCHE: usize = 1 << 16;

/// Un départ par nœud, 0 s'il n'en a pas.
type Tranche = Arc<[AtomicU64]>;

fn place(noeud: NodeId) -> (usize, usize) {
    let noeud = noeud.0 as usize;
    (noeud / TRANCHE, noeud % TRANCHE)
}

/// Grandir ajoute des tranches et n'en déplace aucune : ce qu'un fil écrit dans la
/// sienne n'est jamais perdu.
#[derive(Debug, Default)]
struct Principales(RwLock<Vec<Tranche>>);

impl Principales {
    fn grandir(&self, combien: usize) {
        let mut tranches = self.0.write();
        while tranches.len() < combien {
            let vide = std::iter::repeat_with(AtomicU64::default);
            tranches.push(vide.take(TRANCHE).collect());
        }
    }

    fn lire(&self, noeud: NodeId) -> Option<EdgeId> {
        let (tranche, rang) = place(noeud);
        let tete = self.0.read().get(tranche)?[rang].load(Ordering::Acquire);
        (tete != 0).then_some(EdgeId(tete))
    }

    fn ecrire(&self, noeud: NodeId, tete: EdgeId) {
        let (tranche, rang) = place(noeud);
        if self.0.read().len() <= tranche {
            self.grandir(tranche + 1);
        }
        self.0.read()[tranche][rang].store(tete.0, Ordering::Release);
    }
}

#[derive(Debug, Default)]
pub(crate) struct TetesEntrantes {
    principales: Principales,
    /// Les départs suivants des nœuds qui ont plusieurs chaînes.
    autres: DashMap<NodeId, Vec<EdgeId>, FxBuildHasher>,
    a_des_autres: AtomicBool,
    /// Une écriture à la fois : elles lisent les départs d'un nœud avant de les changer.
    ecriture: Mutex<()>,
}

impl TetesEntrantes {
    /// De quoi tenir les nœuds `0..borne`.
    pub(crate) fn pour(borne: u32) -> Self {
        let tetes = Self::default();
        (tetes.principales).grandir((borne as usize).div_ceil(TRANCHE));
        tetes
    }

    /// Combien de nœuds ont un départ.
    pub(crate) fn len(&self) -> usize {
        let tranches = self.principales.0.read();
        (tranches.iter())
            .flat_map(|t| t.iter())
            .filter(|t| t.load(Ordering::Relaxed) != 0)
            .count()
    }

    /// La tête devant laquelle une nouvelle relation se chaîne.
    pub(crate) fn principale(&self, dst: NodeId) -> Option<EdgeId> {
        self.principales.lire(dst)
    }

    /// Tous les départs, le principal d'abord.
    pub(crate) fn toutes(&self, dst: NodeId) -> SmallVec<[EdgeId; 2]> {
        let mut toutes: SmallVec<[EdgeId; 2]> = self.principale(dst).into_iter().collect();
        if self.plusieurs()
            && let Some(autres) = self.autres.get(&dst)
        {
            toutes.extend(autres.iter().copied());
        }
        toutes
    }

    /// Tous les départs de tous les nœuds.
    pub(crate) fn liste(self) -> impl Iterator<Item = (NodeId, EdgeId)> {
        let autres = (self.autres.into_iter())
            .flat_map(|(dst, autres)| autres.into_iter().map(move |a| (dst, a)));
        let tranches = self.principales.0.into_inner().into_iter().enumerate();
        let principales = tranches.flat_map(|(rang, tranche)| {
            (0..TRANCHE).filter_map(move |i| {
                let tete = tranche[i].load(Ordering::Acquire);
                (tete != 0).then_some((NodeId((rang * TRANCHE + i) as u64), EdgeId(tete)))
            })
        });
        principales.chain(autres)
    }

    #[inline]
    fn plusieurs(&self) -> bool {
        self.a_des_autres.load(Ordering::Acquire)
    }

    pub(crate) fn poser(&self, dst: NodeId, tete: EdgeId) {
        let _seule = self.ecriture.lock();
        self.principales.ecrire(dst, tete);
    }

    /// La relation vivante d'identifiant le plus haut reste la principale. Plusieurs fils
    /// peuvent en donner à la fois, pendant le balayage.
    pub(crate) fn retenir_les_plus_hautes(&self, relations: &[(NodeId, EdgeId)]) {
        let plus_loin = (relations.iter()).map(|(dst, _)| place(*dst).0 + 1).max();
        let combien = plus_loin.unwrap_or(0);
        if self.principales.0.read().len() < combien {
            self.principales.grandir(combien);
        }
        let tranches = self.principales.0.read();
        for (dst, id) in relations {
            let (tranche, rang) = place(*dst);
            tranches[tranche][rang].fetch_max(id.0, Ordering::AcqRel);
        }
    }

    /// Ne laisse, de ces relations, que celles qui ne sont pas le départ principal de
    /// leur nœud.
    pub(crate) fn garder_les_autres(&self, relations: &mut Vec<(NodeId, EdgeId)>) {
        let tranches = self.principales.0.read();
        relations.retain(|(dst, id)| {
            let (tranche, rang) = place(*dst);
            let principale = tranches
                .get(tranche)
                .map(|t| t[rang].load(Ordering::Acquire));
            principale != Some(id.0)
        });
    }

    /// Un départ de plus pour `dst`.
    pub(crate) fn ajouter(&self, dst: NodeId, id: EdgeId) {
        let _seule = self.ecriture.lock();
        self.ajouter_seul(dst, id);
    }

    fn ajouter_seul(&self, dst: NodeId, id: EdgeId) {
        let Some(principale) = self.principales.lire(dst) else {
            self.principales.ecrire(dst, id);
            return;
        };
        if principale == id {
            return;
        }
        let mut autres = self.autres.entry(dst).or_default();
        if !autres.contains(&id) {
            autres.push(id);
            self.a_des_autres.store(true, Ordering::Release);
        }
        if principale.0 < id.0 {
            // La plus récente en tête, comme après un balayage.
            self.principales.ecrire(dst, id);
            for a in autres.iter_mut().filter(|a| **a == id) {
                *a = principale;
            }
        }
    }

    /// Un autre processus a chaîné `id`, qui mène à `suivante` : ce départ-là devient
    /// `id`, ou c'est une chaîne de plus.
    pub(crate) fn prendre(&self, dst: NodeId, id: EdgeId, suivante: EdgeId) {
        let _seule = self.ecriture.lock();
        if suivante.0 != 0 {
            if self.principales.lire(dst) == Some(suivante) {
                self.principales.ecrire(dst, id);
                return;
            }
            if self.plusieurs()
                && let Some(mut autres) = self.autres.get_mut(&dst)
                && let Some(a) = autres.iter_mut().find(|a| **a == suivante)
            {
                *a = id;
                return;
            }
        }
        self.ajouter_seul(dst, id);
    }

    /// `id` quitte la chaîne et menait à `suivante` : ce départ-là, s'il en était un,
    /// devient `suivante`.
    pub(crate) fn retirer(&self, dst: NodeId, id: EdgeId, suivante: EdgeId) {
        let _seule = self.ecriture.lock();
        if self.plusieurs()
            && let Some(mut autres) = self.autres.get_mut(&dst)
        {
            autres.retain_mut(|a| {
                if *a == id {
                    *a = suivante;
                }
                a.0 != 0
            });
        }
        if self.principales.lire(dst) != Some(id) {
            return;
        }
        let relais = if suivante.0 == 0 && self.plusieurs() {
            (self.autres.get_mut(&dst)).and_then(|mut autres| autres.pop())
        } else {
            Some(suivante)
        };
        // 0 : plus aucune relation n'y mène.
        self.principales.ecrire(dst, relais.unwrap_or(EdgeId(0)));
    }
}

/// Les emplacements de la zone qu'un autre désigne.
pub(crate) struct Designes(Vec<AtomicU64>);

impl Designes {
    pub(crate) fn nouveau(emplacements: u64) -> Self {
        let mots = usize::try_from(emplacements / 64 + 1).unwrap_or(0);
        Self((0..mots).map(|_| AtomicU64::new(0)).collect())
    }

    pub(crate) fn noter(&self, id: EdgeId) {
        if let Some(mot) = (usize::try_from(id.0 / 64).ok()).and_then(|m| self.0.get(m)) {
            mot.fetch_or(1 << (id.0 % 64), Ordering::Relaxed);
        }
    }

    pub(crate) fn contient(&self, id: EdgeId) -> bool {
        (usize::try_from(id.0 / 64).ok())
            .and_then(|m| self.0.get(m))
            .is_some_and(|mot| mot.load(Ordering::Relaxed) & (1 << (id.0 % 64)) != 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const B: NodeId = NodeId(2);
    const FIN: EdgeId = EdgeId(0);

    fn tetes(de: &TetesEntrantes) -> Vec<u64> {
        de.toutes(B).iter().map(|e| e.0).collect()
    }

    #[test]
    fn une_chaine_reste_une_chaine() {
        let t = TetesEntrantes::default();
        t.prendre(B, EdgeId(1), FIN);
        t.prendre(B, EdgeId(2), EdgeId(1));
        assert_eq!(tetes(&t), [2]);
        assert!(!t.plusieurs());
        t.retirer(B, EdgeId(1), FIN);
        assert_eq!(tetes(&t), [2], "un maillon du milieu n'est pas un départ");
        t.retirer(B, EdgeId(2), FIN);
        assert!(tetes(&t).is_empty());
    }

    #[test]
    fn deux_chaines_se_suivent_et_se_vident() {
        let t = TetesEntrantes::default();
        t.poser(B, EdgeId(3));
        t.ajouter(B, EdgeId(7));
        t.ajouter(B, EdgeId(7));
        assert_eq!(tetes(&t), [7, 3], "la plus récente d'abord");
        t.prendre(B, EdgeId(8), EdgeId(3));
        assert_eq!(tetes(&t), [7, 8]);
        t.retirer(B, EdgeId(8), EdgeId(3));
        assert_eq!(tetes(&t), [7, 3]);
        t.retirer(B, EdgeId(7), FIN);
        assert_eq!(tetes(&t), [3], "l'autre chaîne prend le relais");
        t.retirer(B, EdgeId(3), FIN);
        assert!(tetes(&t).is_empty());
    }

    /// Le balayage finit dans n'importe quel ordre, et au-delà de ce qui était prévu.
    #[test]
    fn la_plus_haute_reste_la_principale() {
        let t = TetesEntrantes::pour(3);
        let loin = NodeId(5 * TRANCHE as u64 + 7);
        t.retenir_les_plus_hautes(&[(B, EdgeId(5)), (loin, EdgeId(4)), (B, EdgeId(2))]);
        t.retenir_les_plus_hautes(&[(B, EdgeId(8))]);
        assert_eq!(
            (t.principale(B), t.principale(loin)),
            (Some(EdgeId(8)), Some(EdgeId(4)))
        );
        assert_eq!((t.len(), t.principale(NodeId(1))), (2, None));
        let mut relations = vec![(B, EdgeId(8)), (B, EdgeId(5)), (NodeId(1), EdgeId(1))];
        t.garder_les_autres(&mut relations);
        assert_eq!(relations, [(B, EdgeId(5)), (NodeId(1), EdgeId(1))]);
        t.ajouter(B, EdgeId(5));
        let mut liste: Vec<_> = t.liste().map(|(n, e)| (n.0, e.0)).collect();
        liste.sort_unstable();
        assert_eq!(liste, [(2, 5), (2, 8), (loin.0, 4)]);
    }

    /// Un fil écrit dans une tranche pendant qu'un autre en ajoute.
    #[test]
    fn grandir_ne_perd_aucune_ecriture() {
        let t = TetesEntrantes::default();
        std::thread::scope(|s| {
            for fil in 0..4u64 {
                let t = &t;
                s.spawn(move || {
                    for n in (fil..8_000).step_by(4).map(|n| NodeId(n * 97)) {
                        t.poser(n, EdgeId(n.0 + 1));
                    }
                });
            }
        });
        assert_eq!(t.len(), 8_000);
        assert!((0..8_000).all(|n| t.principale(NodeId(n * 97)) == Some(EdgeId(n * 97 + 1))));
    }

    #[test]
    fn un_emplacement_hors_borne_n_est_pas_note() {
        let d = Designes::nouveau(64);
        d.noter(EdgeId(63));
        d.noter(EdgeId(1 << 40));
        assert!(d.contient(EdgeId(63)));
        assert!(!d.contient(EdgeId(62)) && !d.contient(EdgeId(1 << 40)));
    }
}
