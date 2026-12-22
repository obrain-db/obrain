//! Plus courts chemins entre deux nœuds de chaque ligne.
//!
//! La recherche part des deux bouts, niveau par niveau, et s'arrête au premier nœud que les
//! deux côtés atteignent. Une ligne sans chemin ne ressort pas : c'est un `MATCH`. Le NULL
//! d'un `OPTIONAL MATCH` vient de sa jointure externe.

use super::variable_length_expand::{Vue, relations_visibles};
use super::{Operator, OperatorError, OperatorResult};
use crate::execution::chunk::DataChunkBuilder;
use crate::graph::Direction;
use crate::graph::GraphStore;
use hashbrown::hash_map::Entry;
use obrain_common::types::{EdgeId, EpochId, LogicalType, NodeId, TransactionId, Value};
use obrain_common::utils::cancel::Vigie;
use obrain_common::utils::hash::FxHashMap;
use std::sync::Arc;

/// Operator that finds shortest paths between source and target nodes.
///
/// For each input row, it outputs the row once per path, with four more columns: the
/// length, the nodes, the edges, and the path itself (like a named variable-length pattern).
/// A row without a path is dropped.
pub struct ShortestPathOperator {
    /// The graph store.
    store: Arc<dyn GraphStore>,
    /// Input operator providing source/target node pairs.
    input: Box<dyn Operator>,
    /// Column index of the source node.
    source_column: usize,
    /// Column index of the target node.
    target_column: usize,
    /// Edge type filter (empty means all types).
    edge_types: Vec<String>,
    /// Direction of edge traversal.
    direction: Direction,
    /// Whether to find all shortest paths (vs. just one).
    all_paths: bool,
    /// Longueur minimale : 0 accepte le chemin vide, d'un nœud à lui-même.
    min_hops: u32,
    /// Longueur maximale (`None` : pas de borne).
    max_hops: Option<u32>,
    /// Ce que la requête voit du store.
    vue: Vue,
}

/// Un chemin : ses nœuds, et la relation entre chacun et le suivant.
#[derive(Clone)]
struct Chemin {
    noeuds: Vec<NodeId>,
    aretes: Vec<EdgeId>,
}

impl Chemin {
    fn vide(noeud: NodeId) -> Self {
        Self {
            noeuds: vec![noeud],
            aretes: Vec::new(),
        }
    }

    fn prolonge(mut self, saut: Saut) -> Self {
        self.noeuds.push(saut.avant);
        self.aretes.push(saut.arete);
        self
    }
}

/// Le dernier saut d'un plus court chemin vers un nœud.
#[derive(Clone, Copy)]
struct Saut {
    avant: NodeId,
    arete: EdgeId,
    /// Un autre dernier saut, vers le même nœud, d'un chemin de même longueur.
    autre: Option<usize>,
}

/// Un côté de la recherche : les nœuds atteints depuis un des deux bouts.
struct Cote {
    direction: Direction,
    /// Les nœuds atteints au dernier niveau.
    bord: Vec<NodeId>,
    profondeur: u32,
    /// Pour chaque nœud atteint, sa profondeur et le rang de son dernier saut (aucun pour le
    /// bout lui-même).
    atteints: FxHashMap<NodeId, (u32, Option<usize>)>,
    sauts: Vec<Saut>,
}

impl Cote {
    fn depuis(bout: NodeId, direction: Direction) -> Self {
        Self {
            direction,
            bord: vec![bout],
            profondeur: 0,
            atteints: FxHashMap::from_iter([(bout, (0, None))]),
            sauts: Vec::new(),
        }
    }

    /// Les plus courts chemins de `noeud`, atteint, jusqu'au bout de ce côté.
    fn moities(&self, noeud: NodeId) -> Vec<Chemin> {
        let mut moities = vec![Chemin::vide(noeud)];
        for _ in 0..self.atteints[&noeud].0 {
            let mut plus_longues = Vec::with_capacity(moities.len());
            for moitie in moities {
                let dernier = moitie.noeuds[moitie.noeuds.len() - 1];
                let mut rang = self.atteints[&dernier].1;
                while let Some(saut) = rang.map(|rang| self.sauts[rang]) {
                    rang = saut.autre;
                    if rang.is_none() {
                        plus_longues.push(moitie.prolonge(saut));
                        break;
                    }
                    plus_longues.push(moitie.clone().prolonge(saut));
                }
            }
            moities = plus_longues;
        }
        moities
    }
}

impl ShortestPathOperator {
    /// Creates a new shortest path operator. By default, one path of at least one edge.
    pub fn new(
        store: Arc<dyn GraphStore>,
        input: Box<dyn Operator>,
        source_column: usize,
        target_column: usize,
        edge_types: Vec<String>,
        direction: Direction,
    ) -> Self {
        Self {
            store,
            input,
            source_column,
            target_column,
            edge_types,
            direction,
            all_paths: false,
            min_hops: 1,
            max_hops: None,
            vue: Vue::default(),
        }
    }

    /// Sets whether to find all shortest paths.
    #[must_use]
    pub fn with_all_paths(mut self, all_paths: bool) -> Self {
        self.all_paths = all_paths;
        self
    }

    /// Les bornes de longueur du motif. `min_hops` vaut 0 ou 1 : le plus court chemin d'au
    /// moins deux relations n'est pas un plus court chemin.
    #[must_use]
    pub fn with_hops(mut self, min_hops: u32, max_hops: Option<u32>) -> Self {
        self.min_hops = min_hops;
        self.max_hops = max_hops;
        self
    }

    /// Sets the transaction context for MVCC visibility.
    #[must_use]
    pub fn with_transaction_context(
        mut self,
        epoch: EpochId,
        transaction_id: Option<TransactionId>,
    ) -> Self {
        self.vue.epoque = Some(epoch);
        self.vue.transaction = transaction_id;
        self
    }

    /// Marks this operator as read-only, enabling the unversioned visibility checks.
    #[must_use]
    pub fn with_read_only(mut self, read_only: bool) -> Self {
        self.vue.lecture_seule = read_only;
        self
    }

    /// Le plus court chemin de `source` à `cible`, tous s'il faut les donner tous, aucun
    /// s'il n'y en a pas dans les bornes.
    fn chercher(&self, source: NodeId, cible: NodeId) -> Result<Vec<Chemin>, OperatorError> {
        if source == cible {
            let vide = (self.min_hops == 0).then(|| Chemin::vide(source));
            return Ok(vide.into_iter().collect());
        }
        let max = self.max_hops.unwrap_or(u32::MAX);
        let a_rebours = self.store.has_backward_adjacency();
        let mut devant = Cote::depuis(source, self.direction);
        let mut derriere = Cote::depuis(cible, self.direction.reverse());
        let mut vigie = Vigie::avec_intervalle(256);
        // Aucun nœud n'est atteint des deux côtés : tout chemin est plus long que la somme
        // des deux profondeurs.
        while devant.profondeur.saturating_add(derriere.profondeur) < max {
            let (cote, autre) = if !a_rebours || devant.bord.len() <= derriere.bord.len() {
                (&mut devant, &derriere)
            } else {
                (&mut derriere, &devant)
            };
            // Ce côté a tout atteint, sans l'autre bout.
            if cote.bord.is_empty() {
                break;
            }
            let rencontres = self.avancer(cote, autre, &mut vigie)?;
            if !rencontres.is_empty() {
                return Ok(Self::joindre(&devant, &derriere, &rencontres));
            }
        }
        Ok(Vec::new())
    }

    /// Avance `cote` d'un niveau. Rend les nœuds qu'il atteint et que `autre` a atteints :
    /// les plus courts chemins passent par eux.
    fn avancer(
        &self,
        cote: &mut Cote,
        autre: &Cote,
        vigie: &mut Vigie,
    ) -> Result<Vec<NodeId>, OperatorError> {
        cote.profondeur += 1;
        let mut rencontres = Vec::new();
        for avant in std::mem::take(&mut cote.bord) {
            vigie.tick()?;
            let relations = relations_visibles(
                self.store.as_ref(),
                avant,
                cote.direction,
                &self.edge_types,
                &self.vue,
            );
            for (noeud, arete) in relations {
                let rang = cote.sauts.len();
                let precedent = match cote.atteints.entry(noeud) {
                    Entry::Vacant(place) => {
                        place.insert((cote.profondeur, Some(rang)));
                        cote.bord.push(noeud);
                        if autre.atteints.contains_key(&noeud) {
                            rencontres.push(noeud);
                        }
                        None
                    }
                    Entry::Occupied(mut place)
                        if self.all_paths && place.get().0 == cote.profondeur =>
                    {
                        place.insert((cote.profondeur, Some(rang))).1
                    }
                    Entry::Occupied(_) => continue,
                };
                cote.sauts.push(Saut {
                    avant,
                    arete,
                    autre: precedent,
                });
                if !self.all_paths && !rencontres.is_empty() {
                    return Ok(rencontres);
                }
            }
        }
        Ok(rencontres)
    }

    /// Les chemins de la source à la cible qui passent par un des nœuds de `rencontres`.
    fn joindre(devant: &Cote, derriere: &Cote, rencontres: &[NodeId]) -> Vec<Chemin> {
        let mut chemins = Vec::new();
        for &noeud in rencontres {
            let fins = derriere.moities(noeud);
            for debut in devant.moities(noeud) {
                chemins.extend(fins.iter().map(|fin| {
                    Chemin {
                        noeuds: (debut.noeuds.iter().rev())
                            .chain(&fin.noeuds[1..])
                            .copied()
                            .collect(),
                        aretes: (debut.aretes.iter().rev())
                            .chain(&fin.aretes)
                            .copied()
                            .collect(),
                    }
                }));
            }
        }
        chemins
    }
}

impl Operator for ShortestPathOperator {
    fn next(&mut self) -> OperatorResult {
        while let Some(input_chunk) = self.input.next()? {
            super::verifier_annulation()?;
            let num_input_cols = input_chunk.column_count();
            let mut output_schema: Vec<LogicalType> = (0..num_input_cols)
                .map(|i| {
                    input_chunk
                        .column(i)
                        .map_or(LogicalType::Any, |c| c.data_type().clone())
                })
                .collect();
            // Longueur, nœuds, relations, chemin.
            output_schema.extend([
                LogicalType::Int64,
                LogicalType::Any,
                LogicalType::Any,
                LogicalType::Any,
            ]);
            let mut builder =
                DataChunkBuilder::with_capacity(&output_schema, input_chunk.row_count());

            for row in input_chunk.selected_indices() {
                let noeud_de =
                    |colonne: usize| input_chunk.column(colonne).and_then(|c| c.get_node_id(row));
                let (Some(source), Some(cible)) =
                    (noeud_de(self.source_column), noeud_de(self.target_column))
                else {
                    continue;
                };
                for chemin in self.chercher(source, cible)? {
                    for col_idx in 0..num_input_cols {
                        if let Some(in_col) = input_chunk.column(col_idx)
                            && let Some(out_col) = builder.column_mut(col_idx)
                        {
                            if let Some(node_id) = in_col.get_node_id(row) {
                                out_col.push_node_id(node_id);
                            } else if let Some(edge_id) = in_col.get_edge_id(row) {
                                out_col.push_edge_id(edge_id);
                            } else {
                                out_col.push_value(in_col.get_value(row).unwrap_or(Value::Null));
                            }
                        }
                    }
                    let longueur = Value::Int64(chemin.aretes.len() as i64);
                    let nodes: Arc<[Value]> = (chemin.noeuds.iter())
                        .map(|n| Value::Int64(n.0 as i64))
                        .collect();
                    let edges: Arc<[Value]> = (chemin.aretes.iter())
                        .map(|a| Value::Int64(a.0 as i64))
                        .collect();
                    let du_chemin = [
                        longueur,
                        Value::List(Arc::clone(&nodes)),
                        Value::List(Arc::clone(&edges)),
                        Value::Path { nodes, edges },
                    ];
                    for (rang, valeur) in du_chemin.into_iter().enumerate() {
                        if let Some(out_col) = builder.column_mut(num_input_cols + rang) {
                            out_col.push_value(valeur);
                        }
                    }
                    builder.advance_row();
                }
            }

            let chunk = builder.finish();
            if chunk.row_count() > 0 {
                return Ok(Some(chunk));
            }
        }
        Ok(None)
    }

    fn reset(&mut self) {
        self.input.reset();
    }

    fn name(&self) -> &'static str {
        "ShortestPath"
    }
}

// NOTE (T17 W4.p4 closure, 2026-04-23): the in-crate `#[cfg(test)] mod tests`
// block that used to live here has been relocated to
// `crates/obrain-substrate/tests/operators_shortest_path.rs`. Rationale:
// post-T17 cutover, the canonical test fixture is `SubstrateStore::open_tempfile()`
// (the documented replacement for `LpgStore::new()`). A substrate-backed fixture
// cannot live inside `obrain-core` because `obrain-core` cannot take
// `obrain-substrate` as a dev-dependency — that produces a dev-dep cycle
// (Cargo emits two distinct compilation units of `obrain-core`, breaking
// `Arc<SubstrateStore> as Arc<dyn GraphStore>` trait resolution). Empirically
// recorded in gotcha `598dda40-a186-4be3-97f3-c75053af4e6e`; decision
// `0a84cf59-b7d7-4a60-9d62-aa00eec820a3` documents the class-2 structural path.
// The integration-test home in `obrain-substrate/tests/` is the same pattern
// used by `graph_store_parity.rs` and works because the forward direction
// (`obrain-substrate → obrain-core`) has no cycle.
