//! Les index qui se bâtissent pendant que la base s'écrit.
//!
//! Bâtir lit toute une étiquette, parfois des minutes : une écriture n'attend pas. Elle laisse
//! son nœud ici, et l'index le relit avant de se dire prêt. Sans cela, ce qui s'écrivait derrière
//! le balayage était perdu.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering, fence};

use obrain_common::types::NodeId;
use parking_lot::{Mutex, MutexGuard};

/// Tranches de [`Constructions::entree`].
#[cfg(feature = "vector-index")]
const TRANCHES: usize = 64;

pub(super) struct Constructions {
    /// Une construction à la fois : deux sur le même couple se prendraient leurs nœuds.
    une_seule: Mutex<()>,
    /// Les nœuds écrits depuis le début de la construction, par clé d'index.
    en_attente: Mutex<HashMap<String, HashSet<NodeId>>>,
    /// Un index se bâtit. Chaque écriture de propriété le demande : sans cela, elles se
    /// suivraient toutes au verrou.
    en_cours: AtomicBool,
    #[cfg(feature = "vector-index")]
    entrees: [Mutex<()>; TRANCHES],
}

impl Default for Constructions {
    fn default() -> Self {
        Self {
            une_seule: Mutex::default(),
            en_attente: Mutex::default(),
            en_cours: AtomicBool::new(false),
            #[cfg(feature = "vector-index")]
            entrees: [const { Mutex::new(()) }; TRANCHES],
        }
    }
}

impl Constructions {
    /// Pour un index sans verrou propre : l'entrée de `id` s'y met à jour sous celui-ci, lecture
    /// du store comprise. Une notification dit que `id` a pu changer, pas ce qu'il est devenu :
    /// le dernier à passer lit le dernier état.
    #[cfg(feature = "vector-index")]
    pub(super) fn entree(&self, id: NodeId) -> MutexGuard<'_, ()> {
        self.entrees[(id.0 % TRANCHES as u64) as usize].lock()
    }

    /// Attend son tour de bâtir.
    pub(super) fn tour(&self) -> MutexGuard<'_, ()> {
        self.une_seule.lock()
    }

    /// Ce qui s'écrit à partir de maintenant pour l'index `cle` est retenu, jusqu'à ce que
    /// [`Construction::prendre`] n'ait plus rien à rendre, ou que la construction échoue.
    pub(super) fn commencer(&self, cle: &str) -> Construction<'_> {
        let mut en_attente = self.en_attente.lock();
        en_attente.insert(cle.to_string(), HashSet::new());
        self.en_cours.store(true, Ordering::SeqCst);
        drop(en_attente);
        // Ce drapeau, puis la lecture du store ; en face, l'écriture du store, puis la lecture
        // du drapeau : l'un des deux voit l'autre.
        fence(Ordering::SeqCst);
        Construction {
            constructions: self,
            cle: cle.to_string(),
        }
    }

    /// `id` a pu changer. Rend les index en construction dont la clé répond à `concerne`, à qui
    /// il est laissé.
    pub(super) fn retenir(&self, id: NodeId, concerne: impl Fn(&str) -> bool) -> Vec<String> {
        fence(Ordering::SeqCst);
        if !self.en_cours.load(Ordering::SeqCst) {
            return Vec::new();
        }
        (self.en_attente.lock().iter_mut())
            .filter(|(cle, _)| concerne(cle))
            .map(|(cle, noeuds)| {
                noeuds.insert(id);
                cle.clone()
            })
            .collect()
    }

    /// La construction de `cle` n'attend plus rien. Sous le verrou des attentes, où le drapeau
    /// se lève aussi.
    fn oublier(&self, en_attente: &mut HashMap<String, HashSet<NodeId>>, cle: &str) {
        en_attente.remove(cle);
        self.en_cours
            .store(!en_attente.is_empty(), Ordering::SeqCst);
    }

    #[cfg(test)]
    pub(super) fn aucune(&self) -> bool {
        self.en_attente.lock().is_empty()
    }
}

/// Un index en construction.
pub(super) struct Construction<'a> {
    constructions: &'a Constructions,
    cle: String,
}

impl Construction<'_> {
    /// Les nœuds retenus depuis la dernière fois. `None` : il n'y en a plus, et les écritures
    /// suivantes ne sont plus retenues. L'index doit alors déjà les recevoir.
    pub(super) fn prendre(&self) -> Option<HashSet<NodeId>> {
        let mut en_attente = self.constructions.en_attente.lock();
        let noeuds = en_attente.get_mut(&self.cle).map(std::mem::take);
        let noeuds = noeuds.filter(|noeuds| !noeuds.is_empty());
        if noeuds.is_none() {
            self.constructions.oublier(&mut en_attente, &self.cle);
        }
        noeuds
    }
}

impl Drop for Construction<'_> {
    /// Une construction qui échoue ne retient plus rien.
    fn drop(&mut self) {
        let mut en_attente = self.constructions.en_attente.lock();
        self.constructions.oublier(&mut en_attente, &self.cle);
    }
}
