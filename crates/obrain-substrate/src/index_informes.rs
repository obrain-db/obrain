//! ── CE QUE LES INDEX DU MOTEUR DOIVENT APPRENDRE DES PAIRS (obrain#708) ─────
//!
//! Les index texte, vectoriels et spatiaux vivent dans le moteur, qui les tient à jour par les
//! notifications du store ([`crate::store::StoreMutationObserver`]). Une écriture d'un autre
//! processus n'en produit aucune : `suivi_pairs` la lit au WAL, et la retient ici. Une recherche
//! demande qu'on prévienne les index avant de les lire.
//!
//! ## Pourquoi pas dès la lecture du WAL
//!
//! N'importe quelle lecture du store peut la déclencher, y compris celle que fait le moteur en
//! tenant le verrou d'un index qu'il bâtit. Prévenir là se bloquerait contre lui. Une recherche,
//! elle, ne tient rien.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use obrain_common::types::{NodeId, PropertyKey};
use obrain_common::utils::hash::FxHashSet;
use parking_lot::Mutex;

/// Ce qui a changé d'un nœud.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Quoi {
    Propriete(PropertyKey),
    Etiquettes,
    /// Créé, supprimé, ou rendu par une annulation.
    Tout,
}

/// Un nœud qu'un pair a écrit.
pub(crate) type Ecrit = (NodeId, Quoi);

/// Au-delà, relire toute la base coûte moins que de tenir la liste.
const PLAFOND: usize = 1 << 20;

/// À dire aux index.
pub(crate) enum ADire {
    Noeuds(Vec<(NodeId, Option<PropertyKey>)>),
    /// Une part de ce que les pairs ont écrit est inconnue.
    Tout,
}

#[derive(Default)]
struct Retenu {
    tout: bool,
    ecrits: FxHashSet<(NodeId, Option<PropertyKey>)>,
    /// Trames lues, donc publiées, avant que leur écriture ait forcément atteint la zone.
    a_revoir: VecDeque<(Instant, NodeId)>,
}

#[derive(Default)]
pub(crate) struct IndexInformes {
    /// Une recherche a eu lieu, ou un index se bâtit. Avant, il n'y a personne à prévenir.
    suivis: AtomicBool,
    retenu: Mutex<Retenu>,
    reste: AtomicBool,
    /// Tenu par qui prévient les index : une recherche concurrente attend qu'ils le soient.
    tour: Mutex<()>,
}

impl IndexInformes {
    /// À partir d'ici, ce que les pairs écrivent est retenu.
    pub(crate) fn suivre(&self) {
        if !self.suivis.load(Ordering::Acquire) {
            self.suivis.store(true, Ordering::Release);
        }
    }

    /// Validé, et dans les zones.
    pub(crate) fn retenir(&self, ecrits: &[Ecrit]) {
        if ecrits.is_empty() || !self.suivis.load(Ordering::Acquire) {
            return;
        }
        let mut retenu = self.retenu.lock();
        for (id, quoi) in ecrits {
            let cle = match quoi {
                Quoi::Propriete(cle) => Some(cle.clone()),
                Quoi::Etiquettes | Quoi::Tout => None,
            };
            retenu.ajouter(*id, cle);
        }
        self.reste.store(true, Ordering::Release);
    }

    /// Hors transaction : la trame peut précéder l'écriture. Le nœud se relit maintenant, et
    /// une seconde fois quand elle est sûrement posée.
    pub(crate) fn retenir_hors_transaction(&self, id: NodeId, pose: Duration) {
        if !self.suivis.load(Ordering::Acquire) {
            return;
        }
        let mut retenu = self.retenu.lock();
        retenu.reprendre_les_posees(pose);
        retenu.ajouter(id, None);
        retenu.a_revoir.push_back((Instant::now(), id));
        self.reste.store(true, Ordering::Release);
    }

    /// Des nœuds attendent encore d'être relus.
    pub(crate) fn reste(&self) -> bool {
        self.reste.load(Ordering::Acquire)
    }

    /// Un segment du WAL a disparu sans avoir été lu jusqu'au bout.
    pub(crate) fn tout_retenir(&self) {
        if self.suivis.load(Ordering::Acquire) {
            self.retenu.lock().tout_oublier();
            self.reste.store(true, Ordering::Release);
        }
    }

    /// Passe à `dire` ce qui est retenu. Au retour, ce que les pairs avaient écrit à l'appel est
    /// connu des index, par ce fil ou par un autre.
    pub(crate) fn dire(&self, pose: Duration, dire: impl FnOnce(ADire)) {
        let _tour = self.tour.lock();
        if !self.reste.load(Ordering::Acquire) {
            return;
        }
        let a_dire = {
            let mut retenu = self.retenu.lock();
            let a_dire = retenu.prendre(pose);
            self.reste
                .store(!retenu.a_revoir.is_empty(), Ordering::Release);
            a_dire
        };
        if !matches!(&a_dire, ADire::Noeuds(n) if n.is_empty()) {
            dire(a_dire);
        }
    }
}

impl Retenu {
    fn ajouter(&mut self, id: NodeId, cle: Option<PropertyKey>) {
        if self.tout {
            return;
        }
        self.ecrits.insert((id, cle));
        if self.ecrits.len() > PLAFOND {
            self.tout_oublier();
        }
    }

    /// Tout sera relu : la liste ne sert plus.
    fn tout_oublier(&mut self) {
        self.tout = true;
        self.ecrits = FxHashSet::default();
    }

    /// Celles qui sont posées depuis se relisent comme les autres.
    fn reprendre_les_posees(&mut self, pose: Duration) {
        while let Some((quand, id)) = self.a_revoir.front().copied()
            && quand.elapsed() >= pose
        {
            self.a_revoir.pop_front();
            self.ajouter(id, None);
        }
    }

    fn prendre(&mut self, pose: Duration) -> ADire {
        self.reprendre_les_posees(pose);
        let ecrits = std::mem::take(&mut self.ecrits);
        if std::mem::take(&mut self.tout) {
            return ADire::Tout;
        }
        ADire::Noeuds(ecrits.into_iter().collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dits(index: &IndexInformes, pose: Duration) -> Option<Vec<(u64, Option<String>)>> {
        let mut recu = Some(Vec::new());
        index.dire(pose, |a_dire| {
            recu = match a_dire {
                ADire::Tout => None,
                ADire::Noeuds(n) => Some(
                    n.into_iter()
                        .map(|(id, cle)| (id.0, cle.map(|c| c.as_str().to_string())))
                        .collect(),
                ),
            };
        });
        if let Some(l) = &mut recu {
            l.sort();
        }
        recu
    }

    #[test]
    fn chaque_changement_est_dit_une_fois() {
        let index = IndexInformes::default();
        let cle = |c: &str| Quoi::Propriete(PropertyKey::new(c));
        index.retenir(&[(NodeId(1), Quoi::Tout)]);
        assert_eq!(
            dits(&index, Duration::ZERO),
            Some(vec![]),
            "personne à prévenir"
        );
        index.suivre();
        index.retenir(&[(NodeId(1), cle("t")), (NodeId(1), cle("t"))]);
        index.retenir(&[(NodeId(2), Quoi::Etiquettes), (NodeId(2), Quoi::Tout)]);
        let attendu = vec![(1, Some("t".to_string())), (2, None)];
        assert_eq!(dits(&index, Duration::ZERO), Some(attendu));
        assert_eq!(dits(&index, Duration::ZERO), Some(vec![]));
    }

    #[test]
    fn hors_transaction_il_se_relit_une_fois_pose() {
        let index = IndexInformes::default();
        index.suivre();
        let longtemps = Duration::from_secs(3600);
        index.retenir_hors_transaction(NodeId(7), longtemps);
        assert_eq!(dits(&index, longtemps), Some(vec![(7, None)]));
        assert_eq!(dits(&index, longtemps), Some(vec![]), "pas encore posé");
        assert_eq!(dits(&index, Duration::ZERO), Some(vec![(7, None)]));
        assert!(!index.reste.load(Ordering::Acquire));
        // Personne ne cherche : la file ne s'allonge pas.
        for _ in 0..100 {
            index.retenir_hors_transaction(NodeId(7), Duration::ZERO);
        }
        assert_eq!(index.retenu.lock().a_revoir.len(), 1);
    }

    #[test]
    fn au_dela_du_plafond_tout_se_relit() {
        let index = IndexInformes::default();
        index.suivre();
        let ecrits: Vec<Ecrit> = (0..=PLAFOND as u64)
            .map(|i| (NodeId(i), Quoi::Tout))
            .collect();
        index.retenir(&ecrits);
        assert_eq!(dits(&index, Duration::ZERO), None);
        index.retenir(&ecrits[..1]);
        assert_eq!(
            dits(&index, Duration::ZERO),
            Some(vec![(0, None)]),
            "la suite se dit"
        );
        index.tout_retenir();
        assert_eq!(dits(&index, Duration::ZERO), None);
    }
}
