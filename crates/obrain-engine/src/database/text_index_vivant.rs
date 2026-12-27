//! Un index texte suit les écritures, d'où qu'elles viennent (obrain-db/obrain#685).
//!
//! Seule l'API directe l'entretenait : un `SET` ou un `INSERT` par requête ne l'atteignait pas,
//! et l'ancien texte d'un nœud restait trouvable. L'observateur est prévenu par le store, à ses
//! points uniques d'écriture, comme ceux des index vectoriels et spatiaux.
//!
//! Un index déclaré est au registre dès l'ouverture, sans son contenu : la première recherche le
//! lit de son fichier, ou le bâtit. D'ici là, ce qui s'écrit lui laisse les nœuds à relire.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock, Weak};

use obrain_common::types::{EdgeId, NodeId, PropertyKey, Value};
use obrain_core::graph::GraphStore;
use obrain_core::index::text::{BM25Config, InvertedIndex};
use obrain_substrate::SubstrateStore;
use parking_lot::{Mutex, RwLock};

use super::cle_index::{cle_index, porte_sur};
use super::index_gardes::{Empreinte, dater_pour};
use super::text_index_persist::{FichierTexte, Garde, charger, ecrire, garder};

/// Les index texte d'une base, par `étiquette:propriété`.
#[derive(Default)]
pub(super) struct RegistreTexte {
    index: RwLock<HashMap<String, Arc<IndexTexte>>>,
    /// Lus d'un fichier depuis l'ouverture.
    pub(super) charges: AtomicUsize,
    /// Écrits en entier depuis l'ouverture.
    pub(super) persistes: AtomicUsize,
}

impl RegistreTexte {
    /// L'index de `:label(propriete)`, s'il existe. Un autre processus a pu le déclarer depuis
    /// l'ouverture.
    pub(super) fn trouver(
        &self,
        store: &SubstrateStore,
        label: &str,
        propriete: &str,
    ) -> Option<Arc<IndexTexte>> {
        let cle = cle_index(label, propriete);
        if let Some(index) = self.index.read().get(&cle) {
            return Some(Arc::clone(index));
        }
        let declare = (store.declarations_index().iter())
            .any(|d| d.genre == "text" && d.label == label && d.propriete == propriete);
        declare.then(|| self.declarer(label, propriete))
    }

    /// Un index déclaré a sa place, et suit les écritures.
    pub(super) fn declarer(&self, label: &str, propriete: &str) -> Arc<IndexTexte> {
        let mut index = self.index.write();
        let place = index.entry(cle_index(label, propriete));
        Arc::clone(place.or_insert_with(|| Arc::new(IndexTexte::neuf(label, propriete))))
    }

    /// Bâtit l'index de `:label(propriete)` à neuf, à la place de celui qu'il y a.
    pub(super) fn batir(&self, store: &SubstrateStore, label: &str, propriete: &str) {
        let index = Arc::new(IndexTexte::neuf(label, propriete));
        let place = cle_index(label, propriete);
        // Avant de lire le store : il reçoit les écritures dès maintenant.
        self.index.write().insert(place, Arc::clone(&index));
        index.preparer(store, || index.balayer(self, store));
    }

    pub(super) fn retirer(&self, label: &str, propriete: &str) -> bool {
        (self.index.write())
            .remove(&cle_index(label, propriete))
            .is_some()
    }

    pub(super) fn contient(&self, label: &str, propriete: &str) -> bool {
        self.index.read().contains_key(&cle_index(label, propriete))
    }

    /// Ceux dont le contenu est en mémoire.
    pub(super) fn ouverts(&self) -> Vec<Arc<IndexTexte>> {
        let mut index = self.ceux(|_| true);
        index.retain(|index| index.contenu.get().is_some());
        index
    }

    /// Ceux dont la clé répond à `concerne`.
    fn ceux(&self, concerne: impl Fn(&str) -> bool) -> Vec<Arc<IndexTexte>> {
        (self.index.read().iter())
            .filter(|(cle, _)| concerne(cle))
            .map(|(_, index)| Arc::clone(index))
            .collect()
    }
}

pub(super) struct IndexTexte {
    label: String,
    propriete: String,
    contenu: OnceLock<RwLock<InvertedIndex>>,
    /// Tenu par qui lit ou bâtit le contenu : les autres recherches l'attendent.
    preparation: Mutex<()>,
    /// Ce qui s'écrit tant que le contenu n'est pas là.
    a_relire: Mutex<ARelire>,
    /// Ce que porte son fichier, s'il a été lu ou écrit.
    fichier: Mutex<Option<FichierTexte>>,
}

#[derive(Default)]
struct ARelire {
    noeuds: HashSet<NodeId>,
    /// Des nœuds ont changé qu'on ne sait pas nommer, pendant que le contenu se prépare.
    tout: bool,
}

impl IndexTexte {
    fn neuf(label: &str, propriete: &str) -> Self {
        Self {
            label: label.to_string(),
            propriete: propriete.to_string(),
            contenu: OnceLock::new(),
            preparation: Mutex::default(),
            a_relire: Mutex::default(),
            fichier: Mutex::default(),
        }
    }

    fn couple(&self) -> (&str, &str) {
        (&self.label, &self.propriete)
    }

    /// Le contenu. La première recherche le lit de son fichier, ou le bâtit.
    pub(super) fn ouvrir(
        &self,
        registre: &RegistreTexte,
        store: &SubstrateStore,
    ) -> &RwLock<InvertedIndex> {
        let lire = || match charger(store, self.couple()) {
            Some((index, fichier)) => {
                *self.fichier.lock() = Some(fichier);
                registre.charges.fetch_add(1, Ordering::Relaxed);
                index
            }
            None => self.balayer(registre, store),
        };
        self.preparer(store, lire)
    }

    /// Installe ce que rend `lire`, une fois relus les nœuds écrits entre-temps.
    fn preparer(
        &self,
        store: &SubstrateStore,
        lire: impl FnOnce() -> InvertedIndex,
    ) -> &RwLock<InvertedIndex> {
        if let Some(contenu) = self.contenu.get() {
            return contenu;
        }
        let _seul = self.preparation.lock();
        if let Some(contenu) = self.contenu.get() {
            return contenu;
        }
        // Abandonner la requête qui le demande tronquerait un index que les suivantes croiront.
        let _jusqu_au_bout = obrain_common::utils::cancel::frontiere(Some(true), None);
        let mut index = lire();
        loop {
            let mut a_relire = self.a_relire.lock();
            if a_relire.noeuds.is_empty() && !a_relire.tout {
                // Sous ce verrou : l'écriture suivante trouve le contenu.
                return self.contenu.get_or_init(|| RwLock::new(index));
            }
            let ARelire { noeuds, tout } = std::mem::take(&mut *a_relire);
            drop(a_relire);
            let noeuds = if tout {
                self.tous(store, &index)
            } else {
                noeuds.into_iter().collect()
            };
            for noeud in noeuds {
                relire(store, &mut index, noeud, self.couple());
            }
        }
    }

    /// Les nœuds que l'index contient, ou devrait contenir.
    fn tous(&self, store: &SubstrateStore, index: &InvertedIndex) -> Vec<NodeId> {
        let mut noeuds = store.nodes_by_label(&self.label);
        noeuds.extend(index.documents());
        noeuds.sort_unstable();
        noeuds.dedup();
        noeuds
    }

    /// Bâtit le contenu en lisant toute l'étiquette, et le garde sur disque.
    fn balayer(&self, registre: &RegistreTexte, store: &SubstrateStore) -> InvertedIndex {
        // Avant le balayage : une écriture faite pendant qu'il lit suit cette date.
        let empreinte = dater_pour(store, &self.propriete);
        let mut index = InvertedIndex::new(BM25Config::default());
        // Un nœud à la fois : la chaîne est relâchée après insertion. Sur une étiquette de huit
        // millions de documents, tout charger d'un coup allouerait autant de chaînes.
        for id in store.nodes_by_label(&self.label) {
            relire(store, &mut index, id, self.couple());
            #[cfg(test)]
            tests::apres_un_noeud(id);
        }
        let fichier = empreinte.and_then(|date| ecrire(store, self.couple(), &index, date));
        if fichier.is_some() {
            registre.persistes.fetch_add(1, Ordering::Relaxed);
        }
        *self.fichier.lock() = fichier;
        index
    }

    /// À la fermeture. Un index que personne n'a ouvert garde son fichier tel quel : la
    /// prochaine session relira ce qui lui manque.
    pub(super) fn garder(
        &self,
        registre: &RegistreTexte,
        store: &SubstrateStore,
        empreinte: Empreinte,
    ) {
        let Some(contenu) = self.contenu.get() else {
            return;
        };
        let mut fichier = self.fichier.lock();
        match garder(store, self.couple(), &contenu.read(), *fichier, empreinte) {
            Garde::Laisse => {}
            Garde::Redate(porte) => *fichier = Some(porte),
            Garde::Ecrit(porte) => {
                registre.persistes.fetch_add(1, Ordering::Relaxed);
                *fichier = Some(porte);
            }
        }
    }

    /// Le contenu s'il est là, sinon `noter` ce qu'il devra relire.
    fn contenu_ou(&self, noter: impl FnOnce(&mut ARelire)) -> Option<&RwLock<InvertedIndex>> {
        if let Some(contenu) = self.contenu.get() {
            return Some(contenu);
        }
        let mut a_relire = self.a_relire.lock();
        let contenu = self.contenu.get();
        if contenu.is_none() {
            noter(&mut a_relire);
        }
        contenu
    }

    /// `id` a pu changer.
    fn a_change(&self, store: &SubstrateStore, id: NodeId) {
        let noter = |a_relire: &mut ARelire| {
            a_relire.noeuds.insert(id);
        };
        if let Some(contenu) = self.contenu_ou(noter) {
            relire(store, &mut contenu.write(), id, self.couple());
        }
    }

    /// Des nœuds ont pu changer, on ne sait pas lesquels.
    fn tout_a_change(&self, store: &SubstrateStore) {
        // Un contenu que personne ne prépare lira la base telle qu'elle est maintenant. Celui
        // qu'on prépare l'a peut-être déjà lue, et ce fil est peut-être celui qui le prépare :
        // ne pas l'attendre.
        let en_preparation = self.preparation.try_lock().is_none();
        let Some(contenu) = self.contenu_ou(|a_relire| a_relire.tout |= en_preparation) else {
            return;
        };
        let noeuds = self.tous(store, &contenu.read());
        for id in noeuds {
            relire(store, &mut contenu.write(), id, self.couple());
        }
    }
}

/// Met l'entrée de `id` au niveau du store : porte-t-il l'étiquette, et quel texte ?
///
/// Une notification dit que `id` a pu changer, pas ce qu'il est devenu : elles arrivent dans le
/// désordre. L'état se relit sous le verrou de l'index, donc le dernier à passer lit le dernier
/// état.
pub(super) fn relire(
    store: &SubstrateStore,
    index: &mut InvertedIndex,
    id: NodeId,
    (label, propriete): (&str, &str),
) {
    let porte = store.node_has_label(id, label).unwrap_or(false);
    let valeur = porte.then(|| store.get_node_property(id, &PropertyKey::new(propriete)));
    match valeur.flatten() {
        Some(Value::String(texte)) => {
            index.insert_if_changed(id, &texte);
        }
        _ => {
            index.remove(id);
        }
    }
}

/// Prévenu de chaque écriture de nœud par le store, qui le détient : lui ne le tient que par un
/// `Weak`.
pub(super) struct ObservateurIndexTexte {
    pub(super) registre: Arc<RegistreTexte>,
    pub(super) store: Weak<SubstrateStore>,
}

impl ObservateurIndexTexte {
    /// `id` a pu changer pour les index dont la clé répond à `concerne`.
    fn rafraichir(&self, id: NodeId, concerne: impl Fn(&str) -> bool) {
        let concernes = self.registre.ceux(concerne);
        if concernes.is_empty() {
            return;
        }
        let Some(store) = self.store.upgrade() else {
            return;
        };
        for index in concernes {
            index.a_change(&store, id);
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

    fn node_changed_by_peer(&self, id: NodeId, key: Option<&str>) {
        self.rafraichir(id, |cle| key.is_none_or(|key| porte_sur(cle, key)));
    }

    fn any_node_changed_by_peer(&self) {
        let Some(store) = self.store.upgrade() else {
            return;
        };
        for index in self.registre.ceux(|_| true) {
            index.tout_a_change(&store);
        }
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
        // L'écriture suivante atteint l'index elle-même.
        db.set_node_property(noeuds[4], "t", Value::from("beta"));
        assert_eq!(trouves("beta"), [noeuds[0], noeuds[4]]);
    }
}
