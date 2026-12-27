//! Plus courts chemins entre deux nœuds de chaque ligne.
//!
//! La recherche part des deux bouts, niveau par niveau, et s'arrête au premier nœud que les
//! deux côtés atteignent. Une ligne sans chemin ne ressort pas : c'est un `MATCH`. Le NULL
//! d'un `OPTIONAL MATCH` vient de sa jointure externe.
//!
//! Pour en garder plusieurs (`SHORTEST 3`), les chemins s'énumèrent du plus court au plus long
//! ([`Enumeration`]). Chacun des autres quitte à l'un de ses nœuds ceux qu'on a déjà : il
//! suffit de chercher, pour chaque nœud quitté, le plus court chemin qui n'y prend pas la même
//! relation. Aucun chemin sans issue n'est exploré, si dense que soit le graphe.

use super::variable_length_expand::{PathMode, Vue, relations_visibles};
use super::{Operator, OperatorError, OperatorResult};
use crate::execution::chunk::DataChunkBuilder;
use crate::graph::Direction;
use crate::graph::GraphStore;
use crate::graph::traits::TypesDemandes;
use hashbrown::hash_map::Entry;
use obrain_common::types::{EdgeId, EpochId, LogicalType, NodeId, TransactionId, Value};
use obrain_common::utils::cancel::Vigie;
use obrain_common::utils::hash::{FxHashMap, FxHashSet};
use std::collections::BTreeMap;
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
    edge_types: TypesDemandes,
    /// Direction of edge traversal.
    direction: Direction,
    /// Whether to keep every path of a kept length (vs. just enough of them).
    all_paths: bool,
    /// Combien de chemins garder ou, avec `all_paths`, combien de longueurs différentes.
    combien: usize,
    /// Ce qu'un chemin peut reprendre.
    mode: PathMode,
    /// Un nœud est relié à lui-même par une boucle du graphe : voir `with_cycles`.
    boucles: bool,
    /// La variable de relation a sa colonne : voir `with_edge_column`.
    colonne_de_relation: Option<LogicalType>,
    /// Combien de chemins une paire de nœuds peut énumérer.
    limite: Option<usize>,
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

    fn longueur(&self) -> usize {
        self.aretes.len()
    }

    /// Ce chemin jusqu'à sa relation `rang`, puis `suite`, qui part de là.
    fn puis(&self, rang: usize, suite: &Self) -> Self {
        Self {
            noeuds: (self.noeuds[..rang].iter())
                .chain(&suite.noeuds)
                .copied()
                .collect(),
            aretes: (self.aretes[..rang].iter())
                .chain(&suite.aretes)
                .copied()
                .collect(),
        }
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

    /// Les nœuds atteints depuis `depart` par une de ses relations `premieres`. `depart` n'en
    /// est pas : un chemin peut y repasser.
    fn apres(depart: NodeId, premieres: &[(NodeId, EdgeId)], direction: Direction) -> Self {
        let mut cote = Self {
            direction,
            bord: Vec::new(),
            profondeur: 1,
            atteints: FxHashMap::default(),
            sauts: Vec::new(),
        };
        for &(noeud, arete) in premieres {
            if let Entry::Vacant(place) = cote.atteints.entry(noeud) {
                place.insert((1, Some(cote.sauts.len())));
                cote.bord.push(noeud);
                cote.sauts.push(Saut {
                    avant: depart,
                    arete,
                    autre: None,
                });
            }
        }
        cote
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
            edge_types: TypesDemandes::new(edge_types),
            direction,
            all_paths: false,
            combien: 1,
            mode: PathMode::Trail,
            boucles: false,
            colonne_de_relation: None,
            limite: None,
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

    /// Combien de chemins garder, du plus court au plus long. Avec `with_all_paths`, combien de
    /// longueurs différentes : tous les chemins de ces longueurs sont gardés. 1 par défaut.
    #[must_use]
    pub fn with_count(mut self, combien: usize) -> Self {
        self.combien = combien;
        self
    }

    /// Ce qu'un chemin peut reprendre. `Trail` par défaut : pas deux fois la même relation.
    #[must_use]
    pub fn with_path_mode(mut self, mode: PathMode) -> Self {
        self.mode = mode;
        self
    }

    /// Un nœud est-il relié à lui-même par les boucles du graphe qui passent par lui, comme dans
    /// tout motif ? Non par défaut : c'est la règle de `shortestPath`, qui n'y voit que le
    /// chemin vide.
    #[must_use]
    pub fn with_cycles(mut self, boucles: bool) -> Self {
        self.boucles = boucles;
        self
    }

    /// Rend aussi ce que lie la variable de relation du motif, dans une dernière colonne : la
    /// relation, si le motif n'en a qu'une (`une_seule`), ou la liste de celles du chemin.
    #[must_use]
    pub fn with_edge_column(mut self, une_seule: bool) -> Self {
        self.colonne_de_relation = Some(if une_seule {
            LogicalType::Edge
        } else {
            LogicalType::Any
        });
        self
    }

    /// Fait échouer la requête quand une paire de nœuds énumère plus de `limite` chemins.
    #[must_use]
    pub fn with_path_limit(mut self, limite: Option<usize>) -> Self {
        self.limite = limite;
        self
    }

    /// Les bornes de longueur du motif.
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

    /// Les chemins gardés de `source` à `cible`, du plus court au plus long. Aucun s'il n'y en a
    /// pas dans les bornes.
    fn chercher(&self, source: NodeId, cible: NodeId) -> Result<Vec<Chemin>, OperatorError> {
        if source == cible && !self.boucles {
            let vide = (self.min_hops == 0).then(|| Chemin::vide(source));
            return Ok(vide.into_iter().collect());
        }
        // Le plus court chemin entre deux nœuds différents ne reprend rien, quel que soit le mode.
        if source != cible && self.combien == 1 && self.min_hops <= 1 {
            return self.rejoindre(
                Cote::depuis(source, self.direction),
                cible,
                self.max_hops.unwrap_or(u32::MAX),
                self.all_paths,
                &|_, _| true,
                &mut Vigie::avec_intervalle(256),
            );
        }
        self.enumerer(source, cible)
    }

    /// Les plus courts chemins qui prolongent `devant` jusqu'à `cible`, d'au plus `max`
    /// relations : un seul, ou `tous`. `passe` : un chemin peut-il aller sur ce nœud, par cette
    /// relation ?
    fn rejoindre(
        &self,
        mut devant: Cote,
        cible: NodeId,
        max: u32,
        tous: bool,
        passe: &dyn Fn(NodeId, EdgeId) -> bool,
        vigie: &mut Vigie,
    ) -> Result<Vec<Chemin>, OperatorError> {
        let a_rebours = self.store.has_backward_adjacency();
        let mut derriere = Cote::depuis(cible, self.direction.reverse());
        if devant.atteints.contains_key(&cible) && devant.profondeur <= max {
            return Ok(Self::joindre(&devant, &derriere, &[cible]));
        }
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
            let rencontres = self.avancer(cote, autre, tous, passe, vigie)?;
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
        tous: bool,
        passe: &dyn Fn(NodeId, EdgeId) -> bool,
        vigie: &mut Vigie,
    ) -> Result<Vec<NodeId>, OperatorError> {
        cote.profondeur += 1;
        let mut rencontres = Vec::new();
        for avant in std::mem::take(&mut cote.bord) {
            vigie.tick()?;
            for (noeud, arete) in self.relations(avant, cote.direction) {
                if !passe(noeud, arete) {
                    continue;
                }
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
                    Entry::Occupied(mut place) if tous && place.get().0 == cote.profondeur => {
                        place.insert((cote.profondeur, Some(rang))).1
                    }
                    Entry::Occupied(_) => continue,
                };
                cote.sauts.push(Saut {
                    avant,
                    arete,
                    autre: precedent,
                });
                if !tous && !rencontres.is_empty() {
                    return Ok(rencontres);
                }
            }
        }
        Ok(rencontres)
    }

    fn relations(&self, noeud: NodeId, direction: Direction) -> Vec<(NodeId, EdgeId)> {
        let types = &self.edge_types;
        relations_visibles(self.store.as_ref(), noeud, direction, types, &self.vue)
    }

    /// Les chemins de `source` à `cible`, énumérés du plus court au plus long jusqu'à en avoir
    /// assez. Voir la tête de ce module.
    fn enumerer(&self, source: NodeId, cible: NodeId) -> Result<Vec<Chemin>, OperatorError> {
        let mut enumeration = Enumeration {
            recherche: self,
            cible,
            vigie: Vigie::avec_intervalle(256),
        };
        let vide = Chemin::vide(source);
        let premier = if source == cible {
            Some(vide)
        } else {
            enumeration.completer(&vide, 0, &[], 1)?
        };
        // Par longueur de leur plus court chemin, puis dans l'ordre où elles sont nées.
        let mut familles = BTreeMap::new();
        let mut nees = 0;
        familles.extend(premier.map(|chemin| {
            let famille = Famille {
                chemin,
                communes: 0,
                exclues: Vec::new(),
            };
            ((famille.chemin.longueur(), nees), famille)
        }));

        let mut gardes = Vec::new();
        let mut longueurs = 0;
        let mut derniere = None;
        while let Some(((longueur, _), famille)) = familles.pop_first() {
            let Famille {
                chemin,
                communes,
                exclues,
            } = famille;
            if longueur >= self.min_hops as usize {
                if derniere != Some(longueur) {
                    if self.all_paths && longueurs == self.combien {
                        break;
                    }
                    longueurs += 1;
                    derniere = Some(longueur);
                }
                gardes.push(chemin.clone());
                if !self.all_paths && gardes.len() == self.combien {
                    break;
                }
            }
            // Un autre chemin de cette famille quitte celui-ci à l'un de ses nœuds, ou va plus
            // loin que lui.
            for rang in communes..=longueur {
                let mut exclues = if rang == communes {
                    exclues.clone()
                } else {
                    Vec::new()
                };
                exclues.extend(chemin.aretes.get(rang));
                let au_moins = (longueur - rang).max(1);
                if let Some(chemin) = enumeration.completer(&chemin, rang, &exclues, au_moins)? {
                    nees += 1;
                    let famille = Famille {
                        chemin,
                        communes: rang,
                        exclues,
                    };
                    familles.insert((famille.chemin.longueur(), nees), famille);
                }
            }
            if let Some(limite) = self.limite
                && nees > limite
            {
                return Err(OperatorError::Execution(format!(
                    "plus de {limite} chemins énumérés entre deux nœuds, jusqu'à {longueur} \
                     relations. Bornez le motif (`*1..5`), ou demandez moins de chemins. \
                     `OBRAIN_MAX_CHEMINS` règle cette limite, 0 la lève"
                )));
            }
        }
        Ok(gardes)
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

/// Des chemins qui commencent de la même façon : ils ont en commun les `communes` premières
/// relations de `chemin`, puis en prennent une hors de `exclues`. `chemin` est le plus court.
struct Famille {
    chemin: Chemin,
    communes: usize,
    exclues: Vec<EdgeId>,
}

/// L'énumération des chemins qui mènent à un nœud, du plus court au plus long.
struct Enumeration<'a> {
    recherche: &'a ShortestPathOperator,
    cible: NodeId,
    vigie: Vigie,
}

impl Enumeration<'_> {
    /// Le plus court des chemins qui suivent `debut` jusqu'à sa relation `rang`, puis prennent
    /// une relation hors de `exclues`. On sait qu'il leur reste `au_moins` relations.
    fn completer(
        &mut self,
        debut: &Chemin,
        rang: usize,
        exclues: &[EdgeId],
        au_moins: usize,
    ) -> Result<Option<Chemin>, OperatorError> {
        let recherche = self.recherche;
        let cible = self.cible;
        let depart = debut.noeuds[rang];
        // Ce que la suite ne peut pas reprendre.
        let mut aretes: FxHashSet<EdgeId> = FxHashSet::default();
        let mut noeuds: FxHashSet<NodeId> = FxHashSet::default();
        match recherche.mode {
            PathMode::Walk => {}
            PathMode::Trail => aretes.extend(&debut.aretes[..rang]),
            PathMode::Simple | PathMode::Acyclic => noeuds.extend(&debut.noeuds[..=rang]),
        }
        // Un chemin ACYCLIC ne passe par sa cible qu'une fois. Un chemin SIMPLE peut en partir,
        // puis y finir.
        let deja = match recherche.mode {
            PathMode::Walk | PathMode::Trail => false,
            PathMode::Simple => debut.noeuds[1..=rang].contains(&cible),
            PathMode::Acyclic => noeuds.contains(&cible),
        };
        let reste = recherche.max_hops.map_or(usize::MAX, |max| max as usize);
        let Some(mut reste) = reste.checked_sub(rang).filter(|reste| *reste > 0 && !deja) else {
            return Ok(None);
        };

        let mut premieres = recherche.relations(depart, recherche.direction);
        premieres.retain(|(noeud, arete)| {
            !exclues.contains(arete)
                && !aretes.contains(arete)
                && (*noeud == cible || !noeuds.contains(noeud))
        });
        // Sans direction, une relation ramène d'où elle vient. La suite ne peut pas la
        // reprendre : chaque première relation a donc sa recherche.
        let separees = recherche.mode == PathMode::Trail
            && matches!(recherche.direction, Direction::Both | Direction::Undirected);
        let ensemble = if separees { 1 } else { premieres.len().max(1) };
        let mut meilleure: Option<Chemin> = None;
        for premieres in premieres.chunks(ensemble) {
            if reste < au_moins {
                break;
            }
            let prise = separees.then(|| premieres[0].1);
            let passe = |noeud: NodeId, arete: EdgeId| {
                prise != Some(arete)
                    && !aretes.contains(&arete)
                    && (noeud == cible || !noeuds.contains(&noeud))
            };
            let devant = Cote::apres(depart, premieres, recherche.direction);
            let max = u32::try_from(reste).unwrap_or(u32::MAX);
            let suites = recherche.rejoindre(devant, cible, max, false, &passe, &mut self.vigie)?;
            // Seule une suite plus courte vaut mieux.
            if let Some(suite) = suites.into_iter().next() {
                reste = suite.longueur() - 1;
                meilleure = Some(suite);
            }
        }
        Ok(meilleure.map(|suite| debut.puis(rang, &suite)))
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
            output_schema.extend(self.colonne_de_relation.clone());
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
                    let relations = num_input_cols + 4;
                    match self.colonne_de_relation {
                        Some(LogicalType::Edge) => {
                            if let Some(colonne) = builder.column_mut(relations) {
                                colonne.push_edge_id(chemin.aretes[0]);
                            }
                        }
                        Some(_) => {
                            if let Some(colonne) = builder.column_mut(relations) {
                                colonne.push_value(Value::List(Arc::clone(&edges)));
                            }
                        }
                        None => {}
                    }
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
