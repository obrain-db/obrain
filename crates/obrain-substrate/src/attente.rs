//! ── CE QU'UNE TRANSACTION OUVERTE A CHANGÉ, POUR LES AUTRES (obrain#532) ─────
//!
//! Une transaction écrit EN PLACE : propriétés, étiquettes, relations et
//! suppressions sont dans les zones dès l'instruction, et un `ROLLBACK` les défait.
//! Sans ce registre, toute autre session les lisait aussitôt.
//!
//! Il garde, par entité touchée, l'état d'AVANT de chaque transaction qui l'a
//! touchée. `vue_validee` s'en sert pour rendre à une session ce que les autres ont
//! validé, plus ses propres écritures.
//!
//! ## L'ordre qui le rend exact
//!
//! L'écrivain inscrit l'état d'avant, sous le verrou d'écriture, AVANT d'écrire dans
//! les zones. Un lecteur lit les zones PUIS regarde si une autre transaction a
//! inscrit quelque chose : s'il a pu voir une écriture, il voit son inscription.
//!
//! ## Verrous
//!
//! Les inscriptions se font au tout début des mutateurs versionnés, sans aucun autre
//! verrou du store tenu. Un lecteur peut donc tenir ce registre en lecture pendant
//! qu'il lit le store.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use obrain_common::types::{EdgeId, NodeId, PropertyKey, Value};
use obrain_core::graph::lpg::{Edge, Node};
use parking_lot::{RwLock, RwLockReadGuard};

/// Les états d'avant d'UNE donnée, dans l'ordre où des transactions l'ont écrite.
/// La valeur écrite par la transaction de rang `i` est l'état d'avant de rang
/// `i + 1`, ou ce que portent les zones si elle est la dernière.
#[derive(Debug)]
pub(crate) struct Pile<T>(Vec<(u64, T)>);

impl<T> Default for Pile<T> {
    fn default() -> Self {
        Self(Vec::new())
    }
}

impl<T: Clone> Pile<T> {
    fn porte(&self, tx: u64) -> bool {
        self.0.iter().any(|(t, _)| *t == tx)
    }

    /// Ce que voit la transaction `lecteur` (0 : aucune). `None` : ce que portent les
    /// zones.
    pub(crate) fn vue(&self, lecteur: u64) -> Option<&T> {
        let suivant = (self.0.iter())
            .rposition(|(t, _)| *t == lecteur)
            .map_or(0, |rang| rang + 1);
        self.0.get(suivant).map(|(_, avant)| avant)
    }

    /// `tx` est validée. `ecrit` rend ce que portent les zones ; il n'est lu que si
    /// une autre transaction a écrit la même donnée avant elle.
    fn valider(&mut self, tx: u64, ecrit: impl FnOnce() -> T) {
        let Some(rang) = self.0.iter().position(|(t, _)| *t == tx) else {
            return;
        };
        if rang > 0 {
            let valide = match self.0.get(rang + 1) {
                Some((_, avant)) => avant.clone(),
                None => ecrit(),
            };
            for (_, avant) in &mut self.0[..rang] {
                *avant = valide.clone();
            }
        }
        self.0.remove(rang);
    }

    /// `tx` est annulée : la suivante a écrit par-dessus une valeur qui n'a jamais
    /// existé.
    fn annuler(&mut self, tx: u64) {
        let Some(rang) = self.0.iter().position(|(t, _)| *t == tx) else {
            return;
        };
        let (_, avant) = self.0.remove(rang);
        if let Some((_, suivante)) = self.0.get_mut(rang) {
            *suivante = avant;
        }
    }
}

/// Ce qui est en attente sur une entité. `E` : son état complet d'avant sa
/// suppression.
#[derive(Debug)]
pub(crate) struct Touchee<E> {
    /// Transaction qui l'a créée.
    pub(crate) creee_par: Option<u64>,
    pub(crate) proprietes: HashMap<PropertyKey, Pile<Option<Value>>>,
    pub(crate) etiquettes: Pile<Vec<arcstr::ArcStr>>,
    pub(crate) suppression: Pile<Option<E>>,
}

impl<E> Default for Touchee<E> {
    fn default() -> Self {
        Self {
            creee_par: None,
            proprietes: HashMap::new(),
            etiquettes: Pile::default(),
            suppression: Pile::default(),
        }
    }
}

impl<E: Clone> Touchee<E> {
    fn inutile(&self) -> bool {
        self.creee_par.is_none()
            && self.proprietes.is_empty()
            && self.etiquettes.0.is_empty()
            && self.suppression.0.is_empty()
    }

    /// Existe-t-elle pour `lecteur` ? `None` : comme dans les zones.
    pub(crate) fn existe(&self, lecteur: u64) -> Option<bool> {
        if self.creee_par.is_some_and(|tx| tx != lecteur) {
            return Some(false);
        }
        self.suppression.vue(lecteur).map(Option::is_some)
    }
}

#[derive(Debug, Default)]
pub(crate) struct Etat {
    pub(crate) noeuds: HashMap<NodeId, Touchee<Node>>,
    pub(crate) aretes: HashMap<EdgeId, Touchee<Edge>>,
    /// Arêtes supprimées en attente, par extrémité : elles ne sont plus dans les
    /// listes d'adjacence.
    pub(crate) coupees: HashMap<NodeId, Vec<EdgeId>>,
    par_tx: HashMap<u64, Entites>,
}

#[derive(Debug, Default)]
struct Entites {
    noeuds: HashSet<NodeId>,
    aretes: HashSet<EdgeId>,
}

/// Ce que l'écrivain a écrit, relu dans les zones à la validation.
pub(crate) trait Zones {
    fn propriete_noeud(&self, id: NodeId, cle: &PropertyKey) -> Option<Value>;
    fn propriete_arete(&self, id: EdgeId, cle: &PropertyKey) -> Option<Value>;
    fn etiquettes(&self, id: NodeId) -> Vec<arcstr::ArcStr>;
    fn noeud(&self, id: NodeId) -> Option<Node>;
    fn arete(&self, id: EdgeId) -> Option<Edge>;
}

#[derive(Debug, Default)]
pub(crate) struct Attentes {
    /// Transactions qui ont inscrit quelque chose.
    transactions: AtomicUsize,
    /// La seule d'entre elles, s'il n'y en a qu'une ; 0 sinon.
    seule: AtomicU64,
    /// Annulations closes. Une lecture des zones faite pendant qu'une transaction
    /// s'annule a pu voir ce qu'elle retire, alors que plus rien n'est en attente
    /// quand elle le vérifie.
    annulations: AtomicU64,
    /// Tenu en lecture par chaque création, suppression ou annulation d'une
    /// transaction. Un nœud supprimé est marqué avant que le compteur baisse : qui
    /// corrige un compteur doit attendre qu'aucune ne soit à mi-chemin.
    operations: RwLock<()>,
    etat: RwLock<Etat>,
}

impl Attentes {
    /// Une transaction AUTRE que `lecteur` a-t-elle quelque chose en attente ?
    #[inline]
    pub(crate) fn etrangeres(&self, lecteur: u64) -> bool {
        self.transactions.load(Ordering::Acquire) != 0
            && (lecteur == 0 || self.seule.load(Ordering::Acquire) != lecteur)
    }

    #[inline]
    pub(crate) fn annulations(&self) -> u64 {
        self.annulations.load(Ordering::Acquire)
    }

    #[inline]
    pub(crate) fn vides(&self) -> bool {
        self.transactions.load(Ordering::Acquire) == 0
    }

    /// `read_recursive` : une lecture de la vue peut en appeler une autre pendant
    /// qu'un écrivain attend.
    pub(crate) fn lire(&self) -> RwLockReadGuard<'_, Etat> {
        self.etat.read_recursive()
    }

    /// À tenir le temps d'une création, d'une suppression ou d'une annulation.
    pub(crate) fn operation(&self) -> RwLockReadGuard<'_, ()> {
        self.operations.read_recursive()
    }

    /// Attend la fin des opérations en cours et retient les suivantes. À prendre
    /// AVANT [`Self::lire`].
    pub(crate) fn repos(&self) -> parking_lot::RwLockWriteGuard<'_, ()> {
        self.operations.write()
    }

    fn publier(&self, etat: &Etat) {
        let seule = match etat.par_tx.len() {
            1 => etat.par_tx.keys().next().copied().unwrap_or(0),
            _ => 0,
        };
        // Vers « plusieurs » : `seule` d'abord, qu'aucun lecteur ne se croie seul.
        self.seule.store(seule, Ordering::Release);
        self.transactions
            .store(etat.par_tx.len(), Ordering::Release);
    }

    fn inscrire<R>(&self, tx: u64, f: impl FnOnce(&mut Etat) -> R) -> R {
        let mut etat = self.etat.write();
        let nouvelle = !etat.par_tx.contains_key(&tx);
        let r = f(&mut etat);
        if nouvelle {
            self.publier(&etat);
        }
        r
    }

    pub(crate) fn noeud_cree(&self, tx: u64, id: NodeId) {
        self.inscrire(tx, |e| {
            e.par_tx.entry(tx).or_default().noeuds.insert(id);
            e.noeuds.entry(id).or_default().creee_par = Some(tx);
        });
    }

    pub(crate) fn arete_creee(&self, tx: u64, id: EdgeId) {
        self.inscrire(tx, |e| {
            e.par_tx.entry(tx).or_default().aretes.insert(id);
            e.aretes.entry(id).or_default().creee_par = Some(tx);
        });
    }

    pub(crate) fn propriete_noeud(
        &self,
        tx: u64,
        id: NodeId,
        cle: &PropertyKey,
        avant: impl FnOnce() -> Option<Value>,
    ) {
        self.inscrire(tx, |e| {
            e.par_tx.entry(tx).or_default().noeuds.insert(id);
            let t = e.noeuds.entry(id).or_default();
            inscrire_propriete(t, tx, cle, avant);
        });
    }

    pub(crate) fn propriete_arete(
        &self,
        tx: u64,
        id: EdgeId,
        cle: &PropertyKey,
        avant: impl FnOnce() -> Option<Value>,
    ) {
        self.inscrire(tx, |e| {
            e.par_tx.entry(tx).or_default().aretes.insert(id);
            let t = e.aretes.entry(id).or_default();
            inscrire_propriete(t, tx, cle, avant);
        });
    }

    pub(crate) fn etiquettes(
        &self,
        tx: u64,
        id: NodeId,
        avant: impl FnOnce() -> Vec<arcstr::ArcStr>,
    ) {
        self.inscrire(tx, |e| {
            e.par_tx.entry(tx).or_default().noeuds.insert(id);
            let t = e.noeuds.entry(id).or_default();
            if t.creee_par != Some(tx) && !t.etiquettes.porte(tx) {
                t.etiquettes.0.push((tx, avant()));
            }
        });
    }

    pub(crate) fn noeud_supprime(&self, tx: u64, id: NodeId, avant: impl FnOnce() -> Option<Node>) {
        self.inscrire(tx, |e| {
            e.par_tx.entry(tx).or_default().noeuds.insert(id);
            let t = e.noeuds.entry(id).or_default();
            if t.creee_par != Some(tx) && !t.suppression.porte(tx) {
                t.suppression.0.push((tx, avant()));
            }
        });
    }

    pub(crate) fn arete_supprimee(
        &self,
        tx: u64,
        id: EdgeId,
        avant: impl FnOnce() -> Option<Edge>,
    ) {
        self.inscrire(tx, |e| {
            e.par_tx.entry(tx).or_default().aretes.insert(id);
            let t = e.aretes.entry(id).or_default();
            if t.creee_par == Some(tx) || t.suppression.porte(tx) {
                return;
            }
            let arete = avant();
            if let Some(a) = &arete {
                for bout in [a.src, a.dst] {
                    let coupees = e.coupees.entry(bout).or_default();
                    if !coupees.contains(&id) {
                        coupees.push(id);
                    }
                }
            }
            t.suppression.0.push((tx, arete));
        });
    }

    /// Une écriture HORS transaction sur une propriété en attente est validée à
    /// l'instant : c'est elle que les autres doivent lire.
    pub(crate) fn ecrite_hors_transaction_noeud(
        &self,
        id: NodeId,
        cle: &PropertyKey,
        valeur: Option<&Value>,
    ) {
        if self.vides() {
            return;
        }
        let mut etat = self.etat.write();
        if let Some(p) = (etat.noeuds.get_mut(&id)).and_then(|t| t.proprietes.get_mut(cle)) {
            for (_, avant) in &mut p.0 {
                *avant = valeur.cloned();
            }
        }
    }

    /// Pendant de [`Self::ecrite_hors_transaction_noeud`] pour une arête.
    pub(crate) fn ecrite_hors_transaction_arete(
        &self,
        id: EdgeId,
        cle: &PropertyKey,
        valeur: Option<&Value>,
    ) {
        if self.vides() {
            return;
        }
        let mut etat = self.etat.write();
        if let Some(p) = (etat.aretes.get_mut(&id)).and_then(|t| t.proprietes.get_mut(cle)) {
            for (_, avant) in &mut p.0 {
                *avant = valeur.cloned();
            }
        }
    }

    /// Fin de `tx`, d'un seul tenant : aucun lecteur ne la voit à moitié validée.
    pub(crate) fn clore(&self, tx: u64, validee: bool, zones: &impl Zones) {
        if self.vides() {
            return;
        }
        let mut etat = self.etat.write();
        let Some(entites) = etat.par_tx.remove(&tx) else {
            return;
        };
        for id in entites.noeuds {
            let Some(t) = etat.noeuds.get_mut(&id) else {
                continue;
            };
            clore_proprietes(t, tx, validee, |cle| zones.propriete_noeud(id, cle));
            if validee {
                t.etiquettes.valider(tx, || zones.etiquettes(id));
                t.suppression.valider(tx, || zones.noeud(id));
            } else {
                t.etiquettes.annuler(tx);
                t.suppression.annuler(tx);
            }
            if t.inutile() {
                etat.noeuds.remove(&id);
            }
        }
        for id in entites.aretes {
            let Some(t) = etat.aretes.get_mut(&id) else {
                continue;
            };
            clore_proprietes(t, tx, validee, |cle| zones.propriete_arete(id, cle));
            if validee {
                t.suppression.valider(tx, || zones.arete(id));
            } else {
                t.suppression.annuler(tx);
            }
            let (suppressions, inutile) = (!t.suppression.0.is_empty(), t.inutile());
            if inutile {
                etat.aretes.remove(&id);
            }
            if !suppressions {
                etat.coupees.retain(|_, ids| {
                    ids.retain(|autre| *autre != id);
                    !ids.is_empty()
                });
            }
        }
        if !validee {
            self.annulations.fetch_add(1, Ordering::AcqRel);
        }
        self.publier(&etat);
    }
}

fn inscrire_propriete<E>(
    t: &mut Touchee<E>,
    tx: u64,
    cle: &PropertyKey,
    avant: impl FnOnce() -> Option<Value>,
) {
    // Une entité que la transaction a créée n'existe pour personne d'autre.
    if t.creee_par == Some(tx) {
        return;
    }
    let pile = t.proprietes.entry(cle.clone()).or_default();
    if !pile.porte(tx) {
        pile.0.push((tx, avant()));
    }
}

fn clore_proprietes<E>(
    t: &mut Touchee<E>,
    tx: u64,
    validee: bool,
    ecrit: impl Fn(&PropertyKey) -> Option<Value>,
) {
    if t.creee_par == Some(tx) {
        t.creee_par = None;
    }
    t.proprietes.retain(|cle, pile| {
        if validee {
            pile.valider(tx, || ecrit(cle));
        } else {
            pile.annuler(tx);
        }
        !pile.0.is_empty()
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pile(entrees: &[(u64, i32)]) -> Pile<i32> {
        Pile(entrees.to_vec())
    }

    /// Deux transactions écrivent la même donnée : 0 validé, 7 écrit 1, 8 écrit 2.
    #[test]
    fn chacun_voit_le_valide_et_le_sien() {
        let p = pile(&[(7, 0), (8, 1)]);
        assert_eq!(p.vue(0), Some(&0));
        assert_eq!(p.vue(9), Some(&0));
        assert_eq!(p.vue(7), Some(&1));
        assert_eq!(p.vue(8), None, "ce que portent les zones");
    }

    #[test]
    fn valider_ou_annuler_dans_chaque_ordre() {
        let mut p = pile(&[(7, 0), (8, 1)]);
        p.valider(7, || unreachable!("8 garde ce que 7 a écrit"));
        assert_eq!(p.vue(0), Some(&1));

        let mut p = pile(&[(7, 0), (8, 1)]);
        p.valider(8, || 2);
        assert_eq!(p.vue(0), Some(&2));

        let mut p = pile(&[(7, 0), (8, 1)]);
        p.annuler(7);
        assert_eq!(p.vue(0), Some(&0), "le 1 de 7 n'a jamais existé");

        let mut p = pile(&[(7, 0), (8, 1)]);
        p.annuler(8);
        assert_eq!(p.vue(0), Some(&0));
        assert_eq!(p.vue(7), None);
    }
}
