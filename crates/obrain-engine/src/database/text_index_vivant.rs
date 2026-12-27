//! Un index texte suit les écritures, d'où qu'elles viennent (obrain-db/obrain#685).
//!
//! Seule l'API directe l'entretenait : un `SET` ou un `INSERT` par requête ne l'atteignait pas,
//! et l'ancien texte d'un nœud restait trouvable. L'observateur est prévenu par le store, à ses
//! points uniques d'écriture, comme ceux des index vectoriels et spatiaux.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Weak};

use obrain_common::types::{EdgeId, NodeId, PropertyKey, Value};
use obrain_core::graph::GraphStore;
use obrain_core::index::text::{BM25Config, InvertedIndex};
use obrain_substrate::SubstrateStore;
use parking_lot::{Mutex, RwLock, RwLockWriteGuard};

use super::cle_index::{cle_index, lire_cle, porte_sur};

pub(super) type IndexTexte = Arc<RwLock<InvertedIndex>>;
/// Les index texte d'une base, par `étiquette:propriété`.
pub(super) type RegistreTexte = RwLock<HashMap<String, IndexTexte>>;

/// Les index texte qui se bâtissent.
///
/// Bâtir lit toute une étiquette, parfois des minutes : une écriture n'attend pas. Elle laisse
/// son nœud ici, et l'index le relit avant de se dire prêt. Sans cela, ce qui s'écrivait derrière
/// le balayage était perdu.
#[derive(Default)]
pub(super) struct ConstructionsTexte {
    /// Une construction à la fois : deux sur le même couple se prendraient leurs nœuds.
    une_seule: Mutex<()>,
    /// Les nœuds écrits depuis le début de la construction, par clé d'index.
    en_attente: Mutex<HashMap<String, HashSet<NodeId>>>,
}

impl ConstructionsTexte {
    /// L'index `cle` se bâtit-il ? `id` lui est alors laissé.
    fn attendre(&self, cle: &str, id: NodeId) -> bool {
        let mut en_attente = self.en_attente.lock();
        let noeuds = en_attente.get_mut(cle);
        noeuds.map(|noeuds| noeuds.insert(id)).is_some()
    }

    /// Bâtit l'index de `:label(propriete)`, l'installe, et passe ce qu'il contient à `publier`.
    /// Une recherche attend qu'il soit prêt. `sauf_si_present` : un autre fil a pu le bâtir
    /// pendant qu'on attendait son tour.
    pub(super) fn batir<R>(
        &self,
        registre: &RegistreTexte,
        store: &SubstrateStore,
        (label, propriete): (&str, &str),
        sauf_si_present: bool,
        publier: impl FnOnce(&InvertedIndex) -> R,
    ) -> Option<R> {
        let cle = cle_index(label, propriete);
        let _une_seule = self.une_seule.lock();
        if sauf_si_present && registre.read().contains_key(&cle) {
            return None;
        }
        let index: IndexTexte = Arc::new(RwLock::new(InvertedIndex::new(BM25Config::default())));
        let mut garde = index.write();
        self.en_attente.lock().insert(cle.clone(), HashSet::new());
        registre.write().insert(cle.clone(), Arc::clone(&index));
        // Un nœud à la fois : la chaîne est relâchée après insertion. Sur une étiquette de huit
        // millions de documents, tout charger d'un coup allouerait autant de chaînes.
        for id in store.nodes_by_label(label) {
            relire(store, &mut garde, id, label, propriete);
            #[cfg(test)]
            tests::apres_un_noeud(id);
        }
        loop {
            let ecrits = {
                let mut en_attente = self.en_attente.lock();
                match en_attente.get_mut(&cle).map(std::mem::take) {
                    Some(ecrits) if !ecrits.is_empty() => ecrits,
                    // Plus rien : les écritures suivantes attendent l'index lui-même.
                    _ => {
                        en_attente.remove(&cle);
                        break;
                    }
                }
            };
            for id in ecrits {
                relire(store, &mut garde, id, label, propriete);
            }
        }
        Some(publier(&garde))
    }
}

/// Met l'entrée de `id` au niveau du store : porte-t-il l'étiquette, et quel texte ?
///
/// Une notification dit que `id` a pu changer, pas ce qu'il est devenu : elles arrivent dans le
/// désordre. L'état se relit sous le verrou de l'index, donc le dernier à passer lit le dernier
/// état.
fn relire(
    store: &SubstrateStore,
    index: &mut RwLockWriteGuard<'_, InvertedIndex>,
    id: NodeId,
    label: &str,
    propriete: &str,
) {
    let porte = store.node_has_label(id, label).unwrap_or(false);
    let valeur = porte.then(|| store.get_node_property(id, &PropertyKey::new(propriete)));
    match valeur.flatten() {
        Some(Value::String(texte)) => index.insert(id, &texte),
        _ => {
            index.remove(id);
        }
    }
}

/// Prévenu de chaque écriture de nœud par le store, qui le détient : lui ne le tient que par un
/// `Weak`.
pub(super) struct ObservateurIndexTexte {
    pub(super) registre: Arc<RegistreTexte>,
    pub(super) constructions: Arc<ConstructionsTexte>,
    pub(super) store: Weak<SubstrateStore>,
}

impl ObservateurIndexTexte {
    /// `id` a pu changer pour les index dont la clé répond à `concerne`.
    fn rafraichir(&self, id: NodeId, concerne: impl Fn(&str) -> bool) {
        let concernes: Vec<(String, IndexTexte)> = {
            let registre = self.registre.read();
            if registre.is_empty() {
                return;
            }
            (registre.iter())
                .filter(|(cle, _)| concerne(cle))
                .map(|(cle, index)| (cle.clone(), Arc::clone(index)))
                .collect()
        };
        if concernes.is_empty() {
            return;
        }
        let Some(store) = self.store.upgrade() else {
            return;
        };
        for (cle, index) in concernes {
            if self.constructions.attendre(&cle, id) {
                continue;
            }
            let Some((label, propriete)) = lire_cle(&cle) else {
                continue;
            };
            relire(&store, &mut index.write(), id, &label, propriete);
        }
    }
}

impl obrain_substrate::StoreMutationObserver for ObservateurIndexTexte {
    fn node_created(&self, _id: NodeId, _epoch: u64) {}

    fn edge_created(&self, _id: EdgeId, _src: NodeId, _dst: NodeId, _epoch: u64) {}

    fn node_property_set(&self, id: NodeId, key: &str) {
        self.rafraichir(id, |cle| porte_sur(cle, key));
    }

    fn node_property_removed(&self, id: NodeId, key: &str) {
        self.rafraichir(id, |cle| porte_sur(cle, key));
    }

    fn node_deleted(&self, id: NodeId) {
        self.rafraichir(id, |_| true);
    }

    fn node_revived(&self, id: NodeId) {
        self.rafraichir(id, |_| true);
    }

    fn node_label_added(&self, id: NodeId, label: &str) {
        let prefixe = cle_index(label, "");
        self.rafraichir(id, |cle| cle.starts_with(&prefixe));
    }

    fn node_label_removed(&self, id: NodeId, label: &str) {
        self.node_label_added(id, label);
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;
    use crate::ObrainDB;

    type Crochet = Box<dyn FnMut(NodeId)>;

    thread_local! {
        /// Joué par la construction de CE fil, après chaque nœud lu.
        static CROCHET: RefCell<Option<Crochet>> = const { RefCell::new(None) };
    }

    pub(super) fn apres_un_noeud(id: NodeId) {
        // Pris le temps de l'appel : il écrit, et une écriture peut bâtir un index.
        if let Some(mut crochet) = CROCHET.with(|c| c.borrow_mut().take()) {
            crochet(id);
            CROCHET.with(|c| *c.borrow_mut() = Some(crochet));
        }
    }

    /// Chaque écriture vise un nœud que le balayage a déjà lu. Elle n'attend pas la fin de la
    /// construction (ce fil la tient : il se bloquerait), et l'index la connaît une fois prêt.
    #[test]
    fn ce_qui_s_ecrit_derriere_le_balayage_n_est_pas_perdu() {
        let db = Arc::new(ObrainDB::new_in_memory());
        let texte = |t: &str| [("t", Value::from(t))];
        let noeuds: Vec<NodeId> = (0..5)
            .map(|_| db.create_node_with_props(&["Doc"], texte("alpha")))
            .collect();
        let ailleurs = db.create_node_with_props(&["Autre"], texte("delta"));
        let (base, lus) = (Arc::clone(&db), noeuds.clone());
        CROCHET.with(|c| {
            *c.borrow_mut() = Some(Box::new(move |id| {
                let rang = lus.iter().position(|n| *n == id).unwrap();
                match rang {
                    1 => base.set_node_property(lus[0], "t", Value::from("beta")),
                    2 => assert!(base.delete_node(lus[1])),
                    3 => assert!(base.remove_node_label(lus[2], "Doc")),
                    4 => {
                        base.create_node_with_props(&["Doc"], [("t", Value::from("gamma"))]);
                        assert!(base.add_node_label(ailleurs, "Doc"));
                    }
                    _ => {}
                }
            }));
        });
        db.create_text_index("Doc", "t").unwrap();
        CROCHET.with(|c| *c.borrow_mut() = None);
        let trouves = |terme: &str| -> Vec<NodeId> {
            let mut l: Vec<NodeId> = (db.text_search("Doc", "t", terme, 10).unwrap().into_iter())
                .map(|(id, _)| id)
                .collect();
            l.sort_unstable();
            l
        };
        assert_eq!(trouves("alpha"), [noeuds[3], noeuds[4]]);
        assert_eq!(trouves("beta"), [noeuds[0]]);
        assert_eq!(trouves("gamma").len(), 1);
        assert_eq!(trouves("delta"), [ailleurs]);
        // Rien n'attend plus : l'écriture suivante atteint l'index elle-même.
        assert!(db.constructions_texte.en_attente.lock().is_empty());
        db.set_node_property(noeuds[4], "t", Value::from("beta"));
        assert_eq!(trouves("beta"), [noeuds[0], noeuds[4]]);
    }
}
