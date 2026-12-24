//! Variable-length expand operator for multi-hop path traversal.

use super::{Operator, OperatorError, OperatorResult, SessionContext};
use crate::execution::DataChunk;
use crate::execution::base_registry::{
    self, cle_reservee_arete, cle_reservee_noeud, external_edge_value, remote_edge_hydratee,
    remote_node_value, resolve_node_key,
};
use crate::graph::Direction;
use crate::graph::GraphStore;
use obrain_common::types::{
    EdgeId, EpochId, LogicalType, NodeId, PropertyKey, TransactionId, Value,
};
use std::cell::Cell;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

/// Noeud du parcours multi-bases (V4) : `(indice de base, id)`. L'indice 0
/// est TOUJOURS la base primaire ; les autres indexent le petit interneur
/// `bases` de l'operateur. En mono-base tout vit en base 0 et la clef se
/// comporte exactement comme l'ancien `NodeId` nu — la generalisation
/// evite la collision d'ids entre bases dans les modes TRAIL/SIMPLE/
/// ACYCLIC (deux NodeId(7) de deux bases sont deux noeuds distincts).
#[derive(Clone, Copy, PartialEq, Eq)]
struct NoeudM {
    base: u16,
    id: NodeId,
}

/// Arete du parcours multi-bases : `(base SOURCE de l'arete, id)`. Les
/// aretes externes gardent leur bit haut — unique dans leur base source.
#[derive(Clone, Copy, PartialEq, Eq)]
struct AreteM {
    base: u16,
    id: EdgeId,
}

/// Ce qu'une requête voit du store : son époque, sa transaction. Sans époque, tout.
#[derive(Default)]
pub(super) struct Vue {
    pub(super) epoque: Option<EpochId>,
    pub(super) transaction: Option<TransactionId>,
    /// La transaction n'écrit pas : l'époque suffit.
    pub(super) lecture_seule: bool,
}

/// Les relations de `noeud` que la requête voit, d'un des types demandés (`types` vide : de
/// tous), avec le nœud à leur autre bout.
pub(super) fn relations_visibles(
    store: &dyn GraphStore,
    noeud: NodeId,
    direction: Direction,
    types: &[String],
    vue: &Vue,
) -> Vec<(NodeId, EdgeId)> {
    let bon_type = |arete: EdgeId| {
        types.is_empty()
            || store.edge_type(arete).is_some_and(|type_lu| {
                (types.iter()).any(|t| type_lu.as_str().eq_ignore_ascii_case(t.as_str()))
            })
    };
    let visible = |voisin: NodeId, arete: EdgeId| match (vue.epoque, vue.transaction) {
        (None, _) => true,
        (Some(epoque), Some(tx)) if !vue.lecture_seule => {
            store.is_edge_visible_versioned(arete, epoque, tx)
                && store.is_node_visible_versioned(voisin, epoque, tx)
        }
        (Some(epoque), _) => {
            store.is_edge_visible_at_epoch(arete, epoque)
                && store.is_node_visible_at_epoch(voisin, epoque)
        }
    };
    (store.edges_from(noeud, direction).into_iter())
        .filter(|&(voisin, arete)| bon_type(arete) && visible(voisin, arete))
        .collect()
}

/// Path traversal mode controlling which paths are allowed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PathMode {
    /// Allows repeated nodes and edges (default).
    #[default]
    Walk,
    /// No repeated edges in a path.
    Trail,
    /// No repeated nodes except the start and end may be equal.
    Simple,
    /// No repeated nodes at all.
    Acyclic,
}

/// An expand operator that handles variable-length path patterns like `*1..3`.
///
/// For each input row containing a source node, this operator produces
/// output rows for each neighbor reachable within the hop range.
#[allow(clippy::struct_excessive_bools)]
pub struct VariableLengthExpandOperator {
    /// The store to traverse.
    store: Arc<dyn GraphStore>,
    /// Input operator providing source nodes.
    input: Box<dyn Operator>,
    /// Index of the source node column in input.
    source_column: usize,
    /// Direction of edge traversal.
    direction: Direction,
    /// Edge type filter (empty = match all types, multiple = match any).
    edge_types: Vec<String>,
    /// Minimum number of hops.
    min_hops: u32,
    /// Maximum number of hops (`u32::MAX` : the pattern gives none).
    max_hops: u32,
    /// Combien de chemins une ligne d'entrée peut énumérer : voir `with_path_limit`.
    path_limit: Option<usize>,
    /// Chunk capacity.
    chunk_capacity: usize,
    /// Transaction ID for MVCC visibility.
    transaction_id: Option<TransactionId>,
    /// Epoch for version visibility.
    viewing_epoch: Option<EpochId>,
    /// When true, skip versioned MVCC lookups (fast path for read-only queries).
    read_only: bool,
    /// (obrain#189) La colonne « arete » porte la LISTE des aretes du chemin
    /// (`Value::List` d'identifiants) au lieu de la seule derniere arete.
    /// C'est ce que lie une variable d'arete de longueur variable
    /// (`-[rs:T*1..3]->`) : `all(x IN rs WHERE …)`, `size(rs)`, `RETURN rs`.
    /// Sans ce drapeau, le filtre d'unicite entre relation simple et
    /// longueur variable recevait un EdgeId et eliminait toutes les lignes.
    output_edge_list: bool,
    /// Voir [`Self::with_backwards`].
    backwards: bool,
    /// Contexte de session — registre multi-store (aretes inter-bases V2).
    session_context: SessionContext,
    /// (V4) Bases internees du parcours : indice 0 = primaire. VIDE tant
    /// qu'aucun franchissement n'a lieu — une session mono-base n'y touche
    /// jamais (zero cout). Mutex jamais contendu (operateur
    /// mono-thread) : le trait Operator exige Sync.
    bases: parking_lot::Mutex<Vec<(String, Arc<dyn GraphStore>)>>,
    /// Materialized input rows.
    input_rows: Option<Vec<InputRow>>,
    /// Next input row to expand.
    current_input_idx: usize,
    /// L'énumération en cours, interrompue à la fin d'un lot.
    parcours: Option<Parcours>,
    /// Output buffer for pending results.
    output_buffer: VecDeque<OutputRow>,
    /// Whether the operator is exhausted.
    exhausted: bool,
    /// Whether to output path length as an additional column.
    output_path_length: bool,
    /// Whether to output full path detail (node list and edge list).
    output_path_detail: bool,
    /// Path traversal mode (WALK, TRAIL, SIMPLE, ACYCLIC).
    path_mode: PathMode,
    /// (obrain#189) Colonne d'entree qui porte la CIBLE exacte du motif
    /// (`...-[*0..2]->(target)` avec `target` deja lie). Quand elle est
    /// posee, l'expansion est guidee par la cible : voir `with_target_column`.
    target_column: Option<usize>,
    /// (obrain#189) Colonne portant le chemin deja parcouru (`Value::Path`)
    /// par les expansions precedentes du meme motif nomme : voir
    /// `with_path_prefix`.
    path_prefix_column: Option<usize>,
    /// See [`Self::with_path_suffix`].
    path_suffix_column: Option<usize>,
    /// Distances (en sauts, sens inverse) de chaque noeud a une cible, par
    /// cible distincte. Calculees paresseusement, bornees par `max_hops`.
    reach_cache: HashMap<NodeId, Arc<HashMap<NodeId, u32>>>,
    /// (obrain#189) Chemins deja enumeres, par `(base, source, cible guide)`.
    /// L'expansion d'une ligne ne depend QUE de la source et de la cible :
    /// quand plusieurs lignes d'entree partagent la meme source (des milliers
    /// de notes liees au meme noeud), la BFS n'est faite qu'une fois et les
    /// lignes suivantes copient le resultat avec leur propre `input_idx`.
    chemins_par_source: HashMap<(u16, NodeId, Option<NodeId>), Vec<OutputRow>>,
    /// Nombre de lignes retenues dans `chemins_par_source` (borne la memoire).
    lignes_en_cache: usize,
}

/// Plafond de lignes de chemins gardees pour les sources deja parcourues.
const LIGNES_CACHE_MAX: usize = 500_000;

/// Clé d'identité (base, id) d'un élément de chemin déjà émis en `Value` :
/// primaire = `Int64` (base vide), distant = `Map` avec `_base` et `_id`.
/// `None` pour une valeur sans identité (ex. `Null`, absent) : non comparée.
fn cle_valeur(valeur: &Value) -> Option<(String, u64)> {
    match valeur {
        Value::Int64(i) => Some((String::new(), *i as u64)),
        Value::Map(map) => {
            let slug = match map.get(&PropertyKey::new(base_registry::BASE_KEY)) {
                Some(Value::String(s)) => s.to_string(),
                _ => return None,
            };
            match map.get(&PropertyKey::new("_id")) {
                Some(Value::Int64(i)) => Some((slug, *i as u64)),
                _ => None,
            }
        }
        _ => None,
    }
}

thread_local! {
    /// (obrain#189) Nombre de chemins ENUMERES (emis par l'expansion avant
    /// tout filtre aval), sur ce thread. Observabilite des tests : c'est la
    /// quantite que le guidage par la cible doit faire tomber.
    static CHEMINS_ENUMERES: Cell<u64> = const { Cell::new(0) };
}

/// Chemins enumeres par les expansions de longueur variable de CE thread
/// depuis sa creation (compteur monotone ; comparer deux lectures).
pub fn chemins_enumeres() -> u64 {
    CHEMINS_ENUMERES.with(Cell::get)
}

/// A materialized input row.
struct InputRow {
    /// All column values from the input.
    columns: Vec<ColumnValue>,
    /// The source node for expansion (base 0 = primaire).
    source_node: NoeudM,
}

/// A column value that can be node ID, edge ID, or generic value.
#[derive(Clone)]
enum ColumnValue {
    NodeId(NodeId),
    EdgeId(EdgeId),
    Value(obrain_common::types::Value),
}

/// A ready output row.
#[derive(Clone)]
struct OutputRow {
    /// Index into input_rows for the source row.
    input_idx: usize,
    /// The final edge in the path. `None` for a zero-length path (`*0..n`) :
    /// the target is the source itself and no edge was taken.
    edge_id: Option<AreteM>,
    /// The target node.
    target_id: NoeudM,
    /// The path length (number of edges/hops).
    path_length: u32,
    /// All nodes along the path (source through target), populated when
    /// tracking. Identites (base, id) conservees : la sortie les convertit en
    /// Value (primaire = Int64, distant = Map hydratee).
    path_nodes: Option<Vec<NoeudM>>,
    /// All edges along the path, populated when tracking.
    path_edges: Option<Vec<AreteM>>,
}

/// Un chemin depuis la source, donné par son dernier nœud et par le segment d'avant.
///
/// Les chemins d'un parcours partagent leurs débuts : en prolonger un coûte un segment. On
/// ne les recopie que pour les rendre.
#[derive(Clone, Copy)]
struct Segment {
    noeud: NoeudM,
    /// La relation qui y mène. `None` : la source.
    arete: Option<AreteM>,
    /// Le rang du segment d'avant dans `Parcours::segments`.
    avant: usize,
    longueur: u32,
}

/// L'énumération en largeur des chemins d'une ligne d'entrée. Elle s'interrompt quand un lot
/// est plein, et reprend : un `LIMIT` en aval l'arrête.
struct Parcours {
    input_idx: usize,
    source: NoeudM,
    /// La cible exacte, et la distance de chaque nœud jusqu'à elle.
    guide: Option<(NodeId, Arc<HashMap<NodeId, u32>>)>,
    /// Les chemins énumérés, du plus court au plus long. Ceux d'avant `suivant` sont visités.
    segments: Vec<Segment>,
    suivant: usize,
    /// Combien de segments ont été oubliés, faute de servir encore.
    oublies: usize,
    /// Ce que ce parcours a rendu, tant qu'on le garde pour une autre ligne de même source.
    memoire: Option<Vec<OutputRow>>,
}

impl Parcours {
    /// Peut-on encore atteindre la cible depuis `noeud`, atteint en `longueur` sauts ?
    fn peut_atteindre(&self, noeud: NoeudM, longueur: u32, max: u32) -> bool {
        self.guide.as_ref().is_none_or(|(_, distances)| {
            (distances.get(&noeud.id)).is_some_and(|d| longueur.saturating_add(*d) <= max)
        })
    }

    fn est_cible(&self, noeud: NoeudM) -> bool {
        (self.guide.as_ref()).is_none_or(|(cible, _)| noeud.id == *cible)
    }

    /// Les segments du chemin qui finit au rang `rang`, du dernier à la source.
    fn chemin(&self, rang: usize) -> impl Iterator<Item = Segment> {
        std::iter::successors(Some(self.segments[rang]), |segment| {
            (segment.longueur > 0).then(|| self.segments[segment.avant])
        })
    }

    fn noeuds(&self, rang: usize) -> Vec<NoeudM> {
        let mut noeuds: Vec<NoeudM> = self.chemin(rang).map(|segment| segment.noeud).collect();
        noeuds.reverse();
        noeuds
    }

    fn aretes(&self, rang: usize) -> Vec<AreteM> {
        let mut aretes: Vec<AreteM> = (self.chemin(rang))
            .filter_map(|segment| segment.arete)
            .collect();
        aretes.reverse();
        aretes
    }

    /// Oublie les segments visités. Aucun chemin à venir ne doit en dépendre.
    fn oublier_les_visites(&mut self) {
        // Pas à chaque pas : retirer le début d'un `Vec` déplace tout le reste.
        if self.suivant > 1024 && self.suivant * 2 > self.segments.len() {
            self.segments.drain(..self.suivant);
            self.oublies += self.suivant;
            self.suivant = 0;
        }
    }
}

impl VariableLengthExpandOperator {
    /// Creates a new variable-length expand operator.
    pub fn new(
        store: Arc<dyn GraphStore>,
        input: Box<dyn Operator>,
        source_column: usize,
        direction: Direction,
        edge_types: Vec<String>,
        min_hops: u32,
        max_hops: u32,
    ) -> Self {
        Self {
            store,
            input,
            source_column,
            direction,
            edge_types,
            min_hops,
            max_hops: max_hops.max(min_hops), // Ensure max >= min
            path_limit: None,
            chunk_capacity: 2048,
            transaction_id: None,
            viewing_epoch: None,
            read_only: false,
            output_edge_list: false,
            backwards: false,
            session_context: SessionContext::default(),
            bases: parking_lot::Mutex::new(Vec::new()),
            input_rows: None,
            current_input_idx: 0,
            parcours: None,
            output_buffer: VecDeque::new(),
            exhausted: false,
            output_path_length: false,
            output_path_detail: false,
            path_mode: PathMode::Walk,
            target_column: None,
            path_prefix_column: None,
            path_suffix_column: None,
            reach_cache: HashMap::new(),
            chemins_par_source: HashMap::new(),
            lignes_en_cache: 0,
        }
    }

    /// (obrain#189) Guide l'expansion par la cible exacte portee par la
    /// colonne `column` de l'entree.
    ///
    /// Le motif `(a)-[*0..k]->(t)` avec `t` deja lie ne garde que les chemins
    /// qui FINISSENT sur `t`. Enumerer tous les chemins de `a` avant de
    /// filtrer coute la taille du `k`-voisinage de CHAQUE source (exponentiel
    /// en `k`, sans borne memoire). On calcule donc une fois par cible
    /// l'ensemble des noeuds qui l'atteignent en au plus `max_hops` sauts
    /// (BFS en sens inverse), et l'on n'avance que vers un noeud pour lequel
    /// `profondeur + distance <= max_hops`. L'ensemble des chemins emis est
    /// exactement celui des chemins qui finissent sur la cible : le filtre
    /// d'egalite en aval reste correct et devient une no-op.
    ///
    /// Sans effet sur un motif sans direction, ni avec un registre multi-bases.
    #[must_use]
    pub fn with_target_column(mut self, column: usize) -> Self {
        self.target_column = Some(column);
        self
    }

    /// (obrain#189) Colonne d'entree qui porte le CHEMIN DEJA PARCOURU
    /// (`Value::Path`) par les expansions precedentes d'un meme motif nomme :
    /// `MATCH p = (n)-[:A]->(s)-[:B*0..k]->(t)` enchaine deux expansions. La
    /// sortie de la seconde est alors `prefixe ++ segment` (noeuds sans le
    /// premier, aretes concatenees, longueur additionnee), au lieu du seul
    /// segment : sans cela `length(p)`, `nodes(p)` et `relationships(p)`
    /// ignoraient tout ce qui precede le `*`.
    ///
    /// Le prefixe est applique a l'emission de chaque ligne, pas dans le cache
    /// des chemins par source : celui-ci reste valable pour toute ligne.
    #[must_use]
    pub fn with_path_prefix(mut self, column: usize) -> Self {
        self.path_prefix_column = Some(column);
        self
    }

    /// The input column with the part of the path, already walked, that is written after this
    /// segment: `p = (a)-[:A]->(b)-[:B]->(c)`, walked from `c`. It can have a prefix too, when both
    /// ends were reached first.
    #[must_use]
    pub fn with_path_suffix(mut self, column: usize) -> Self {
        self.path_suffix_column = Some(column);
        self
    }

    /// Fait échouer la requête quand une seule ligne d'entrée énumère plus de `limit` chemins.
    ///
    /// Sans borne haute, le nombre de chemins peut croître comme une exponentielle (TRAIL), ou
    /// sans fin sur un cycle (WALK). Mieux vaut une erreur qu'une mémoire épuisée, ou qu'un
    /// résultat tronqué.
    #[must_use]
    pub fn with_path_limit(mut self, limit: usize) -> Self {
        self.path_limit = Some(limit);
        self
    }

    /// Sets the path traversal mode.
    pub fn with_path_mode(mut self, mode: PathMode) -> Self {
        self.path_mode = mode;
        self
    }

    /// Enables path length output as an additional column.
    pub fn with_path_length_output(mut self) -> Self {
        self.output_path_length = true;
        self
    }

    /// Emits the edge column as the list of the path's edges (see
    /// `output_edge_list`). Implies path tracking.
    #[must_use]
    pub fn with_edge_list_output(mut self) -> Self {
        self.output_edge_list = true;
        self
    }

    /// The pattern is written from the target to the source: `(a)-[r*1..3]->(b)`, walked from
    /// `b`. The edge list and the path are given in the written order, from the target.
    #[must_use]
    pub fn with_backwards(mut self) -> Self {
        self.backwards = true;
        self
    }

    /// Enables full path detail output (node list and edge list columns).
    pub fn with_path_detail_output(mut self) -> Self {
        self.output_path_detail = true;
        self
    }

    /// Sets the chunk capacity.
    pub fn with_chunk_capacity(mut self, capacity: usize) -> Self {
        self.chunk_capacity = capacity;
        self
    }

    /// Sets the transaction context for MVCC visibility.
    pub fn with_transaction_context(
        mut self,
        epoch: EpochId,
        transaction_id: Option<TransactionId>,
    ) -> Self {
        self.viewing_epoch = Some(epoch);
        self.transaction_id = transaction_id;
        self
    }

    /// Marks this expand as read-only, enabling fast-path lookups.
    pub fn with_read_only(mut self, read_only: bool) -> Self {
        self.read_only = read_only;
        self
    }

    /// Attache le contexte de session (registre multi-store — aretes
    /// inter-bases V2). Le motif de longueur variable ne traverse pas
    /// encore la frontiere (reste V4) : le registre sert uniquement a
    /// honorer le contrat trivalue — une source DISTANTE (Map) donne une
    /// ligne absente, jamais une erreur.
    #[must_use]
    pub fn with_session_context(mut self, ctx: SessionContext) -> Self {
        self.session_context = ctx;
        self
    }

    /// Materializes all input rows.
    fn materialize_input(&mut self) -> Result<(), OperatorError> {
        let mut rows = Vec::new();

        while let Some(mut chunk) = self.input.next()? {
            super::verifier_annulation()?;
            // Flatten to handle selection vectors
            chunk.flatten();

            for row_idx in 0..chunk.row_count() {
                // Extract the source node ID
                let col = chunk.column(self.source_column).ok_or_else(|| {
                    OperatorError::ColumnNotFound(format!(
                        "Column {} not found",
                        self.source_column
                    ))
                })?;

                // Source NULL : aucune ligne (voir `ExpandOperator`).
                if col.is_null(row_idx) {
                    continue;
                }
                let source_node = match col.get_node_id(row_idx) {
                    Some(id) => NoeudM { base: 0, id },
                    None => {
                        if let Some(reg) = self.session_context.base_registry.clone() {
                            // (V4) Source DISTANTE (Map _base/_id) : le
                            // parcours reprend dans SA base — c'est un
                            // franchissement, donc resolution GARDEE
                            // (droits du lecteur). Irresoluble/refuse/
                            // absent = ligne ABSENTE, jamais une erreur.
                            if let Some(Value::Map(map)) = col.get_value(row_idx)
                                && let Some(Value::String(slug)) =
                                    map.get(&PropertyKey::new(base_registry::BASE_KEY))
                                && let Some(Value::Int64(id)) = map.get(&PropertyKey::new("_id"))
                                && let Some(store) = reg.store_for_reader(
                                    self.session_context.access_context.as_deref(),
                                    None,
                                    slug.as_str(),
                                    "",
                                )
                            {
                                NoeudM {
                                    base: self.indice_base(slug.as_str(), &store),
                                    id: NodeId(*id as u64),
                                }
                            } else {
                                continue;
                            }
                        } else {
                            return Err(OperatorError::Execution(
                                "Expected node ID in source column".into(),
                            ));
                        }
                    }
                };

                // Materialize all columns
                let mut columns = Vec::with_capacity(chunk.column_count());
                for col_idx in 0..chunk.column_count() {
                    let col = chunk
                        .column(col_idx)
                        .expect("col_idx within column_count range");
                    let value = if let Some(node_id) = col.get_node_id(row_idx) {
                        ColumnValue::NodeId(node_id)
                    } else if let Some(edge_id) = col.get_edge_id(row_idx) {
                        ColumnValue::EdgeId(edge_id)
                    } else if let Some(val) = col.get_value(row_idx) {
                        ColumnValue::Value(val)
                    } else {
                        ColumnValue::Value(obrain_common::types::Value::Null)
                    };
                    columns.push(value);
                }

                rows.push(InputRow {
                    columns,
                    source_node,
                });
            }
        }

        self.input_rows = Some(rows);
        Ok(())
    }

    /// (V4) Indice interne d'une base du parcours. 0 = primaire ;
    /// l'interneur ne grandit qu'aux franchissements (mono-base : jamais).
    fn indice_base(&self, slug: &str, store: &Arc<dyn GraphStore>) -> u16 {
        let mut bases = self.bases.lock();
        if bases.is_empty() {
            let primaire = self
                .session_context
                .base_registry
                .as_ref()
                .map_or_else(String::new, |r| r.primary_slug().to_string());
            bases.push((primaire, Arc::clone(&self.store)));
        }
        if let Some(i) = bases.iter().position(|(s, _)| s == slug) {
            return u16::try_from(i).unwrap_or(0);
        }
        bases.push((slug.to_string(), Arc::clone(store)));
        u16::try_from(bases.len() - 1).unwrap_or(0)
    }

    /// Slug et store d'un indice de base (0 = primaire meme sans interneur).
    fn base_de(&self, idx: u16) -> (String, Arc<dyn GraphStore>) {
        let bases = self.bases.lock();
        if let Some((slug, store)) = bases.get(idx as usize) {
            (slug.clone(), Arc::clone(store))
        } else {
            let primaire = self
                .session_context
                .base_registry
                .as_ref()
                .map_or_else(String::new, |r| r.primary_slug().to_string());
            (primaire, Arc::clone(&self.store))
        }
    }

    /// (V4) Expansion d'un niveau, multi-bases : aretes internes de la base
    /// du noeud + bras EXTERNE (resolution GARDEE par saut — droits,
    /// pendantes et refus = branche absente). Sans registre : strictement
    /// equivalent a `get_edges` (le bras externe ne s'active jamais).
    fn get_edges_multi(&self, node: NoeudM) -> Vec<(NoeudM, AreteM)> {
        let mut out: Vec<(NoeudM, AreteM)> = Vec::new();
        if node.base == 0 {
            // Base primaire : chemin historique (filtres MVCC compris).
            for (t, e) in self.get_edges(node.id) {
                out.push((NoeudM { base: 0, id: t }, AreteM { base: 0, id: e }));
            }
        } else {
            // Base distante : lectures NON versionnees (les epoques de la
            // base primaire n'y ont aucun sens), type + vivacite.
            let (_slug, store) = self.base_de(node.base);
            for (t, e) in store.edges_from(node.id, self.direction) {
                if !self.edge_types.is_empty() {
                    let ok = store.edge_type(e).is_some_and(|ty| {
                        self.edge_types
                            .iter()
                            .any(|et| ty.as_str().eq_ignore_ascii_case(et.as_str()))
                    });
                    if !ok {
                        continue;
                    }
                }
                if store.get_node_labels(t).is_none() {
                    continue;
                }
                out.push((
                    NoeudM {
                        base: node.base,
                        id: t,
                    },
                    AreteM {
                        base: node.base,
                        id: e,
                    },
                ));
            }
        }
        // Bras EXTERNE : uniquement avec un registre (zero cout mono-base).
        if let Some(reg) = self.session_context.base_registry.clone()
            && !matches!(self.direction, Direction::Incoming)
        {
            let (_slug, src_store) = self.base_de(node.base);
            for e in src_store.external_edges_from(node.id) {
                if !self.edge_types.is_empty()
                    && !self
                        .edge_types
                        .iter()
                        .any(|et| e.edge_type.eq_ignore_ascii_case(et.as_str()))
                {
                    continue;
                }
                let Some(target_store) = reg.store_for_reader(
                    self.session_context.access_context.as_deref(),
                    e.to_host.as_deref(),
                    &e.to_store,
                    &e.to_key,
                ) else {
                    continue;
                };
                let Some(target_id) = resolve_node_key(&*target_store, &e.to_key) else {
                    reg.note_dangling();
                    continue;
                };
                let cible_base = if reg.is_primary(e.to_host.as_deref(), &e.to_store) {
                    // Retour a la primaire : base 0, chemin natif.
                    0
                } else {
                    self.indice_base(&e.to_store, &target_store)
                };
                out.push((
                    NoeudM {
                        base: cible_base,
                        id: target_id,
                    },
                    AreteM {
                        base: node.base,
                        id: e.id,
                    },
                ));
            }
        }
        out
    }

    /// Gets edges from a node, respecting filters and visibility.
    fn get_edges(&self, node_id: NodeId) -> Vec<(NodeId, EdgeId)> {
        self.get_edges_dir(node_id, self.direction)
    }

    /// Comme `get_edges`, dans la direction donnee.
    fn get_edges_dir(&self, node_id: NodeId, direction: Direction) -> Vec<(NodeId, EdgeId)> {
        let vue = Vue {
            epoque: self.viewing_epoch,
            transaction: self.transaction_id,
            lecture_seule: self.read_only,
        };
        relations_visibles(
            self.store.as_ref(),
            node_id,
            direction,
            &self.edge_types,
            &vue,
        )
    }

    /// Le chemin qui finit au rang `rang` peut-il continuer par `arete` jusqu'à `voisin`,
    /// dans le mode du motif ?
    fn is_expansion_allowed(
        &self,
        parcours: &Parcours,
        rang: usize,
        voisin: NoeudM,
        arete: AreteM,
    ) -> bool {
        let passe_par = |noeud: NoeudM| parcours.chemin(rang).any(|s| s.noeud == noeud);
        match self.path_mode {
            PathMode::Walk => true,
            PathMode::Trail => parcours.chemin(rang).all(|s| s.arete != Some(arete)),
            // No repeated nodes except the start may equal the end
            PathMode::Simple => voisin == parcours.source || !passe_par(voisin),
            PathMode::Acyclic => !passe_par(voisin),
        }
    }

    /// Distances inverses vers `target`, bornees par `max_hops` (BFS).
    /// `None` quand le guidage ne s'applique pas (voir `with_target_column`).
    fn reach_for(&mut self, target: NodeId) -> Option<Arc<HashMap<NodeId, u32>>> {
        let reverse = match self.direction {
            Direction::Outgoing => Direction::Incoming,
            Direction::Incoming => Direction::Outgoing,
            Direction::Both | Direction::Undirected => return None,
        };
        if self.session_context.base_registry.is_some() {
            return None;
        }
        if let Some(cached) = self.reach_cache.get(&target) {
            return Some(Arc::clone(cached));
        }
        let mut dist: HashMap<NodeId, u32> = HashMap::new();
        dist.insert(target, 0);
        let mut frontier = vec![target];
        for depth in 1..=self.max_hops {
            let mut next = Vec::new();
            for node in frontier {
                for (pred, _) in self.get_edges_dir(node, reverse) {
                    if let std::collections::hash_map::Entry::Vacant(v) = dist.entry(pred) {
                        v.insert(depth);
                        next.push(pred);
                    }
                }
            }
            if next.is_empty() {
                break;
            }
            frontier = next;
        }
        let dist = Arc::new(dist);
        self.reach_cache.insert(target, Arc::clone(&dist));
        Some(dist)
    }

    /// Le parcours qui énumère les chemins de la ligne d'entrée `input_idx`.
    ///
    /// `guide` : `(cible, distances inverses)` quand l'expansion est guidee
    /// par la cible — seuls les chemins qui finissent sur elle sont emis, et
    /// l'on n'avance que vers les noeuds qui peuvent encore l'atteindre.
    fn parcours_depuis(
        &self,
        input_idx: usize,
        source: NoeudM,
        guide: Option<(NodeId, Arc<HashMap<NodeId, u32>>)>,
    ) -> Parcours {
        let mut parcours = Parcours {
            input_idx,
            source,
            guide,
            segments: Vec::new(),
            suivant: 0,
            oublies: 0,
            memoire: Some(Vec::new()),
        };
        if parcours.peut_atteindre(source, 0, self.max_hops) {
            parcours.segments.push(Segment {
                noeud: source,
                arete: None,
                avant: 0,
                longueur: 0,
            });
        }
        parcours
    }

    /// Avance `parcours` jusqu'à rendre `combien` lignes, ou jusqu'au bout.
    ///
    /// # Errors
    ///
    /// La requête est annulée, ou le parcours énumère plus de chemins que `path_limit`.
    fn avancer(
        &self,
        parcours: &mut Parcours,
        combien: usize,
    ) -> Result<Vec<OutputRow>, OperatorError> {
        let detail = self.output_path_detail;
        // Les nœuds du segment servent au détail de chemin ET à la résolution
        // des arêtes externes dans la liste (extrémités nécessaires, #189
        // revue 3). En mono-base, aucune arête externe ne peut apparaître :
        // inutile de collecter les nœuds pour la seule liste d'arêtes.
        let avec_noeuds =
            detail || (self.output_edge_list && self.session_context.base_registry.is_some());
        let avec_aretes = detail || self.output_edge_list;
        // Un segment visité ne se relit que pour suivre un chemin jusqu'à sa source.
        let suivi = avec_noeuds || avec_aretes || self.path_mode != PathMode::Walk;

        let mut rendues = Vec::new();
        let mut vigie = obrain_common::utils::cancel::Vigie::avec_intervalle(256);
        while rendues.len() < combien && parcours.suivant < parcours.segments.len() {
            vigie.tick()?;
            let rang = parcours.suivant;
            let Segment {
                noeud,
                arete,
                longueur,
                ..
            } = parcours.segments[rang];
            parcours.suivant += 1;
            // `*0..n` : le chemin de longueur 0 (source = cible, aucune arete)
            // existe dans tous les modes — un chemin vide ne repete ni noeud ni
            // arete (obrain-db/obrain#189, `*0..3` vers un projet).
            if longueur >= self.min_hops && parcours.est_cible(noeud) {
                rendues.push(OutputRow {
                    input_idx: parcours.input_idx,
                    edge_id: arete,
                    target_id: noeud,
                    path_length: longueur,
                    path_nodes: avec_noeuds.then(|| parcours.noeuds(rang)),
                    path_edges: avec_aretes.then(|| parcours.aretes(rang)),
                });
            }
            // Un chemin SIMPLE qui revient à sa source est fini.
            let ferme =
                self.path_mode == PathMode::Simple && longueur > 0 && noeud == parcours.source;
            if longueur < self.max_hops && !ferme {
                for (voisin, arete) in self.get_edges_multi(noeud) {
                    if parcours.peut_atteindre(voisin, longueur + 1, self.max_hops)
                        && self.is_expansion_allowed(parcours, rang, voisin, arete)
                    {
                        parcours.segments.push(Segment {
                            noeud: voisin,
                            arete: Some(arete),
                            avant: rang,
                            longueur: longueur + 1,
                        });
                    }
                }
            }
            if let Some(limite) = self.path_limit
                && parcours.oublies + parcours.segments.len() > limite
            {
                return Err(OperatorError::Execution(format!(
                    "motif de longueur variable sans borne haute : plus de {limite} chemins \
                     depuis un seul nœud, jusqu'à {longueur} relations. Bornez-le \
                     (`*1..5`), ou cherchez un plus court chemin (`shortestPath`). \
                     `OBRAIN_MAX_CHEMINS` règle cette limite, 0 la lève"
                )));
            }
            if !suivi {
                parcours.oublier_les_visites();
            }
        }
        CHEMINS_ENUMERES.with(|c| c.set(c.get() + rendues.len() as u64));
        Ok(rendues)
    }

    /// Clé d'identité (base, id) d'un nœud du chemin (base 0 = primaire).
    fn cle_noeud(&self, n: NoeudM) -> (String, u64) {
        if n.base == 0 {
            (String::new(), n.id.0)
        } else {
            (self.base_de(n.base).0, n.id.0)
        }
    }

    /// Clé d'identité (base, id) d'une arête du chemin. Une arête EXTERNE (bit haut,
    /// portée par la base SOURCE) porte la clé de sa base source, quelle qu'elle soit :
    /// même clé que la `Map` émise (`_base` = slug source, `_id`).
    fn cle_arete(&self, a: AreteM) -> (String, u64) {
        if a.id.0 & crate::graph::EXTERNAL_EDGE_ID_BIT != 0 {
            return (self.base_de(a.base).0, a.id.0);
        }
        if a.base == 0 {
            (String::new(), a.id.0)
        } else {
            (self.base_de(a.base).0, a.id.0)
        }
    }

    /// Valeur émise d'un nœud de chemin : primaire = `Int64` ; distant = `Map`
    /// hydratée. Une propriété utilisateur RÉSERVÉE sur un élément distant est refusée
    /// (erreur explicite, jamais une métadonnée falsifiée).
    fn valeur_noeud(&self, n: NoeudM) -> Result<Value, OperatorError> {
        if n.base == 0 {
            return Ok(Value::Int64(n.id.0 as i64));
        }
        let (slug, store) = self.base_de(n.base);
        let Some(noeud) = store.get_node(n.id) else {
            return Ok(Value::Null);
        };
        if let Some(r) = cle_reservee_noeud(&noeud.properties) {
            return Err(OperatorError::Execution(format!(
                "chemin refusé : le noeud distant {slug}/{} porte la propriété utilisateur « {r} », réservée aux métadonnées de noeud distant",
                n.id.0
            )));
        }
        Ok(remote_node_value(&slug, store.as_ref(), n.id).unwrap_or(Value::Null))
    }

    /// Valeur émise d'une arête de chemin : primaire = `Int64` ; externe = métadonnées
    /// de la base SOURCE ; distante = `Map` hydratée (propriétés réservées refusées).
    fn valeur_arete(
        &self,
        a: AreteM,
        avant: Option<NoeudM>,
        apres: Option<NoeudM>,
    ) -> Result<Value, OperatorError> {
        // Arête EXTERNE : absente de `get_edge` (sidecar). Lue dans le store de sa base
        // SOURCE, par son noeud de départ. Introuvable : erreur explicite.
        if a.id.0 & crate::graph::EXTERNAL_EDGE_ID_BIT != 0 {
            let (slug, store) = self.base_de(a.base);
            for n in [avant, apres].into_iter().flatten() {
                if n.base != a.base {
                    continue;
                }
                if let Some(e) = store
                    .external_edges_from(n.id)
                    .into_iter()
                    .find(|e| e.id == a.id)
                {
                    return Ok(external_edge_value(&e, &slug));
                }
            }
            return Err(OperatorError::Execution(format!(
                "chemin refusé : l'arête externe {slug}/{} est introuvable depuis ses extrémités du chemin",
                a.id.0 & !crate::graph::EXTERNAL_EDGE_ID_BIT
            )));
        }
        if a.base == 0 {
            return Ok(Value::Int64(a.id.0 as i64));
        }
        let (slug, store) = self.base_de(a.base);
        let Some(arete) = store.get_edge(a.id) else {
            return Ok(Value::Null);
        };
        if let Some(r) = cle_reservee_arete(&arete.properties) {
            return Err(OperatorError::Execution(format!(
                "chemin refusé : l'arête distante {slug}/{} porte la propriété utilisateur « {r} », réservée aux métadonnées d'arête distante",
                a.id.0
            )));
        }
        Ok(remote_edge_hydratee(&slug, store.as_ref(), a.id).unwrap_or(Value::Null))
    }

    /// Valeur d'une arête dans la liste `rs` d'une relation de longueur variable :
    /// MÊME représentation que la colonne d'arête unique (`valeur_arete`) : primaire =
    /// `Int64`, externe et distante = Map hydratée (`_type`, `_source`, `_target`…).
    /// `[e IN rs | type(e)]` rend ainsi le type exact, et `x <> r` compare deux
    /// valeurs de même nature. `noeuds` = nœuds du segment ; l'arête `k` est entre
    /// `noeuds[k]` et `noeuds[k+1]`. Extrémités absentes pour une arête externe :
    /// erreur explicite (jamais de `Null` silencieux).
    fn arete_liste_valeur(
        &self,
        a: AreteM,
        noeuds: Option<&[NoeudM]>,
        k: usize,
    ) -> Result<Value, OperatorError> {
        let avant = noeuds.and_then(|n| n.get(k).copied());
        let apres = noeuds.and_then(|n| n.get(k + 1).copied());
        if a.base == 0 && a.id.0 & crate::graph::EXTERNAL_EDGE_ID_BIT == 0 {
            return Ok(Value::Int64(a.id.0 as i64));
        }
        if a.id.0 & crate::graph::EXTERNAL_EDGE_ID_BIT != 0 && avant.is_none() && apres.is_none() {
            return Err(OperatorError::Execution(
                "chemin refusé : extrémités de l'arête externe inconnues dans la liste d'arêtes"
                    .into(),
            ));
        }
        self.valeur_arete(a, avant, apres)
    }

    /// Aucun autre segment du chemin n'est encore parcouru.
    fn segment_seul(&self) -> bool {
        self.path_prefix_column.is_none() && self.path_suffix_column.is_none()
    }

    /// Les morceaux du chemin nommé que ce segment touche, déjà parcourus : celui qui s'écrit
    /// avant lui, puis celui qui le suit ; de chacun, les nœuds et les relations.
    fn autour<'l>(&self, ligne: &'l InputRow) -> [Option<(&'l [Value], &'l [Value])>; 2] {
        [self.path_prefix_column, self.path_suffix_column].map(|colonne| {
            match ligne.columns.get(colonne?) {
                Some(ColumnValue::Value(Value::Path { nodes, edges })) => {
                    Some((&**nodes, &**edges))
                }
                _ => None,
            }
        })
    }

    /// Le chemin que font ce segment et ceux qui le touchent, tel qu'il s'écrit : ses nœuds, puis
    /// ses relations. Deux morceaux voisins ont un nœud en commun, qu'on ne répète pas.
    fn composer<T, E>(
        &self,
        [avant, apres]: [Option<(&[Value], &[Value])>; 2],
        segment: &OutputRow,
        ecrit: impl Fn(&Value) -> T,
        noeud: impl Fn(NoeudM) -> Result<T, E>,
        arete: impl Fn(AreteM, Option<NoeudM>, Option<NoeudM>) -> Result<T, E>,
    ) -> Result<(Vec<T>, Vec<T>), E> {
        let du_segment = segment.path_nodes.as_deref().unwrap_or(&[]);
        let parcourues = segment.path_edges.as_deref().unwrap_or(&[]);
        let rang = |k: usize, combien: usize| if self.backwards { combien - 1 - k } else { k };
        let deja: usize = [avant, apres].iter().flatten().map(|(_, a)| a.len()).sum();

        let (debut_noeuds, debut_aretes) = avant.unwrap_or((&[], &[]));
        let mut noeuds = Vec::with_capacity(deja + du_segment.len());
        noeuds.extend(debut_noeuds.iter().map(&ecrit));
        for k in usize::from(avant.is_some())..du_segment.len() {
            noeuds.push(noeud(du_segment[rang(k, du_segment.len())])?);
        }
        let mut aretes = Vec::with_capacity(deja + parcourues.len());
        aretes.extend(debut_aretes.iter().map(&ecrit));
        for k in 0..parcourues.len() {
            let k = rang(k, parcourues.len());
            let bouts = (du_segment.get(k).copied(), du_segment.get(k + 1).copied());
            aretes.push(arete(parcourues[k], bouts.0, bouts.1)?);
        }
        if let Some((fin_noeuds, fin_aretes)) = apres {
            noeuds.extend(fin_noeuds.iter().skip(1).map(&ecrit));
            aretes.extend(fin_aretes.iter().map(&ecrit));
        }
        Ok((noeuds, aretes))
    }

    /// (obrain#189) Le chemin COMPOSE (avec les segments voisins) respecte-t-il le mode
    /// de parcours ? Chaque segment est verifie seul par `is_expansion_allowed` ;
    /// une violation entre deux segments (noeud revisite en ACYCLIC, arete reprise
    /// en TRAIL) ne l'est pas. Le contrôle porte sur les CLÉS (base, id) de tout le
    /// chemin : deux éléments de bases distinctes de même identifiant brut ne sont
    /// jamais confondus. Une clé absente (`Null`) n'est pas comparée.
    fn chemin_compose_respecte_mode(&self, input_row: &InputRow, rang: &OutputRow) -> bool {
        let autour = self.autour(input_row);
        if autour == [None, None] {
            return true;
        }
        let compose = self.composer::<_, std::convert::Infallible>(
            autour,
            rang,
            cle_valeur,
            |n| Ok(Some(self.cle_noeud(n))),
            |a, _, _| Ok(Some(self.cle_arete(a))),
        );
        let Ok((noeuds, aretes)) = compose;
        let sans_doublon = |v: &[Option<(String, u64)>]| {
            let mut vus = std::collections::HashSet::new();
            v.iter().flatten().all(|cle| vus.insert(cle))
        };
        match self.path_mode {
            PathMode::Walk => true,
            PathMode::Trail => sans_doublon(&aretes),
            PathMode::Acyclic => sans_doublon(&noeuds),
            // Simple : un noeud ne se répète pas, sauf un cycle qui revient à sa source.
            PathMode::Simple => {
                let corps = if noeuds.len() > 1 && noeuds.first() == noeuds.last() {
                    &noeuds[..noeuds.len() - 1]
                } else {
                    &noeuds[..]
                };
                sans_doublon(corps)
            }
        }
    }

    /// Filtre les chemins d'une ligne d'entree selon le mode, quand le segment
    /// en prolonge d'autres. Seul ou en WALK : identite (aucun cout).
    fn filtrer_par_mode(&self, idx: usize, rangs: Vec<OutputRow>) -> Vec<OutputRow> {
        if self.segment_seul() || self.path_mode == PathMode::Walk {
            return rangs;
        }
        let Some(input_row) = self.input_rows.as_ref().and_then(|r| r.get(idx)) else {
            return rangs;
        };
        rangs
            .into_iter()
            .filter(|r| self.chemin_compose_respecte_mode(input_row, r))
            .collect()
    }

    /// Commence la ligne d'entrée suivante. `None` : ses chemins sont déjà connus, et rendus.
    fn commencer_la_ligne(&mut self, idx: usize) -> Option<Parcours> {
        let row = &self.input_rows.as_ref().expect("lignes matérialisées")[idx];
        let source = row.source_node;
        let target = self.target_column.and_then(|c| match row.columns.get(c) {
            Some(ColumnValue::NodeId(id)) => Some(*id),
            _ => None,
        });
        let guide = target.and_then(|t| self.reach_for(t).map(|r| (t, r)));
        let cle = (source.base, source.id, guide.as_ref().map(|(t, _)| *t));
        let Some(modele) = self.chemins_par_source.get(&cle) else {
            return Some(self.parcours_depuis(idx, source, guide));
        };
        let copies = modele.iter().map(|r| OutputRow {
            input_idx: idx,
            ..r.clone()
        });
        // (#189 revue 4) Chemin chaud : pas de Vec intermédiaire
        // quand le filtrage par mode est un no-op (segment seul ou Walk).
        if self.segment_seul() || self.path_mode == PathMode::Walk {
            self.output_buffer.extend(copies);
        } else {
            let copies = copies.collect();
            self.output_buffer
                .extend(self.filtrer_par_mode(idx, copies));
        }
        None
    }

    /// Remplit le tampon de sortie jusqu'à un lot plein, ou jusqu'à la fin des lignes.
    fn fill_output_buffer(&mut self) -> Result<(), OperatorError> {
        let lignes = self.input_rows.as_ref().map_or(0, Vec::len);
        while self.output_buffer.len() < self.chunk_capacity {
            // Sur une entree de 100 000 lignes, cette boucle est le vrai moteur du cout.
            super::verifier_annulation()?;
            let mut parcours = match self.parcours.take() {
                Some(parcours) => parcours,
                None if self.current_input_idx < lignes => {
                    let idx = self.current_input_idx;
                    self.current_input_idx += 1;
                    match self.commencer_la_ligne(idx) {
                        Some(parcours) => parcours,
                        None => continue,
                    }
                }
                None => break,
            };
            let manquent = self.chunk_capacity - self.output_buffer.len();
            let rendues = self.avancer(&mut parcours, manquent)?;

            // La dernière ligne d'entrée n'a personne à qui laisser ses chemins.
            if let Some(memoire) = &mut parcours.memoire {
                let total = self.lignes_en_cache + memoire.len() + rendues.len();
                if self.current_input_idx < lignes && total <= LIGNES_CACHE_MAX {
                    memoire.extend(rendues.iter().cloned());
                } else {
                    parcours.memoire = None;
                }
            }
            let rendues = self.filtrer_par_mode(parcours.input_idx, rendues);
            self.output_buffer.extend(rendues);

            if parcours.suivant < parcours.segments.len() {
                self.parcours = Some(parcours);
            } else if let Some(memoire) = parcours.memoire {
                let cle = (
                    parcours.source.base,
                    parcours.source.id,
                    parcours.guide.map(|(t, _)| t),
                );
                self.lignes_en_cache += memoire.len();
                self.chemins_par_source.insert(cle, memoire);
            }
        }
        Ok(())
    }
}

impl Operator for VariableLengthExpandOperator {
    fn next(&mut self) -> OperatorResult {
        super::verifier_annulation()?;
        if self.exhausted {
            return Ok(None);
        }

        // Materialize input on first call
        if self.input_rows.is_none() {
            self.materialize_input()?;
            if self.input_rows.as_ref().map_or(true, Vec::is_empty) {
                self.exhausted = true;
                return Ok(None);
            }
        }

        self.fill_output_buffer()?;

        if self.output_buffer.is_empty() {
            self.exhausted = true;
            return Ok(None);
        }

        let input_rows = self
            .input_rows
            .as_ref()
            .expect("input_rows is Some: populated during BFS");

        // Build output chunk from buffer
        let num_input_cols = input_rows.first().map_or(0, |r| r.columns.len());

        // Schema: [input_columns..., edge, target, (path_length)?, (path_nodes)?, (path_edges)?, (path)?]
        let extra_cols =
            2 + usize::from(self.output_path_length) + usize::from(self.output_path_detail) * 3;
        let mut schema: Vec<LogicalType> = Vec::with_capacity(num_input_cols + extra_cols);
        if let Some(first_row) = input_rows.first() {
            for col_val in &first_row.columns {
                let ty = match col_val {
                    ColumnValue::NodeId(_) => LogicalType::Node,
                    ColumnValue::EdgeId(_) => LogicalType::Edge,
                    ColumnValue::Value(_) => LogicalType::Any,
                };
                schema.push(ty);
            }
        }
        // (V4) Multi-bases : les colonnes arete/cible peuvent porter des
        // valeurs distantes (Map) — type Any (Generic). Mono-base : types
        // historiques, zero changement.
        if self.session_context.base_registry.is_some() {
            schema.push(LogicalType::Any);
            schema.push(LogicalType::Any);
        } else if self.output_edge_list {
            schema.push(LogicalType::Any); // liste des aretes du chemin
            schema.push(LogicalType::Node);
        } else {
            schema.push(LogicalType::Edge);
            schema.push(LogicalType::Node);
        }
        if self.output_path_length {
            schema.push(LogicalType::Int64);
        }
        if self.output_path_detail {
            schema.push(LogicalType::Any); // path_nodes as Value::List
            schema.push(LogicalType::Any); // path_edges as Value::List
            schema.push(LogicalType::Any); // Value::Path (first-class path)
        }

        let mut chunk = DataChunk::with_capacity(&schema, self.chunk_capacity);

        // Take up to chunk_capacity rows from buffer
        let take_count = self.output_buffer.len().min(self.chunk_capacity);
        let to_output: Vec<_> = self.output_buffer.drain(..take_count).collect();

        for out_row in &to_output {
            let input_row = &input_rows[out_row.input_idx];

            // Copy input columns
            for (col_idx, col_val) in input_row.columns.iter().enumerate() {
                if let Some(out_col) = chunk.column_mut(col_idx) {
                    match col_val {
                        ColumnValue::NodeId(id) => out_col.push_node_id(*id),
                        ColumnValue::EdgeId(id) => out_col.push_edge_id(*id),
                        ColumnValue::Value(v) => out_col.push_value(v.clone()),
                    }
                }
            }

            // Add edge column. (V4) Une arete d'une base distante s'emet
            // en Map minimale {_id, _base} — son id nu serait ambigu.
            if let Some(col) = chunk.column_mut(num_input_cols) {
                if self.output_edge_list {
                    // Liste des aretes du chemin (ids bruts, base primaire —
                    // meme limitation documentee que `path_edges` en V4).
                    let mut liste: Vec<Value> = out_row
                        .path_edges
                        .as_deref()
                        .unwrap_or(&[])
                        .iter()
                        .enumerate()
                        .map(|(k, a)| self.arete_liste_valeur(*a, out_row.path_nodes.as_deref(), k))
                        .collect::<Result<Vec<Value>, OperatorError>>()?;
                    if self.backwards {
                        liste.reverse();
                    }
                    col.push_value(Value::List(liste.into()));
                } else {
                    match out_row.edge_id {
                        // Chemin de longueur 0 : pas d'arete (bitmap de validite).
                        None => col.push_value(Value::Null),
                        Some(edge_id)
                            if edge_id.base == 0
                                && edge_id.id.0 & crate::graph::EXTERNAL_EDGE_ID_BIT == 0 =>
                        {
                            col.push_edge_id(edge_id.id);
                        }
                        Some(edge_id) => {
                            let (slug, _) = self.base_de(edge_id.base);
                            let mut map = std::collections::BTreeMap::new();
                            map.insert(
                                PropertyKey::new("_id"),
                                Value::Int64(edge_id.id.as_u64() as i64),
                            );
                            map.insert(
                                PropertyKey::new(base_registry::BASE_KEY),
                                Value::String(slug.into()),
                            );
                            col.push_value(Value::Map(Arc::new(map)));
                        }
                    }
                }
            }

            // Add target node column. (V4) Cible distante : hydratation
            // frontière (Map _base + propriétés), comme ExpandOperator.
            // (#189 revue) Vérifie `cle_reservee_noeud` : un noeud distant
            // dont une propriété utilisateur a le même nom qu'une métadonnée
            // (`_id`, `_labels`, `_base`) rendrait une valeur silencieusement
            // fausse dans la Map — refus explicite comme `valeur_noeud`.
            if let Some(col) = chunk.column_mut(num_input_cols + 1) {
                if out_row.target_id.base == 0 {
                    col.push_node_id(out_row.target_id.id);
                } else {
                    let (slug, store) = self.base_de(out_row.target_id.base);
                    if let Some(noeud) = store.get_node(out_row.target_id.id)
                        && let Some(r) = cle_reservee_noeud(&noeud.properties)
                    {
                        return Err(OperatorError::Execution(format!(
                            "noeud distant {slug}/{} : propriété utilisateur « {r} » réservée aux métadonnées de noeud distant",
                            out_row.target_id.id.0
                        )));
                    }
                    match remote_node_value(&slug, &*store, out_row.target_id.id) {
                        Some(v) => col.push_value(v),
                        None => col.push_value(Value::Null),
                    }
                }
            }

            // (obrain#189) Les segments du motif nomme deja parcourus : leur longueur
            // s'ajoute, leurs noeuds et leurs aretes precedent ceux du segment, ou les suivent.
            let autour = self.autour(input_row);

            // Add path length column if requested
            if self.output_path_length
                && let Some(col) = chunk.column_mut(num_input_cols + 2)
            {
                let voisines: usize = autour
                    .iter()
                    .flatten()
                    .map(|(_, aretes)| aretes.len())
                    .sum();
                col.push_value(obrain_common::types::Value::Int64(
                    i64::from(out_row.path_length) + voisines as i64,
                ));
            }

            // Add path detail columns if requested
            if self.output_path_detail {
                let base = num_input_cols + 2 + usize::from(self.output_path_length);
                // Distant = Map hydratée, primaire = Int64.
                let (nodes, edges) = self.composer(
                    autour,
                    out_row,
                    Value::clone,
                    |n| self.valeur_noeud(n),
                    |a, avant, apres| self.valeur_arete(a, avant, apres),
                )?;
                let nodes: Arc<[obrain_common::types::Value]> = nodes.into();
                let edges: Arc<[obrain_common::types::Value]> = edges.into();

                // Path nodes column
                if let Some(col) = chunk.column_mut(base) {
                    col.push_value(obrain_common::types::Value::List(Arc::clone(&nodes)));
                }

                // Path edges column
                if let Some(col) = chunk.column_mut(base + 1) {
                    col.push_value(obrain_common::types::Value::List(Arc::clone(&edges)));
                }

                // Value::Path column (first-class path value)
                if let Some(col) = chunk.column_mut(base + 2) {
                    col.push_value(obrain_common::types::Value::Path { nodes, edges });
                }
            }
        }

        chunk.set_count(to_output.len());
        Ok(Some(chunk))
    }

    fn reset(&mut self) {
        self.input.reset();
        self.input_rows = None;
        self.current_input_idx = 0;
        self.parcours = None;
        self.output_buffer.clear();
        self.chemins_par_source.clear();
        self.lignes_en_cache = 0;
        self.exhausted = false;
    }

    fn name(&self) -> &'static str {
        "VariableLengthExpand"
    }
}

// Tests relocated to `crates/obrain-substrate/tests/operators_variable_length_expand.rs`
// (T17 Step 3 W2 Class-2 migration — decision `b1dfe229`). obrain-core cannot
// take obrain-substrate as a dev-dep (dev-dep cycle, gotcha `598dda40`), so
// the LPG-era fixtures are rebuilt against SubstrateStore in an integration
// test of obrain-substrate.
#[cfg(test)]
mod tests {}
