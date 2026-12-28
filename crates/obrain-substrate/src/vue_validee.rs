//! ── LA VUE « VALIDÉ SEULEMENT » D'UNE SESSION (obrain#532) ──────────────────
//!
//! [`VueValidee`] rend à une session ce que les autres ont validé, plus ce que sa
//! propre transaction a écrit. Elle enveloppe le store ; les opérateurs ne savent
//! pas qu'elle est là.
//!
//! - Rien en attente chez les autres dans le domaine lu (le cas courant) : la
//!   lecture va au store, raccourcis compris, puis vérifie que c'est toujours vrai.
//!   Quelques lectures atomiques.
//! - Sinon [`Lente`] répond : la lecture du store, corrigée des seules entités
//!   touchées ([`crate::attente`]). Les comptes sont corrigés de même. Les autres
//!   raccourcis (histogrammes, index ordonnés d'une propriété en attente) se
//!   taisent : leurs appelants savent s'en passer.
//!
//! Une requête qui ne fait que lire la prend à son début, et la garde telle
//! ([`GraphStoreMut::instantane`], obrain#750). Une transaction, elle, n'est PAS un
//! instantané : deux de ses requêtes peuvent encadrer la validation d'une autre.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use arcstr::ArcStr;
use obrain_common::memory::arena::AllocError;
use obrain_common::types::{EdgeId, EpochId, NodeId, PropertyKey, TransactionId, Value};
use obrain_common::utils::hash::{FxHashMap, FxHashSet};
use obrain_core::graph::lpg::{CompareOp, Edge, Node};
use obrain_core::graph::traits::{Garde, PredicatTexte, TypesDemandes, VueDeLecture};
use obrain_core::graph::{Direction, ExternalEdge, GraphStore, GraphStoreMut};
use obrain_core::statistics::Statistics;

use crate::attente::{ARETES, Entite, Etat, Lecteur, NOEUDS, PROPS_ARETES, PROPS_NOEUDS, TOUT};
use crate::store::SubstrateStore;

/// Au-delà, un balayage que des annulations bousculent se refait sous le verrou.
const ESSAIS_BALAYAGE: usize = 3;
/// Au-delà, des pairs qui déclarent sans arrêt ne font plus refaire une lecture qui ne se
/// découpe pas. Ce qu'ils ont déclaré avant son dernier essai y est caché.
const ESSAIS_PAIRS: usize = 32;
/// Le même seuil, quand l'appelant sait s'en passer.
const ESSAIS_AVANT_REPLI: usize = 0;
/// Chaque tour ne relit que ce que des pairs ont touché pendant le précédent.
const TOURS_DE_REPRISE: usize = 100_000;
/// Lecture seule : combien de fois redemander un compte que les zones ne portent pas
/// encore. Chaque demande peut recompter toute la base : au-delà, mieux vaut la balayer.
const ESSAIS_COMPTE: usize = 2;

pub(crate) struct VueValidee {
    base: Arc<SubstrateStore>,
    /// La transaction de la session, 0 sans. Les identifiants ne resservent pas : un
    /// numéro resté là après la fin de sa transaction ne désigne plus personne.
    lecteur: Arc<AtomicU64>,
    /// Pour une requête qui ne fait que lire : ce qui est validé après son début lui est
    /// caché. `None` : elle voit tout ce qui est validé.
    instant: Option<Instantane>,
}

/// L'instant d'une requête. Tant qu'il est tenu, ce qu'il faut pour y lire est gardé.
struct Instantane {
    base: Arc<SubstrateStore>,
    instant: u64,
}

impl Drop for Instantane {
    fn drop(&mut self) {
        self.base.attentes().finir(self.instant, &*self.base);
    }
}

impl VueValidee {
    pub(crate) fn nouvelle(base: Arc<SubstrateStore>, lecteur: Arc<AtomicU64>) -> Self {
        Self {
            base,
            lecteur,
            instant: None,
        }
    }

    fn lecteur(&self) -> Lecteur {
        let tx = self.lecteur.load(Ordering::Acquire);
        match &self.instant {
            Some(i) => Lecteur {
                tx,
                instant: i.instant,
            },
            None => Lecteur::du_present(tx),
        }
    }

    /// `vite` sur le store s'il n'y a rien à cacher dans ces `domaines`, `lentement`
    /// sinon.
    ///
    /// La question se pose APRÈS la lecture : ce qu'une transaction écrit, elle l'a
    /// inscrit avant, ou déclaré si elle est d'un autre processus (obrain#648). Et une
    /// annulation survenue entre-temps a pu retirer ce qui vient d'être lu.
    #[inline]
    fn lire<R>(
        &self,
        domaines: u8,
        vite: impl FnOnce(&SubstrateStore) -> R,
        lentement: impl Fn(&Lente<'_>) -> R,
    ) -> R {
        let lecteur = self.lecteur();
        self.lire_vite(domaines, lecteur, vite).unwrap_or_else(|| {
            self.lire_lentement(domaines, lecteur, ESSAIS_PAIRS, lentement)
                .unwrap_or_else(|perimee| perimee)
        })
    }

    /// `None` : une autre transaction avait à cacher dans ces domaines.
    #[inline]
    fn lire_vite<R>(
        &self,
        domaines: u8,
        lecteur: Lecteur,
        vite: impl FnOnce(&SubstrateStore) -> R,
    ) -> Option<R> {
        let attentes = self.base.attentes();
        self.base.suivre_les_pairs();
        if !attentes.etrangeres(lecteur, domaines) {
            let annulations = attentes.annulations();
            let lu = vite(&self.base);
            std::sync::atomic::fence(Ordering::Acquire);
            self.base.suivre_les_pairs();
            if !attentes.etrangeres(lecteur, domaines)
                && attentes.annulations() == annulations
                && !self.base.lecture_a_refaire()
            {
                return Some(lu);
            }
        }
        None
    }

    /// Une lecture par entité, dans l'ordre d'`ids` : seules se relisent celles que des
    /// pairs touchent pendant qu'elle se fait.
    fn lire_lot<K: Copy, T>(
        &self,
        domaines: u8,
        ids: &[K],
        entite: impl Fn(K) -> Entite,
        vite: impl FnOnce(&SubstrateStore) -> Vec<T>,
        lentement: impl Fn(&Lente<'_>, &[K]) -> Vec<T>,
    ) -> Vec<T> {
        let lecteur = self.lecteur();
        if let Some(lus) = self.lire_vite(domaines, lecteur, vite) {
            return lus;
        }
        self.reprendre(
            lecteur,
            |v| lentement(v, ids),
            |v, lus, touchees| {
                let rangs: Vec<usize> = (0..ids.len())
                    .filter(|r| touchees.contains(&entite(ids[*r])))
                    .collect();
                let a_relire: Vec<K> = rangs.iter().map(|r| ids[*r]).collect();
                if !a_relire.is_empty() {
                    for (rang, relu) in rangs.into_iter().zip(lentement(v, &a_relire)) {
                        lus[rang] = relu;
                    }
                }
            },
        )
    }

    /// Les nœuds que `garder` retient : ceux que des pairs touchent pendant le balayage
    /// sont rejugés un à un.
    fn lire_ids(
        &self,
        domaines: u8,
        vite: impl FnOnce(&SubstrateStore) -> Vec<NodeId>,
        lentement: impl Fn(&Lente<'_>) -> Vec<NodeId>,
        garder: impl Fn(&Lente<'_>, &Etat, NodeId) -> bool,
    ) -> Vec<NodeId> {
        let lecteur = self.lecteur();
        if let Some(ids) = self.lire_vite(domaines, lecteur, vite) {
            return ids;
        }
        let (mut ids, verdicts) = self.reprendre(
            lecteur,
            |v| (lentement(v), FxHashMap::<NodeId, bool>::default()),
            |v, (_, verdicts), touchees| {
                let etat = self.base.attentes().lire();
                for touchee in touchees {
                    if let Entite::Noeud(id) = touchee {
                        verdicts.insert(*id, garder(v, &etat, *id));
                    }
                }
            },
        );
        if verdicts.is_empty() {
            return ids;
        }
        let mut ajoutes: FxHashSet<NodeId> = (verdicts.iter().filter(|(_, garde)| **garde))
            .map(|(id, _)| *id)
            .collect();
        ids.retain(|id| {
            ajoutes.remove(id);
            verdicts.get(id) != Some(&false)
        });
        if !ajoutes.is_empty() {
            ids.extend(ajoutes);
            ids.sort_unstable_by_key(|id| id.0);
        }
        ids
    }

    /// `lire`, puis `corriger` ce que des pairs ont touché depuis, jusqu'à ce qu'ils n'aient
    /// rien touché pendant la dernière correction.
    fn reprendre<R>(
        &self,
        lecteur: Lecteur,
        lire: impl Fn(&Lente<'_>) -> R,
        corriger: impl Fn(&Lente<'_>, &mut R, &FxHashSet<Entite>),
    ) -> R {
        let attentes = self.base.attentes();
        let lente = Lente {
            base: &self.base,
            lecteur,
        };
        let mut essais = 0;
        loop {
            let mut depuis = attentes.position();
            let mut lu = lire(&lente);
            for _ in 0..TOURS_DE_REPRISE {
                std::sync::atomic::fence(Ordering::Acquire);
                self.base.suivre_les_pairs();
                if self.base.lecture_a_refaire() {
                    break;
                }
                let Some((touchees, maintenant)) = attentes.touchees_depuis(depuis) else {
                    break;
                };
                if touchees.is_empty() {
                    return lu;
                }
                depuis = maintenant;
                corriger(&lente, &mut lu, &touchees.into_iter().collect());
            }
            if essais == ESSAIS_PAIRS {
                return lu;
            }
            essais += 1;
        }
    }

    /// Un compte tenu par le store, quand il n'y a rien à y cacher.
    fn compter_vite<R>(
        &self,
        domaines: u8,
        lecteur: Lecteur,
        vite: impl FnOnce(&SubstrateStore) -> R,
    ) -> Option<R> {
        self.base.assurer_comptes_a_jour();
        let refaits = self.base.comptes_poses()?;
        let lu = self.lire_vite(domaines, lecteur, vite)?;
        (self.base.comptes_poses() == Some(refaits)).then_some(lu)
    }

    /// Un compte tenu par le store, corrigé de ce qu'il faut cacher ([`Lente::compter`]).
    /// `None` : le store ne sait pas, ou des pairs écrivent trop.
    fn lire_compte<R>(
        &self,
        domaines: u8,
        vite: impl FnOnce(&SubstrateStore) -> Option<R>,
        lentement: impl FnOnce(&Lente<'_>) -> Option<R>,
    ) -> Option<R> {
        let lecteur = self.lecteur();
        self.compter_vite(domaines, lecteur, vite)
            .unwrap_or_else(|| {
                lentement(&Lente {
                    base: &self.base,
                    lecteur,
                })
            })
    }

    /// Pareil. `repli` : quand le compte ne se fait pas d'un seul tenant.
    fn compter_ou<R>(
        &self,
        domaines: u8,
        vite: impl FnOnce(&SubstrateStore) -> R,
        lentement: impl Fn(&Lente<'_>) -> R,
        repli: impl FnOnce() -> R,
    ) -> R {
        let lecteur = self.lecteur();
        self.compter_vite(domaines, lecteur, vite)
            .unwrap_or_else(|| {
                self.lire_lentement(domaines, lecteur, ESSAIS_AVANT_REPLI, lentement)
                    .unwrap_or_else(|_| repli())
            })
    }

    /// `Err` : des pairs ont déclaré pendant chaque essai, elle a pu voir ce qu'ils écrivent.
    fn lire_lentement<R>(
        &self,
        domaines: u8,
        lecteur: Lecteur,
        essais_max: usize,
        lentement: impl Fn(&Lente<'_>) -> R,
    ) -> Result<R, R> {
        let attentes = self.base.attentes();
        // Le registre tenu en lecture retient les écrivains de ce processus, pas les
        // pairs : une déclaration arrivée pendant la lecture la fait refaire.
        let mut essais = 0;
        loop {
            let declarations = attentes.declarations(domaines);
            let lu = lentement(&Lente {
                base: &self.base,
                lecteur,
            });
            std::sync::atomic::fence(Ordering::Acquire);
            self.base.suivre_les_pairs();
            let stable = attentes.declarations(domaines) == declarations;
            if stable && !self.base.lecture_a_refaire() {
                return Ok(lu);
            }
            if essais == essais_max {
                return Err(lu);
            }
            essais += 1;
        }
    }

    /// Une lecture qui ne dépend que d'UNE propriété des nœuds : un raccourci du store
    /// y répond encore si c'est une autre propriété qui est en attente.
    fn lire_cle<R>(
        &self,
        cle: &str,
        vite: impl Fn(&SubstrateStore) -> R,
        lentement: impl Fn(&Lente<'_>) -> R,
    ) -> R {
        self.lire(NOEUDS | PROPS_NOEUDS, &vite, |v| {
            let attentes = self.base.attentes();
            let cle = PropertyKey::new(cle);
            let intacte =
                || !attentes.etrangeres(v.lecteur, NOEUDS) && !attentes.lire().index.touche(&cle);
            if intacte() {
                let annulations = attentes.annulations();
                let lu = vite(&self.base);
                std::sync::atomic::fence(Ordering::Acquire);
                self.base.suivre_les_pairs();
                if intacte() && attentes.annulations() == annulations {
                    return lu;
                }
            }
            lentement(v)
        })
    }
}

/// Les lectures corrigées des entités en attente chez d'autres transactions.
struct Lente<'a> {
    base: &'a SubstrateStore,
    lecteur: Lecteur,
}

impl Lente<'_> {
    fn noeud(&self, etat: &Etat, id: NodeId) -> Option<Node> {
        let Some(t) = etat.noeuds.get(&id) else {
            return self.base.get_node(id);
        };
        if t.existe(etat.qui(self.lecteur)) == Some(false) {
            return None;
        }
        let mut noeud = match t.suppression.vue(etat.qui(self.lecteur)) {
            Some(avant) => avant.clone()?,
            None => self.base.get_node(id)?,
        };
        if let Some(etiquettes) = t.etiquettes.vue(etat.qui(self.lecteur)) {
            noeud.labels = etiquettes.iter().cloned().collect();
        }
        for (cle, pile) in &t.proprietes {
            match pile.vue(etat.qui(self.lecteur)) {
                Some(Some(v)) => {
                    noeud.properties.insert(cle.clone(), v.clone());
                }
                Some(None) => {
                    noeud.properties.remove(cle);
                }
                None => {}
            }
        }
        Some(noeud)
    }

    fn arete(&self, etat: &Etat, id: EdgeId) -> Option<Edge> {
        let Some(t) = etat.aretes.get(&id) else {
            return self.base.get_edge(id);
        };
        if t.existe(etat.qui(self.lecteur)) == Some(false) {
            return None;
        }
        let mut arete = match t.suppression.vue(etat.qui(self.lecteur)) {
            Some(avant) => avant.clone()?,
            None => self.base.get_edge(id)?,
        };
        for (cle, pile) in &t.proprietes {
            match pile.vue(etat.qui(self.lecteur)) {
                Some(Some(v)) => {
                    arete.properties.insert(cle.clone(), v.clone());
                }
                Some(None) => {
                    arete.properties.remove(cle);
                }
                None => {}
            }
        }
        Some(arete)
    }

    fn vivant(&self, etat: &Etat, id: NodeId) -> bool {
        (etat
            .noeuds
            .get(&id)
            .and_then(|t| t.existe(etat.qui(self.lecteur))))
        .unwrap_or_else(|| self.base.is_live_on_disk(id))
    }

    /// Le nœud existe-t-il, avec cette étiquette ?
    fn porte(&self, etat: &Etat, id: NodeId, etiquette: &str) -> bool {
        let Some(t) = etat.noeuds.get(&id) else {
            return self.base.node_has_label(id, etiquette) == Some(true);
        };
        if t.existe(etat.qui(self.lecteur)) == Some(false) {
            return false;
        }
        if let Some(avant) = t.etiquettes.vue(etat.qui(self.lecteur)) {
            return avant.iter().any(|l| l == etiquette);
        }
        match t.suppression.vue(etat.qui(self.lecteur)) {
            Some(avant) => {
                (avant.as_ref()).is_some_and(|n| n.labels.iter().any(|l| l == etiquette))
            }
            None => self.base.node_has_label(id, etiquette) == Some(true),
        }
    }

    fn satisfait(&self, etat: &Etat, id: NodeId, conditions: &[(PropertyKey, &Value)]) -> bool {
        self.vivant(etat, id)
            && conditions.iter().all(|(cle, attendue)| {
                (self.propriete_noeud(etat, id, cle))
                    .is_some_and(|v| crate::store::valeurs_egales_gql(&v, attendue))
            })
    }

    /// Le type de l'arête, si elle existe.
    fn type_d_arete(&self, etat: &Etat, id: EdgeId) -> Option<ArcStr> {
        let Some(t) = etat.aretes.get(&id) else {
            return self.base.edge_type(id);
        };
        if t.existe(etat.qui(self.lecteur)) == Some(false) {
            return None;
        }
        match t.suppression.vue(etat.qui(self.lecteur)) {
            Some(avant) => avant.as_ref().map(|a| a.edge_type.clone()),
            None => self.base.edge_type(id),
        }
    }

    fn propriete_noeud(&self, etat: &Etat, id: NodeId, cle: &PropertyKey) -> Option<Value> {
        let Some(t) = etat.noeuds.get(&id) else {
            return self.base.get_node_property(id, cle);
        };
        if t.existe(etat.qui(self.lecteur)) == Some(false) {
            return None;
        }
        if let Some(avant) = t.propriete(cle).and_then(|p| p.vue(etat.qui(self.lecteur))) {
            return avant.clone();
        }
        match t.suppression.vue(etat.qui(self.lecteur)) {
            Some(avant) => avant.as_ref()?.properties.get(cle).cloned(),
            None => self.base.get_node_property(id, cle),
        }
    }

    fn propriete_arete(&self, etat: &Etat, id: EdgeId, cle: &PropertyKey) -> Option<Value> {
        let Some(t) = etat.aretes.get(&id) else {
            return self.base.get_edge_property(id, cle);
        };
        if t.existe(etat.qui(self.lecteur)) == Some(false) {
            return None;
        }
        if let Some(avant) = t.propriete(cle).and_then(|p| p.vue(etat.qui(self.lecteur))) {
            return avant.clone();
        }
        match t.suppression.vue(etat.qui(self.lecteur)) {
            Some(avant) => avant.as_ref()?.properties.get(cle).cloned(),
            None => self.base.get_edge_property(id, cle),
        }
    }

    /// Le nœud est-il vivant ET né à `epoque` ? `None` : rien en attente sur lui.
    fn noeud_touche_visible(&self, etat: &Etat, id: NodeId, epoque: EpochId) -> Option<bool> {
        let t = etat.noeuds.get(&id)?;
        let existe =
            (t.existe(etat.qui(self.lecteur))).unwrap_or_else(|| self.base.is_live_on_disk(id));
        Some(existe && self.base.noeud_ne_a(id, epoque))
    }

    fn arete_visible(&self, etat: &Etat, id: EdgeId) -> bool {
        (etat
            .aretes
            .get(&id)
            .and_then(|t| t.existe(etat.qui(self.lecteur))))
        .unwrap_or_else(|| self.base.is_edge_visible_at_epoch(id, EpochId(u64::MAX)))
    }

    /// Un balayage du store, dont les nœuds touchés sont rejugés un à un par `garder` ;
    /// `candidats` : ceux que le store ne rend plus et que ce lecteur voit peut-être.
    ///
    /// Le balayage se fait HORS du verrou : il peut être long, et les écrivains
    /// attendraient. Une transaction validée entre-temps est validée ; une annulée
    /// le fait refaire.
    fn balayer(
        &self,
        balayage: impl Fn(&SubstrateStore) -> Vec<NodeId>,
        candidats: impl Fn(&Etat) -> Vec<NodeId>,
        garder: impl Fn(&Etat, NodeId) -> bool,
    ) -> Vec<NodeId> {
        let attentes = self.base.attentes();
        for _ in 0..ESSAIS_BALAYAGE {
            let annulations = attentes.annulations();
            let ids = balayage(self.base);
            // Ce que le balayage a vu d'un pair est déclaré : à lire avant de juger.
            std::sync::atomic::fence(Ordering::Acquire);
            self.base.suivre_les_pairs();
            let etat = attentes.lire();
            if attentes.annulations() == annulations {
                return corriger(&etat, ids, &candidats, &garder);
            }
        }
        let etat = attentes.lire();
        corriger(&etat, balayage(self.base), &candidats, &garder)
    }

    /// `lire`, sur des compteurs et un registre des attentes qui disent le même instant.
    /// `None` : des pairs écrivent plus vite que les zones ne se laissent compter.
    ///
    /// Les pairs se suivent registre RENDU : leurs déclarations s'y inscrivent, et ce fil
    /// s'attendrait lui-même pour toujours (obrain#689).
    fn compter<R>(&self, lire: impl Fn(&Etat) -> Option<R>) -> Option<R> {
        let attentes = self.base.attentes();
        let _repos = attentes.repos();
        for _ in 0..ESSAIS_COMPTE {
            if !self.base.comptes_utilisables() {
                return None;
            }
            if let Some(refaits) = self.base.comptes_poses() {
                let etat = attentes.lire();
                #[cfg(test)]
                tests::pendant_un_compte();
                let lu = lire(&etat)?;
                drop(etat);
                std::sync::atomic::fence(Ordering::Acquire);
                if self.base.comptes_poses() == Some(refaits) {
                    return Some(lu);
                }
            }
            std::thread::yield_now();
        }
        None
    }

    /// Le compte `brut` du store, moins les entités `touchees` qu'il `compte`, plus celles
    /// que ce lecteur `voit`.
    fn compter_les<K: Copy>(
        &self,
        brut: impl Fn() -> Option<usize>,
        touchees: impl Fn(&Etat) -> &FxHashSet<K>,
        compte: impl Fn(K) -> bool,
        voit: impl Fn(&Etat, K) -> bool,
    ) -> Option<usize> {
        self.compter(|etat| {
            let brut = brut()?;
            let touchees = touchees(etat);
            let comptees = touchees.iter().filter(|id| compte(**id)).count();
            let vues = touchees.iter().filter(|id| voit(etat, **id)).count();
            Some((brut + vues).saturating_sub(comptees))
        })
    }
}

/// Relit une à une, dans un lot lu au store, les entités touchées.
fn retoucher<K: std::hash::Hash + Eq + Copy, T, V>(
    touches: &FxHashMap<K, T>,
    ids: &[K],
    lus: &mut [V],
    relire: impl Fn(K) -> V,
) {
    for (id, lu) in ids.iter().zip(lus) {
        if touches.contains_key(id) {
            *lu = relire(*id);
        }
    }
}

fn corriger(
    etat: &Etat,
    mut ids: Vec<NodeId>,
    candidats: &impl Fn(&Etat) -> Vec<NodeId>,
    garder: &impl Fn(&Etat, NodeId) -> bool,
) -> Vec<NodeId> {
    let mut juges: FxHashSet<NodeId> = FxHashSet::default();
    ids.retain(|id| {
        !etat.noeuds.contains_key(id) || {
            juges.insert(*id);
            garder(etat, *id)
        }
    });
    let rendus = ids.len();
    for id in candidats(etat) {
        if juges.insert(id) && garder(etat, id) {
            ids.push(id);
        }
    }
    if ids.len() > rendus {
        ids.sort_unstable_by_key(|id| id.0);
    }
    ids
}

fn aucun_touche<'i, K: std::hash::Hash + Eq + 'i, T>(
    touches: &FxHashMap<K, T>,
    ids: impl IntoIterator<Item = &'i K>,
) -> bool {
    !ids.into_iter().any(|id| touches.contains_key(id))
}

impl GraphStore for Lente<'_> {
    fn get_node(&self, id: NodeId) -> Option<Node> {
        self.noeud(&self.base.attentes().lire(), id)
    }

    fn get_edge(&self, id: EdgeId) -> Option<Edge> {
        self.arete(&self.base.attentes().lire(), id)
    }

    fn get_node_versioned(
        &self,
        id: NodeId,
        epoch: EpochId,
        transaction_id: TransactionId,
    ) -> Option<Node> {
        let etat = self.base.attentes().lire();
        match self.noeud_touche_visible(&etat, id, epoch) {
            Some(visible) => visible.then(|| self.noeud(&etat, id)).flatten(),
            None => self.base.get_node_versioned(id, epoch, transaction_id),
        }
    }

    fn get_edge_versioned(
        &self,
        id: EdgeId,
        epoch: EpochId,
        transaction_id: TransactionId,
    ) -> Option<Edge> {
        let etat = self.base.attentes().lire();
        if etat.aretes.contains_key(&id) {
            self.arete(&etat, id)
        } else {
            self.base.get_edge_versioned(id, epoch, transaction_id)
        }
    }

    fn get_node_at_epoch(&self, id: NodeId, epoch: EpochId) -> Option<Node> {
        let etat = self.base.attentes().lire();
        match self.noeud_touche_visible(&etat, id, epoch) {
            Some(visible) => visible.then(|| self.noeud(&etat, id)).flatten(),
            None => self.base.get_node_at_epoch(id, epoch),
        }
    }

    fn get_edge_at_epoch(&self, id: EdgeId, epoch: EpochId) -> Option<Edge> {
        let etat = self.base.attentes().lire();
        if etat.aretes.contains_key(&id) {
            self.arete(&etat, id)
        } else {
            self.base.get_edge_at_epoch(id, epoch)
        }
    }

    fn get_node_property(&self, id: NodeId, key: &PropertyKey) -> Option<Value> {
        self.propriete_noeud(&self.base.attentes().lire(), id, key)
    }

    fn get_edge_property(&self, id: EdgeId, key: &PropertyKey) -> Option<Value> {
        self.propriete_arete(&self.base.attentes().lire(), id, key)
    }

    fn get_node_property_batch(&self, ids: &[NodeId], key: &PropertyKey) -> Vec<Option<Value>> {
        let etat = self.base.attentes().lire();
        let mut lus = self.base.get_node_property_batch(ids, key);
        retoucher(&etat.noeuds, ids, &mut lus, |id| {
            self.propriete_noeud(&etat, id, key)
        });
        lus
    }

    fn get_node_property_at_epoch(
        &self,
        id: NodeId,
        key: &PropertyKey,
        epoch: EpochId,
    ) -> Option<Value> {
        let etat = self.base.attentes().lire();
        match self.noeud_touche_visible(&etat, id, epoch) {
            Some(visible) => visible
                .then(|| self.propriete_noeud(&etat, id, key))
                .flatten(),
            None => self.base.get_node_property_at_epoch(id, key, epoch),
        }
    }

    fn get_node_property_versioned(
        &self,
        id: NodeId,
        key: &PropertyKey,
        epoch: EpochId,
        transaction_id: TransactionId,
    ) -> Option<Value> {
        let etat = self.base.attentes().lire();
        match self.noeud_touche_visible(&etat, id, epoch) {
            Some(visible) => visible
                .then(|| self.propriete_noeud(&etat, id, key))
                .flatten(),
            None => (self.base).get_node_property_versioned(id, key, epoch, transaction_id),
        }
    }

    fn get_node_property_batch_at_epoch(
        &self,
        ids: &[NodeId],
        key: &PropertyKey,
        epoch: EpochId,
    ) -> Vec<Option<Value>> {
        let etat = self.base.attentes().lire();
        let mut lus = self.base.get_node_property_batch_at_epoch(ids, key, epoch);
        retoucher(&etat.noeuds, ids, &mut lus, |id| {
            self.get_node_property_at_epoch(id, key, epoch)
        });
        lus
    }

    fn get_node_property_batch_versioned(
        &self,
        ids: &[NodeId],
        key: &PropertyKey,
        epoch: EpochId,
        transaction_id: TransactionId,
    ) -> Vec<Option<Value>> {
        let etat = self.base.attentes().lire();
        let mut lus =
            (self.base).get_node_property_batch_versioned(ids, key, epoch, transaction_id);
        retoucher(&etat.noeuds, ids, &mut lus, |id| {
            self.get_node_property_versioned(id, key, epoch, transaction_id)
        });
        lus
    }

    fn get_nodes_properties_batch(&self, ids: &[NodeId]) -> Vec<FxHashMap<PropertyKey, Value>> {
        let etat = self.base.attentes().lire();
        let mut lus = self.base.get_nodes_properties_batch(ids);
        retoucher(&etat.noeuds, ids, &mut lus, |id| {
            self.noeud(&etat, id)
                .map(|n| n.properties.into_iter().collect())
                .unwrap_or_default()
        });
        lus
    }

    fn get_nodes_properties_selective_batch(
        &self,
        ids: &[NodeId],
        keys: &[PropertyKey],
    ) -> Vec<FxHashMap<PropertyKey, Value>> {
        let etat = self.base.attentes().lire();
        let mut lus = self.base.get_nodes_properties_selective_batch(ids, keys);
        retoucher(&etat.noeuds, ids, &mut lus, |id| {
            (keys.iter())
                .filter_map(|k| Some((k.clone(), self.propriete_noeud(&etat, id, k)?)))
                .collect()
        });
        lus
    }

    fn get_edges_properties_selective_batch(
        &self,
        ids: &[EdgeId],
        keys: &[PropertyKey],
    ) -> Vec<FxHashMap<PropertyKey, Value>> {
        let etat = self.base.attentes().lire();
        let mut lus = self.base.get_edges_properties_selective_batch(ids, keys);
        retoucher(&etat.aretes, ids, &mut lus, |id| {
            (keys.iter())
                .filter_map(|k| Some((k.clone(), self.propriete_arete(&etat, id, k)?)))
                .collect()
        });
        lus
    }

    fn neighbors(&self, node: NodeId, direction: Direction) -> Vec<NodeId> {
        (self.edges_from(node, direction).into_iter())
            .map(|(voisin, _)| voisin)
            .collect()
    }

    fn edges_from(&self, node: NodeId, direction: Direction) -> Vec<(NodeId, EdgeId)> {
        let etat = self.base.attentes().lire();
        if (etat.noeuds.get(&node)).is_some_and(|t| t.existe(etat.qui(self.lecteur)) == Some(false))
        {
            return Vec::new();
        }
        let mut aretes = self.base.edges_from(node, direction);
        aretes.retain(|(_, id)| {
            // Celles qu'une autre transaction supprime viennent des `coupees` : elles
            // sont encore ici tant que sa suppression n'est pas faite.
            (etat.aretes.get(id)).is_none_or(|t| t.existe(etat.qui(self.lecteur)).is_none())
        });
        for id in etat.coupees.get(&node).into_iter().flatten() {
            let Some(Some(avant)) =
                (etat.aretes.get(id)).and_then(|t| t.suppression.vue(etat.qui(self.lecteur)))
            else {
                continue;
            };
            if direction != Direction::Incoming && avant.src == node {
                aretes.push((avant.dst, *id));
            }
            // Une boucle est déjà parmi les sortantes, sauf pour `Both` qui la rend
            // deux fois.
            let deja = direction == Direction::Undirected && avant.src == node;
            if direction != Direction::Outgoing && avant.dst == node && !deja {
                aretes.push((avant.src, *id));
            }
        }
        aretes
    }

    fn out_degree(&self, node: NodeId) -> usize {
        self.edges_from(node, Direction::Outgoing).len()
    }

    fn in_degree(&self, node: NodeId) -> usize {
        self.edges_from(node, Direction::Incoming).len()
    }

    fn out_degree_by_type(&self, node: NodeId, edge_type: Option<&str>) -> usize {
        self.degre(node, Direction::Outgoing, edge_type)
    }

    fn in_degree_by_type(&self, node: NodeId, edge_type: Option<&str>) -> usize {
        self.degre(node, Direction::Incoming, edge_type)
    }

    fn typed_degree_reliable(&self, _edge_type: &str) -> bool {
        false
    }

    fn has_backward_adjacency(&self) -> bool {
        self.base.has_backward_adjacency()
    }

    fn node_ids(&self) -> Vec<NodeId> {
        self.balayer(GraphStore::node_ids, structure, |e, id| self.vivant(e, id))
    }

    fn all_node_ids(&self) -> Vec<NodeId> {
        self.balayer(GraphStore::all_node_ids, structure, |e, id| {
            self.vivant(e, id)
        })
    }

    fn node_ids_capped(&self, max: usize) -> Vec<NodeId> {
        let mut ids = self.node_ids();
        ids.truncate(max);
        ids
    }

    fn scan_visibility_is_trivial(&self) -> bool {
        false
    }

    fn nodes_by_label(&self, label: &str) -> Vec<NodeId> {
        self.balayer(
            |b| b.porteurs(label, usize::MAX),
            |e| (e.index.reetiquetes(label).chain(e.index.supprimes(label))).collect(),
            |e, id| self.porte(e, id, label),
        )
    }

    fn node_count_by_label(&self, label: &str) -> usize {
        self.compter_les(
            || Some(self.base.node_count_by_label(label)),
            |etat| &etat.index.noeuds,
            |id| self.base.node_has_label(id, label) == Some(true),
            |etat, id| self.porte(etat, id, label),
        )
        .unwrap_or_else(|| self.nodes_by_label(label).len())
    }

    fn edge_count_by_type(&self, edge_type: &str) -> Option<usize> {
        self.compter_les(
            || self.base.edge_count_by_type(edge_type),
            |etat| &etat.index.aretes,
            |id| (self.base.edge_type(id)).is_some_and(|t| t == edge_type),
            |etat, id| (self.type_d_arete(etat, id)).is_some_and(|t| t == edge_type),
        )
    }

    fn edge_counts_by_type(&self) -> Option<HashMap<String, usize>> {
        self.compter(|etat| {
            let mut comptes = self.base.edge_counts_by_type()?;
            for id in &etat.index.aretes {
                if let Some(t) = self.base.edge_type(*id)
                    && let Some(c) = comptes.get_mut(t.as_str())
                {
                    *c = c.saturating_sub(1);
                }
                if let Some(vu) = self.type_d_arete(etat, *id) {
                    *comptes.entry(vu.to_string()).or_default() += 1;
                }
            }
            comptes.retain(|_, c| *c > 0);
            Some(comptes)
        })
    }

    fn node_count(&self) -> usize {
        self.compter_les(
            || Some(self.base.node_count()),
            |etat| &etat.index.noeuds,
            |id| self.base.is_live_on_disk(id),
            |etat, id| self.vivant(etat, id),
        )
        .unwrap_or_else(|| self.node_ids().len())
    }

    fn edge_count(&self) -> usize {
        self.compter_les(
            || Some(self.base.edge_count()),
            |etat| &etat.index.aretes,
            |id| self.base.edge_type(id).is_some(),
            |etat, id| self.type_d_arete(etat, id).is_some(),
        )
        .unwrap_or_else(|| {
            (self.node_ids().into_iter())
                .map(|id| self.out_degree(id))
                .sum()
        })
    }

    fn edge_type(&self, id: EdgeId) -> Option<ArcStr> {
        self.type_d_arete(&self.base.attentes().lire(), id)
    }

    fn get_node_labels(&self, id: NodeId) -> Option<Vec<ArcStr>> {
        let etat = self.base.attentes().lire();
        if etat.noeuds.contains_key(&id) {
            self.noeud(&etat, id)
                .map(|n| n.labels.into_iter().collect())
        } else {
            self.base.get_node_labels(id)
        }
    }

    fn node_has_label(&self, id: NodeId, label: &str) -> Option<bool> {
        let etat = self.base.attentes().lire();
        if etat.noeuds.contains_key(&id) {
            self.vivant(&etat, id).then(|| self.porte(&etat, id, label))
        } else {
            self.base.node_has_label(id, label)
        }
    }

    fn has_property_index(&self, property: &str) -> bool {
        self.base.has_property_index(property)
    }

    fn find_nodes_by_property(&self, property: &str, value: &Value) -> Vec<NodeId> {
        self.find_nodes_by_properties(&[(property, value.clone())])
    }

    fn find_nodes_by_properties(&self, conditions: &[(&str, Value)]) -> Vec<NodeId> {
        let cles = avec_cles(conditions);
        self.balayer(
            |b| match conditions {
                [(cle, valeur)] => b.find_nodes_by_property(cle, valeur),
                _ => b.find_nodes_by_properties(conditions),
            },
            |e| par_valeurs(e, &cles),
            |e, id| self.satisfait(e, id, &cles),
        )
    }

    fn find_nodes_by_properties_for_label(
        &self,
        label: &str,
        conditions: &[(&str, Value)],
    ) -> Vec<NodeId> {
        let cles = avec_cles(conditions);
        self.balayer(
            |b| b.find_nodes_by_properties_for_label(label, conditions),
            |e| {
                let mut ids = par_valeurs(e, &cles);
                ids.extend(e.index.reetiquetes(label));
                if cles.is_empty() {
                    ids.extend(e.index.supprimes(label));
                }
                ids
            },
            |e, id| self.porte(e, id, label) && self.satisfait(e, id, &cles),
        )
    }

    fn find_nodes_in_range(
        &self,
        property: &str,
        min: Option<&Value>,
        max: Option<&Value>,
        min_inclusive: bool,
        max_inclusive: bool,
    ) -> Vec<NodeId> {
        let cle = PropertyKey::new(property);
        self.balayer(
            |b| b.find_nodes_in_range(property, min, max, min_inclusive, max_inclusive),
            |e| e.index.par_cle(&cle),
            |e, id| {
                (self.propriete_noeud(e, id, &cle)).is_some_and(|v| {
                    crate::store::valeur_entre(&v, min, max, min_inclusive, max_inclusive)
                })
            },
        )
    }

    fn node_property_might_match(
        &self,
        _property: &PropertyKey,
        _op: CompareOp,
        _value: &Value,
    ) -> bool {
        true
    }

    fn edge_property_might_match(
        &self,
        _property: &PropertyKey,
        _op: CompareOp,
        _value: &Value,
    ) -> bool {
        true
    }

    fn statistics(&self) -> Arc<Statistics> {
        self.base.statistics()
    }

    fn estimate_label_cardinality(&self, label: &str) -> f64 {
        self.base.estimate_label_cardinality(label)
    }

    fn estimate_avg_degree(&self, edge_type: &str, outgoing: bool) -> f64 {
        self.base.estimate_avg_degree(edge_type, outgoing)
    }

    fn current_epoch(&self) -> EpochId {
        self.base.current_epoch()
    }

    fn is_node_visible_at_epoch(&self, id: NodeId, epoch: EpochId) -> bool {
        let etat = self.base.attentes().lire();
        (self.noeud_touche_visible(&etat, id, epoch))
            .unwrap_or_else(|| self.base.is_node_visible_at_epoch(id, epoch))
    }

    fn is_node_visible_versioned(
        &self,
        id: NodeId,
        epoch: EpochId,
        transaction_id: TransactionId,
    ) -> bool {
        let etat = self.base.attentes().lire();
        (self.noeud_touche_visible(&etat, id, epoch))
            .unwrap_or_else(|| (self.base).is_node_visible_versioned(id, epoch, transaction_id))
    }

    fn is_edge_visible_at_epoch(&self, id: EdgeId, _epoch: EpochId) -> bool {
        self.arete_visible(&self.base.attentes().lire(), id)
    }

    fn is_edge_visible_versioned(
        &self,
        id: EdgeId,
        _epoch: EpochId,
        _transaction_id: TransactionId,
    ) -> bool {
        self.arete_visible(&self.base.attentes().lire(), id)
    }

    fn filter_visible_node_ids(&self, ids: &[NodeId], epoch: EpochId) -> Vec<NodeId> {
        self.filtrer(ids, epoch, |b, ids| b.filter_visible_node_ids(ids, epoch))
    }

    fn filter_visible_node_ids_versioned(
        &self,
        ids: &[NodeId],
        epoch: EpochId,
        transaction_id: TransactionId,
    ) -> Vec<NodeId> {
        self.filtrer(ids, epoch, |b, ids| {
            b.filter_visible_node_ids_versioned(ids, epoch, transaction_id)
        })
    }
}

impl Lente<'_> {
    fn degre(&self, node: NodeId, direction: Direction, edge_type: Option<&str>) -> usize {
        let aretes = self.edges_from(node, direction);
        match edge_type {
            None => aretes.len(),
            Some(t) => (aretes.iter())
                .filter(|(_, id)| self.edge_type(*id).is_some_and(|x| x == t))
                .count(),
        }
    }

    /// Le filtre du store sur les nœuds que rien ne touche, le nôtre sur les autres,
    /// dans l'ordre reçu.
    fn filtrer(
        &self,
        ids: &[NodeId],
        epoque: EpochId,
        brut: impl Fn(&SubstrateStore, &[NodeId]) -> Vec<NodeId>,
    ) -> Vec<NodeId> {
        let etat = self.base.attentes().lire();
        if aucun_touche(&etat.noeuds, ids) {
            return brut(self.base, ids);
        }
        let mut visibles = Vec::with_capacity(ids.len());
        for tranche in
            ids.chunk_by(|a, b| etat.noeuds.contains_key(a) == etat.noeuds.contains_key(b))
        {
            if etat.noeuds.contains_key(&tranche[0]) {
                visibles.extend(
                    (tranche.iter().copied())
                        .filter(|id| self.noeud_touche_visible(&etat, *id, epoque) == Some(true)),
                );
            } else {
                visibles.extend(brut(self.base, tranche));
            }
        }
        visibles
    }
}

fn avec_cles<'c>(conditions: &'c [(&str, Value)]) -> Vec<(PropertyKey, &'c Value)> {
    (conditions.iter())
        .map(|(cle, valeur)| (PropertyKey::new(*cle), valeur))
        .collect()
}

/// Un nœud qui satisfait toutes les conditions et que le store ne rend pas en a au
/// moins une dont la valeur est en attente : il est rangé sous sa valeur d'avant.
fn par_valeurs(etat: &Etat, conditions: &[(PropertyKey, &Value)]) -> Vec<NodeId> {
    if conditions.is_empty() {
        return structure(etat);
    }
    (conditions.iter())
        .flat_map(|(cle, valeur)| etat.index.par_valeur(cle, valeur))
        .collect()
}

fn structure(etat: &Etat) -> Vec<NodeId> {
    etat.index.noeuds.iter().copied().collect()
}

impl GraphStore for VueValidee {
    fn get_node(&self, id: NodeId) -> Option<Node> {
        self.lire(
            NOEUDS | PROPS_NOEUDS,
            |b| GraphStore::get_node(b, id),
            |v| v.get_node(id),
        )
    }

    fn get_edge(&self, id: EdgeId) -> Option<Edge> {
        self.lire(
            ARETES | PROPS_ARETES,
            |b| GraphStore::get_edge(b, id),
            |v| v.get_edge(id),
        )
    }

    fn get_node_versioned(
        &self,
        id: NodeId,
        epoch: EpochId,
        transaction_id: TransactionId,
    ) -> Option<Node> {
        self.lire(
            NOEUDS | PROPS_NOEUDS,
            |b| GraphStore::get_node_versioned(b, id, epoch, transaction_id),
            |v| v.get_node_versioned(id, epoch, transaction_id),
        )
    }

    fn get_edge_versioned(
        &self,
        id: EdgeId,
        epoch: EpochId,
        transaction_id: TransactionId,
    ) -> Option<Edge> {
        self.lire(
            ARETES | PROPS_ARETES,
            |b| GraphStore::get_edge_versioned(b, id, epoch, transaction_id),
            |v| v.get_edge_versioned(id, epoch, transaction_id),
        )
    }

    fn get_node_at_epoch(&self, id: NodeId, epoch: EpochId) -> Option<Node> {
        self.lire(
            NOEUDS | PROPS_NOEUDS,
            |b| GraphStore::get_node_at_epoch(b, id, epoch),
            |v| v.get_node_at_epoch(id, epoch),
        )
    }

    fn get_edge_at_epoch(&self, id: EdgeId, epoch: EpochId) -> Option<Edge> {
        self.lire(
            ARETES | PROPS_ARETES,
            |b| GraphStore::get_edge_at_epoch(b, id, epoch),
            |v| v.get_edge_at_epoch(id, epoch),
        )
    }

    fn get_node_property(&self, id: NodeId, key: &PropertyKey) -> Option<Value> {
        self.lire(
            NOEUDS | PROPS_NOEUDS,
            |b| GraphStore::get_node_property(b, id, key),
            |v| v.get_node_property(id, key),
        )
    }

    fn get_edge_property(&self, id: EdgeId, key: &PropertyKey) -> Option<Value> {
        self.lire(
            ARETES | PROPS_ARETES,
            |b| GraphStore::get_edge_property(b, id, key),
            |v| v.get_edge_property(id, key),
        )
    }

    fn get_node_property_batch(&self, ids: &[NodeId], key: &PropertyKey) -> Vec<Option<Value>> {
        self.lire_lot(
            NOEUDS | PROPS_NOEUDS,
            ids,
            Entite::Noeud,
            |b| GraphStore::get_node_property_batch(b, ids, key),
            |v, ids| v.get_node_property_batch(ids, key),
        )
    }

    fn get_node_property_at_epoch(
        &self,
        id: NodeId,
        key: &PropertyKey,
        epoch: EpochId,
    ) -> Option<Value> {
        self.lire(
            NOEUDS | PROPS_NOEUDS,
            |b| GraphStore::get_node_property_at_epoch(b, id, key, epoch),
            |v| v.get_node_property_at_epoch(id, key, epoch),
        )
    }

    fn get_node_property_versioned(
        &self,
        id: NodeId,
        key: &PropertyKey,
        epoch: EpochId,
        transaction_id: TransactionId,
    ) -> Option<Value> {
        self.lire(
            NOEUDS | PROPS_NOEUDS,
            |b| GraphStore::get_node_property_versioned(b, id, key, epoch, transaction_id),
            |v| v.get_node_property_versioned(id, key, epoch, transaction_id),
        )
    }

    fn get_node_property_batch_at_epoch(
        &self,
        ids: &[NodeId],
        key: &PropertyKey,
        epoch: EpochId,
    ) -> Vec<Option<Value>> {
        self.lire_lot(
            NOEUDS | PROPS_NOEUDS,
            ids,
            Entite::Noeud,
            |b| GraphStore::get_node_property_batch_at_epoch(b, ids, key, epoch),
            |v, ids| v.get_node_property_batch_at_epoch(ids, key, epoch),
        )
    }

    fn get_node_property_batch_versioned(
        &self,
        ids: &[NodeId],
        key: &PropertyKey,
        epoch: EpochId,
        transaction_id: TransactionId,
    ) -> Vec<Option<Value>> {
        self.lire_lot(
            NOEUDS | PROPS_NOEUDS,
            ids,
            Entite::Noeud,
            |b| GraphStore::get_node_property_batch_versioned(b, ids, key, epoch, transaction_id),
            |v, ids| v.get_node_property_batch_versioned(ids, key, epoch, transaction_id),
        )
    }

    fn get_nodes_properties_batch(&self, ids: &[NodeId]) -> Vec<FxHashMap<PropertyKey, Value>> {
        self.lire_lot(
            NOEUDS | PROPS_NOEUDS,
            ids,
            Entite::Noeud,
            |b| GraphStore::get_nodes_properties_batch(b, ids),
            |v, ids| v.get_nodes_properties_batch(ids),
        )
    }

    fn get_nodes_properties_selective_batch(
        &self,
        ids: &[NodeId],
        keys: &[PropertyKey],
    ) -> Vec<FxHashMap<PropertyKey, Value>> {
        self.lire_lot(
            NOEUDS | PROPS_NOEUDS,
            ids,
            Entite::Noeud,
            |b| GraphStore::get_nodes_properties_selective_batch(b, ids, keys),
            |v, ids| v.get_nodes_properties_selective_batch(ids, keys),
        )
    }

    fn get_edges_properties_selective_batch(
        &self,
        ids: &[EdgeId],
        keys: &[PropertyKey],
    ) -> Vec<FxHashMap<PropertyKey, Value>> {
        self.lire_lot(
            ARETES | PROPS_ARETES,
            ids,
            Entite::Arete,
            |b| GraphStore::get_edges_properties_selective_batch(b, ids, keys),
            |v, ids| v.get_edges_properties_selective_batch(ids, keys),
        )
    }

    fn neighbors(&self, node: NodeId, direction: Direction) -> Vec<NodeId> {
        self.lire(
            NOEUDS | ARETES,
            |b| GraphStore::neighbors(b, node, direction),
            |v| v.neighbors(node, direction),
        )
    }

    fn edges_from(&self, node: NodeId, direction: Direction) -> Vec<(NodeId, EdgeId)> {
        self.lire(
            NOEUDS | ARETES,
            |b| GraphStore::edges_from(b, node, direction),
            |v| v.edges_from(node, direction),
        )
    }

    fn relations_retenues(
        &self,
        node: NodeId,
        direction: Direction,
        types: &TypesDemandes,
        vue: VueDeLecture,
    ) -> (Vec<(NodeId, EdgeId)>, usize) {
        self.lire(
            NOEUDS | ARETES,
            |b| GraphStore::relations_retenues(b, node, direction, types, vue),
            |v| v.relations_retenues(node, direction, types, vue),
        )
    }

    fn out_degree(&self, node: NodeId) -> usize {
        self.lire(
            NOEUDS | ARETES,
            |b| GraphStore::out_degree(b, node),
            |v| v.out_degree(node),
        )
    }

    fn in_degree(&self, node: NodeId) -> usize {
        self.lire(
            NOEUDS | ARETES,
            |b| GraphStore::in_degree(b, node),
            |v| v.in_degree(node),
        )
    }

    fn out_degree_by_type(&self, node: NodeId, edge_type: Option<&str>) -> usize {
        self.lire(
            NOEUDS | ARETES,
            |b| GraphStore::out_degree_by_type(b, node, edge_type),
            |v| v.out_degree_by_type(node, edge_type),
        )
    }

    fn in_degree_by_type(&self, node: NodeId, edge_type: Option<&str>) -> usize {
        self.lire(
            NOEUDS | ARETES,
            |b| GraphStore::in_degree_by_type(b, node, edge_type),
            |v| v.in_degree_by_type(node, edge_type),
        )
    }

    fn supports_typed_degree(&self) -> bool {
        GraphStore::supports_typed_degree(&*self.base)
    }

    fn typed_degree_reliable(&self, edge_type: &str) -> bool {
        self.lire(
            ARETES,
            |b| GraphStore::typed_degree_reliable(b, edge_type),
            |v| v.typed_degree_reliable(edge_type),
        )
    }

    fn edge_target_labels(&self, edge_type: &str) -> std::collections::HashSet<String> {
        self.lire(
            NOEUDS | ARETES,
            |b| GraphStore::edge_target_labels(b, edge_type),
            |v| v.edge_target_labels(edge_type),
        )
    }

    fn edge_source_labels(&self, edge_type: &str) -> std::collections::HashSet<String> {
        self.lire(
            NOEUDS | ARETES,
            |b| GraphStore::edge_source_labels(b, edge_type),
            |v| v.edge_source_labels(edge_type),
        )
    }

    fn supports_edge_label_histogram(&self) -> bool {
        GraphStore::supports_edge_label_histogram(&*self.base)
    }

    fn has_backward_adjacency(&self) -> bool {
        GraphStore::has_backward_adjacency(&*self.base)
    }

    fn node_ids(&self) -> Vec<NodeId> {
        self.lire_ids(
            NOEUDS,
            GraphStore::node_ids,
            |v| v.node_ids(),
            |v, e, id| v.vivant(e, id),
        )
    }

    fn all_node_ids(&self) -> Vec<NodeId> {
        self.lire_ids(
            NOEUDS,
            GraphStore::all_node_ids,
            |v| v.all_node_ids(),
            |v, e, id| v.vivant(e, id),
        )
    }

    fn node_ids_capped(&self, max: usize) -> Vec<NodeId> {
        let lecteur = self.lecteur();
        self.lire_vite(NOEUDS, lecteur, |b| GraphStore::node_ids_capped(b, max))
            .unwrap_or_else(|| {
                let mut ids = GraphStore::node_ids(self);
                ids.truncate(max);
                ids
            })
    }

    fn scan_visibility_is_trivial(&self) -> bool {
        self.lire(NOEUDS, GraphStore::scan_visibility_is_trivial, |v| {
            v.scan_visibility_is_trivial()
        })
    }

    fn nodes_by_label(&self, label: &str) -> Vec<NodeId> {
        self.lire_ids(
            NOEUDS,
            |b| GraphStore::nodes_by_label(b, label),
            |v| v.nodes_by_label(label),
            |v, e, id| v.porte(e, id, label),
        )
    }

    fn nodes_by_label_capped(&self, label: &str, max: usize) -> Vec<NodeId> {
        let lecteur = self.lecteur();
        self.lire_vite(NOEUDS, lecteur, |b| {
            GraphStore::nodes_by_label_capped(b, label, max)
        })
        .unwrap_or_else(|| {
            let mut ids = GraphStore::nodes_by_label(self, label);
            ids.truncate(max);
            ids
        })
    }

    fn node_count(&self) -> usize {
        self.compter_ou(
            NOEUDS,
            GraphStore::node_count,
            |v| v.node_count(),
            || GraphStore::node_ids(self).len(),
        )
    }

    fn node_count_by_label(&self, label: &str) -> usize {
        self.compter_ou(
            NOEUDS,
            |b| GraphStore::node_count_by_label(b, label),
            |v| v.node_count_by_label(label),
            || GraphStore::nodes_by_label(self, label).len(),
        )
    }

    fn node_count_hint(&self, label: Option<&str>) -> usize {
        self.base.node_count_hint(label)
    }

    fn edge_count_hint(&self, edge_type: Option<&str>) -> Option<usize> {
        self.base.edge_count_hint(edge_type)
    }

    fn labelled_edge_count_hint(
        &self,
        edge_type: &str,
        label: &str,
        direction: Direction,
    ) -> Option<usize> {
        self.base
            .labelled_edge_count_hint(edge_type, label, direction)
    }

    fn edge_count(&self) -> usize {
        self.compter_ou(
            ARETES,
            GraphStore::edge_count,
            |v| v.edge_count(),
            || {
                (GraphStore::node_ids(self).into_iter())
                    .map(|id| GraphStore::out_degree(self, id))
                    .sum()
            },
        )
    }

    fn edge_type(&self, id: EdgeId) -> Option<ArcStr> {
        self.lire(
            ARETES,
            |b| GraphStore::edge_type(b, id),
            |v| v.edge_type(id),
        )
    }

    fn edge_type_versioned(
        &self,
        id: EdgeId,
        epoch: EpochId,
        transaction_id: TransactionId,
    ) -> Option<ArcStr> {
        self.lire(
            ARETES,
            |b| GraphStore::edge_type_versioned(b, id, epoch, transaction_id),
            |v| v.edge_type_versioned(id, epoch, transaction_id),
        )
    }

    fn external_edges_from(&self, node: NodeId) -> Vec<ExternalEdge> {
        GraphStore::external_edges_from(&*self.base, node)
    }

    fn external_inbound_refs(&self, to_store: &str, to_key: &str) -> Vec<(NodeId, EdgeId)> {
        GraphStore::external_inbound_refs(&*self.base, to_store, to_key)
    }

    fn external_edge_count(&self) -> u64 {
        GraphStore::external_edge_count(&*self.base)
    }

    fn external_edge_count_by_type(&self, edge_type: Option<&str>) -> u64 {
        GraphStore::external_edge_count_by_type(&*self.base, edge_type)
    }

    fn has_property_index(&self, property: &str) -> bool {
        GraphStore::has_property_index(&*self.base, property)
    }

    fn get_node_labels(&self, id: NodeId) -> Option<Vec<ArcStr>> {
        self.lire(
            NOEUDS,
            |b| GraphStore::get_node_labels(b, id),
            |v| v.get_node_labels(id),
        )
    }

    fn node_has_label(&self, id: NodeId, label: &str) -> Option<bool> {
        self.lire(
            NOEUDS,
            |b| GraphStore::node_has_label(b, id, label),
            |v| v.node_has_label(id, label),
        )
    }

    fn node_has_any_label(&self, id: NodeId, labels: &[&str]) -> Option<bool> {
        self.lire(
            NOEUDS,
            |b| GraphStore::node_has_any_label(b, id, labels),
            |v| v.node_has_any_label(id, labels),
        )
    }

    fn find_nodes_by_property(&self, property: &str, value: &Value) -> Vec<NodeId> {
        let cles = [(PropertyKey::new(property), value)];
        self.lire_ids(
            NOEUDS | PROPS_NOEUDS,
            |b| GraphStore::find_nodes_by_property(b, property, value),
            |v| v.find_nodes_by_property(property, value),
            |v, e, id| v.satisfait(e, id, &cles),
        )
    }

    fn find_nodes_by_properties(&self, conditions: &[(&str, Value)]) -> Vec<NodeId> {
        let cles = avec_cles(conditions);
        self.lire_ids(
            NOEUDS | PROPS_NOEUDS,
            |b| GraphStore::find_nodes_by_properties(b, conditions),
            |v| v.find_nodes_by_properties(conditions),
            |v, e, id| v.satisfait(e, id, &cles),
        )
    }

    fn find_nodes_by_properties_for_label(
        &self,
        label: &str,
        conditions: &[(&str, Value)],
    ) -> Vec<NodeId> {
        let cles = avec_cles(conditions);
        self.lire_ids(
            NOEUDS | PROPS_NOEUDS,
            |b| GraphStore::find_nodes_by_properties_for_label(b, label, conditions),
            |v| v.find_nodes_by_properties_for_label(label, conditions),
            |v, e, id| v.porte(e, id, label) && v.satisfait(e, id, &cles),
        )
    }

    fn find_nodes_with_property(&self, property: &str) -> Option<Vec<NodeId>> {
        self.lire_cle(
            property,
            |b| GraphStore::find_nodes_with_property(b, property),
            |v| v.find_nodes_with_property(property),
        )
    }

    fn verdicts_texte_batch(
        &self,
        ids: &[NodeId],
        key: &PropertyKey,
        predicats: &[PredicatTexte<'_>],
    ) -> Option<Vec<Vec<Option<bool>>>> {
        self.lire_cle(
            key.as_str(),
            |b| GraphStore::verdicts_texte_batch(b, ids, key, predicats),
            |v| v.verdicts_texte_batch(ids, key, predicats),
        )
    }

    fn peut_indexer_propriete(&self, propriete: &str, sans_lui: u64) -> bool {
        GraphStore::peut_indexer_propriete(&*self.base, propriete, sans_lui)
    }

    fn combien_par_index(&self, property: &str, value: &Value) -> Option<u64> {
        self.lire_cle(
            property,
            |b| GraphStore::combien_par_index(b, property, value),
            |v| v.combien_par_index(property, value),
        )
    }

    fn noeuds_par_predicat_texte(
        &self,
        key: &PropertyKey,
        predicat: &PredicatTexte<'_>,
        sans_lui: u64,
    ) -> Option<Vec<NodeId>> {
        self.lire_cle(
            key.as_str(),
            |b| GraphStore::noeuds_par_predicat_texte(b, key, predicat, sans_lui),
            |v| v.noeuds_par_predicat_texte(key, predicat, sans_lui),
        )
    }

    fn index_ordonne_pour(&self, propriete: &str) -> bool {
        GraphStore::index_ordonne_pour(&*self.base, propriete)
    }

    fn index_ordonne_disponible(&self, propriete: &str) -> bool {
        GraphStore::index_ordonne_disponible(&*self.base, propriete)
    }

    fn find_nodes_in_range(
        &self,
        property: &str,
        min: Option<&Value>,
        max: Option<&Value>,
        min_inclusive: bool,
        max_inclusive: bool,
    ) -> Vec<NodeId> {
        self.lire_cle(
            property,
            |b| {
                GraphStore::find_nodes_in_range(b, property, min, max, min_inclusive, max_inclusive)
            },
            |v| v.find_nodes_in_range(property, min, max, min_inclusive, max_inclusive),
        )
    }

    fn find_nodes_by_property_contains(&self, property: &str, needle: &str) -> Option<Vec<NodeId>> {
        self.lire_cle(
            property,
            |b| GraphStore::find_nodes_by_property_contains(b, property, needle),
            |v| v.find_nodes_by_property_contains(property, needle),
        )
    }

    fn min_par_index(&self, property: &str) -> Option<Value> {
        self.lire_cle(
            property,
            |b| GraphStore::min_par_index(b, property),
            |v| v.min_par_index(property),
        )
    }

    fn max_par_index(&self, property: &str) -> Option<Value> {
        self.lire_cle(
            property,
            |b| GraphStore::max_par_index(b, property),
            |v| v.max_par_index(property),
        )
    }

    fn premiers_k_ordonnes(&self, property: &str, k: usize) -> Option<Vec<NodeId>> {
        self.lire_cle(
            property,
            |b| GraphStore::premiers_k_ordonnes(b, property, k),
            |v| v.premiers_k_ordonnes(property, k),
        )
    }

    fn derniers_k_ordonnes(&self, property: &str, k: usize) -> Option<Vec<NodeId>> {
        self.lire_cle(
            property,
            |b| GraphStore::derniers_k_ordonnes(b, property, k),
            |v| v.derniers_k_ordonnes(property, k),
        )
    }

    fn nb_valeurs_ordonnees(&self, property: &str) -> Option<usize> {
        self.lire_cle(
            property,
            |b| GraphStore::nb_valeurs_ordonnees(b, property),
            |v| v.nb_valeurs_ordonnees(property),
        )
    }

    fn find_nodes_by_label_property_contains_bounded(
        &self,
        label: Option<&str>,
        property: &str,
        substring: &str,
        limit: usize,
        max_scan: usize,
    ) -> Vec<NodeId> {
        self.lire_cle(
            property,
            |b| {
                GraphStore::find_nodes_by_label_property_contains_bounded(
                    b, label, property, substring, limit, max_scan,
                )
            },
            |v| {
                v.find_nodes_by_label_property_contains_bounded(
                    label, property, substring, limit, max_scan,
                )
            },
        )
    }

    fn node_property_might_match(
        &self,
        property: &PropertyKey,
        op: CompareOp,
        value: &Value,
    ) -> bool {
        self.lire_cle(
            property.as_str(),
            |b| GraphStore::node_property_might_match(b, property, op, value),
            |v| v.node_property_might_match(property, op, value),
        )
    }

    fn edge_property_might_match(
        &self,
        property: &PropertyKey,
        op: CompareOp,
        value: &Value,
    ) -> bool {
        self.lire(
            ARETES | PROPS_ARETES,
            |b| GraphStore::edge_property_might_match(b, property, op, value),
            |v| v.edge_property_might_match(property, op, value),
        )
    }

    fn statistics(&self) -> Arc<Statistics> {
        GraphStore::statistics(&*self.base)
    }

    fn estimate_label_cardinality(&self, label: &str) -> f64 {
        GraphStore::estimate_label_cardinality(&*self.base, label)
    }

    fn estimate_avg_degree(&self, edge_type: &str, outgoing: bool) -> f64 {
        GraphStore::estimate_avg_degree(&*self.base, edge_type, outgoing)
    }

    fn current_epoch(&self) -> EpochId {
        GraphStore::current_epoch(&*self.base)
    }

    fn all_labels(&self) -> Vec<String> {
        GraphStore::all_labels(&*self.base)
    }

    fn all_edge_types(&self) -> Vec<String> {
        GraphStore::all_edge_types(&*self.base)
    }

    fn all_property_keys(&self) -> Vec<String> {
        GraphStore::all_property_keys(&*self.base)
    }

    fn edge_counts_by_type(&self) -> Option<std::collections::HashMap<String, usize>> {
        self.lire_compte(ARETES, GraphStore::edge_counts_by_type, |v| {
            v.edge_counts_by_type()
        })
    }

    fn edge_count_by_type(&self, edge_type: &str) -> Option<usize> {
        self.lire_compte(
            ARETES,
            |b| GraphStore::edge_count_by_type(b, edge_type),
            |v| v.edge_count_by_type(edge_type),
        )
    }

    fn walked_edge_counts_by_type(&self) -> Option<std::collections::HashMap<String, usize>> {
        // Un parcours : il ne lit pas les compteurs.
        let lecteur = self.lecteur();
        self.lire_vite(ARETES, lecteur, GraphStore::walked_edge_counts_by_type)?
    }

    fn node_counts_by_first_label(&self) -> Option<Vec<(Option<String>, usize)>> {
        self.lire_compte(NOEUDS, GraphStore::node_counts_by_first_label, |v| {
            v.node_counts_by_first_label()
        })
    }

    fn nb_types_distincts(&self) -> Option<usize> {
        self.lire_compte(ARETES, GraphStore::nb_types_distincts, |v| {
            v.nb_types_distincts()
        })
    }

    fn nb_premiers_labels_distincts(&self) -> Option<usize> {
        self.lire_compte(NOEUDS, GraphStore::nb_premiers_labels_distincts, |v| {
            v.nb_premiers_labels_distincts()
        })
    }

    fn has_pending_writes(&self) -> bool {
        GraphStore::has_pending_writes(&*self.base)
    }

    fn index_ord_valeur_couvre_courant(&self) -> bool {
        self.lire(TOUT, GraphStore::index_ord_valeur_couvre_courant, |v| {
            v.index_ord_valeur_couvre_courant()
        })
    }

    fn is_node_visible_at_epoch(&self, id: NodeId, epoch: EpochId) -> bool {
        self.lire(
            NOEUDS,
            |b| GraphStore::is_node_visible_at_epoch(b, id, epoch),
            |v| v.is_node_visible_at_epoch(id, epoch),
        )
    }

    fn is_node_visible_versioned(
        &self,
        id: NodeId,
        epoch: EpochId,
        transaction_id: TransactionId,
    ) -> bool {
        self.lire(
            NOEUDS,
            |b| GraphStore::is_node_visible_versioned(b, id, epoch, transaction_id),
            |v| v.is_node_visible_versioned(id, epoch, transaction_id),
        )
    }

    fn is_edge_visible_at_epoch(&self, id: EdgeId, epoch: EpochId) -> bool {
        self.lire(
            ARETES,
            |b| GraphStore::is_edge_visible_at_epoch(b, id, epoch),
            |v| v.is_edge_visible_at_epoch(id, epoch),
        )
    }

    fn is_edge_visible_versioned(
        &self,
        id: EdgeId,
        epoch: EpochId,
        transaction_id: TransactionId,
    ) -> bool {
        self.lire(
            ARETES,
            |b| GraphStore::is_edge_visible_versioned(b, id, epoch, transaction_id),
            |v| v.is_edge_visible_versioned(id, epoch, transaction_id),
        )
    }

    fn read_current(&self, read: &mut dyn FnMut()) -> Vec<NodeId> {
        let lecteur = self.lecteur();
        let attentes = self.base.attentes();
        // Une transaction s'inscrit avant d'écrire : ce que `read` a pu voir d'elle est su
        // ensuite, sauf si une annulation l'a défait et rayé entre les deux.
        let mut essais = 0;
        loop {
            let annulations = attentes.annulations();
            read();
            std::sync::atomic::fence(Ordering::Acquire);
            self.base.suivre_les_pairs();
            let autres = attentes.noeuds_des_autres(lecteur);
            essais += 1;
            if attentes.annulations() == annulations || essais > ESSAIS_PAIRS {
                return autres;
            }
        }
    }

    fn filter_visible_node_ids(&self, ids: &[NodeId], epoch: EpochId) -> Vec<NodeId> {
        let lecteur = self.lecteur();
        let vite = |b: &SubstrateStore| GraphStore::filter_visible_node_ids(b, ids, epoch);
        self.lire_vite(NOEUDS, lecteur, vite).unwrap_or_else(|| {
            self.lire_lentement(NOEUDS, lecteur, ESSAIS_AVANT_REPLI, |v| {
                v.filter_visible_node_ids(ids, epoch)
            })
            .unwrap_or_else(|_| {
                (ids.iter().copied())
                    .filter(|id| GraphStore::is_node_visible_at_epoch(self, *id, epoch))
                    .collect()
            })
        })
    }

    fn filter_visible_node_ids_versioned(
        &self,
        ids: &[NodeId],
        epoch: EpochId,
        transaction_id: TransactionId,
    ) -> Vec<NodeId> {
        let lecteur = self.lecteur();
        let vite = |b: &SubstrateStore| {
            GraphStore::filter_visible_node_ids_versioned(b, ids, epoch, transaction_id)
        };
        self.lire_vite(NOEUDS, lecteur, vite).unwrap_or_else(|| {
            self.lire_lentement(NOEUDS, lecteur, ESSAIS_AVANT_REPLI, |v| {
                v.filter_visible_node_ids_versioned(ids, epoch, transaction_id)
            })
            .unwrap_or_else(|_| {
                (ids.iter().copied())
                    .filter(|id| {
                        GraphStore::is_node_visible_versioned(self, *id, epoch, transaction_id)
                    })
                    .collect()
            })
        })
    }

    fn get_node_history(&self, id: NodeId) -> Vec<(EpochId, Option<EpochId>, Node)> {
        GraphStore::get_node_history(&*self.base, id)
    }

    fn get_edge_history(&self, id: EdgeId) -> Vec<(EpochId, Option<EpochId>, Edge)> {
        GraphStore::get_edge_history(&*self.base, id)
    }
}

/// Les écritures vont au store telles quelles.
impl GraphStoreMut for VueValidee {
    fn instantane(&self) -> Option<Arc<dyn GraphStoreMut>> {
        // Ce que des pairs ont validé avant ce début en fait partie.
        self.base.suivre_les_pairs();
        let instant = self.base.attentes().commencer();
        Some(Arc::new(Self {
            base: Arc::clone(&self.base),
            lecteur: Arc::clone(&self.lecteur),
            instant: Some(Instantane {
                base: Arc::clone(&self.base),
                instant,
            }),
        }))
    }

    fn seul_a_verifier(&self) -> Option<Box<dyn Garde + '_>> {
        (self.base).attendre_la_porte(self.lecteur().tx);
        self.base.seul_a_verifier()
    }

    fn attente_d_autrui(&self) -> Option<&dyn GraphStore> {
        self.base.suivre_les_pairs();
        let autrui = (self.base.attentes()).etrangeres(self.lecteur(), TOUT);
        autrui.then(|| {
            self.base.apprendre_les_attentes();
            &*self.base as &dyn GraphStore
        })
    }

    fn reecrit(&self, id: NodeId, tx: TransactionId) {
        self.base.reecrit(id, tx);
    }

    fn creations_de(&self, tx: TransactionId) -> (usize, usize) {
        self.base.creations_de(tx)
    }

    fn bout_perdu(&self, id: NodeId) -> bool {
        std::sync::atomic::fence(Ordering::SeqCst);
        if self.base.is_live_on_disk(id) {
            return false;
        }
        let tx = self.lecteur().tx;
        self.base.suivre_les_pairs();
        let etat = self.base.attentes().lire();
        // Supprimé par la transaction de cette session : c'est son affaire.
        !(etat.noeuds.get(&id)).is_some_and(|t| t.creee_par == Some(tx) || t.suppression.porte(tx))
    }

    fn encore_relie(&self, id: NodeId) -> bool {
        // Ma suppression se voit avant que je regarde ; de l'autre côté, sa relation se voit
        // avant qu'elle regarde ce nœud ([`Self::bout_perdu`]). L'un des deux voit l'autre.
        std::sync::atomic::fence(Ordering::SeqCst);
        // D'abord ce que les pairs n'ont pas validé : ce qu'ils valident pendant qu'on le lit
        // entre dans les chaînes, parcourues ensuite.
        if self.base.relie_par_un_pair(id) {
            return true;
        }
        let mut relie = false;
        let mut voir = |arete| relie |= self.base.is_live_edge_on_disk(arete);
        self.base.walk_outgoing_chain(id, |_, arete| voir(arete));
        self.base.walk_incoming_chain(id, |_, arete| voir(arete));
        relie
    }

    fn position_des_pairs(&self) -> Option<u64> {
        self.base.position_des_pairs()
    }

    fn tenir_noeud(&self, id: NodeId, tx: TransactionId, depuis: u64) -> Result<(), &'static str> {
        (self.base).tenir(crate::store::EntityKind::Node, id.0, tx.0, depuis)
    }

    fn tenir_arete(&self, id: EdgeId, tx: TransactionId, depuis: u64) -> Result<(), &'static str> {
        (self.base).tenir(crate::store::EntityKind::Edge, id.0, tx.0, depuis)
    }

    fn edge_created_by_other_transaction(&self, id: EdgeId, tx: TransactionId) -> bool {
        GraphStoreMut::edge_created_by_other_transaction(&*self.base, id, tx)
    }

    fn create_node(&self, labels: &[&str]) -> NodeId {
        GraphStoreMut::create_node(&*self.base, labels)
    }

    fn valider_etiquettes(&self, labels: &[&str]) -> Result<(), String> {
        GraphStoreMut::valider_etiquettes(&*self.base, labels)
    }

    fn valider_etiquettes_du_noeud(&self, noeud: NodeId, labels: &[&str]) -> Result<(), String> {
        GraphStoreMut::valider_etiquettes_du_noeud(&*self.base, noeud, labels)
    }

    fn valider_noms(&self, types: &[&str], cles: &[&str]) -> Result<(), String> {
        GraphStoreMut::valider_noms(&*self.base, types, cles)
    }

    fn create_node_versioned(
        &self,
        labels: &[&str],
        epoch: EpochId,
        transaction_id: TransactionId,
    ) -> NodeId {
        GraphStoreMut::create_node_versioned(&*self.base, labels, epoch, transaction_id)
    }

    fn create_edge(&self, src: NodeId, dst: NodeId, edge_type: &str) -> EdgeId {
        GraphStoreMut::create_edge(&*self.base, src, dst, edge_type)
    }

    fn create_edge_versioned(
        &self,
        src: NodeId,
        dst: NodeId,
        edge_type: &str,
        epoch: EpochId,
        transaction_id: TransactionId,
    ) -> EdgeId {
        GraphStoreMut::create_edge_versioned(
            &*self.base,
            src,
            dst,
            edge_type,
            epoch,
            transaction_id,
        )
    }

    fn batch_create_edges(&self, edges: &[(NodeId, NodeId, &str)]) -> Vec<EdgeId> {
        GraphStoreMut::batch_create_edges(&*self.base, edges)
    }

    fn create_external_edge(
        &self,
        src: NodeId,
        edge_type: &str,
        to_host: Option<&str>,
        to_store: &str,
        to_key: &str,
    ) -> Option<EdgeId> {
        GraphStoreMut::create_external_edge(&*self.base, src, edge_type, to_host, to_store, to_key)
    }

    fn delete_external_edge(&self, id: EdgeId) -> bool {
        GraphStoreMut::delete_external_edge(&*self.base, id)
    }

    fn delete_node(&self, id: NodeId) -> bool {
        GraphStoreMut::delete_node(&*self.base, id)
    }

    fn delete_node_versioned(
        &self,
        id: NodeId,
        epoch: EpochId,
        transaction_id: TransactionId,
    ) -> bool {
        GraphStoreMut::delete_node_versioned(&*self.base, id, epoch, transaction_id)
    }

    fn delete_node_edges(&self, node_id: NodeId) {
        GraphStoreMut::delete_node_edges(&*self.base, node_id)
    }

    fn delete_edge(&self, id: EdgeId) -> bool {
        GraphStoreMut::delete_edge(&*self.base, id)
    }

    fn delete_edge_versioned(
        &self,
        id: EdgeId,
        epoch: EpochId,
        transaction_id: TransactionId,
    ) -> bool {
        GraphStoreMut::delete_edge_versioned(&*self.base, id, epoch, transaction_id)
    }

    fn set_node_property(&self, id: NodeId, key: &str, value: Value) {
        GraphStoreMut::set_node_property(&*self.base, id, key, value)
    }

    fn set_edge_property(&self, id: EdgeId, key: &str, value: Value) {
        GraphStoreMut::set_edge_property(&*self.base, id, key, value)
    }

    fn set_node_property_versioned(
        &self,
        id: NodeId,
        key: &str,
        value: Value,
        transaction_id: TransactionId,
    ) {
        GraphStoreMut::set_node_property_versioned(&*self.base, id, key, value, transaction_id)
    }

    fn set_edge_property_versioned(
        &self,
        id: EdgeId,
        key: &str,
        value: Value,
        transaction_id: TransactionId,
    ) {
        GraphStoreMut::set_edge_property_versioned(&*self.base, id, key, value, transaction_id)
    }

    fn remove_node_property(&self, id: NodeId, key: &str) -> Option<Value> {
        GraphStoreMut::remove_node_property(&*self.base, id, key)
    }

    fn remove_edge_property(&self, id: EdgeId, key: &str) -> Option<Value> {
        GraphStoreMut::remove_edge_property(&*self.base, id, key)
    }

    fn remove_node_property_versioned(
        &self,
        id: NodeId,
        key: &str,
        transaction_id: TransactionId,
    ) -> Option<Value> {
        GraphStoreMut::remove_node_property_versioned(&*self.base, id, key, transaction_id)
    }

    fn remove_edge_property_versioned(
        &self,
        id: EdgeId,
        key: &str,
        transaction_id: TransactionId,
    ) -> Option<Value> {
        GraphStoreMut::remove_edge_property_versioned(&*self.base, id, key, transaction_id)
    }

    fn add_label(&self, node_id: NodeId, label: &str) -> bool {
        GraphStoreMut::add_label(&*self.base, node_id, label)
    }

    fn remove_label(&self, node_id: NodeId, label: &str) -> bool {
        GraphStoreMut::remove_label(&*self.base, node_id, label)
    }

    fn add_label_versioned(
        &self,
        node_id: NodeId,
        label: &str,
        transaction_id: TransactionId,
    ) -> bool {
        GraphStoreMut::add_label_versioned(&*self.base, node_id, label, transaction_id)
    }

    fn remove_label_versioned(
        &self,
        node_id: NodeId,
        label: &str,
        transaction_id: TransactionId,
    ) -> bool {
        GraphStoreMut::remove_label_versioned(&*self.base, node_id, label, transaction_id)
    }

    fn create_node_with_props(
        &self,
        labels: &[&str],
        properties: &[(PropertyKey, Value)],
    ) -> NodeId {
        GraphStoreMut::create_node_with_props(&*self.base, labels, properties)
    }

    fn create_node_with_props_versioned(
        &self,
        labels: &[&str],
        properties: &[(PropertyKey, Value)],
        epoch: EpochId,
        transaction_id: TransactionId,
    ) -> NodeId {
        GraphStoreMut::create_node_with_props_versioned(
            &*self.base,
            labels,
            properties,
            epoch,
            transaction_id,
        )
    }

    fn create_edge_with_props(
        &self,
        src: NodeId,
        dst: NodeId,
        edge_type: &str,
        properties: &[(PropertyKey, Value)],
    ) -> EdgeId {
        GraphStoreMut::create_edge_with_props(&*self.base, src, dst, edge_type, properties)
    }

    fn finalize_version_epochs(&self, transaction_id: TransactionId, commit_epoch: EpochId) {
        GraphStoreMut::finalize_version_epochs(&*self.base, transaction_id, commit_epoch)
    }

    fn commit_transaction_properties(&self, transaction_id: TransactionId) {
        GraphStoreMut::commit_transaction_properties(&*self.base, transaction_id)
    }

    fn commit_transaction_properties_with_observation(
        &self,
        transaction_id: TransactionId,
        commit_epoch: EpochId,
    ) {
        GraphStoreMut::commit_transaction_properties_with_observation(
            &*self.base,
            transaction_id,
            commit_epoch,
        )
    }

    fn rollback_transaction_properties(&self, transaction_id: TransactionId) {
        GraphStoreMut::rollback_transaction_properties(&*self.base, transaction_id)
    }

    fn rollback_transaction_properties_to(&self, transaction_id: TransactionId, since: usize) {
        GraphStoreMut::rollback_transaction_properties_to(&*self.base, transaction_id, since)
    }

    fn sync_epoch(&self, epoch: EpochId) {
        GraphStoreMut::sync_epoch(&*self.base, epoch)
    }

    fn seal_commit(
        &self,
        transaction_id: TransactionId,
    ) -> std::result::Result<(), obrain_common::utils::error::Error> {
        GraphStoreMut::seal_commit(&*self.base, transaction_id)
    }

    fn gc_versions(&self, min_epoch: EpochId) {
        GraphStoreMut::gc_versions(&*self.base, min_epoch)
    }

    fn peek_next_node_id(&self) -> u64 {
        GraphStoreMut::peek_next_node_id(&*self.base)
    }

    fn property_undo_log_position(&self, transaction_id: TransactionId) -> usize {
        GraphStoreMut::property_undo_log_position(&*self.base, transaction_id)
    }

    fn discard_uncommitted_versions(&self, transaction_id: TransactionId) {
        GraphStoreMut::discard_uncommitted_versions(&*self.base, transaction_id)
    }

    fn peek_next_edge_id(&self) -> u64 {
        GraphStoreMut::peek_next_edge_id(&*self.base)
    }

    fn discard_entities_by_id(
        &self,
        transaction_id: TransactionId,
        node_ids: &[NodeId],
        edge_ids: &[EdgeId],
    ) {
        GraphStoreMut::discard_entities_by_id(&*self.base, transaction_id, node_ids, edge_ids)
    }

    fn supports_named_graphs(&self) -> bool {
        GraphStoreMut::supports_named_graphs(&*self.base)
    }

    fn graph_scope(&self) -> u64 {
        GraphStoreMut::graph_scope(&*self.base)
    }

    fn create_named_graph(&self, name: &str) -> Result<bool, AllocError> {
        GraphStoreMut::create_named_graph(&*self.base, name)
    }

    fn drop_named_graph(&self, name: &str) -> bool {
        GraphStoreMut::drop_named_graph(&*self.base, name)
    }

    fn named_graph_names(&self) -> Vec<String> {
        GraphStoreMut::named_graph_names(&*self.base)
    }

    fn create_node_with_id(&self, id: NodeId, labels: &[&str]) -> Result<(), AllocError> {
        GraphStoreMut::create_node_with_id(&*self.base, id, labels)
    }

    fn copy_named_graph(&self, source: Option<&str>, dest: Option<&str>) -> Result<(), String> {
        GraphStoreMut::copy_named_graph(&*self.base, source, dest)
    }

    fn create_property_index(&self, property: &str) {
        GraphStoreMut::create_property_index(&*self.base, property)
    }

    fn drop_property_index(&self, property: &str) -> bool {
        GraphStoreMut::drop_property_index(&*self.base, property)
    }

    fn memory_breakdown(
        &self,
    ) -> (
        obrain_common::memory::usage::StoreMemory,
        obrain_common::memory::usage::IndexMemory,
        obrain_common::memory::usage::MvccMemory,
        obrain_common::memory::usage::StringPoolMemory,
    ) {
        GraphStoreMut::memory_breakdown(&*self.base)
    }

    fn named_graph(&self, name: &str) -> Option<Arc<dyn GraphStoreMut>> {
        self.base
            .named_graph(name)?
            .vue_validee(Arc::clone(&self.lecteur))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::time::Duration;

    thread_local! {
        /// Ce que fait un pair pendant que ce fil compte, registre des attentes tenu.
        static PENDANT: RefCell<Option<Box<dyn FnMut()>>> = const { RefCell::new(None) };
    }

    pub(super) fn pendant_un_compte() {
        PENDANT.with_borrow_mut(|f| {
            if let Some(f) = f {
                f();
            }
        });
    }

    const TX: TransactionId = TransactionId(7);
    const EPOQUE: EpochId = EpochId(1);

    /// Une base de 40 nœuds `N` reliés deux à deux par `R`.
    fn base() -> (tempfile::TempDir, std::path::PathBuf) {
        let td = tempfile::tempdir().unwrap();
        let chemin = td.path().join("b");
        let s = SubstrateStore::create(&chemin).unwrap();
        for _ in 0..20 {
            let (a, b) = (s.create_node(&["N"]), s.create_node(&["N"]));
            s.create_edge(a, b, "R");
        }
        s.flush().unwrap();
        (td, chemin)
    }

    fn vue(base: SubstrateStore) -> VueValidee {
        VueValidee::nouvelle(Arc::new(base), Arc::default())
    }

    /// Le corps dans un autre fil : un interblocage est un échec, pas une attente.
    fn sans_se_bloquer(f: impl FnOnce() + Send + 'static) {
        let (fini, attendre) = std::sync::mpsc::channel();
        let fil = std::thread::spawn(move || {
            f();
            let _ = fini.send(());
        });
        let recu = attendre.recv_timeout(Duration::from_secs(30));
        assert_ne!(
            recu,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout),
            "le compte ne revient pas"
        );
        fil.join().unwrap();
    }

    /// Un pair supprime une relation ou crée un nœud à chaque essai du compte, pendant qu'il se
    /// fait : le compte ne se bloque pas, et ne rend rien de ce qui n'est pas validé.
    #[test]
    fn un_pair_declare_pendant_que_l_on_compte() {
        for lecteur in [true, false] {
            sans_se_bloquer(move || {
                let (_td, chemin) = base();
                let pair = Arc::new(SubstrateStore::open_shared_write(&chemin).unwrap());
                let vue = vue(if lecteur {
                    SubstrateStore::open_read_only(&chemin).unwrap()
                } else {
                    SubstrateStore::open_shared_write(&chemin).unwrap()
                });
                // Les compteurs d'un écrivain attendent que les pairs se taisent.
                std::thread::sleep(Duration::from_millis(40));
                assert_eq!(GraphStore::edge_count_by_type(&vue, "R"), Some(20));

                let mut aretes = 0..20;
                let ecrire = {
                    let pair = Arc::clone(&pair);
                    move || {
                        GraphStoreMut::create_node_versioned(&*pair, &["N"], EPOQUE, TX);
                        let id = EdgeId(aretes.next().unwrap() + 1);
                        assert!(GraphStoreMut::delete_edge_versioned(&*pair, id, EPOQUE, TX));
                    }
                };
                let mut fois = 0;
                let mut ecrire = ecrire;
                ecrire();
                PENDANT.set(Some(Box::new(move || {
                    fois += 1;
                    if fois <= 12 {
                        ecrire();
                    }
                })));
                let par_type = GraphStore::edge_counts_by_type(&vue);
                assert!(
                    par_type.is_none_or(|c| c.get("R") == Some(&20)),
                    "lecteur {lecteur}"
                );
                let d_un_type = GraphStore::edge_count_by_type(&vue, "R");
                assert!(
                    matches!(d_un_type, None | Some(20)),
                    "lecteur {lecteur} : {d_un_type:?}"
                );
                assert_eq!(GraphStore::edge_count(&vue), 20, "lecteur {lecteur}");
                assert_eq!(GraphStore::node_count(&vue), 40, "lecteur {lecteur}");
                assert_eq!(
                    GraphStore::node_count_by_label(&vue, "N"),
                    40,
                    "lecteur {lecteur}"
                );
                PENDANT.set(None);

                pair.discard_uncommitted_versions(TX);
                assert_eq!(
                    GraphStore::edge_count(&vue),
                    20,
                    "lecteur {lecteur}, annulé"
                );
                assert_eq!(
                    GraphStore::node_count(&vue),
                    40,
                    "lecteur {lecteur}, annulé"
                );
            });
        }
    }

    /// Un graphe où tout se mêle : trois types, boucles, relations doubles, suppressions.
    fn graphe_mele(s: &SubstrateStore) -> Vec<NodeId> {
        let ids: Vec<NodeId> = (0..30).map(|_| s.create_node(&["N"])).collect();
        let mut tirage = 7_u64;
        let mut tirer = |parmi: usize| {
            tirage = tirage
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            (tirage >> 33) as usize % parmi
        };
        let relations: Vec<EdgeId> = (0..200)
            .map(|_| {
                let (a, b) = (ids[tirer(30)], ids[tirer(30)]);
                s.create_edge(a, b, ["R", "s", "Autre"][tirer(3)])
            })
            .collect();
        for relation in relations.iter().step_by(9) {
            assert!(s.delete_edge(*relation));
        }
        s.delete_node(ids[29]);
        ids
    }

    /// Ce que rend `relations_retenues` est ce que `edges_from` et `relation_retenue` rendent
    /// l'un après l'autre, comme le fait la version par défaut du trait.
    fn memes_relations(s: &dyn GraphStore, ids: &[NodeId], quand: &str) -> usize {
        let types = [
            &[][..],
            &["R"],
            &["autre"],
            &["r", "S"],
            &["R", "s", "Autre"],
            &["Absent"],
        ]
        .map(|noms| TypesDemandes::new(noms.iter().map(ToString::to_string).collect()));
        let vues = [
            None,
            Some((EPOQUE, None)),
            Some((EPOQUE, Some(TX))),
            Some((EpochId(5), Some(TransactionId(8)))),
        ];
        let mut rendues = 0;
        for &id in ids {
            for direction in [
                Direction::Outgoing,
                Direction::Incoming,
                Direction::Both,
                Direction::Undirected,
            ] {
                for (types, vue) in types.iter().flat_map(|t| vues.map(|v| (t, v))) {
                    let mut attendu = s.edges_from(id, direction);
                    let lues = attendu.len();
                    attendu.retain(|r| s.relation_retenue(r.0, r.1, types, vue));
                    let (obtenu, obtenu_lues) = s.relations_retenues(id, direction, types, vue);
                    let cas = format!("{quand}, {id:?}, {direction:?}, {types:?}, {vue:?}");
                    assert_eq!(obtenu, attendu, "{cas}");
                    // Celles que cache le locataire sont lues aussi.
                    assert!(obtenu_lues >= lues, "{cas}");
                    rendues += obtenu.len();
                }
            }
        }
        rendues
    }

    #[test]
    fn relations_retenues_rend_ce_que_rend_le_chemin_d_avant() {
        let td = tempfile::tempdir().unwrap();
        let base = Arc::new(SubstrateStore::create(td.path().join("b")).unwrap());
        let mut ids = graphe_mele(&base);
        let vue = VueValidee::nouvelle(Arc::clone(&base), Arc::default());
        let calme = memes_relations(&*base, &ids, "rien en attente");
        assert!(calme > 5_000, "{calme}");
        assert_eq!(memes_relations(&vue, &ids, "vue, rien en attente"), calme);

        // Une transaction en cours crée un nœud et des relations, en supprime d'autres.
        ids.push(base.create_node_versioned(&["N"], EPOQUE, TX));
        let neuf = ids[30];
        base.create_edge_versioned(ids[0], neuf, "R", EPOQUE, TX);
        base.create_edge_versioned(neuf, ids[1], "Nouveau", EPOQUE, TX);
        let supprimee = base.edges_from(ids[2], Direction::Both)[0].1;
        assert!(base.delete_edge_versioned(supprimee, EPOQUE, TX));
        assert!(base.delete_node_versioned(ids[3], EPOQUE, TX));
        memes_relations(&*base, &ids, "transaction en cours");
        memes_relations(&vue, &ids, "vue, transaction en cours");
        let sienne = VueValidee::nouvelle(Arc::clone(&base), Arc::new(TX.0.into()));
        memes_relations(&sienne, &ids, "sa propre vue");

        base.discard_uncommitted_versions(TX);
        memes_relations(&*base, &ids, "annulée");
        assert_eq!(
            memes_relations(&vue, &ids[..30], "vue, annulée"),
            calme,
            "rien ne reste de la transaction"
        );
    }

    /// Un lecteur qui a un locataire ne voit ni les nœuds d'un autre, ni ce qui y mène.
    #[test]
    fn relations_retenues_respecte_le_locataire() {
        let td = tempfile::tempdir().unwrap();
        let chemin = td.path().join("b");
        let s = SubstrateStore::create(&chemin).unwrap();
        let ids = graphe_mele(&s);
        let tout = memes_relations(&s, &ids, "sans locataire");
        for (rang, id) in ids.iter().enumerate().take(29) {
            let mut fiche = s.writer().read_node(id.0 as u32).unwrap().unwrap();
            fiche.tenant_id = [0, 1, 2, u32::MAX][rang % 4];
            s.writer().update_node(id.0 as u32, fiche).unwrap();
        }
        s.flush().unwrap();
        drop(s);
        let s = SubstrateStore::open(&chemin).unwrap();
        s.avec_principal(crate::PrincipalSubstrat::nouveau(1).unwrap())
            .unwrap();
        let siennes = memes_relations(&s, &ids, "locataire 1");
        assert!(0 < siennes && siennes < tout / 2, "{siennes} sur {tout}");
    }

    /// Pendant qu'un autre fil recompte, les compteurs ne disent rien.
    #[test]
    fn un_compte_ne_se_lit_pas_a_moitie_refait() {
        let (_td, chemin) = base();
        for lecteur in [true, false] {
            let vue = vue(if lecteur {
                SubstrateStore::open_read_only(&chemin).unwrap()
            } else {
                SubstrateStore::open_shared_write(&chemin).unwrap()
            });
            std::thread::sleep(Duration::from_millis(40));
            assert_eq!(GraphStore::node_count_by_label(&vue, "N"), 40);
            vue.base.recompter_a_moitie(|| {
                assert_eq!(GraphStore::node_count_by_label(&vue, "N"), 40);
                assert_eq!(GraphStore::node_count(&vue), 40);
                assert_eq!(GraphStore::edge_count(&vue), 20);
                assert_eq!(GraphStore::nb_types_distincts(&vue), None);
            });
            assert_eq!(GraphStore::node_count(&vue), 40);
        }
    }
}
