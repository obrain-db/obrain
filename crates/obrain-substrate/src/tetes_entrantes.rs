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

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use dashmap::DashMap;
use obrain_common::types::{EdgeId, NodeId};
use obrain_common::utils::hash::FxBuildHasher;
use smallvec::SmallVec;

use crate::record::{EdgeRecord, U48};

/// Une relation qui n'est peut-être dans aucune chaîne : une synapse sans suivante.
/// Une relation `:SYNAPSE` créée par une requête a le même enregistrement, mais la
/// chaîne sortante de son origine mène à elle.
pub(crate) fn hors_chaine_possible(rec: &EdgeRecord, synapse: Option<u16>) -> bool {
    synapse == Some(rec.edge_type) && rec.next_from == U48::ZERO && rec.next_to == U48::ZERO
}

#[derive(Debug, Default)]
pub(crate) struct TetesEntrantes {
    principales: DashMap<NodeId, EdgeId, FxBuildHasher>,
    /// Les départs suivants des nœuds qui ont plusieurs chaînes.
    autres: DashMap<NodeId, Vec<EdgeId>, FxBuildHasher>,
    a_des_autres: AtomicBool,
}

impl TetesEntrantes {
    pub(crate) fn len(&self) -> usize {
        self.principales.len()
    }

    /// La tête devant laquelle une nouvelle relation se chaîne.
    pub(crate) fn principale(&self, dst: NodeId) -> Option<EdgeId> {
        self.principales.get(&dst).map(|t| *t)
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
        self.principales.into_iter().chain(autres)
    }

    #[inline]
    fn plusieurs(&self) -> bool {
        self.a_des_autres.load(Ordering::Acquire)
    }

    pub(crate) fn poser(&self, dst: NodeId, tete: EdgeId) {
        self.principales.insert(dst, tete);
    }

    /// La relation vivante d'identifiant le plus haut reste la principale.
    pub(crate) fn retenir_la_plus_haute(&self, dst: NodeId, id: EdgeId) {
        (self.principales.entry(dst))
            .and_modify(|t| t.0 = t.0.max(id.0))
            .or_insert(id);
    }

    /// Un départ de plus pour `dst`.
    pub(crate) fn ajouter(&self, dst: NodeId, id: EdgeId) {
        let mut principale = self.principales.entry(dst).or_insert(id);
        if *principale == id {
            return;
        }
        let mut autres = self.autres.entry(dst).or_default();
        if !autres.contains(&id) {
            autres.push(id);
            self.a_des_autres.store(true, Ordering::Release);
        }
        if principale.0 < id.0 {
            // La plus récente en tête, comme après un balayage.
            let ancienne = std::mem::replace(&mut *principale, id);
            for a in autres.iter_mut().filter(|a| **a == id) {
                *a = ancienne;
            }
        }
    }

    /// Un autre processus a chaîné `id`, qui mène à `suivante` : ce départ-là devient
    /// `id`, ou c'est une chaîne de plus.
    pub(crate) fn prendre(&self, dst: NodeId, id: EdgeId, suivante: EdgeId) {
        if suivante.0 != 0 {
            if let Some(mut principale) = self.principales.get_mut(&dst)
                && *principale == suivante
            {
                *principale = id;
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
        self.ajouter(dst, id);
    }

    /// `id` quitte la chaîne et menait à `suivante` : ce départ-là, s'il en était un,
    /// devient `suivante`.
    pub(crate) fn retirer(&self, dst: NodeId, id: EdgeId, suivante: EdgeId) {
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
        if self.principale(dst) != Some(id) {
            return;
        }
        let relais = if suivante.0 == 0 && self.plusieurs() {
            (self.autres.get_mut(&dst)).and_then(|mut autres| autres.pop())
        } else {
            Some(suivante).filter(|s| s.0 != 0)
        };
        match relais {
            Some(tete) => self.poser(dst, tete),
            None => {
                self.principales.remove(&dst);
            }
        }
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

    #[test]
    fn un_emplacement_hors_borne_n_est_pas_note() {
        let d = Designes::nouveau(64);
        d.noter(EdgeId(63));
        d.noter(EdgeId(1 << 40));
        assert!(d.contient(EdgeId(63)));
        assert!(!d.contient(EdgeId(62)) && !d.contient(EdgeId(1 << 40)));
    }
}
