//! ── LA VUE « VALIDÉ SEULEMENT » D'UNE SESSION (obrain#532) ──────────────────
//!
//! [`VueValidee`] rend à une session ce que les autres ont validé, plus ce que sa
//! propre transaction a écrit. Elle enveloppe le store ; les opérateurs ne savent
//! pas qu'elle est là.
//!
//! - Rien en attente chez les autres (le cas courant) : chaque lecture va au store,
//!   raccourcis compris, puis vérifie que c'est toujours vrai. Deux lectures
//!   atomiques.
//! - Sinon [`Lente`] répond : la lecture du store, corrigée des seules entités
//!   touchées ([`crate::attente`]). Les raccourcis (compteurs tenus, histogrammes,
//!   index ordonnés) s'y refusent : ils comptent ce qui n'est pas validé, et leurs
//!   appelants savent s'en passer.
//!
//! Ce n'est PAS un instantané : deux lectures de la même transaction peuvent
//! encadrer la validation d'une autre.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use arcstr::ArcStr;
use obrain_common::memory::arena::AllocError;
use obrain_common::types::{EdgeId, EpochId, NodeId, PropertyKey, TransactionId, Value};
use obrain_common::utils::hash::FxHashMap;
use obrain_core::graph::lpg::{CompareOp, Edge, Node};
use obrain_core::graph::traits::PredicatTexte;
use obrain_core::graph::{Direction, ExternalEdge, GraphStore, GraphStoreMut};
use obrain_core::statistics::Statistics;

use crate::attente::Etat;
use crate::store::SubstrateStore;

/// Au-delà, un balayage que des annulations bousculent se refait sous le verrou.
const ESSAIS_BALAYAGE: usize = 3;

pub(crate) struct VueValidee {
    base: Arc<SubstrateStore>,
    /// La transaction de la session, 0 sans. Les identifiants ne resservent pas : un
    /// numéro resté là après la fin de sa transaction ne désigne plus personne.
    lecteur: Arc<AtomicU64>,
}

impl VueValidee {
    pub(crate) fn nouvelle(base: Arc<SubstrateStore>, lecteur: Arc<AtomicU64>) -> Self {
        Self { base, lecteur }
    }

    /// `vite` sur le store s'il n'y a rien à cacher, `lentement` sinon.
    ///
    /// La question se pose APRÈS la lecture : ce qu'une transaction écrit, elle l'a
    /// inscrit avant. Et une annulation survenue entre-temps a pu retirer ce qui
    /// vient d'être lu.
    #[inline]
    fn lire<R>(
        &self,
        vite: impl FnOnce(&SubstrateStore) -> R,
        lentement: impl FnOnce(&Lente<'_>) -> R,
    ) -> R {
        let attentes = self.base.attentes();
        let lecteur = self.lecteur.load(Ordering::Acquire);
        if !attentes.etrangeres(lecteur) {
            let annulations = attentes.annulations();
            let lu = vite(&self.base);
            std::sync::atomic::fence(Ordering::Acquire);
            if !attentes.etrangeres(lecteur) && attentes.annulations() == annulations {
                return lu;
            }
        }
        lentement(&Lente {
            base: &self.base,
            lecteur,
        })
    }
}

/// Les lectures corrigées des entités en attente chez d'autres transactions.
struct Lente<'a> {
    base: &'a SubstrateStore,
    lecteur: u64,
}

impl Lente<'_> {
    fn noeud(&self, etat: &Etat, id: NodeId) -> Option<Node> {
        let Some(t) = etat.noeuds.get(&id) else {
            return self.base.get_node(id);
        };
        if t.existe(self.lecteur) == Some(false) {
            return None;
        }
        let mut noeud = match t.suppression.vue(self.lecteur) {
            Some(avant) => avant.clone()?,
            None => self.base.get_node(id)?,
        };
        if let Some(etiquettes) = t.etiquettes.vue(self.lecteur) {
            noeud.labels = etiquettes.iter().cloned().collect();
        }
        for (cle, pile) in &t.proprietes {
            match pile.vue(self.lecteur) {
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
        if t.existe(self.lecteur) == Some(false) {
            return None;
        }
        let mut arete = match t.suppression.vue(self.lecteur) {
            Some(avant) => avant.clone()?,
            None => self.base.get_edge(id)?,
        };
        for (cle, pile) in &t.proprietes {
            match pile.vue(self.lecteur) {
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

    fn propriete_noeud(&self, etat: &Etat, id: NodeId, cle: &PropertyKey) -> Option<Value> {
        let Some(t) = etat.noeuds.get(&id) else {
            return self.base.get_node_property(id, cle);
        };
        if t.existe(self.lecteur) == Some(false) {
            return None;
        }
        if let Some(avant) = t.proprietes.get(cle).and_then(|p| p.vue(self.lecteur)) {
            return avant.clone();
        }
        match t.suppression.vue(self.lecteur) {
            Some(avant) => avant.as_ref()?.properties.get(cle).cloned(),
            None => self.base.get_node_property(id, cle),
        }
    }

    fn propriete_arete(&self, etat: &Etat, id: EdgeId, cle: &PropertyKey) -> Option<Value> {
        let Some(t) = etat.aretes.get(&id) else {
            return self.base.get_edge_property(id, cle);
        };
        if t.existe(self.lecteur) == Some(false) {
            return None;
        }
        if let Some(avant) = t.proprietes.get(cle).and_then(|p| p.vue(self.lecteur)) {
            return avant.clone();
        }
        match t.suppression.vue(self.lecteur) {
            Some(avant) => avant.as_ref()?.properties.get(cle).cloned(),
            None => self.base.get_edge_property(id, cle),
        }
    }

    /// Le nœud est-il vivant ET né à `epoque` ? `None` : rien en attente sur lui.
    fn noeud_touche_visible(&self, etat: &Etat, id: NodeId, epoque: EpochId) -> Option<bool> {
        let t = etat.noeuds.get(&id)?;
        let existe = (t.existe(self.lecteur)).unwrap_or_else(|| self.base.get_node(id).is_some());
        Some(existe && self.base.noeud_ne_a(id, epoque))
    }

    fn arete_visible(&self, etat: &Etat, id: EdgeId) -> bool {
        (etat.aretes.get(&id).and_then(|t| t.existe(self.lecteur)))
            .unwrap_or_else(|| self.base.is_edge_visible_at_epoch(id, EpochId(u64::MAX)))
    }

    /// Un balayage du store, dont les nœuds touchés sont rejugés un à un par `garder`.
    ///
    /// Le balayage se fait HORS du verrou : il peut être long, et les écrivains
    /// attendraient. Une transaction validée entre-temps est validée ; une annulée
    /// le fait refaire.
    fn balayer(
        &self,
        balayage: impl Fn(&SubstrateStore) -> Vec<NodeId>,
        garder: impl Fn(&Node) -> bool,
    ) -> Vec<NodeId> {
        let attentes = self.base.attentes();
        for _ in 0..ESSAIS_BALAYAGE {
            let annulations = attentes.annulations();
            let ids = balayage(self.base);
            let etat = attentes.lire();
            if attentes.annulations() == annulations {
                return self.corriger(&etat, ids, &garder);
            }
        }
        let etat = attentes.lire();
        self.corriger(&etat, balayage(self.base), &garder)
    }

    fn corriger(
        &self,
        etat: &Etat,
        mut ids: Vec<NodeId>,
        garder: &impl Fn(&Node) -> bool,
    ) -> Vec<NodeId> {
        ids.retain(|id| !etat.noeuds.contains_key(id));
        let gardes: Vec<NodeId> = (etat.noeuds.keys().copied())
            .filter(|id| self.noeud(etat, *id).is_some_and(|n| garder(&n)))
            .collect();
        if !gardes.is_empty() {
            ids.extend(gardes);
            ids.sort_unstable_by_key(|id| id.0);
        }
        ids
    }

    /// `brut` corrigé : moins ce que le store compte et que ce lecteur ne voit pas,
    /// plus l'inverse.
    fn compter(&self, brut: usize, dans_les_zones: usize, vus: usize) -> usize {
        (brut + vus).saturating_sub(dans_les_zones)
    }
}

fn aucun_touche<'i, K: std::hash::Hash + Eq + 'i, T>(
    touches: &HashMap<K, T>,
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
        if aucun_touche(&etat.noeuds, ids) {
            return self.base.get_node_property_batch(ids, key);
        }
        (ids.iter())
            .map(|id| self.propriete_noeud(&etat, *id, key))
            .collect()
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
        if aucun_touche(&etat.noeuds, ids) {
            return self.base.get_node_property_batch_at_epoch(ids, key, epoch);
        }
        (ids.iter())
            .map(|id| self.get_node_property_at_epoch(*id, key, epoch))
            .collect()
    }

    fn get_node_property_batch_versioned(
        &self,
        ids: &[NodeId],
        key: &PropertyKey,
        epoch: EpochId,
        transaction_id: TransactionId,
    ) -> Vec<Option<Value>> {
        let etat = self.base.attentes().lire();
        if aucun_touche(&etat.noeuds, ids) {
            return (self.base).get_node_property_batch_versioned(ids, key, epoch, transaction_id);
        }
        (ids.iter())
            .map(|id| self.get_node_property_versioned(*id, key, epoch, transaction_id))
            .collect()
    }

    fn get_nodes_properties_batch(&self, ids: &[NodeId]) -> Vec<FxHashMap<PropertyKey, Value>> {
        let etat = self.base.attentes().lire();
        if aucun_touche(&etat.noeuds, ids) {
            return self.base.get_nodes_properties_batch(ids);
        }
        (ids.iter())
            .map(|id| {
                self.noeud(&etat, *id)
                    .map(|n| n.properties.into_iter().collect())
                    .unwrap_or_default()
            })
            .collect()
    }

    fn get_nodes_properties_selective_batch(
        &self,
        ids: &[NodeId],
        keys: &[PropertyKey],
    ) -> Vec<FxHashMap<PropertyKey, Value>> {
        let etat = self.base.attentes().lire();
        if aucun_touche(&etat.noeuds, ids) {
            return self.base.get_nodes_properties_selective_batch(ids, keys);
        }
        (ids.iter())
            .map(|id| {
                (keys.iter())
                    .filter_map(|k| Some((k.clone(), self.propriete_noeud(&etat, *id, k)?)))
                    .collect()
            })
            .collect()
    }

    fn get_edges_properties_selective_batch(
        &self,
        ids: &[EdgeId],
        keys: &[PropertyKey],
    ) -> Vec<FxHashMap<PropertyKey, Value>> {
        let etat = self.base.attentes().lire();
        if aucun_touche(&etat.aretes, ids) {
            return self.base.get_edges_properties_selective_batch(ids, keys);
        }
        (ids.iter())
            .map(|id| {
                (keys.iter())
                    .filter_map(|k| Some((k.clone(), self.propriete_arete(&etat, *id, k)?)))
                    .collect()
            })
            .collect()
    }

    fn neighbors(&self, node: NodeId, direction: Direction) -> Vec<NodeId> {
        (self.edges_from(node, direction).into_iter())
            .map(|(voisin, _)| voisin)
            .collect()
    }

    fn edges_from(&self, node: NodeId, direction: Direction) -> Vec<(NodeId, EdgeId)> {
        let etat = self.base.attentes().lire();
        if (etat.noeuds.get(&node)).is_some_and(|t| t.existe(self.lecteur) == Some(false)) {
            return Vec::new();
        }
        let mut aretes = self.base.edges_from(node, direction);
        aretes.retain(|(_, id)| {
            // Celles qu'une autre transaction supprime viennent des `coupees` : elles
            // sont encore ici tant que sa suppression n'est pas faite.
            (etat.aretes.get(id)).is_none_or(|t| t.existe(self.lecteur).is_none())
        });
        for id in etat.coupees.get(&node).into_iter().flatten() {
            let Some(Some(avant)) =
                (etat.aretes.get(id)).and_then(|t| t.suppression.vue(self.lecteur))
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
        self.balayer(GraphStore::node_ids, |_| true)
    }

    fn all_node_ids(&self) -> Vec<NodeId> {
        self.balayer(GraphStore::all_node_ids, |_| true)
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
            |b| b.nodes_by_label(label),
            |n| n.labels.iter().any(|l| l.as_str() == label),
        )
    }

    fn node_count(&self) -> usize {
        let _repos = self.base.attentes().repos();
        let etat = self.base.attentes().lire();
        let zones = (etat.noeuds.keys())
            .filter(|id| self.base.get_node(**id).is_some())
            .count();
        let vus = (etat.noeuds.keys())
            .filter(|id| self.noeud(&etat, **id).is_some())
            .count();
        self.compter(self.base.node_count(), zones, vus)
    }

    fn edge_count(&self) -> usize {
        let _repos = self.base.attentes().repos();
        let etat = self.base.attentes().lire();
        let zones = (etat.aretes.keys())
            .filter(|id| self.base.get_edge(**id).is_some())
            .count();
        let vus = (etat.aretes.keys())
            .filter(|id| self.arete(&etat, **id).is_some())
            .count();
        self.compter(self.base.edge_count(), zones, vus)
    }

    fn edge_type(&self, id: EdgeId) -> Option<ArcStr> {
        let etat = self.base.attentes().lire();
        if etat.aretes.contains_key(&id) {
            self.arete(&etat, id).map(|a| a.edge_type)
        } else {
            self.base.edge_type(id)
        }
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
            Some(self.noeud(&etat, id)?.labels.iter().any(|l| l == label))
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
        self.balayer(
            |b| match conditions {
                [(cle, valeur)] => b.find_nodes_by_property(cle, valeur),
                _ => b.find_nodes_by_properties(conditions),
            },
            |n| satisfait(n, conditions),
        )
    }

    fn find_nodes_by_properties_for_label(
        &self,
        label: &str,
        conditions: &[(&str, Value)],
    ) -> Vec<NodeId> {
        self.balayer(
            |b| b.find_nodes_by_properties_for_label(label, conditions),
            |n| n.labels.iter().any(|l| l.as_str() == label) && satisfait(n, conditions),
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
        self.balayer(
            |b| b.find_nodes_in_range(property, min, max, min_inclusive, max_inclusive),
            |n| {
                (n.properties.get(&PropertyKey::new(property))).is_some_and(|v| {
                    crate::store::valeur_entre(v, min, max, min_inclusive, max_inclusive)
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

fn satisfait(noeud: &Node, conditions: &[(&str, Value)]) -> bool {
    conditions.iter().all(|(cle, attendue)| {
        (noeud.properties.get(&PropertyKey::new(*cle)))
            .is_some_and(|v| crate::store::valeurs_egales_gql(v, attendue))
    })
}

impl GraphStore for VueValidee {
    fn get_node(&self, id: NodeId) -> Option<Node> {
        self.lire(|b| GraphStore::get_node(b, id), |v| v.get_node(id))
    }

    fn get_edge(&self, id: EdgeId) -> Option<Edge> {
        self.lire(|b| GraphStore::get_edge(b, id), |v| v.get_edge(id))
    }

    fn get_node_versioned(
        &self,
        id: NodeId,
        epoch: EpochId,
        transaction_id: TransactionId,
    ) -> Option<Node> {
        self.lire(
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
            |b| GraphStore::get_edge_versioned(b, id, epoch, transaction_id),
            |v| v.get_edge_versioned(id, epoch, transaction_id),
        )
    }

    fn get_node_at_epoch(&self, id: NodeId, epoch: EpochId) -> Option<Node> {
        self.lire(
            |b| GraphStore::get_node_at_epoch(b, id, epoch),
            |v| v.get_node_at_epoch(id, epoch),
        )
    }

    fn get_edge_at_epoch(&self, id: EdgeId, epoch: EpochId) -> Option<Edge> {
        self.lire(
            |b| GraphStore::get_edge_at_epoch(b, id, epoch),
            |v| v.get_edge_at_epoch(id, epoch),
        )
    }

    fn get_node_property(&self, id: NodeId, key: &PropertyKey) -> Option<Value> {
        self.lire(
            |b| GraphStore::get_node_property(b, id, key),
            |v| v.get_node_property(id, key),
        )
    }

    fn get_edge_property(&self, id: EdgeId, key: &PropertyKey) -> Option<Value> {
        self.lire(
            |b| GraphStore::get_edge_property(b, id, key),
            |v| v.get_edge_property(id, key),
        )
    }

    fn get_node_property_batch(&self, ids: &[NodeId], key: &PropertyKey) -> Vec<Option<Value>> {
        self.lire(
            |b| GraphStore::get_node_property_batch(b, ids, key),
            |v| v.get_node_property_batch(ids, key),
        )
    }

    fn get_node_property_at_epoch(
        &self,
        id: NodeId,
        key: &PropertyKey,
        epoch: EpochId,
    ) -> Option<Value> {
        self.lire(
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
        self.lire(
            |b| GraphStore::get_node_property_batch_at_epoch(b, ids, key, epoch),
            |v| v.get_node_property_batch_at_epoch(ids, key, epoch),
        )
    }

    fn get_node_property_batch_versioned(
        &self,
        ids: &[NodeId],
        key: &PropertyKey,
        epoch: EpochId,
        transaction_id: TransactionId,
    ) -> Vec<Option<Value>> {
        self.lire(
            |b| GraphStore::get_node_property_batch_versioned(b, ids, key, epoch, transaction_id),
            |v| v.get_node_property_batch_versioned(ids, key, epoch, transaction_id),
        )
    }

    fn get_nodes_properties_batch(&self, ids: &[NodeId]) -> Vec<FxHashMap<PropertyKey, Value>> {
        self.lire(
            |b| GraphStore::get_nodes_properties_batch(b, ids),
            |v| v.get_nodes_properties_batch(ids),
        )
    }

    fn get_nodes_properties_selective_batch(
        &self,
        ids: &[NodeId],
        keys: &[PropertyKey],
    ) -> Vec<FxHashMap<PropertyKey, Value>> {
        self.lire(
            |b| GraphStore::get_nodes_properties_selective_batch(b, ids, keys),
            |v| v.get_nodes_properties_selective_batch(ids, keys),
        )
    }

    fn get_edges_properties_selective_batch(
        &self,
        ids: &[EdgeId],
        keys: &[PropertyKey],
    ) -> Vec<FxHashMap<PropertyKey, Value>> {
        self.lire(
            |b| GraphStore::get_edges_properties_selective_batch(b, ids, keys),
            |v| v.get_edges_properties_selective_batch(ids, keys),
        )
    }

    fn neighbors(&self, node: NodeId, direction: Direction) -> Vec<NodeId> {
        self.lire(
            |b| GraphStore::neighbors(b, node, direction),
            |v| v.neighbors(node, direction),
        )
    }

    fn edges_from(&self, node: NodeId, direction: Direction) -> Vec<(NodeId, EdgeId)> {
        self.lire(
            |b| GraphStore::edges_from(b, node, direction),
            |v| v.edges_from(node, direction),
        )
    }

    fn out_degree(&self, node: NodeId) -> usize {
        self.lire(|b| GraphStore::out_degree(b, node), |v| v.out_degree(node))
    }

    fn in_degree(&self, node: NodeId) -> usize {
        self.lire(|b| GraphStore::in_degree(b, node), |v| v.in_degree(node))
    }

    fn out_degree_by_type(&self, node: NodeId, edge_type: Option<&str>) -> usize {
        self.lire(
            |b| GraphStore::out_degree_by_type(b, node, edge_type),
            |v| v.out_degree_by_type(node, edge_type),
        )
    }

    fn in_degree_by_type(&self, node: NodeId, edge_type: Option<&str>) -> usize {
        self.lire(
            |b| GraphStore::in_degree_by_type(b, node, edge_type),
            |v| v.in_degree_by_type(node, edge_type),
        )
    }

    fn supports_typed_degree(&self) -> bool {
        GraphStore::supports_typed_degree(&*self.base)
    }

    fn typed_degree_reliable(&self, edge_type: &str) -> bool {
        self.lire(
            |b| GraphStore::typed_degree_reliable(b, edge_type),
            |v| v.typed_degree_reliable(edge_type),
        )
    }

    fn edge_target_labels(&self, edge_type: &str) -> std::collections::HashSet<String> {
        self.lire(
            |b| GraphStore::edge_target_labels(b, edge_type),
            |v| v.edge_target_labels(edge_type),
        )
    }

    fn edge_source_labels(&self, edge_type: &str) -> std::collections::HashSet<String> {
        self.lire(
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
        self.lire(|b| GraphStore::node_ids(b), |v| v.node_ids())
    }

    fn all_node_ids(&self) -> Vec<NodeId> {
        self.lire(|b| GraphStore::all_node_ids(b), |v| v.all_node_ids())
    }

    fn node_ids_capped(&self, max: usize) -> Vec<NodeId> {
        self.lire(
            |b| GraphStore::node_ids_capped(b, max),
            |v| v.node_ids_capped(max),
        )
    }

    fn scan_visibility_is_trivial(&self) -> bool {
        self.lire(
            |b| GraphStore::scan_visibility_is_trivial(b),
            |v| v.scan_visibility_is_trivial(),
        )
    }

    fn nodes_by_label(&self, label: &str) -> Vec<NodeId> {
        self.lire(
            |b| GraphStore::nodes_by_label(b, label),
            |v| v.nodes_by_label(label),
        )
    }

    fn nodes_by_label_capped(&self, label: &str, max: usize) -> Vec<NodeId> {
        self.lire(
            |b| GraphStore::nodes_by_label_capped(b, label, max),
            |v| v.nodes_by_label_capped(label, max),
        )
    }

    fn node_count(&self) -> usize {
        self.lire(|b| GraphStore::node_count(b), |v| v.node_count())
    }

    fn node_count_by_label(&self, label: &str) -> usize {
        self.lire(
            |b| GraphStore::node_count_by_label(b, label),
            |v| v.node_count_by_label(label),
        )
    }

    fn edge_count(&self) -> usize {
        self.lire(|b| GraphStore::edge_count(b), |v| v.edge_count())
    }

    fn edge_type(&self, id: EdgeId) -> Option<ArcStr> {
        self.lire(|b| GraphStore::edge_type(b, id), |v| v.edge_type(id))
    }

    fn edge_type_versioned(
        &self,
        id: EdgeId,
        epoch: EpochId,
        transaction_id: TransactionId,
    ) -> Option<ArcStr> {
        self.lire(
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
            |b| GraphStore::get_node_labels(b, id),
            |v| v.get_node_labels(id),
        )
    }

    fn node_has_label(&self, id: NodeId, label: &str) -> Option<bool> {
        self.lire(
            |b| GraphStore::node_has_label(b, id, label),
            |v| v.node_has_label(id, label),
        )
    }

    fn node_has_any_label(&self, id: NodeId, labels: &[&str]) -> Option<bool> {
        self.lire(
            |b| GraphStore::node_has_any_label(b, id, labels),
            |v| v.node_has_any_label(id, labels),
        )
    }

    fn find_nodes_by_property(&self, property: &str, value: &Value) -> Vec<NodeId> {
        self.lire(
            |b| GraphStore::find_nodes_by_property(b, property, value),
            |v| v.find_nodes_by_property(property, value),
        )
    }

    fn find_nodes_by_properties(&self, conditions: &[(&str, Value)]) -> Vec<NodeId> {
        self.lire(
            |b| GraphStore::find_nodes_by_properties(b, conditions),
            |v| v.find_nodes_by_properties(conditions),
        )
    }

    fn find_nodes_by_properties_for_label(
        &self,
        label: &str,
        conditions: &[(&str, Value)],
    ) -> Vec<NodeId> {
        self.lire(
            |b| GraphStore::find_nodes_by_properties_for_label(b, label, conditions),
            |v| v.find_nodes_by_properties_for_label(label, conditions),
        )
    }

    fn find_nodes_with_property(&self, property: &str) -> Option<Vec<NodeId>> {
        self.lire(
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
        self.lire(
            |b| GraphStore::verdicts_texte_batch(b, ids, key, predicats),
            |v| v.verdicts_texte_batch(ids, key, predicats),
        )
    }

    fn peut_indexer_propriete(&self, propriete: &str) -> bool {
        GraphStore::peut_indexer_propriete(&*self.base, propriete)
    }

    fn combien_par_index(&self, property: &str, value: &Value) -> Option<u64> {
        self.lire(
            |b| GraphStore::combien_par_index(b, property, value),
            |v| v.combien_par_index(property, value),
        )
    }

    fn noeuds_par_predicat_texte(
        &self,
        key: &PropertyKey,
        predicat: &PredicatTexte<'_>,
    ) -> Option<Vec<NodeId>> {
        self.lire(
            |b| GraphStore::noeuds_par_predicat_texte(b, key, predicat),
            |v| v.noeuds_par_predicat_texte(key, predicat),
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
        self.lire(
            |b| {
                GraphStore::find_nodes_in_range(b, property, min, max, min_inclusive, max_inclusive)
            },
            |v| v.find_nodes_in_range(property, min, max, min_inclusive, max_inclusive),
        )
    }

    fn find_nodes_by_property_contains(&self, property: &str, needle: &str) -> Option<Vec<NodeId>> {
        self.lire(
            |b| GraphStore::find_nodes_by_property_contains(b, property, needle),
            |v| v.find_nodes_by_property_contains(property, needle),
        )
    }

    fn min_par_index(&self, property: &str) -> Option<Value> {
        self.lire(
            |b| GraphStore::min_par_index(b, property),
            |v| v.min_par_index(property),
        )
    }

    fn max_par_index(&self, property: &str) -> Option<Value> {
        self.lire(
            |b| GraphStore::max_par_index(b, property),
            |v| v.max_par_index(property),
        )
    }

    fn premiers_k_ordonnes(&self, property: &str, k: usize) -> Option<Vec<NodeId>> {
        self.lire(
            |b| GraphStore::premiers_k_ordonnes(b, property, k),
            |v| v.premiers_k_ordonnes(property, k),
        )
    }

    fn derniers_k_ordonnes(&self, property: &str, k: usize) -> Option<Vec<NodeId>> {
        self.lire(
            |b| GraphStore::derniers_k_ordonnes(b, property, k),
            |v| v.derniers_k_ordonnes(property, k),
        )
    }

    fn nb_valeurs_ordonnees(&self, property: &str) -> Option<usize> {
        self.lire(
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
        self.lire(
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
        self.lire(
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
        self.lire(
            |b| GraphStore::edge_counts_by_type(b),
            |v| v.edge_counts_by_type(),
        )
    }

    fn edge_count_by_type(&self, edge_type: &str) -> Option<usize> {
        self.lire(
            |b| GraphStore::edge_count_by_type(b, edge_type),
            |v| v.edge_count_by_type(edge_type),
        )
    }

    fn walked_edge_counts_by_type(&self) -> Option<std::collections::HashMap<String, usize>> {
        self.lire(
            |b| GraphStore::walked_edge_counts_by_type(b),
            |v| v.walked_edge_counts_by_type(),
        )
    }

    fn node_counts_by_first_label(&self) -> Option<Vec<(Option<String>, usize)>> {
        self.lire(
            |b| GraphStore::node_counts_by_first_label(b),
            |v| v.node_counts_by_first_label(),
        )
    }

    fn nb_types_distincts(&self) -> Option<usize> {
        self.lire(
            |b| GraphStore::nb_types_distincts(b),
            |v| v.nb_types_distincts(),
        )
    }

    fn nb_premiers_labels_distincts(&self) -> Option<usize> {
        self.lire(
            |b| GraphStore::nb_premiers_labels_distincts(b),
            |v| v.nb_premiers_labels_distincts(),
        )
    }

    fn has_pending_writes(&self) -> bool {
        GraphStore::has_pending_writes(&*self.base)
    }

    fn index_ord_valeur_couvre_courant(&self) -> bool {
        self.lire(
            |b| GraphStore::index_ord_valeur_couvre_courant(b),
            |v| v.index_ord_valeur_couvre_courant(),
        )
    }

    fn is_node_visible_at_epoch(&self, id: NodeId, epoch: EpochId) -> bool {
        self.lire(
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
            |b| GraphStore::is_node_visible_versioned(b, id, epoch, transaction_id),
            |v| v.is_node_visible_versioned(id, epoch, transaction_id),
        )
    }

    fn is_edge_visible_at_epoch(&self, id: EdgeId, epoch: EpochId) -> bool {
        self.lire(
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
            |b| GraphStore::is_edge_visible_versioned(b, id, epoch, transaction_id),
            |v| v.is_edge_visible_versioned(id, epoch, transaction_id),
        )
    }

    fn filter_visible_node_ids(&self, ids: &[NodeId], epoch: EpochId) -> Vec<NodeId> {
        self.lire(
            |b| GraphStore::filter_visible_node_ids(b, ids, epoch),
            |v| v.filter_visible_node_ids(ids, epoch),
        )
    }

    fn filter_visible_node_ids_versioned(
        &self,
        ids: &[NodeId],
        epoch: EpochId,
        transaction_id: TransactionId,
    ) -> Vec<NodeId> {
        self.lire(
            |b| GraphStore::filter_visible_node_ids_versioned(b, ids, epoch, transaction_id),
            |v| v.filter_visible_node_ids_versioned(ids, epoch, transaction_id),
        )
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
    fn merge_guard(&self) -> Option<std::sync::Arc<std::sync::Mutex<()>>> {
        GraphStoreMut::merge_guard(&*self.base)
    }

    fn attente_d_autrui(&self) -> Option<&dyn GraphStore> {
        (self.base.attentes())
            .etrangeres(self.lecteur.load(Ordering::Acquire))
            .then_some(&*self.base as &dyn GraphStore)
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
