//! Logical query plan representation.
//!
//! The logical plan is the intermediate representation between parsed queries
//! and physical execution. Both GQL and Cypher queries are translated to this
//! common representation.

use std::collections::HashSet;
use std::fmt;

use obrain_common::types::Value;
use obrain_core::execution::operators::AggregateSemantics;

/// A count expression for SKIP/LIMIT: either a resolved literal or an unresolved parameter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CountExpr {
    /// A resolved integer count.
    Literal(usize),
    /// An unresolved parameter reference (e.g., `$limit`).
    Parameter(String),
}

impl CountExpr {
    /// Returns the resolved count, or panics if still a parameter reference.
    ///
    /// Call this only after parameter substitution has run.
    pub fn value(&self) -> usize {
        match self {
            Self::Literal(n) => *n,
            Self::Parameter(name) => panic!("Unresolved parameter: ${name}"),
        }
    }

    /// Returns the resolved count, or an error if still a parameter reference.
    pub fn try_value(&self) -> Result<usize, String> {
        match self {
            Self::Literal(n) => Ok(*n),
            Self::Parameter(name) => Err(format!("Unresolved SKIP/LIMIT parameter: ${name}")),
        }
    }

    /// Returns the count as f64 for cardinality estimation (defaults to 10 for unresolved params).
    pub fn estimate(&self) -> f64 {
        match self {
            Self::Literal(n) => *n as f64,
            Self::Parameter(_) => 10.0, // reasonable default for unresolved params
        }
    }
}

impl fmt::Display for CountExpr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Literal(n) => write!(f, "{n}"),
            Self::Parameter(name) => write!(f, "${name}"),
        }
    }
}

impl From<usize> for CountExpr {
    fn from(n: usize) -> Self {
        Self::Literal(n)
    }
}

impl PartialEq<usize> for CountExpr {
    fn eq(&self, other: &usize) -> bool {
        matches!(self, Self::Literal(n) if n == other)
    }
}

/// A logical query plan.
#[derive(Debug, Clone)]
pub struct LogicalPlan {
    /// The root operator of the plan.
    pub root: LogicalOperator,
    /// When true, return the plan tree as text instead of executing.
    pub explain: bool,
    /// When true, execute the query and return per-operator runtime metrics.
    pub profile: bool,
    /// When true, [`ExpandDirection::Both`] follows an edge from a node to itself both ways,
    /// hence twice: Gremlin's `both()`. An undirected pattern matches it once.
    pub loops_both_ways: bool,
}

impl LogicalPlan {
    /// Creates a new logical plan with the given root operator.
    pub fn new(root: LogicalOperator) -> Self {
        Self {
            root,
            explain: false,
            profile: false,
            loops_both_ways: false,
        }
    }

    /// Creates an EXPLAIN plan that returns the plan tree without executing.
    pub fn explain(root: LogicalOperator) -> Self {
        Self {
            root,
            explain: true,
            profile: false,
            loops_both_ways: false,
        }
    }

    /// Creates a PROFILE plan that executes and returns per-operator metrics.
    pub fn profile(root: LogicalOperator) -> Self {
        Self {
            root,
            explain: false,
            profile: true,
            loops_both_ways: false,
        }
    }
}

/// A logical operator in the query plan.
#[derive(Debug, Clone)]
pub enum LogicalOperator {
    /// Scan all nodes, optionally filtered by label.
    NodeScan(NodeScanOp),

    /// Scan all edges, optionally filtered by type.
    EdgeScan(EdgeScanOp),

    /// Expand from nodes to neighbors via edges.
    Expand(ExpandOp),

    /// Filter rows based on a predicate.
    Filter(FilterOp),

    /// Project specific columns.
    Project(ProjectOp),

    /// Join two inputs.
    Join(JoinOp),

    /// Aggregate with grouping.
    Aggregate(AggregateOp),

    /// Limit the number of results.
    Limit(LimitOp),

    /// Skip a number of results.
    Skip(SkipOp),

    /// Sort results.
    Sort(SortOp),

    /// Remove duplicate results.
    Distinct(DistinctOp),

    /// Create a new node.
    CreateNode(CreateNodeOp),

    /// Create a new edge.
    CreateEdge(CreateEdgeOp),
    /// (2026-08-17, aretes inter-bases V1) Creation d'une arete EXTERNE :
    /// source locale (variable liee), cible = adresse (hote?, slug, clef)
    /// dans une autre base. Voir [`CreateExternalEdgeOp`].
    CreateExternalEdge(CreateExternalEdgeOp),

    /// Delete a node.
    DeleteNode(DeleteNodeOp),

    /// Delete an edge.
    DeleteEdge(DeleteEdgeOp),

    /// Set properties on a node or edge.
    SetProperty(SetPropertyOp),

    /// Add labels to a node.
    AddLabel(AddLabelOp),

    /// Remove labels from a node.
    RemoveLabel(RemoveLabelOp),

    /// Return results (terminal operator).
    Return(ReturnOp),

    /// Empty result set.
    Empty,

    // ==================== RDF/SPARQL Operators ====================
    /// Scan RDF triples matching a pattern.
    TripleScan(TripleScanOp),

    /// Nodes linked by a property path of any length (`p+`, `p*`, `p?`).
    PathScan(PathScanOp),

    /// Union of multiple result sets.
    Union(UnionOp),

    /// Left outer join for OPTIONAL patterns.
    LeftJoin(LeftJoinOp),

    /// Anti-join for MINUS patterns.
    AntiJoin(AntiJoinOp),

    /// Bind a variable to an expression.
    Bind(BindOp),

    /// Unwind a list into individual rows.
    Unwind(UnwindOp),

    /// Collect grouped key-value rows into a single Map value.
    /// Used for Gremlin `groupCount()` semantics.
    MapCollect(MapCollectOp),

    /// Merge a node pattern (match or create).
    Merge(MergeOp),

    /// Merge a relationship pattern (match or create).
    MergeRelationship(MergeRelationshipOp),

    /// Find shortest path between nodes.
    ShortestPath(ShortestPathOp),

    // ==================== SPARQL Update Operators ====================
    /// Insert RDF triples.
    InsertTriple(InsertTripleOp),

    /// Delete RDF triples.
    DeleteTriple(DeleteTripleOp),

    /// SPARQL MODIFY operation (DELETE/INSERT WHERE).
    /// Evaluates WHERE once, applies DELETE templates, then INSERT templates.
    Modify(ModifyOp),

    /// Clear a graph (remove all triples).
    ClearGraph(ClearGraphOp),

    /// Create a new named graph.
    CreateGraph(CreateGraphOp),

    /// Drop (remove) a named graph.
    DropGraph(DropGraphOp),

    /// Load data from a URL into a graph.
    LoadGraph(LoadGraphOp),

    /// Copy triples from one graph to another.
    CopyGraph(CopyGraphOp),

    /// Move triples from one graph to another.
    MoveGraph(MoveGraphOp),

    /// Add (merge) triples from one graph to another.
    AddGraph(AddGraphOp),

    /// Per-row aggregation over a list-valued column (horizontal aggregation, GE09).
    HorizontalAggregate(HorizontalAggregateOp),

    // ==================== Set Operations ====================
    /// Set difference: rows in left that are not in right.
    Except(ExceptOp),

    /// Set intersection: rows common to all inputs.
    Intersect(IntersectOp),

    /// Fallback: use left result if non-empty, otherwise right.
    Otherwise(OtherwiseOp),

    // ==================== Correlated Subquery ====================
    /// Apply (lateral join): evaluate a subplan per input row.
    Apply(ApplyOp),

    /// Parameter scan: leaf of a correlated inner plan that receives values
    /// from the outer Apply operator. The column names match `ApplyOp.shared_variables`.
    ParameterScan(ParameterScanOp),

    // ==================== DDL Operators ====================
    /// Define a property graph schema (SQL/PGQ DDL).
    CreatePropertyGraph(CreatePropertyGraphOp),

    // ==================== Multi-Way Join ====================
    /// Multi-way join using worst-case optimal join (leapfrog).
    /// Used for cyclic patterns (triangles, cliques) with 3+ relations.
    MultiWayJoin(MultiWayJoinOp),

    // ==================== Procedure Call Operators ====================
    /// Invoke a stored procedure (CALL ... YIELD).
    CallProcedure(CallProcedureOp),

    // ==================== Data Import Operators ====================
    /// Load data from a file (CSV, JSONL, or Parquet), producing one row per record.
    LoadData(LoadDataOp),
}

/// Les procedures INTEGREES dont on SAIT qu'elles lisent. Rien d'autre.
///
/// ── L'INVERSION DE POLARITE, APPLIQUEE AUX NOMS ──────────────────────
///
/// Une version precedente ne testait qu'UNE des six familles que
/// `plan_call_procedure` sait resoudre — la procedure utilisateur — et
/// rendait `false` pour tout le reste. Les familles 3 et 4 sont pourtant
/// executees PENDANT la planification, donc apres que la frontiere a arme
/// le jeton, et au moins quatre d'entre elles ECRIVENT :
/// `obrain.cognitive.reinforce`, `obrain.engrams.forget` (effacement),
/// `obrain.projection.create`, `obrain.projection.drop`.
///
/// Mesure : `CALL obrain.cognitive.reinforce(1,2)` sous jeton arme rendait
/// `Err(Cancelled)` avec la synapse ECRITE et aucune transaction ouverte.
/// Le mecanisme n'etait pas ignore, il etait engage a l'envers. Et c'est un
/// chemin de PRODUCTION : `obrain.query` d'obrain-tmn passe par
/// `execute_annulable`, et le superviseur demande explicitement a l'agent
/// d'appeler `reinforce`.
///
/// La liste est donc celle des LECTURES CONNUES, et tout ce qui n'y figure
/// pas — nom inconnu, famille non reconnue, integree ajoutee demain —
/// compte comme une ecriture. C'est le meme geste que `mute_par_lui_meme`
/// sans bras attrape-tout, applique aux noms au lieu des variantes : ce
/// qu'on oublie de declarer est sur-approxime, jamais sous-estime.
///
/// Les chaines sont celles que `plan_call_procedure` compare, mot pour mot,
/// sur `call.name.join(".")`.
#[cfg(feature = "algos")]
const PROCEDURES_DE_LECTURE: &[&str] = &[
    // Famille 1 — le catalogue des procedures lui-meme.
    "obrain.procedures",
    "procedures",
    // Famille 2 — introspection de schema (`plan_catalog_procedure`).
    "db.labels",
    "obrain.labels",
    "db.relationshipTypes",
    "obrain.relationshipTypes",
    "db.propertyKeys",
    "obrain.propertyKeys",
    // Famille 3 — projection : SEULE `list` lit. `create` et `drop`
    // ecrivent, et leur absence d'ici est ce qui les protege.
    "obrain.projection.list",
    "projection.list",
    // Famille 4 — cognition. `spread` lit la colonne d'incidence des synapses.
    // `list` et `inspect` lisent les engrammes du cache, et `metrics` charge
    // les compteurs atomiques. Le test `lecture_seule_cognitive` vérifie
    // l'absence de changement de fichiers et le refus de `reinforce` et `forget`.
    "obrain.cognitive.spread",
    "cognitive.spread",
    "obrain.engrams.list",
    "engrams.list",
    "obrain.engrams.inspect",
    "engrams.inspect",
    "obrain.cognitive.metrics",
    "cognitive.metrics",
    // (DEC-P1) EXCEPTION PROUVÉE : `obrain.decide`. Lecture pure — la
    // distribution calibrée est recalculée depuis des comptes lus dans le
    // cache chaud, aucune mutation (voir `execute_decide`). Sans cette entrée,
    // une session `open_read_only` refuserait `decide` avec
    // `Transaction(ReadOnly)` (même piège que `spread`). `obrain.settle`
    // reste ABSENT — il écrit, prouvé (DEC-C2).
    "obrain.decide",
    "decide",
    // Fenetre 2D substrate (RFC zorder C5) : `window_query_2d_sorted` est une
    // pure lecture (scan exact + plages Z, repli scan) — aucune mutation.
    // Sans cette entree, une session `open_read_only` refuserait la fenetre
    // avec `Transaction(ReadOnly)` (meme piege que `spread`, corrige plus
    // haut). `window_2d` n'ecrit jamais : il enumere des slots vivants.
    "obrain.window_2d",
    "window_2d",
    // Variante cognitive C3 (fenêtre + seuil d'énergie) : même lecture pure —
    // scan/plages Z + lecture inline du record. Jamais d'écriture.
    "obrain.window_2d_energy",
    "window_2d_energy",
    // Diff CDC graphe (search_delta) : lecture pure de la fenêtre chaude —
    // jamais d'écriture. Sans cette entrée, une session read-only refuserait
    // la recherche (même piège que spread/window).
    "obrain.search_delta",
    "search_delta",
    // Surprise d'activité (search_surprise) : lecture pure — fenêtre CDC +
    // degrés substrate (edge_endpoints_by_id / out_degree). Jamais d'écriture.
    "obrain.search_surprise",
    "search_surprise",
    // Relief contextuel (obrain.relief) : lecture pure — recompose surprise/
    // recency/degré/conflits depuis la fenêtre CDC + degrés. Jamais d'écriture.
    "obrain.relief",
    "relief",
    // Rôle structurel (search_by_role) : calculé en mémoire, sans rien écrire.
    "obrain.search_by_role",
    "search_by_role",
    // Dissonance d'état (search_conflicts) : lecture pure de la fenêtre CDC.
    "obrain.search_conflicts",
    "search_conflicts",
    // Spread directionnel causal (search_causes/search_effects) : BFS avant/
    // inverse amorti — lecture pure substrate.
    "obrain.search_causes",
    "search_causes",
    "obrain.search_effects",
    "search_effects",
    // Comptage de portée (reachable_count) : fermeture par frontières
    // distinctes sur l'adjacence substrate — lecture pure, aucune écriture.
    "obrain.reachable_count",
    "reachable_count",
    // Recherche hybride (hybrid_search) : BM25 + cosinus sur les registres
    // d'index de la base, fusion en mémoire — lecture pure. La reconstruction
    // à la demande d'un index déclaré n'est PAS sur ce chemin (la procédure
    // refuse explicitement un index non chargé), donc rien n'écrit.
    "obrain.hybrid_search",
    "hybrid_search",
    // Recherche vectorielle par nom d'index, forme Neo4j (#209) : k-NN sur le
    // registre d'index de la base, en mémoire — lecture pure. Comme pour
    // hybrid_search, aucune reconstruction sur ce chemin (le préchargement des
    // index nommés se fait à la création de la session, hors plan).
    "db.index.vector.queryNodes",
    // Composition native (`obrain.composition.*`, PR #416) : lecture pure
    // PROUVÉE par la signature — les trois procédures passent par
    // `composition::GrapheComposition`, qui n'expose que `noeud`, `arete`,
    // `aretes` et `ids_noeuds` (aucun create/set/delete). `construct` et
    // `abandon_incomplete` ne sont PAS exposés en `CALL` : sans cette entrée,
    // une session `open_read_only` refuserait la LECTURE d'une composition —
    // le même piège que `spread` et `decide`.
    "obrain.composition.definition",
    "composition.definition",
    "obrain.composition.resolve",
    "composition.resolve",
    "obrain.composition.key",
    "composition.key",
    "obrain.composition.list",
    "composition.list",
];

impl LogicalOperator {
    /// Le motif d'une sous-requête, s'il n'est qu'un saut, `(n)-[r:T]->(m)` : une expression sait
    /// alors le chercher ou le compter elle-même, relation par relation, sans sous-plan.
    ///
    /// Tout le reste se perdrait sans bruit : une étiquette, un nombre de sauts (obrain#565).
    pub(crate) fn saut_seul(&self) -> Option<&ExpandOp> {
        let Self::Expand(saut) = self else {
            return None;
        };
        let Self::NodeScan(depart) = &*saut.input else {
            return None;
        };
        let un_saut = saut.une_seule_relation() && saut.path_alias.is_none();
        let sans_detail = depart.label.is_none()
            && depart.variable == saut.from_variable
            && matches!(depart.input.as_deref(), None | Some(Self::ParameterScan(_)));
        (un_saut && sans_detail).then_some(saut)
    }

    /// Celui dont la ligne ne lie que le départ (`liee`). Il coûte le degré de `n` ; s'il lie
    /// aussi `m` ou `r`, une jointure évite de relire toutes les relations de `n` à chaque ligne.
    pub(crate) fn saut_nu(&self, liee: impl Fn(&str) -> bool) -> Option<&ExpandOp> {
        self.saut_seul().filter(|saut| {
            liee(&saut.from_variable)
                && !liee(&saut.to_variable)
                && !saut.edge_variable.as_deref().is_some_and(&liee)
        })
    }

    /// Returns `true` if this operator or any of its children perform mutations.
    ///
    /// ── DERIVEE DE `children()`, ET C'EST TOUT L'INTERET (2026-08-24) ──
    ///
    /// La version precedente re-declarait la structure de l'arbre a la main,
    /// arme par arme. Elle mentait sur SEPT operateurs — `NodeScan`,
    /// `EdgeScan`, `TripleScan`, `VectorScan` (enfant optionnel), `Expand`,
    /// `ShortestPath`, `VectorJoin` (enfant REQUIS) — qu'elle traitait en
    /// feuilles alors que `children()`, dans le meme `impl`, leur donne un
    /// enfant. Une ecriture placee sous l'un d'eux etait invisible a la
    /// frontiere d'annulation, bien qu'elle fut PRESENTE dans le plan.
    ///
    /// Deux consequences mesurees sur le commit precedent :
    ///
    ///   · `MATCH (b:Big) CREATE (c:Copie {v: b.v}) MATCH (z:S) RETURN
    ///     count(z)` rendait `false`, et annule en vol laissait des milliers
    ///     de noeuds persistes sans transaction ni retour arriere ;
    ///   · `MATCH (b:Big) DETACH DELETE b MATCH (z:S) RETURN count(z)`
    ///     rendait `false` aussi, et DETRUISAIT des milliers de noeuds sur
    ///     une requete que le moteur declarait annulee.
    ///
    /// Corriger les sept aurait garanti un huitieme — c'est exactement le
    /// raisonnement qui a sorti la frontiere de chaque point d'entree pour
    /// la poser une fois. La recursion ne re-declare donc plus rien : elle
    /// DEMANDE ses enfants a `children()`, seule autorite sur la forme de
    /// l'arbre. Un operateur ajoute demain avec un enfant sera couvert sans
    /// que son auteur y pense, pourvu qu'il le declare a `children()` — ce
    /// que le profileur l'obligera de toute facon a faire.
    ///
    /// La condition de validite est que `children()` ne mente pas. Elle est
    /// verifiee par `children_ne_ment_pas` (voir les tests) : aucun champ de
    /// type `LogicalOperator` d'aucune struct d'operateur ne lui echappe, et
    /// elle ne rend aucun enfant qui n'existe pas.
    #[must_use]
    pub fn has_mutations(&self) -> bool {
        self.mutations_avec(None)
    }

    /// [`has_mutations`](Self::has_mutations) en connaissance du CATALOGUE.
    ///
    /// ── POURQUOI UN CATALOGUE, ET POURQUOI PAS UN DRAPEAU ────────────
    ///
    /// `CallProcedure` couvre six familles. Cinq sont des lectures
    /// certaines — `obrain.procedures()`, l'introspection de catalogue, les
    /// procedures de projection (dont le resultat est calcule des la
    /// PLANIFICATION), les procedures cognitives, et les algorithmes
    /// integres `pagerank` / `sssp`. Une seule est inconnaissable depuis le
    /// plan : la procedure UTILISATEUR, dont le corps vit en texte dans le
    /// catalogue.
    ///
    /// Repondre `true` en bloc — ce que faisait la version precedente —
    /// retirait l'annulation a `CALL obrain.pagerank` sur un gros graphe,
    /// c'est-a-dire exactement au genre de calcul long qui a motive tout ce
    /// travail (« 700-800 % de CPU en permanence »). C'etait une regression,
    /// pas une precaution.
    ///
    /// Le test decisif est le MEME que celui du planificateur, mot pour
    /// mot : `catalog.get_procedure(dernier_segment).is_some()`. Il n'y a
    /// donc pas deux logiques de resolution a garder d'accord — la seule
    /// facon connue de les faire diverger serait de les ecrire deux fois.
    ///
    /// SURETE, dans les deux sens :
    ///
    ///   · sans catalogue (`None`), tout `CALL` compte comme une ecriture.
    ///     Un appelant qui oublie de fournir le catalogue sur-approxime,
    ///     donc protege ;
    ///   · avec catalogue, une procedure utilisateur rend toujours `true`,
    ///     y compris si son nom est masque par une famille statique — le
    ///     planificateur executerait alors la famille statique, qui LIT, et
    ///     nous aurions sur-approxime. Encore la direction sure.
    ///
    /// Et le verdict n'est PAS memorise dans le plan. Un drapeau pose dans
    /// `CallProcedureOp` serait fige au moment ou le plan entre au cache,
    /// et un `CREATE PROCEDURE` ulterieur le rendrait faux sans que rien ne
    /// l'invalide. Ici la question est reposee a chaque execution, contre le
    /// catalogue vivant.
    #[must_use]
    pub fn mutations_avec(&self, catalogue: Option<&crate::catalog::Catalog>) -> bool {
        self.mute_par_lui_meme(catalogue)
            || self.children().iter().any(|c| c.mutations_avec(catalogue))
    }

    /// Cet operateur, PRIS SEUL, ecrit-il ? Sans regarder ses enfants.
    ///
    /// ── PAS DE BRAS `_` : LE COMPILATEUR TIENT LA LISTE ──────────────
    ///
    /// Le filet de `has_mutations` couvre l'oubli de RECURSION ; celui-ci
    /// couvre l'oubli de CLASSIFICATION. Un bras attrape-tout rendrait
    /// `false` par defaut pour toute variante ajoutee — c'est-a-dire
    /// « lecture » pour un operateur dont personne n'a rien dit, la
    /// mauvaise direction. L'enumeration est donc exhaustive et sans
    /// joker : ajouter une variante a `LogicalOperator` ne compile plus
    /// tant que son auteur n'a pas repondu a la question.
    fn mute_par_lui_meme(&self, catalogue: Option<&crate::catalog::Catalog>) -> bool {
        match self {
            // ── ECRIVENT ────────────────────────────────────────────
            Self::CreateNode(_)
            | Self::CreateEdge(_)
            | Self::CreateExternalEdge(_)
            | Self::DeleteNode(_)
            | Self::DeleteEdge(_)
            | Self::SetProperty(_)
            | Self::AddLabel(_)
            | Self::RemoveLabel(_)
            | Self::Merge(_)
            | Self::MergeRelationship(_)
            | Self::InsertTriple(_)
            | Self::DeleteTriple(_)
            | Self::Modify(_)
            | Self::ClearGraph(_)
            | Self::CreateGraph(_)
            | Self::DropGraph(_)
            | Self::LoadGraph(_)
            | Self::CopyGraph(_)
            | Self::MoveGraph(_)
            | Self::AddGraph(_)
            | Self::CreatePropertyGraph(_) => true,

            // ── LE CAS QU'ON NE PEUT PAS TRANCHER SUR LE PLAN SEUL ──
            //
            // `CallProcedure` couvre six familles, dont cinq sont des
            // lectures certaines (introspection, projection, cognitif,
            // algorithmes integres) et une seule est inconnaissable : la
            // procedure UTILISATEUR, dont le corps n'est pas dans le plan
            // mais en TEXTE dans le catalogue, et qui peut ecrire.
            //
            Self::CallProcedure(op) => Self::procedure_mute(op, catalogue),

            // ── NE FONT QUE LIRE, OU NE FONT QUE COMBINER ───────────
            //
            // Leurs enfants sont traites par `has_mutations`; ce bras ne
            // parle QUE de l'operateur lui-meme.
            Self::NodeScan(_)
            | Self::EdgeScan(_)
            | Self::TripleScan(_)
            | Self::PathScan(_)
            | Self::Expand(_)
            | Self::ShortestPath(_)
            | Self::Filter(_)
            | Self::Project(_)
            | Self::Aggregate(_)
            | Self::HorizontalAggregate(_)
            | Self::Limit(_)
            | Self::Skip(_)
            | Self::Sort(_)
            | Self::Distinct(_)
            | Self::Unwind(_)
            | Self::Bind(_)
            | Self::MapCollect(_)
            | Self::Return(_)
            | Self::Join(_)
            | Self::LeftJoin(_)
            | Self::AntiJoin(_)
            | Self::Except(_)
            | Self::Intersect(_)
            | Self::Otherwise(_)
            | Self::Union(_)
            | Self::MultiWayJoin(_)
            | Self::Apply(_)
            | Self::ParameterScan(_)
            | Self::LoadData(_)
            | Self::Empty => false,
        }
    }

    /// Un `CALL` mute-t-il ? Les six familles de `plan_call_procedure`,
    /// dans SON ordre de resolution.
    ///
    ///   1-4. familles statiques, resolues sur le NOM avant tout acces au
    ///        catalogue : lecture si et seulement si le nom figure dans
    ///        [`PROCEDURES_DE_LECTURE`] ;
    ///   5.   procedure UTILISATEUR — le corps vit en texte dans le
    ///        catalogue et peut ecrire : toujours une ecriture ;
    ///   6.   algorithme du registre — lecture par CONSTRUCTION, le trait
    ///        `GraphAlgorithm` ne recoit qu'un `&dyn GraphStore`.
    ///
    /// Tout le reste rend `true`.
    #[allow(unused_variables)]
    fn procedure_mute(op: &CallProcedureOp, catalogue: Option<&crate::catalog::Catalog>) -> bool {
        #[cfg(not(feature = "algos"))]
        {
            // Sans `algos`, `plan_call_procedure` n'existe pas et tout `CALL`
            // echoue a la planification. Rien a classer, et la reponse sure
            // reste la meme.
            true
        }
        #[cfg(feature = "algos")]
        {
            let nom = op.name.join(".");
            if PROCEDURES_DE_LECTURE.contains(&nom.as_str()) {
                return false;
            }
            // Famille 5. Sans catalogue on ne peut pas trancher : on
            // sur-approxime, donc on protege.
            let Some(cat) = catalogue else {
                return true;
            };
            let court = op.name.last().map_or("", String::as_str);
            if cat.get_procedure(court).is_some() {
                return true;
            }
            // Famille 6, puis l'inconnu.
            !crate::procedures::est_algorithme_integre(&op.name)
        }
    }

    /// Returns references to the child operators.
    #[must_use]
    pub fn children(&self) -> Vec<&LogicalOperator> {
        match self {
            // Optional single input
            Self::NodeScan(op) => op.input.as_deref().into_iter().collect(),
            Self::EdgeScan(op) => op.input.as_deref().into_iter().collect(),
            Self::TripleScan(op) => op.input.as_deref().into_iter().collect(),
            Self::PathScan(op) => op.input.as_deref().into_iter().collect(),
            Self::CreateNode(op) => op.input.as_deref().into_iter().collect(),
            Self::InsertTriple(op) => op.input.as_deref().into_iter().collect(),
            Self::DeleteTriple(op) => op.input.as_deref().into_iter().collect(),

            // Single required input
            Self::Expand(op) => vec![&*op.input],
            Self::Filter(op) => vec![&*op.input],
            Self::Project(op) => vec![&*op.input],
            Self::Aggregate(op) => vec![&*op.input],
            Self::Limit(op) => vec![&*op.input],
            Self::Skip(op) => vec![&*op.input],
            Self::Sort(op) => vec![&*op.input],
            Self::Distinct(op) => vec![&*op.input],
            Self::Return(op) => vec![&*op.input],
            Self::Unwind(op) => vec![&*op.input],
            Self::Bind(op) => vec![&*op.input],
            Self::MapCollect(op) => vec![&*op.input],
            Self::ShortestPath(op) => vec![&*op.input],
            Self::Merge(op) => vec![&*op.input],
            Self::MergeRelationship(op) => vec![&*op.input],
            Self::CreateEdge(op) => vec![&*op.input],
            Self::CreateExternalEdge(op) => vec![&*op.input],
            Self::DeleteNode(op) => vec![&*op.input],
            Self::DeleteEdge(op) => vec![&*op.input],
            Self::SetProperty(op) => vec![&*op.input],
            Self::AddLabel(op) => vec![&*op.input],
            Self::RemoveLabel(op) => vec![&*op.input],
            Self::HorizontalAggregate(op) => vec![&*op.input],
            Self::Modify(op) => vec![&*op.where_clause],

            // Two children (left + right)
            Self::Join(op) => vec![&*op.left, &*op.right],
            Self::LeftJoin(op) => vec![&*op.left, &*op.right],
            Self::AntiJoin(op) => vec![&*op.left, &*op.right],
            Self::Except(op) => vec![&*op.left, &*op.right],
            Self::Intersect(op) => vec![&*op.left, &*op.right],
            Self::Otherwise(op) => vec![&*op.left, &*op.right],

            // Two children (input + subplan)
            Self::Apply(op) => vec![&*op.input, &*op.subplan],

            // Vec children
            Self::Union(op) => op.inputs.iter().collect(),
            Self::MultiWayJoin(op) => op.inputs.iter().collect(),

            // Leaf operators
            Self::Empty
            | Self::ParameterScan(_)
            | Self::CallProcedure(_)
            | Self::ClearGraph(_)
            | Self::CreateGraph(_)
            | Self::DropGraph(_)
            | Self::LoadGraph(_)
            | Self::CopyGraph(_)
            | Self::MoveGraph(_)
            | Self::AddGraph(_)
            | Self::CreatePropertyGraph(_)
            | Self::LoadData(_) => vec![],
        }
    }

    /// Les enfants que rend [`children`](Self::children), dans le même ordre, à réécrire.
    pub(crate) fn children_mut(&mut self) -> Vec<&mut LogicalOperator> {
        match self {
            // Optional single input
            Self::NodeScan(op) => op.input.as_deref_mut().into_iter().collect(),
            Self::EdgeScan(op) => op.input.as_deref_mut().into_iter().collect(),
            Self::TripleScan(op) => op.input.as_deref_mut().into_iter().collect(),
            Self::PathScan(op) => op.input.as_deref_mut().into_iter().collect(),
            Self::CreateNode(op) => op.input.as_deref_mut().into_iter().collect(),
            Self::InsertTriple(op) => op.input.as_deref_mut().into_iter().collect(),
            Self::DeleteTriple(op) => op.input.as_deref_mut().into_iter().collect(),

            // Single required input
            Self::Expand(op) => vec![&mut *op.input],
            Self::Filter(op) => vec![&mut *op.input],
            Self::Project(op) => vec![&mut *op.input],
            Self::Aggregate(op) => vec![&mut *op.input],
            Self::Limit(op) => vec![&mut *op.input],
            Self::Skip(op) => vec![&mut *op.input],
            Self::Sort(op) => vec![&mut *op.input],
            Self::Distinct(op) => vec![&mut *op.input],
            Self::Return(op) => vec![&mut *op.input],
            Self::Unwind(op) => vec![&mut *op.input],
            Self::Bind(op) => vec![&mut *op.input],
            Self::MapCollect(op) => vec![&mut *op.input],
            Self::ShortestPath(op) => vec![&mut *op.input],
            Self::Merge(op) => vec![&mut *op.input],
            Self::MergeRelationship(op) => vec![&mut *op.input],
            Self::CreateEdge(op) => vec![&mut *op.input],
            Self::CreateExternalEdge(op) => vec![&mut *op.input],
            Self::DeleteNode(op) => vec![&mut *op.input],
            Self::DeleteEdge(op) => vec![&mut *op.input],
            Self::SetProperty(op) => vec![&mut *op.input],
            Self::AddLabel(op) => vec![&mut *op.input],
            Self::RemoveLabel(op) => vec![&mut *op.input],
            Self::HorizontalAggregate(op) => vec![&mut *op.input],
            Self::Modify(op) => vec![&mut *op.where_clause],

            // Two children (left + right)
            Self::Join(op) => vec![&mut *op.left, &mut *op.right],
            Self::LeftJoin(op) => vec![&mut *op.left, &mut *op.right],
            Self::AntiJoin(op) => vec![&mut *op.left, &mut *op.right],
            Self::Except(op) => vec![&mut *op.left, &mut *op.right],
            Self::Intersect(op) => vec![&mut *op.left, &mut *op.right],
            Self::Otherwise(op) => vec![&mut *op.left, &mut *op.right],

            // Two children (input + subplan)
            Self::Apply(op) => vec![&mut *op.input, &mut *op.subplan],

            // Vec children
            Self::Union(op) => op.inputs.iter_mut().collect(),
            Self::MultiWayJoin(op) => op.inputs.iter_mut().collect(),

            // Leaf operators
            Self::Empty
            | Self::ParameterScan(_)
            | Self::CallProcedure(_)
            | Self::ClearGraph(_)
            | Self::CreateGraph(_)
            | Self::DropGraph(_)
            | Self::LoadGraph(_)
            | Self::CopyGraph(_)
            | Self::MoveGraph(_)
            | Self::AddGraph(_)
            | Self::CreatePropertyGraph(_)
            | Self::LoadData(_) => vec![],
        }
    }

    /// Les expressions que porte cet opérateur, PRIS SEUL.
    ///
    /// Sans bras « autre » : une variante ajoutée ne compile pas sans dire les siennes.
    /// `expressions_ne_ment_pas` vérifie qu'aucun champ n'est oublié.
    pub(crate) fn expressions(&self) -> Vec<&LogicalExpression> {
        fn valeurs(
            cles: &[(String, LogicalExpression)],
        ) -> impl Iterator<Item = &LogicalExpression> {
            cles.iter().map(|(_, valeur)| valeur)
        }
        fn cotes(conditions: &[JoinCondition]) -> impl Iterator<Item = &LogicalExpression> {
            conditions.iter().flat_map(|c| [&c.left, &c.right])
        }
        match self {
            Self::Filter(op) => vec![&op.predicate],
            Self::Unwind(op) => vec![&op.expression],
            Self::Bind(op) => vec![&op.expression],
            Self::Project(op) => op.projections.iter().map(|p| &p.expression).collect(),
            Self::Return(op) => op.items.iter().map(|item| &item.expression).collect(),
            Self::Sort(op) => op.keys.iter().map(|cle| &cle.expression).collect(),
            Self::Aggregate(op) => (op.group_by.iter())
                .chain(
                    (op.aggregates.iter()).flat_map(|a| a.expression.iter().chain(&a.expression2)),
                )
                .chain(&op.having)
                .collect(),
            Self::Join(op) => cotes(&op.conditions).collect(),
            Self::MultiWayJoin(op) => cotes(&op.conditions).collect(),
            Self::LeftJoin(op) => op.condition.iter().collect(),
            Self::CreateNode(op) => valeurs(&op.properties).collect(),
            Self::CreateEdge(op) => valeurs(&op.properties).collect(),
            Self::SetProperty(op) => valeurs(&op.properties).collect(),
            Self::Merge(op) => valeurs(&op.match_properties)
                .chain(valeurs(&op.on_create))
                .chain(valeurs(&op.on_match))
                .collect(),
            Self::MergeRelationship(op) => valeurs(&op.match_properties)
                .chain(valeurs(&op.on_create))
                .chain(valeurs(&op.on_match))
                .collect(),
            Self::CallProcedure(op) => op.arguments.iter().collect(),

            Self::NodeScan(_)
            | Self::EdgeScan(_)
            | Self::Expand(_)
            | Self::ShortestPath(_)
            | Self::ParameterScan(_)
            | Self::Limit(_)
            | Self::Skip(_)
            | Self::Distinct(_)
            | Self::MapCollect(_)
            | Self::HorizontalAggregate(_)
            | Self::AntiJoin(_)
            | Self::Union(_)
            | Self::Except(_)
            | Self::Intersect(_)
            | Self::Otherwise(_)
            | Self::Apply(_)
            | Self::Empty
            | Self::CreateExternalEdge(_)
            | Self::DeleteNode(_)
            | Self::DeleteEdge(_)
            | Self::AddLabel(_)
            | Self::RemoveLabel(_)
            | Self::LoadData(_)
            | Self::CreatePropertyGraph(_)
            // RDF : des composants de triplet, pas des expressions.
            | Self::TripleScan(_)
            | Self::PathScan(_)
            | Self::InsertTriple(_)
            | Self::DeleteTriple(_)
            | Self::Modify(_)
            | Self::ClearGraph(_)
            | Self::CreateGraph(_)
            | Self::DropGraph(_)
            | Self::LoadGraph(_)
            | Self::CopyGraph(_)
            | Self::MoveGraph(_)
            | Self::AddGraph(_) => Vec::new(),
        }
    }

    /// Les mêmes que [`Self::expressions`], dans le même ordre, à modifier.
    pub(crate) fn expressions_mut(&mut self) -> Vec<&mut LogicalExpression> {
        fn valeurs(
            cles: &mut [(String, LogicalExpression)],
        ) -> impl Iterator<Item = &mut LogicalExpression> {
            cles.iter_mut().map(|(_, valeur)| valeur)
        }
        fn cotes(conditions: &mut [JoinCondition]) -> impl Iterator<Item = &mut LogicalExpression> {
            (conditions.iter_mut()).flat_map(|c| [&mut c.left, &mut c.right])
        }
        match self {
            Self::Filter(op) => vec![&mut op.predicate],
            Self::Unwind(op) => vec![&mut op.expression],
            Self::Bind(op) => vec![&mut op.expression],
            Self::Project(op) => op.projections.iter_mut().map(|p| &mut p.expression).collect(),
            Self::Return(op) => op.items.iter_mut().map(|item| &mut item.expression).collect(),
            Self::Sort(op) => op.keys.iter_mut().map(|cle| &mut cle.expression).collect(),
            Self::Aggregate(op) => (op.group_by.iter_mut())
                .chain(
                    (op.aggregates.iter_mut()).flat_map(|a| a.expression.iter_mut().chain(&mut a.expression2)),
                )
                .chain(&mut op.having)
                .collect(),
            Self::Join(op) => cotes(&mut op.conditions).collect(),
            Self::MultiWayJoin(op) => cotes(&mut op.conditions).collect(),
            Self::LeftJoin(op) => op.condition.iter_mut().collect(),
            Self::CreateNode(op) => valeurs(&mut op.properties).collect(),
            Self::CreateEdge(op) => valeurs(&mut op.properties).collect(),
            Self::SetProperty(op) => valeurs(&mut op.properties).collect(),
            Self::Merge(op) => valeurs(&mut op.match_properties)
                .chain(valeurs(&mut op.on_create))
                .chain(valeurs(&mut op.on_match))
                .collect(),
            Self::MergeRelationship(op) => valeurs(&mut op.match_properties)
                .chain(valeurs(&mut op.on_create))
                .chain(valeurs(&mut op.on_match))
                .collect(),
            Self::CallProcedure(op) => op.arguments.iter_mut().collect(),

            Self::NodeScan(_)
            | Self::EdgeScan(_)
            | Self::Expand(_)
            | Self::ShortestPath(_)
            | Self::ParameterScan(_)
            | Self::Limit(_)
            | Self::Skip(_)
            | Self::Distinct(_)
            | Self::MapCollect(_)
            | Self::HorizontalAggregate(_)
            | Self::AntiJoin(_)
            | Self::Union(_)
            | Self::Except(_)
            | Self::Intersect(_)
            | Self::Otherwise(_)
            | Self::Apply(_)
            | Self::Empty
            | Self::CreateExternalEdge(_)
            | Self::DeleteNode(_)
            | Self::DeleteEdge(_)
            | Self::AddLabel(_)
            | Self::RemoveLabel(_)
            | Self::LoadData(_)
            | Self::CreatePropertyGraph(_)
            // RDF : des composants de triplet, pas des expressions.
            | Self::TripleScan(_)
            | Self::PathScan(_)
            | Self::InsertTriple(_)
            | Self::DeleteTriple(_)
            | Self::Modify(_)
            | Self::ClearGraph(_)
            | Self::CreateGraph(_)
            | Self::DropGraph(_)
            | Self::LoadGraph(_)
            | Self::CopyGraph(_)
            | Self::MoveGraph(_)
            | Self::AddGraph(_) => Vec::new(),
        }
    }

    /// Returns a compact display label for this operator, used in PROFILE output.
    #[must_use]
    pub fn display_label(&self) -> String {
        match self {
            Self::NodeScan(op) => {
                let label = op.label.as_deref().unwrap_or("*");
                format!("{}:{}", op.variable, label)
            }
            Self::EdgeScan(op) => {
                let types = if op.edge_types.is_empty() {
                    "*".to_string()
                } else {
                    op.edge_types.join("|")
                };
                format!("{}:{}", op.variable, types)
            }
            Self::Expand(op) => {
                let types = if op.edge_types.is_empty() {
                    "*".to_string()
                } else {
                    op.edge_types.join("|")
                };
                let dir = match op.direction {
                    ExpandDirection::Outgoing => "->",
                    ExpandDirection::Incoming => "<-",
                    ExpandDirection::Both => "--",
                };
                format!(
                    "({from}){dir}[:{types}]{dir}({to})",
                    from = op.from_variable,
                    to = op.to_variable,
                )
            }
            Self::Filter(op) => {
                let hint = match &op.pushdown_hint {
                    Some(PushdownHint::IndexLookup { property }) => {
                        format!(" [index: {property}]")
                    }
                    Some(PushdownHint::RangeScan { property }) => {
                        format!(" [range: {property}]")
                    }
                    Some(PushdownHint::LabelFirst) => " [label-first]".to_string(),
                    Some(PushdownHint::SourceCap { count }) => {
                        format!(" [cap: {count}]")
                    }
                    None => String::new(),
                };
                format!("{}{hint}", fmt_expr(&op.predicate))
            }
            Self::Project(op) => {
                let cols: Vec<String> = op
                    .projections
                    .iter()
                    .map(|p| match &p.alias {
                        Some(alias) => alias.clone(),
                        None => fmt_expr(&p.expression),
                    })
                    .collect();
                cols.join(", ")
            }
            Self::Join(op) => format!("{:?}", op.join_type),
            Self::Aggregate(op) => {
                let groups: Vec<String> = op.group_by.iter().map(fmt_expr).collect();
                format!("group: [{}]", groups.join(", "))
            }
            Self::Limit(op) => format!("{}", op.count),
            Self::Skip(op) => format!("{}", op.count),
            Self::Sort(op) => {
                let keys: Vec<String> = op
                    .keys
                    .iter()
                    .map(|k| {
                        let dir = match k.order {
                            SortOrder::Ascending => "ASC",
                            SortOrder::Descending => "DESC",
                        };
                        format!("{} {dir}", fmt_expr(&k.expression))
                    })
                    .collect();
                keys.join(", ")
            }
            Self::Distinct(_) => String::new(),
            Self::Return(op) => {
                let items: Vec<String> = op
                    .items
                    .iter()
                    .map(|item| match &item.alias {
                        Some(alias) => alias.clone(),
                        None => fmt_expr(&item.expression),
                    })
                    .collect();
                items.join(", ")
            }
            Self::Union(op) => format!("{} branches", op.inputs.len()),
            Self::MultiWayJoin(op) => {
                format!("{} inputs", op.inputs.len())
            }
            Self::LeftJoin(_) => String::new(),
            Self::AntiJoin(_) => String::new(),
            Self::Unwind(op) => op.variable.clone(),
            Self::Bind(op) => op.variable.clone(),
            Self::MapCollect(op) => op.alias.clone(),
            Self::ShortestPath(op) => {
                format!("{} -> {}", op.source_var, op.target_var)
            }
            Self::Merge(op) => op.variable.clone(),
            Self::MergeRelationship(op) => op.variable.clone(),
            Self::CreateNode(op) => {
                let labels = op.labels.join(":");
                format!("{}:{labels}", op.variable)
            }
            Self::CreateEdge(op) => {
                format!(
                    "[{}:{}]",
                    op.variable.as_deref().unwrap_or("?"),
                    op.edge_type
                )
            }
            Self::DeleteNode(op) => op.variable.clone(),
            Self::DeleteEdge(op) => op.variable.clone(),
            Self::SetProperty(op) => op.variable.clone(),
            Self::AddLabel(op) => {
                let labels = op.labels.join(":");
                format!("{}:{labels}", op.variable)
            }
            Self::RemoveLabel(op) => {
                let labels = op.labels.join(":");
                format!("{}:{labels}", op.variable)
            }
            Self::CallProcedure(op) => op.name.join("."),
            Self::LoadData(op) => format!("{} AS {}", op.path, op.variable),
            Self::Apply(_) => String::new(),
            _ => String::new(),
        }
    }
}

impl LogicalOperator {
    /// Formats this operator tree as a human-readable plan for EXPLAIN output.
    pub fn explain_tree(&self) -> String {
        let mut output = String::new();
        self.fmt_tree(&mut output, 0);
        output
    }

    fn fmt_tree(&self, out: &mut String, depth: usize) {
        use std::fmt::Write;

        let indent = "  ".repeat(depth);
        match self {
            Self::NodeScan(op) => {
                let label = op.label.as_deref().unwrap_or("*");
                let _ = writeln!(out, "{indent}NodeScan ({var}:{label})", var = op.variable);
                if let Some(input) = &op.input {
                    input.fmt_tree(out, depth + 1);
                }
            }
            Self::EdgeScan(op) => {
                let types = if op.edge_types.is_empty() {
                    "*".to_string()
                } else {
                    op.edge_types.join("|")
                };
                let _ = writeln!(out, "{indent}EdgeScan ({var}:{types})", var = op.variable);
            }
            Self::Expand(op) => {
                let types = if op.edge_types.is_empty() {
                    "*".to_string()
                } else {
                    op.edge_types.join("|")
                };
                let dir = match op.direction {
                    ExpandDirection::Outgoing => "->",
                    ExpandDirection::Incoming => "<-",
                    ExpandDirection::Both => "--",
                };
                let hops = match (op.min_hops, op.max_hops) {
                    (1, Some(1)) if !op.repeated => String::new(),
                    (min, Some(max)) if min == max => format!("*{min}"),
                    (min, Some(max)) => format!("*{min}..{max}"),
                    (min, None) => format!("*{min}.."),
                };
                let _ = writeln!(
                    out,
                    "{indent}Expand ({from}){dir}[:{types}{hops}]{dir}({to})",
                    from = op.from_variable,
                    to = op.to_variable,
                );
                op.input.fmt_tree(out, depth + 1);
            }
            Self::Filter(op) => {
                let hint = match &op.pushdown_hint {
                    Some(PushdownHint::IndexLookup { property }) => {
                        format!(" [index: {property}]")
                    }
                    Some(PushdownHint::RangeScan { property }) => {
                        format!(" [range: {property}]")
                    }
                    Some(PushdownHint::LabelFirst) => " [label-first]".to_string(),
                    Some(PushdownHint::SourceCap { count }) => {
                        format!(" [cap: {count}]")
                    }
                    None => String::new(),
                };
                let _ = writeln!(
                    out,
                    "{indent}Filter ({expr}){hint}",
                    expr = fmt_expr(&op.predicate)
                );
                op.input.fmt_tree(out, depth + 1);
            }
            Self::Project(op) => {
                let cols: Vec<String> = op
                    .projections
                    .iter()
                    .map(|p| {
                        let expr = fmt_expr(&p.expression);
                        match &p.alias {
                            Some(alias) => format!("{expr} AS {alias}"),
                            None => expr,
                        }
                    })
                    .collect();
                let _ = writeln!(out, "{indent}Project ({cols})", cols = cols.join(", "));
                op.input.fmt_tree(out, depth + 1);
            }
            Self::Join(op) => {
                let _ = writeln!(out, "{indent}Join ({ty:?})", ty = op.join_type);
                op.left.fmt_tree(out, depth + 1);
                op.right.fmt_tree(out, depth + 1);
            }
            Self::Aggregate(op) => {
                let groups: Vec<String> = op.group_by.iter().map(fmt_expr).collect();
                let aggs: Vec<String> = op
                    .aggregates
                    .iter()
                    .map(|a| {
                        let func = format!("{:?}", a.function).to_lowercase();
                        match &a.alias {
                            Some(alias) => format!("{func}(...) AS {alias}"),
                            None => format!("{func}(...)"),
                        }
                    })
                    .collect();
                let _ = writeln!(
                    out,
                    "{indent}Aggregate (group: [{groups}], aggs: [{aggs}])",
                    groups = groups.join(", "),
                    aggs = aggs.join(", "),
                );
                op.input.fmt_tree(out, depth + 1);
            }
            Self::Limit(op) => {
                let _ = writeln!(out, "{indent}Limit ({})", op.count);
                op.input.fmt_tree(out, depth + 1);
            }
            Self::Skip(op) => {
                let _ = writeln!(out, "{indent}Skip ({})", op.count);
                op.input.fmt_tree(out, depth + 1);
            }
            Self::Sort(op) => {
                let keys: Vec<String> = op
                    .keys
                    .iter()
                    .map(|k| {
                        let dir = match k.order {
                            SortOrder::Ascending => "ASC",
                            SortOrder::Descending => "DESC",
                        };
                        format!("{} {dir}", fmt_expr(&k.expression))
                    })
                    .collect();
                let _ = writeln!(out, "{indent}Sort ({keys})", keys = keys.join(", "));
                op.input.fmt_tree(out, depth + 1);
            }
            Self::Distinct(op) => {
                let _ = writeln!(out, "{indent}Distinct");
                op.input.fmt_tree(out, depth + 1);
            }
            Self::Return(op) => {
                let items: Vec<String> = op
                    .items
                    .iter()
                    .map(|item| {
                        let expr = fmt_expr(&item.expression);
                        match &item.alias {
                            Some(alias) => format!("{expr} AS {alias}"),
                            None => expr,
                        }
                    })
                    .collect();
                let distinct = if op.distinct { " DISTINCT" } else { "" };
                let _ = writeln!(
                    out,
                    "{indent}Return{distinct} ({items})",
                    items = items.join(", ")
                );
                op.input.fmt_tree(out, depth + 1);
            }
            Self::Union(op) => {
                let _ = writeln!(out, "{indent}Union ({n} branches)", n = op.inputs.len());
                for input in &op.inputs {
                    input.fmt_tree(out, depth + 1);
                }
            }
            Self::MultiWayJoin(op) => {
                let vars = op.shared_variables.join(", ");
                let _ = writeln!(
                    out,
                    "{indent}MultiWayJoin ({n} inputs, shared: [{vars}])",
                    n = op.inputs.len()
                );
                for input in &op.inputs {
                    input.fmt_tree(out, depth + 1);
                }
            }
            Self::LeftJoin(op) => {
                if let Some(cond) = &op.condition {
                    let _ = writeln!(out, "{indent}LeftJoin (condition: {})", fmt_expr(cond));
                } else {
                    let _ = writeln!(out, "{indent}LeftJoin");
                }
                op.left.fmt_tree(out, depth + 1);
                op.right.fmt_tree(out, depth + 1);
            }
            Self::AntiJoin(op) => {
                let _ = writeln!(out, "{indent}AntiJoin");
                op.left.fmt_tree(out, depth + 1);
                op.right.fmt_tree(out, depth + 1);
            }
            Self::Unwind(op) => {
                let _ = writeln!(out, "{indent}Unwind ({var})", var = op.variable);
                op.input.fmt_tree(out, depth + 1);
            }
            Self::Bind(op) => {
                let _ = writeln!(out, "{indent}Bind ({var})", var = op.variable);
                op.input.fmt_tree(out, depth + 1);
            }
            Self::MapCollect(op) => {
                let _ = writeln!(
                    out,
                    "{indent}MapCollect ({key} -> {val} AS {alias})",
                    key = op.key_var,
                    val = op.value_var,
                    alias = op.alias
                );
                op.input.fmt_tree(out, depth + 1);
            }
            Self::Apply(op) => {
                let _ = writeln!(out, "{indent}Apply");
                op.input.fmt_tree(out, depth + 1);
                op.subplan.fmt_tree(out, depth + 1);
            }
            Self::Except(op) => {
                let all = if op.all { " ALL" } else { "" };
                let _ = writeln!(out, "{indent}Except{all}");
                op.left.fmt_tree(out, depth + 1);
                op.right.fmt_tree(out, depth + 1);
            }
            Self::Intersect(op) => {
                let all = if op.all { " ALL" } else { "" };
                let _ = writeln!(out, "{indent}Intersect{all}");
                op.left.fmt_tree(out, depth + 1);
                op.right.fmt_tree(out, depth + 1);
            }
            Self::Otherwise(op) => {
                let _ = writeln!(out, "{indent}Otherwise");
                op.left.fmt_tree(out, depth + 1);
                op.right.fmt_tree(out, depth + 1);
            }
            Self::ShortestPath(op) => {
                let garde = match (op.selection.count, op.all_paths) {
                    (1, _) => String::new(),
                    (n, false) => format!(", {n} paths"),
                    (n, true) => format!(", {n} lengths"),
                };
                let _ = writeln!(
                    out,
                    "{indent}ShortestPath ({from} -> {to}{garde})",
                    from = op.source_var,
                    to = op.target_var
                );
                op.input.fmt_tree(out, depth + 1);
            }
            Self::Merge(op) => {
                let _ = writeln!(out, "{indent}Merge ({var})", var = op.variable);
                op.input.fmt_tree(out, depth + 1);
            }
            Self::MergeRelationship(op) => {
                let _ = writeln!(out, "{indent}MergeRelationship ({var})", var = op.variable);
                op.input.fmt_tree(out, depth + 1);
            }
            Self::CreateNode(op) => {
                let labels = op.labels.join(":");
                let _ = writeln!(
                    out,
                    "{indent}CreateNode ({var}:{labels})",
                    var = op.variable
                );
                if let Some(input) = &op.input {
                    input.fmt_tree(out, depth + 1);
                }
            }
            Self::CreateExternalEdge(op) => {
                let hote = op.to_host.as_deref().unwrap_or("");
                let _ = writeln!(
                    out,
                    "{indent}CreateExternalEdge{merge} ({from})-[:{ty}]->ref({hote:?}, {store:?}, {key:?})",
                    merge = if op.merge { " (merge)" } else { "" },
                    from = op.from_variable,
                    ty = op.edge_type,
                    store = op.to_store,
                    key = op.to_key
                );
                op.input.fmt_tree(out, depth + 1);
            }
            Self::CreateEdge(op) => {
                let var = op.variable.as_deref().unwrap_or("?");
                let _ = writeln!(
                    out,
                    "{indent}CreateEdge ({from})-[{var}:{ty}]->({to})",
                    from = op.from_variable,
                    ty = op.edge_type,
                    to = op.to_variable
                );
                op.input.fmt_tree(out, depth + 1);
            }
            Self::DeleteNode(op) => {
                let _ = writeln!(out, "{indent}DeleteNode ({var})", var = op.variable);
                op.input.fmt_tree(out, depth + 1);
            }
            Self::DeleteEdge(op) => {
                let _ = writeln!(out, "{indent}DeleteEdge ({var})", var = op.variable);
                op.input.fmt_tree(out, depth + 1);
            }
            Self::SetProperty(op) => {
                let props: Vec<String> = op
                    .properties
                    .iter()
                    .map(|(k, _)| format!("{}.{k}", op.variable))
                    .collect();
                let _ = writeln!(
                    out,
                    "{indent}SetProperty ({props})",
                    props = props.join(", ")
                );
                op.input.fmt_tree(out, depth + 1);
            }
            Self::AddLabel(op) => {
                let labels = op.labels.join(":");
                let _ = writeln!(out, "{indent}AddLabel ({var}:{labels})", var = op.variable);
                op.input.fmt_tree(out, depth + 1);
            }
            Self::RemoveLabel(op) => {
                let labels = op.labels.join(":");
                let _ = writeln!(
                    out,
                    "{indent}RemoveLabel ({var}:{labels})",
                    var = op.variable
                );
                op.input.fmt_tree(out, depth + 1);
            }
            Self::CallProcedure(op) => {
                let _ = writeln!(
                    out,
                    "{indent}CallProcedure ({name})",
                    name = op.name.join(".")
                );
            }
            Self::LoadData(op) => {
                let format_name = match op.format {
                    LoadDataFormat::Csv => "LoadCsv",
                    LoadDataFormat::Jsonl => "LoadJsonl",
                    LoadDataFormat::Parquet => "LoadParquet",
                };
                let headers = if op.with_headers && op.format == LoadDataFormat::Csv {
                    " WITH HEADERS"
                } else {
                    ""
                };
                let _ = writeln!(
                    out,
                    "{indent}{format_name}{headers} ('{path}' AS {var})",
                    path = op.path,
                    var = op.variable,
                );
            }
            Self::TripleScan(op) => {
                let _ = writeln!(
                    out,
                    "{indent}TripleScan ({s} {p} {o})",
                    s = fmt_triple_component(&op.subject),
                    p = fmt_triple_component(&op.predicate),
                    o = fmt_triple_component(&op.object)
                );
                if let Some(input) = &op.input {
                    input.fmt_tree(out, depth + 1);
                }
            }
            Self::PathScan(op) => {
                let _ = writeln!(
                    out,
                    "{indent}PathScan ({s} {p} {o})",
                    s = fmt_triple_component(&op.subject),
                    p = op.path,
                    o = fmt_triple_component(&op.object)
                );
                if let Some(input) = &op.input {
                    input.fmt_tree(out, depth + 1);
                }
            }
            Self::Empty => {
                let _ = writeln!(out, "{indent}Empty");
            }
            // Remaining operators: show a simple name
            _ => {
                let _ = writeln!(out, "{indent}{:?}", std::mem::discriminant(self));
            }
        }
    }
}

/// Format a logical expression compactly for EXPLAIN output.
fn fmt_expr(expr: &LogicalExpression) -> String {
    match expr {
        LogicalExpression::Variable(name) => name.clone(),
        LogicalExpression::Property { variable, property } => format!("{variable}.{property}"),
        LogicalExpression::Literal(val) => fmt_constante(val),
        LogicalExpression::Binary { left, op, right } => {
            format!("{} {op:?} {}", fmt_expr(left), fmt_expr(right))
        }
        LogicalExpression::Unary { op, operand } => {
            format!("{op:?} {}", fmt_expr(operand))
        }
        LogicalExpression::FunctionCall { name, args, .. } => {
            let arg_strs: Vec<String> = args.iter().map(fmt_expr).collect();
            format!("{name}({})", arg_strs.join(", "))
        }
        _ => format!("{expr:?}"),
    }
}

/// Format a triple component for EXPLAIN output.
fn fmt_triple_component(comp: &TripleComponent) -> String {
    match comp {
        TripleComponent::Variable(name) => format!("?{name}"),
        TripleComponent::Iri(iri) => format!("<{iri}>"),
        TripleComponent::Literal(val) => fmt_constante(val),
    }
}

/// Une constante de la requête. Un terme RDF s'écrit comme en N-Triples.
fn fmt_constante(valeur: &Value) -> String {
    #[cfg(any(feature = "rdf", feature = "sparql"))]
    if let Some(terme) = super::rdf_valeur::lisible(valeur) {
        return terme;
    }
    valeur.to_string()
}

/// Scan nodes from the graph.
#[derive(Debug, Clone)]
pub struct NodeScanOp {
    /// Variable name to bind the node to.
    pub variable: String,
    /// Optional label filter.
    pub label: Option<String>,
    /// Child operator (if any, for chained patterns).
    pub input: Option<Box<LogicalOperator>>,
    /// (2026-08-31) Hint de pushdown posé par l'annotation (RUN 21) :
    /// `SourceCap` borne le scan quand un Limit est au-dessus d'un Expand.
    pub pushdown_hint: Option<PushdownHint>,
}

/// Scan edges from the graph.
#[derive(Debug, Clone)]
pub struct EdgeScanOp {
    /// Variable name to bind the edge to.
    pub variable: String,
    /// Edge type filter (empty = match all types).
    pub edge_types: Vec<String>,
    /// Child operator (if any).
    pub input: Option<Box<LogicalOperator>>,
}

/// Path traversal mode for variable-length expansion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PathMode {
    /// Allows repeated nodes and edges (default).
    #[default]
    Walk,
    /// No repeated edges.
    Trail,
    /// No repeated nodes except endpoints.
    Simple,
    /// No repeated nodes at all.
    Acyclic,
}

/// (obrain#189) Marqueur des colonnes internes de segment d'un chemin nomme compose.
///
/// Renvoie la plus petite chaine `\u{1}seg{k}\u{1}` qui n'apparait PAS dans le
/// texte de la requete. Preuve que cela suffit a exclure toute collision avec
/// un identifiant utilisateur : un identifiant entre accents graves est une
/// sous-chaine du texte, ou ses `` doubles ont ete reduits a un accent grave ;
/// le marqueur ne contient aucun accent grave, donc un identifiant qui le
/// contiendrait ferait apparaitre le marqueur dans le texte, ce qui est exclu.
/// Aucun identifiant accepte, U+0001 compris, n'est donc refuse.
#[must_use]
pub(crate) fn marqueur_segment_pour(texte_requete: &str) -> String {
    let mut k = 0usize;
    loop {
        let marqueur = format!("\u{1}seg{k}\u{1}");
        if !texte_requete.contains(&marqueur) {
            return marqueur;
        }
        k += 1;
    }
}

/// Alias interne du segment de rang `rang` d'un chemin nomme `base`.
#[must_use]
pub(crate) fn alias_segment(base: &str, rang: usize, marqueur: &str) -> String {
    format!("{base}{marqueur}{rang}")
}

/// Le chemin que nomme l'alias d'un segment, et le rang où celui-ci s'écrit. Le segment que le plan
/// parcourt en dernier porte le nom seul : son rang est celui qui manque ([`rang_qui_manque`]).
#[must_use]
pub(crate) fn lire_alias_de_segment<'a>(
    alias: &'a str,
    marqueur: &str,
) -> (&'a str, Option<usize>) {
    match alias.split_once(marqueur) {
        Some((base, rang)) => (base, rang.parse().ok()),
        None => (alias, None),
    }
}

/// Le premier rang que n'a aucun des `autres` segments du chemin.
#[must_use]
pub(crate) fn rang_qui_manque(autres: &HashSet<usize>) -> usize {
    let mut rangs = 0..=autres.len();
    rangs
        .find(|rang| !autres.contains(rang))
        .unwrap_or_default()
}

/// Expand from nodes to their neighbors.
#[derive(Debug, Clone)]
pub struct ExpandOp {
    /// Source node variable.
    pub from_variable: String,
    /// Target node variable to bind.
    pub to_variable: String,
    /// Edge variable to bind (optional).
    pub edge_variable: Option<String>,
    /// Direction of expansion.
    pub direction: ExpandDirection,
    /// Edge type filter (empty = match all types, multiple = match any).
    pub edge_types: Vec<String>,
    /// Minimum hops (for variable-length patterns).
    pub min_hops: u32,
    /// Maximum hops (for variable-length patterns).
    pub max_hops: Option<u32>,
    /// `-[r*1..1]->`: the edge variable is the list of the path's relationships, as with any
    /// written length, even though there is always one.
    pub repeated: bool,
    /// Input operator.
    pub input: Box<LogicalOperator>,
    /// Path alias for variable-length patterns (e.g., `p` in `p = (a)-[*1..3]->(b)`).
    /// When set, a path length column will be output under this name.
    pub path_alias: Option<String>,
    /// Path traversal mode (WALK, TRAIL, SIMPLE, ACYCLIC).
    pub path_mode: PathMode,
    /// The pattern is written from `to_variable` to `from_variable`: the list of relationships
    /// and the named path are given in that order.
    pub backwards: bool,
}

impl ExpandOp {
    /// A single relationship, which the edge variable designates itself.
    pub(crate) fn une_seule_relation(&self) -> bool {
        self.min_hops == 1 && self.max_hops == Some(1) && !self.repeated
    }
}

/// Direction for edge expansion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExpandDirection {
    /// Follow outgoing edges.
    Outgoing,
    /// Follow incoming edges.
    Incoming,
    /// Follow edges in either direction.
    Both,
}

/// Join two inputs.
#[derive(Debug, Clone)]
pub struct JoinOp {
    /// Left input.
    pub left: Box<LogicalOperator>,
    /// Right input.
    pub right: Box<LogicalOperator>,
    /// Join type.
    pub join_type: JoinType,
    /// Join conditions.
    pub conditions: Vec<JoinCondition>,
}

/// Join type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinType {
    /// Inner join.
    Inner,
    /// Left outer join.
    Left,
    /// Right outer join.
    Right,
    /// Full outer join.
    Full,
    /// Cross join (Cartesian product).
    Cross,
    /// Semi join (returns left rows with matching right rows).
    Semi,
    /// Anti join (returns left rows without matching right rows).
    Anti,
}

/// A join condition.
#[derive(Debug, Clone)]
pub struct JoinCondition {
    /// Left expression.
    pub left: LogicalExpression,
    /// Right expression.
    pub right: LogicalExpression,
}

/// Multi-way join for worst-case optimal joins (leapfrog).
///
/// Unlike binary `JoinOp`, this joins 3+ relations simultaneously
/// using the leapfrog trie join algorithm. Preferred for cyclic patterns
/// (triangles, cliques) where cascading binary joins hit O(N^2).
#[derive(Debug, Clone)]
pub struct MultiWayJoinOp {
    /// Input relations (one per relation in the join).
    pub inputs: Vec<LogicalOperator>,
    /// All pairwise join conditions.
    pub conditions: Vec<JoinCondition>,
    /// Variables shared across multiple inputs (intersection keys).
    pub shared_variables: Vec<String>,
}

/// Aggregate with grouping.
///
/// With neither key nor function, it reads its whole input and returns one row
/// without columns: that is how a `FOREACH` body ends.
#[derive(Debug, Clone)]
pub struct AggregateOp {
    /// Group by expressions.
    pub group_by: Vec<LogicalExpression>,
    /// Aggregate functions.
    pub aggregates: Vec<AggregateExpr>,
    /// Input operator.
    pub input: Box<LogicalOperator>,
    /// HAVING clause filter (applied after aggregation).
    pub having: Option<LogicalExpression>,
    /// Profil de spécification du dialecte d'entrée (obrain#196, D4) : décide
    /// la valeur de `sum` / `avg` sur ensemble vide. Chaque traducteur
    /// renseigne le sien ; il n'y a volontairement pas de `Default` pour que
    /// l'oubli soit une erreur de compilation, jamais un profil silencieux.
    pub semantics: AggregateSemantics,
}

/// Whether a horizontal aggregate operates on edges or nodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntityKind {
    /// Aggregate over edges in a path.
    Edge,
    /// Aggregate over nodes in a path.
    Node,
}

/// Per-row aggregation over a list-valued column (horizontal aggregation, GE09).
///
/// For each input row, reads a list of entity IDs from `list_column`, accesses
/// `property` on each entity, computes the aggregate, and emits the scalar result.
#[derive(Debug, Clone)]
pub struct HorizontalAggregateOp {
    /// The list column name (e.g., `_path_edges_p`).
    pub list_column: String,
    /// Whether the list contains edge IDs or node IDs.
    pub entity_kind: EntityKind,
    /// The aggregate function to apply.
    pub function: AggregateFunction,
    /// The property to access on each entity.
    pub property: String,
    /// Output alias for the result column.
    pub alias: String,
    /// Profil de spécification du dialecte d'entrée (obrain#196, D4).
    pub semantics: AggregateSemantics,
    /// Input operator.
    pub input: Box<LogicalOperator>,
}

/// An aggregate expression.
#[derive(Debug, Clone)]
pub struct AggregateExpr {
    /// Aggregate function.
    pub function: AggregateFunction,
    /// Expression to aggregate (first/only argument, y for binary set functions).
    pub expression: Option<LogicalExpression>,
    /// Second expression for binary set functions (x for COVAR, CORR, REGR_*).
    pub expression2: Option<LogicalExpression>,
    /// Whether to use DISTINCT.
    pub distinct: bool,
    /// Alias for the result.
    pub alias: Option<String>,
    /// Percentile parameter for PERCENTILE_DISC/PERCENTILE_CONT (0.0 to 1.0).
    pub percentile: Option<f64>,
    /// Separator string for GROUP_CONCAT / LISTAGG (defaults to space for GROUP_CONCAT, comma for LISTAGG).
    pub separator: Option<String>,
}

/// Aggregate function.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AggregateFunction {
    /// Count all rows (COUNT(*)).
    Count,
    /// Count non-null values (COUNT(expr)).
    CountNonNull,
    /// Sum values.
    Sum,
    /// Average values.
    Avg,
    /// Minimum value.
    Min,
    /// Maximum value.
    Max,
    /// Collect into list.
    Collect,
    /// Sample standard deviation (STDEV).
    StdDev,
    /// Population standard deviation (STDEVP).
    StdDevPop,
    /// Sample variance (VAR_SAMP / VARIANCE).
    Variance,
    /// Population variance (VAR_POP).
    VariancePop,
    /// Discrete percentile (PERCENTILE_DISC).
    PercentileDisc,
    /// Continuous percentile (PERCENTILE_CONT).
    PercentileCont,
    /// Concatenate values with separator (GROUP_CONCAT).
    GroupConcat,
    /// Return an arbitrary value from the group (SAMPLE).
    Sample,
    /// The value of a group's only row, or NULL without a row. A second row is an error: the
    /// planner lifts `VALUE { … }` into it, no query names it.
    Single,
    /// Sample covariance (COVAR_SAMP(y, x)).
    CovarSamp,
    /// Population covariance (COVAR_POP(y, x)).
    CovarPop,
    /// Pearson correlation coefficient (CORR(y, x)).
    Corr,
    /// Regression slope (REGR_SLOPE(y, x)).
    RegrSlope,
    /// Regression intercept (REGR_INTERCEPT(y, x)).
    RegrIntercept,
    /// Coefficient of determination (REGR_R2(y, x)).
    RegrR2,
    /// Regression count of non-null pairs (REGR_COUNT(y, x)).
    RegrCount,
    /// Regression sum of squares for x (REGR_SXX(y, x)).
    RegrSxx,
    /// Regression sum of squares for y (REGR_SYY(y, x)).
    RegrSyy,
    /// Regression sum of cross-products (REGR_SXY(y, x)).
    RegrSxy,
    /// Regression average of x (REGR_AVGX(y, x)).
    RegrAvgx,
    /// Regression average of y (REGR_AVGY(y, x)).
    RegrAvgy,
}

/// Hint about how a filter will be executed at the physical level.
///
/// Set during EXPLAIN annotation to communicate pushdown decisions.
#[derive(Debug, Clone)]
pub enum PushdownHint {
    /// Equality predicate resolved via a property index.
    IndexLookup {
        /// The indexed property name.
        property: String,
    },
    /// Range predicate resolved via a range/btree index.
    RangeScan {
        /// The indexed property name.
        property: String,
    },
    /// No index available, but label narrows the scan before filtering.
    LabelFirst,
    /// (2026-08-31) CAP DE SOURCES — un `Limit(n)` au-dessus d'une chaîne
    /// `Limit → Return/Filter → Expand → NodeScan(label)` peut borner le
    /// scan amont : le NodeScan ne matérialise qu'un petit lot de sources au
    /// lieu de TOUT le label (mesuré : matérialiser 3 725 ids coûte ~1 ms
    /// même pour un `LIMIT 3` dont les résultats sortent dès la 3e source).
    /// Le facteur compense les sources rejetées par l'expand (pas d'arête du
    /// type demandé). Consommé par le planner pour choisir
    /// `nodes_by_label_capped`.
    SourceCap {
        /// Nombre de sources à demander au scan.
        count: usize,
    },
}

/// Filter rows based on a predicate.
#[derive(Debug, Clone)]
pub struct FilterOp {
    /// The filter predicate.
    pub predicate: LogicalExpression,
    /// Input operator.
    pub input: Box<LogicalOperator>,
    /// Optional hint about pushdown strategy (populated by EXPLAIN).
    pub pushdown_hint: Option<PushdownHint>,
}

/// Project specific columns.
#[derive(Debug, Clone)]
pub struct ProjectOp {
    /// Columns to project.
    pub projections: Vec<Projection>,
    /// Input operator.
    pub input: Box<LogicalOperator>,
    /// When true, all input columns are passed through and the explicit
    /// projections are appended as additional output columns. Used by GQL
    /// LET clauses which add bindings without replacing the existing scope.
    pub pass_through_input: bool,
}

/// A single projection (column selection or computation).
#[derive(Debug, Clone)]
pub struct Projection {
    /// Expression to compute.
    pub expression: LogicalExpression,
    /// Alias for the result.
    pub alias: Option<String>,
}

/// Limit the number of results.
#[derive(Debug, Clone)]
pub struct LimitOp {
    /// Maximum number of rows to return (literal or parameter reference).
    pub count: CountExpr,
    /// Input operator.
    pub input: Box<LogicalOperator>,
}

/// Skip a number of results.
#[derive(Debug, Clone)]
pub struct SkipOp {
    /// Number of rows to skip (literal or parameter reference).
    pub count: CountExpr,
    /// Input operator.
    pub input: Box<LogicalOperator>,
}

/// Sort results.
#[derive(Debug, Clone)]
pub struct SortOp {
    /// Sort keys.
    pub keys: Vec<SortKey>,
    /// Input operator.
    pub input: Box<LogicalOperator>,
}

/// A sort key.
#[derive(Debug, Clone)]
pub struct SortKey {
    /// Expression to sort by.
    pub expression: LogicalExpression,
    /// Sort order.
    pub order: SortOrder,
    /// Optional null ordering (NULLS FIRST / NULLS LAST).
    pub nulls: Option<NullsOrdering>,
}

/// Sort order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortOrder {
    /// Ascending order.
    Ascending,
    /// Descending order.
    Descending,
}

/// Null ordering for sort operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NullsOrdering {
    /// Nulls sort before all non-null values.
    First,
    /// Nulls sort after all non-null values.
    Last,
}

/// Remove duplicate results.
#[derive(Debug, Clone)]
pub struct DistinctOp {
    /// Input operator.
    pub input: Box<LogicalOperator>,
    /// Optional columns to use for deduplication.
    /// If None, all columns are used.
    pub columns: Option<Vec<String>>,
}

/// Create a new node.
#[derive(Debug, Clone)]
pub struct CreateNodeOp {
    /// Variable name to bind the created node to.
    pub variable: String,
    /// Labels for the new node.
    pub labels: Vec<String>,
    /// Properties for the new node.
    pub properties: Vec<(String, LogicalExpression)>,
    /// Input operator (for chained creates).
    pub input: Option<Box<LogicalOperator>>,
}

/// Create a new edge.
#[derive(Debug, Clone)]
pub struct CreateEdgeOp {
    /// Variable name to bind the created edge to.
    pub variable: Option<String>,
    /// Source node variable.
    pub from_variable: String,
    /// Target node variable.
    pub to_variable: String,
    /// Edge type.
    pub edge_type: String,
    /// Properties for the new edge.
    pub properties: Vec<(String, LogicalExpression)>,
    /// Input operator.
    pub input: Box<LogicalOperator>,
}

/// Delete a node.
#[derive(Debug, Clone)]
pub struct DeleteNodeOp {
    /// Variable of the node to delete.
    pub variable: String,
    /// Whether to detach (delete connected edges) before deleting.
    pub detach: bool,
    /// Input operator.
    pub input: Box<LogicalOperator>,
}

/// Delete an edge.
#[derive(Debug, Clone)]
pub struct DeleteEdgeOp {
    /// Variable of the edge to delete.
    pub variable: String,
    /// Input operator.
    pub input: Box<LogicalOperator>,
}

/// Set properties on a node or edge.
#[derive(Debug, Clone)]
pub struct SetPropertyOp {
    /// Variable of the entity to update.
    pub variable: String,
    /// Properties to set (name -> expression).
    pub properties: Vec<(String, LogicalExpression)>,
    /// Whether to replace all properties (vs. merge).
    pub replace: bool,
    /// Whether the target variable is an edge (vs. node).
    pub is_edge: bool,
    /// Whether the listed properties must be REMOVED (real key deletion)
    /// rather than assigned. `REMOVE n.x` compiles with `remove: true` so the
    /// executor calls `remove_*_property` (tombstone + `RemoveNodeProperty`
    /// WAL record) instead of writing a stored NULL. The property expressions
    /// are ignored on this path.
    pub remove: bool,
    /// Input operator.
    pub input: Box<LogicalOperator>,
}

/// Add labels to a node.
#[derive(Debug, Clone)]
pub struct AddLabelOp {
    /// Variable of the node to update.
    pub variable: String,
    /// Labels to add.
    pub labels: Vec<String>,
    /// Input operator.
    pub input: Box<LogicalOperator>,
}

/// Remove labels from a node.
#[derive(Debug, Clone)]
pub struct RemoveLabelOp {
    /// Variable of the node to update.
    pub variable: String,
    /// Labels to remove.
    pub labels: Vec<String>,
    /// Input operator.
    pub input: Box<LogicalOperator>,
}

// ==================== RDF/SPARQL Operators ====================

/// Scan RDF triples matching a pattern.
#[derive(Debug, Clone)]
pub struct TripleScanOp {
    /// Subject pattern (variable name or IRI).
    pub subject: TripleComponent,
    /// Predicate pattern (variable name or IRI).
    pub predicate: TripleComponent,
    /// Object pattern (variable name, IRI, or literal).
    pub object: TripleComponent,
    /// Named graph (optional).
    pub graph: Option<TripleComponent>,
    /// Input operator (for chained patterns).
    pub input: Option<Box<LogicalOperator>>,
}

/// Nodes linked by a property path of any length, followed in the RDF store.
#[derive(Debug, Clone)]
pub struct PathScanOp {
    /// Start of the path (variable name, IRI, or literal).
    pub subject: TripleComponent,
    /// The path to follow.
    pub path: RdfPath,
    /// End of the path (variable name, IRI, or literal).
    pub object: TripleComponent,
    /// Named graph (optional).
    pub graph: Option<TripleComponent>,
    /// Rows that may already bind the subject, the object or the graph.
    pub input: Option<Box<LogicalOperator>>,
}

/// A SPARQL property path (SPARQL 1.1, section 9.1).
#[derive(Debug, Clone, PartialEq)]
pub enum RdfPath {
    /// `iri`
    Predicate(String),
    /// `^path`
    Inverse(Box<RdfPath>),
    /// `path1 / path2`
    Sequence(Vec<RdfPath>),
    /// `path1 | path2`
    Alternative(Vec<RdfPath>),
    /// `!(iri1 | ^iri2)`: any predicate but these. `None`: this direction is not followed.
    Negated {
        /// The predicates excluded from subject to object.
        forward: Option<Vec<String>>,
        /// The predicates excluded from object to subject.
        inverse: Option<Vec<String>>,
    },
    /// `path?`, `path*` or `path+`.
    Repeat {
        /// The path to repeat.
        path: Box<RdfPath>,
        /// Whether a node reaches itself in zero steps.
        zero: bool,
        /// Whether the path may be followed more than once.
        many: bool,
    },
}

impl std::fmt::Display for RdfPath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        fn join(paths: &[RdfPath], sign: &str) -> String {
            let paths: Vec<String> = paths.iter().map(ToString::to_string).collect();
            paths.join(sign)
        }
        match self {
            Self::Predicate(iri) => write!(f, "<{iri}>"),
            Self::Inverse(path) => write!(f, "^{path}"),
            Self::Sequence(paths) => write!(f, "({})", join(paths, "/")),
            Self::Alternative(paths) => write!(f, "({})", join(paths, "|")),
            Self::Negated { forward, inverse } => {
                let excluded: Vec<String> = (forward.iter().flatten())
                    .map(|iri| format!("<{iri}>"))
                    .chain(inverse.iter().flatten().map(|iri| format!("^<{iri}>")))
                    .collect();
                write!(f, "!({})", excluded.join("|"))
            }
            Self::Repeat { path, zero, many } => {
                let sign = match (zero, many) {
                    (true, true) => "*",
                    (false, true) => "+",
                    _ => "?",
                };
                write!(f, "{path}{sign}")
            }
        }
    }
}

/// A component of a triple pattern.
#[derive(Debug, Clone)]
pub enum TripleComponent {
    /// A variable to bind.
    Variable(String),
    /// A constant IRI.
    Iri(String),
    /// A constant literal value.
    Literal(Value),
}

/// Union of multiple result sets.
#[derive(Debug, Clone)]
pub struct UnionOp {
    /// Inputs to union together.
    pub inputs: Vec<LogicalOperator>,
}

/// Set difference: rows in left that are not in right.
#[derive(Debug, Clone)]
pub struct ExceptOp {
    /// Left input.
    pub left: Box<LogicalOperator>,
    /// Right input (rows to exclude).
    pub right: Box<LogicalOperator>,
    /// If true, preserve duplicates (EXCEPT ALL); if false, deduplicate (EXCEPT DISTINCT).
    pub all: bool,
}

/// Set intersection: rows common to both inputs.
#[derive(Debug, Clone)]
pub struct IntersectOp {
    /// Left input.
    pub left: Box<LogicalOperator>,
    /// Right input.
    pub right: Box<LogicalOperator>,
    /// If true, preserve duplicates (INTERSECT ALL); if false, deduplicate (INTERSECT DISTINCT).
    pub all: bool,
}

/// Fallback operator: use left result if non-empty, otherwise use right.
#[derive(Debug, Clone)]
pub struct OtherwiseOp {
    /// Primary input (preferred).
    pub left: Box<LogicalOperator>,
    /// Fallback input (used only if left produces zero rows).
    pub right: Box<LogicalOperator>,
}

/// Apply (lateral join): evaluate a subplan for each row of the outer input.
///
/// The subplan can reference variables bound by the outer input. Results are
/// concatenated (cross-product per row).
#[derive(Debug, Clone)]
pub struct ApplyOp {
    /// Outer input providing rows.
    pub input: Box<LogicalOperator>,
    /// Subplan to evaluate per outer row.
    pub subplan: Box<LogicalOperator>,
    /// Variables imported from the outer scope into the inner plan.
    /// When non-empty, the planner injects these via `ParameterState`.
    pub shared_variables: Vec<String>,
    /// When true, uses left-join semantics: outer rows with no matching inner
    /// rows are emitted with NULLs for the inner columns (OPTIONAL CALL).
    pub optional: bool,
}

/// Parameter scan: leaf operator for correlated subquery inner plans.
///
/// Emits a single row containing the values injected from the outer Apply.
/// Column names correspond to the outer variables imported via WITH.
#[derive(Debug, Clone)]
pub struct ParameterScanOp {
    /// Column names for the injected parameters.
    pub columns: Vec<String>,
}

/// Left outer join for OPTIONAL patterns.
#[derive(Debug, Clone)]
pub struct LeftJoinOp {
    /// Left (required) input.
    pub left: Box<LogicalOperator>,
    /// Right (optional) input.
    pub right: Box<LogicalOperator>,
    /// Optional filter condition.
    pub condition: Option<LogicalExpression>,
}

/// Anti-join for MINUS patterns.
#[derive(Debug, Clone)]
pub struct AntiJoinOp {
    /// Left input (results to keep if no match on right).
    pub left: Box<LogicalOperator>,
    /// Right input (patterns to exclude).
    pub right: Box<LogicalOperator>,
}

/// Bind a variable to an expression.
#[derive(Debug, Clone)]
pub struct BindOp {
    /// Expression to compute.
    pub expression: LogicalExpression,
    /// Variable to bind the result to.
    pub variable: String,
    /// Input operator.
    pub input: Box<LogicalOperator>,
}

/// Unwind a list into individual rows.
///
/// For each input row, evaluates the expression (which should return a list)
/// and emits one row for each element in the list.
#[derive(Debug, Clone)]
pub struct UnwindOp {
    /// The list expression to unwind.
    pub expression: LogicalExpression,
    /// The variable name for each element.
    pub variable: String,
    /// Optional variable for 1-based element position (ORDINALITY).
    pub ordinality_var: Option<String>,
    /// Optional variable for 0-based element position (OFFSET).
    pub offset_var: Option<String>,
    /// Input operator.
    pub input: Box<LogicalOperator>,
}

/// Collect grouped key-value rows into a single Map value.
/// Used for Gremlin `groupCount()` semantics.
#[derive(Debug, Clone)]
pub struct MapCollectOp {
    /// Variable holding the map key.
    pub key_var: String,
    /// Variable holding the map value.
    pub value_var: String,
    /// Output variable alias.
    pub alias: String,
    /// Input operator (typically a grouped aggregate).
    pub input: Box<LogicalOperator>,
}

/// (2026-08-17, aretes inter-bases V1) Creation d'une arete EXTERNE.
///
/// La SOURCE est une variable liee de la base courante ; la CIBLE est une
/// ADRESSE `(to_host, to_store, to_key)` — jamais resolue a l'ecriture
/// (spec : une seule WAL, celle du store source). `merge = true` pour la
/// variante MERGE : idempotente, une arete identique n'est pas dupliquee.
/// Pas de variable d'arete ni de proprietes en V1.
#[derive(Debug, Clone)]
pub struct CreateExternalEdgeOp {
    /// Variable source (doit etre liee par l'amont).
    pub from_variable: String,
    /// Type d'arete.
    pub edge_type: String,
    /// Hote de la base cible (`None` = local ; multi-host reserve).
    pub to_host: Option<String>,
    /// Slug de la base cible.
    pub to_store: String,
    /// Clef du noeud cible (numerique = NodeId, sinon propriete "id").
    pub to_key: String,
    /// Variante MERGE (idempotente).
    pub merge: bool,
    /// Input operator.
    pub input: Box<LogicalOperator>,
}

/// Merge a pattern (match or create).
///
/// MERGE tries to match a pattern in the graph. If found, returns the existing
/// elements (optionally applying ON MATCH SET). If not found, creates the pattern
/// (optionally applying ON CREATE SET).
#[derive(Debug, Clone)]
pub struct MergeOp {
    /// The node to merge.
    pub variable: String,
    /// Labels to match/create.
    pub labels: Vec<String>,
    /// Properties that must match (used for both matching and creation).
    pub match_properties: Vec<(String, LogicalExpression)>,
    /// Properties to set on CREATE.
    pub on_create: Vec<(String, LogicalExpression)>,
    /// Properties to set on MATCH.
    pub on_match: Vec<(String, LogicalExpression)>,
    /// Boolean output column: whether the row's node was created, when something reads it.
    pub created_flag: Option<String>,
    /// Input operator.
    pub input: Box<LogicalOperator>,
}

/// Merge a relationship pattern (match or create between two bound nodes).
///
/// MERGE on a relationship tries to find an existing relationship of the given type
/// between the source and target nodes. If found, returns the existing relationship
/// (optionally applying ON MATCH SET). If not found, creates it (optionally applying
/// ON CREATE SET).
#[derive(Debug, Clone)]
pub struct MergeRelationshipOp {
    /// Variable to bind the relationship to.
    pub variable: String,
    /// Source node variable (must already be bound).
    pub source_variable: String,
    /// Target node variable (must already be bound).
    pub target_variable: String,
    /// `(a)-[r:R]-(b)`: a relationship in either direction matches. One is created from source
    /// to target.
    pub undirected: bool,
    /// Relationship type.
    pub edge_type: String,
    /// Properties that must match (used for both matching and creation).
    pub match_properties: Vec<(String, LogicalExpression)>,
    /// Properties to set on CREATE.
    pub on_create: Vec<(String, LogicalExpression)>,
    /// Properties to set on MATCH.
    pub on_match: Vec<(String, LogicalExpression)>,
    /// Boolean output column: whether the row's relationship was created, when something
    /// reads it.
    pub created_flag: Option<String>,
    /// Input operator.
    pub input: Box<LogicalOperator>,
}

/// Find shortest path between two nodes.
///
/// This operator uses Dijkstra's algorithm to find the shortest path(s)
/// between a source node and a target node, optionally filtered by edge type.
#[derive(Debug, Clone)]
pub struct ShortestPathOp {
    /// Input operator providing source/target nodes.
    pub input: Box<LogicalOperator>,
    /// Variable name for the source node.
    pub source_var: String,
    /// Variable name for the target node.
    pub target_var: String,
    /// Edge type filter (empty = match all types, multiple = match any).
    pub edge_types: Vec<String>,
    /// Direction of edge traversal.
    pub direction: ExpandDirection,
    /// Variable name to bind the path result.
    pub path_alias: String,
    /// La variable de relation du motif : la liste des relations du chemin, ou la relation d'un
    /// motif sans longueur variable.
    pub edge_variable: Option<String>,
    /// Whether to keep every path of a kept length (vs. just enough of them).
    pub all_paths: bool,
    /// Ce qu'on garde, au-delà d'un seul plus court chemin.
    pub selection: PathSelection,
    /// Longueur minimale du chemin.
    pub min_hops: u32,
    /// Longueur maximale (`None` : pas de borne).
    pub max_hops: Option<u32>,
}

impl ShortestPathOp {
    /// Le motif n'a qu'une relation, sans longueur variable : sa variable est cette relation, et
    /// non une liste.
    pub(crate) fn une_seule_relation(&self) -> bool {
        self.min_hops == 1 && self.max_hops == Some(1)
    }
}

/// Ce que garde un plus court chemin entre deux nœuds. Par défaut, un seul chemin : c'est
/// `shortestPath`. Les préfixes de GQL en gardent plus (`SHORTEST 3`, `ANY 2`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathSelection {
    /// Combien de chemins, du plus court au plus long. Avec `all_paths`, combien de longueurs
    /// différentes.
    pub count: usize,
    /// Ce qu'un chemin peut reprendre.
    pub path_mode: PathMode,
    /// Un nœud est relié à lui-même par une boucle du graphe, comme dans tout motif, et non par
    /// le seul chemin vide.
    pub cycles: bool,
}

impl Default for PathSelection {
    fn default() -> Self {
        Self {
            count: 1,
            path_mode: PathMode::Trail,
            cycles: false,
        }
    }
}

// ==================== SPARQL Update Operators ====================

/// Insert RDF triples.
#[derive(Debug, Clone)]
pub struct InsertTripleOp {
    /// Subject of the triple.
    pub subject: TripleComponent,
    /// Predicate of the triple.
    pub predicate: TripleComponent,
    /// Object of the triple.
    pub object: TripleComponent,
    /// Named graph (optional).
    pub graph: Option<String>,
    /// Input operator (provides variable bindings).
    pub input: Option<Box<LogicalOperator>>,
}

/// Delete RDF triples.
#[derive(Debug, Clone)]
pub struct DeleteTripleOp {
    /// Subject pattern.
    pub subject: TripleComponent,
    /// Predicate pattern.
    pub predicate: TripleComponent,
    /// Object pattern.
    pub object: TripleComponent,
    /// Named graph (optional).
    pub graph: Option<String>,
    /// Input operator (provides variable bindings).
    pub input: Option<Box<LogicalOperator>>,
}

/// SPARQL MODIFY operation (DELETE/INSERT WHERE).
///
/// Per SPARQL 1.1 Update spec, this operator:
/// 1. Evaluates the WHERE clause once to get bindings
/// 2. Applies DELETE templates using those bindings
/// 3. Applies INSERT templates using the SAME bindings
///
/// This ensures DELETE and INSERT see consistent data.
#[derive(Debug, Clone)]
pub struct ModifyOp {
    /// DELETE triple templates (patterns with variables).
    pub delete_templates: Vec<TripleTemplate>,
    /// INSERT triple templates (patterns with variables).
    pub insert_templates: Vec<TripleTemplate>,
    /// WHERE clause that provides variable bindings.
    pub where_clause: Box<LogicalOperator>,
    /// Named graph context (for WITH clause).
    pub graph: Option<String>,
}

/// A triple template for DELETE/INSERT operations.
#[derive(Debug, Clone)]
pub struct TripleTemplate {
    /// Subject (may be a variable).
    pub subject: TripleComponent,
    /// Predicate (may be a variable).
    pub predicate: TripleComponent,
    /// Object (may be a variable or literal).
    pub object: TripleComponent,
    /// Named graph (optional).
    pub graph: Option<String>,
}

/// Clear all triples from a graph.
#[derive(Debug, Clone)]
pub struct ClearGraphOp {
    /// Target graph (None = default graph, Some("") = all named, Some(iri) = specific graph).
    pub graph: Option<String>,
    /// Whether to silently ignore errors.
    pub silent: bool,
}

/// Create a new named graph.
#[derive(Debug, Clone)]
pub struct CreateGraphOp {
    /// IRI of the graph to create.
    pub graph: String,
    /// Whether to silently ignore if graph already exists.
    pub silent: bool,
}

/// Drop (remove) a named graph.
#[derive(Debug, Clone)]
pub struct DropGraphOp {
    /// Target graph (None = default graph).
    pub graph: Option<String>,
    /// Whether to silently ignore errors.
    pub silent: bool,
}

/// Load data from a URL into a graph.
#[derive(Debug, Clone)]
pub struct LoadGraphOp {
    /// Source URL to load data from.
    pub source: String,
    /// Destination graph (None = default graph).
    pub destination: Option<String>,
    /// Whether to silently ignore errors.
    pub silent: bool,
}

/// Copy triples from one graph to another.
#[derive(Debug, Clone)]
pub struct CopyGraphOp {
    /// Source graph.
    pub source: Option<String>,
    /// Destination graph.
    pub destination: Option<String>,
    /// Whether to silently ignore errors.
    pub silent: bool,
}

/// Move triples from one graph to another.
#[derive(Debug, Clone)]
pub struct MoveGraphOp {
    /// Source graph.
    pub source: Option<String>,
    /// Destination graph.
    pub destination: Option<String>,
    /// Whether to silently ignore errors.
    pub silent: bool,
}

/// Add (merge) triples from one graph to another.
#[derive(Debug, Clone)]
pub struct AddGraphOp {
    /// Source graph.
    pub source: Option<String>,
    /// Destination graph.
    pub destination: Option<String>,
    /// Whether to silently ignore errors.
    pub silent: bool,
}

// ==================== Vector Search Operators ====================

/// Vector distance/similarity metric for vector scan operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VectorMetric {
    /// Cosine similarity (1 - cosine_distance). Best for normalized embeddings.
    Cosine,
    /// Euclidean (L2) distance. Best when magnitude matters.
    Euclidean,
    /// Dot product. Best for maximum inner product search.
    DotProduct,
    /// Manhattan (L1) distance. Less sensitive to outliers.
    Manhattan,
}

/// Return results (terminal operator).
#[derive(Debug, Clone)]
pub struct ReturnOp {
    /// Items to return.
    pub items: Vec<ReturnItem>,
    /// Whether to return distinct results.
    pub distinct: bool,
    /// Input operator.
    pub input: Box<LogicalOperator>,
}

/// A single return item.
#[derive(Debug, Clone)]
pub struct ReturnItem {
    /// Expression to return.
    pub expression: LogicalExpression,
    /// Alias for the result column.
    pub alias: Option<String>,
}

/// Define a property graph schema (SQL/PGQ DDL).
#[derive(Debug, Clone)]
pub struct CreatePropertyGraphOp {
    /// Graph name.
    pub name: String,
    /// Node table schemas (label name + column definitions).
    pub node_tables: Vec<PropertyGraphNodeTable>,
    /// Edge table schemas (type name + column definitions + references).
    pub edge_tables: Vec<PropertyGraphEdgeTable>,
}

/// A node table in a property graph definition.
#[derive(Debug, Clone)]
pub struct PropertyGraphNodeTable {
    /// Table name (maps to a node label).
    pub name: String,
    /// Column definitions as (name, type_name) pairs.
    pub columns: Vec<(String, String)>,
}

/// An edge table in a property graph definition.
#[derive(Debug, Clone)]
pub struct PropertyGraphEdgeTable {
    /// Table name (maps to an edge type).
    pub name: String,
    /// Column definitions as (name, type_name) pairs.
    pub columns: Vec<(String, String)>,
    /// Source node table name.
    pub source_table: String,
    /// Target node table name.
    pub target_table: String,
}

// ==================== Procedure Call Types ====================

/// A CALL procedure operation.
///
/// ```text
/// CALL obrain.pagerank({damping: 0.85}) YIELD nodeId, score
/// ```
#[derive(Debug, Clone)]
pub struct CallProcedureOp {
    /// Dotted procedure name, e.g. `["obrain", "pagerank"]`.
    pub name: Vec<String>,
    /// Argument expressions (constants in Phase 1).
    pub arguments: Vec<LogicalExpression>,
    /// Optional YIELD clause: which columns to expose + aliases.
    pub yield_items: Option<Vec<ProcedureYield>>,
}

/// A single YIELD item in a procedure call.
#[derive(Debug, Clone)]
pub struct ProcedureYield {
    /// Column name from the procedure result.
    pub field_name: String,
    /// Optional alias (YIELD score AS rank).
    pub alias: Option<String>,
}

/// Re-export format enum from the physical operator.
pub use obrain_core::execution::operators::LoadDataFormat;

/// LOAD DATA operator: reads a file and produces rows.
///
/// With headers (CSV), each row is bound as a `Value::Map` with column names as keys.
/// Without headers (CSV), each row is bound as a `Value::List` of string values.
/// JSONL always produces `Value::Map`. Parquet always produces `Value::Map`.
#[derive(Debug, Clone)]
pub struct LoadDataOp {
    /// File format.
    pub format: LoadDataFormat,
    /// Whether the file has a header row (CSV only, ignored for JSONL/Parquet).
    pub with_headers: bool,
    /// File path (local filesystem).
    pub path: String,
    /// Variable name to bind each row to.
    pub variable: String,
    /// Field separator character (CSV only, default: comma).
    pub field_terminator: Option<char>,
}

/// A logical expression.
#[derive(Debug, Clone)]
pub enum LogicalExpression {
    /// A literal value.
    Literal(Value),

    /// A variable reference.
    Variable(String),

    /// Property access (e.g., n.name).
    Property {
        /// The variable to access.
        variable: String,
        /// The property name.
        property: String,
    },

    /// Binary operation.
    Binary {
        /// Left operand.
        left: Box<LogicalExpression>,
        /// Operator.
        op: BinaryOp,
        /// Right operand.
        right: Box<LogicalExpression>,
    },

    /// Unary operation.
    Unary {
        /// Operator.
        op: UnaryOp,
        /// Operand.
        operand: Box<LogicalExpression>,
    },

    /// Function call.
    FunctionCall {
        /// Function name.
        name: String,
        /// Arguments.
        args: Vec<LogicalExpression>,
        /// Whether DISTINCT is applied (e.g., COUNT(DISTINCT x)).
        distinct: bool,
    },

    /// List literal.
    List(Vec<LogicalExpression>),

    /// Map literal (e.g., {name: 'Alix', age: 30}).
    Map(Vec<(String, LogicalExpression)>),

    /// Index access (e.g., `list[0]`).
    IndexAccess {
        /// The base expression (typically a list or string).
        base: Box<LogicalExpression>,
        /// The index expression.
        index: Box<LogicalExpression>,
    },

    /// Slice access (e.g., list[1..3]).
    SliceAccess {
        /// The base expression (typically a list or string).
        base: Box<LogicalExpression>,
        /// Start index (None means from beginning).
        start: Option<Box<LogicalExpression>>,
        /// End index (None means to end).
        end: Option<Box<LogicalExpression>>,
    },

    /// CASE expression.
    Case {
        /// Test expression (for simple CASE).
        operand: Option<Box<LogicalExpression>>,
        /// WHEN clauses.
        when_clauses: Vec<(LogicalExpression, LogicalExpression)>,
        /// ELSE clause.
        else_clause: Option<Box<LogicalExpression>>,
    },

    /// Parameter reference.
    Parameter(String),

    /// Labels of a node.
    Labels(String),

    /// Type of an edge.
    Type(String),

    /// ID of a node or edge.
    Id(String),

    /// List comprehension: [x IN list WHERE predicate | expression]
    ListComprehension {
        /// Variable name for each element.
        variable: String,
        /// The source list expression.
        list_expr: Box<LogicalExpression>,
        /// Optional filter predicate.
        filter_expr: Option<Box<LogicalExpression>>,
        /// The mapping expression for each element.
        map_expr: Box<LogicalExpression>,
    },

    /// List predicate: all/any/none/single(x IN list WHERE pred).
    ListPredicate {
        /// The kind of list predicate.
        kind: ListPredicateKind,
        /// The iteration variable name.
        variable: String,
        /// The source list expression.
        list_expr: Box<LogicalExpression>,
        /// The predicate to test for each element.
        predicate: Box<LogicalExpression>,
    },

    /// EXISTS subquery.
    ExistsSubquery(Box<LogicalOperator>),

    /// COUNT subquery.
    CountSubquery(Box<LogicalOperator>),

    /// VALUE subquery: returns scalar value from first row of inner query.
    ValueSubquery(Box<LogicalOperator>),

    /// Map projection: `node { .prop1, .prop2, key: expr, .* }`.
    MapProjection {
        /// The base variable name.
        base: String,
        /// Projection entries (property selectors, literal entries, all-properties).
        entries: Vec<MapProjectionEntry>,
    },

    /// reduce() accumulator: `reduce(acc = init, x IN list | expr)`.
    Reduce {
        /// Accumulator variable name.
        accumulator: String,
        /// Initial value for the accumulator.
        initial: Box<LogicalExpression>,
        /// Iteration variable name.
        variable: String,
        /// List to iterate over.
        list: Box<LogicalExpression>,
        /// Body expression evaluated per iteration (references both accumulator and variable).
        expression: Box<LogicalExpression>,
    },

    /// Pattern comprehension: `[(pattern) WHERE pred | expr]`.
    ///
    /// Executes the inner subplan, evaluates the projection for each row,
    /// and collects the results into a list.
    PatternComprehension {
        /// The subplan produced by translating the pattern (+optional WHERE).
        subplan: Box<LogicalOperator>,
        /// The projection expression evaluated for each match.
        projection: Box<LogicalExpression>,
    },
}

impl LogicalExpression {
    /// Recompose des prédicats dans leur ordre, sans en cloner aucun.
    /// Sur un MATCH de n sauts, l'unicité des relations produit n(n−1)/2
    /// comparaisons. Une chaîne de AND de cette profondeur suffit à faire
    /// déborder la pile (#586), à la traduction comme après la poussée
    /// des filtres. En coupant en deux, la profondeur reste logarithmique.
    pub(crate) fn conjonction(predicats: Vec<Self>) -> Option<Self> {
        fn assembler(
            it: &mut impl Iterator<Item = LogicalExpression>,
            n: usize,
        ) -> LogicalExpression {
            if n == 1 {
                return it.next().expect("un prédicat par feuille");
            }
            let gauche = n.div_ceil(2);
            LogicalExpression::Binary {
                left: Box::new(assembler(it, gauche)),
                op: BinaryOp::And,
                right: Box::new(assembler(it, n - gauche)),
            }
        }

        let n = predicats.len();
        (n > 0).then(|| assembler(&mut predicats.into_iter(), n))
    }

    /// Ses sous-expressions directes qui se calculent une fois, sur la ligne.
    ///
    /// Celles qui se calculent pour chaque élément d'une liste (le filtre et le résultat
    /// d'une compréhension) n'en sont pas : elles lisent une variable que la ligne n'a pas.
    /// Le corps d'une sous-requête non plus.
    pub(crate) fn sur_la_ligne(&self) -> Vec<&LogicalExpression> {
        match self {
            Self::Binary { left, right, .. } => vec![&**left, &**right],
            Self::Unary { operand, .. } => vec![&**operand],
            Self::FunctionCall { args, .. } => args.iter().collect(),
            Self::List(elements) => elements.iter().collect(),
            Self::Map(champs) => champs.iter().map(|(_, valeur)| valeur).collect(),
            Self::IndexAccess { base, index } => vec![&**base, &**index],
            Self::SliceAccess { base, start, end } => std::iter::once(&**base)
                .chain(start.as_deref())
                .chain(end.as_deref())
                .collect(),
            Self::Case {
                operand,
                when_clauses,
                else_clause,
            } => operand
                .as_deref()
                .into_iter()
                .chain(
                    when_clauses
                        .iter()
                        .flat_map(|(quand, alors)| [quand, alors]),
                )
                .chain(else_clause.as_deref())
                .collect(),
            Self::ListComprehension { list_expr, .. } => vec![&**list_expr],
            Self::ListPredicate { list_expr, .. } => vec![&**list_expr],
            Self::Reduce { initial, list, .. } => vec![&**initial, &**list],
            Self::MapProjection { entries, .. } => entries
                .iter()
                .filter_map(|entree| match entree {
                    MapProjectionEntry::LiteralEntry(_, valeur) => Some(valeur),
                    _ => None,
                })
                .collect(),
            Self::Literal(_)
            | Self::Variable(_)
            | Self::Property { .. }
            | Self::Parameter(_)
            | Self::Labels(_)
            | Self::Type(_)
            | Self::Id(_)
            | Self::ExistsSubquery(_)
            | Self::CountSubquery(_)
            | Self::ValueSubquery(_)
            | Self::PatternComprehension { .. } => Vec::new(),
        }
    }

    /// Les mêmes que [`Self::sur_la_ligne`], dans le même ordre, à modifier.
    pub(crate) fn sur_la_ligne_mut(&mut self) -> Vec<&mut LogicalExpression> {
        match self {
            Self::Binary { left, right, .. } => vec![&mut **left, &mut **right],
            Self::Unary { operand, .. } => vec![&mut **operand],
            Self::FunctionCall { args, .. } => args.iter_mut().collect(),
            Self::List(elements) => elements.iter_mut().collect(),
            Self::Map(champs) => champs.iter_mut().map(|(_, valeur)| valeur).collect(),
            Self::IndexAccess { base, index } => vec![&mut **base, &mut **index],
            Self::SliceAccess { base, start, end } => std::iter::once(&mut **base)
                .chain(start.as_deref_mut())
                .chain(end.as_deref_mut())
                .collect(),
            Self::Case {
                operand,
                when_clauses,
                else_clause,
            } => operand
                .as_deref_mut()
                .into_iter()
                .chain(
                    when_clauses
                        .iter_mut()
                        .flat_map(|(quand, alors)| [quand, alors]),
                )
                .chain(else_clause.as_deref_mut())
                .collect(),
            Self::ListComprehension { list_expr, .. } => vec![&mut **list_expr],
            Self::ListPredicate { list_expr, .. } => vec![&mut **list_expr],
            Self::Reduce { initial, list, .. } => vec![&mut **initial, &mut **list],
            Self::MapProjection { entries, .. } => entries
                .iter_mut()
                .filter_map(|entree| match entree {
                    MapProjectionEntry::LiteralEntry(_, valeur) => Some(valeur),
                    _ => None,
                })
                .collect(),
            Self::Literal(_)
            | Self::Variable(_)
            | Self::Property { .. }
            | Self::Parameter(_)
            | Self::Labels(_)
            | Self::Type(_)
            | Self::Id(_)
            | Self::ExistsSubquery(_)
            | Self::CountSubquery(_)
            | Self::ValueSubquery(_)
            | Self::PatternComprehension { .. } => Vec::new(),
        }
    }

    /// Passe à `f` chacune de ses sous-expressions, elle comprise, avec les noms que lient les
    /// compréhensions de liste qui l'entourent. Le corps d'une sous-requête n'est pas visité.
    pub(crate) fn visiter(
        &mut self,
        lies: &mut Vec<String>,
        f: &mut dyn FnMut(&mut Self, &[String]),
    ) {
        f(self, lies);
        for sous_expression in self.sur_la_ligne_mut() {
            sous_expression.visiter(lies, f);
        }
        // Ce qui se calcule pour chaque élément d'une liste.
        let dehors = lies.len();
        let par_element: Vec<&mut Self> = match self {
            Self::ListComprehension {
                variable,
                filter_expr,
                map_expr,
                ..
            } => {
                lies.push(variable.clone());
                (filter_expr.as_deref_mut().into_iter())
                    .chain([&mut **map_expr])
                    .collect()
            }
            Self::ListPredicate {
                variable,
                predicate,
                ..
            } => {
                lies.push(variable.clone());
                vec![&mut **predicate]
            }
            Self::Reduce {
                accumulator,
                variable,
                expression,
                ..
            } => {
                lies.extend([accumulator.clone(), variable.clone()]);
                vec![&mut **expression]
            }
            _ => Vec::new(),
        };
        for sous_expression in par_element {
            sous_expression.visiter(lies, f);
        }
        lies.truncate(dehors);
    }

    /// Passe à `f` chaque nom de variable qu'elle lit, hors de ceux que lie une compréhension
    /// de liste. Le corps d'une sous-requête n'est pas visité.
    pub(crate) fn pour_chaque_nom(&mut self, f: &mut dyn FnMut(&mut String)) {
        self.visiter(&mut Vec::new(), &mut |expression, lies| {
            if let Self::Variable(nom)
            | Self::Property { variable: nom, .. }
            | Self::Labels(nom)
            | Self::Type(nom)
            | Self::Id(nom)
            | Self::MapProjection { base: nom, .. } = expression
                && !lies.contains(nom)
            {
                f(nom);
            }
        });
    }

    /// Les noms de variables qu'elle lit (voir [`Self::pour_chaque_nom`]).
    pub(crate) fn noms_lus(&self) -> Vec<String> {
        let mut noms = Vec::new();
        (self.clone()).pour_chaque_nom(&mut |nom| noms.push(nom.clone()));
        noms
    }

    /// S'écrit-elle comme `autre`, et calcule-t-elle donc la même chose ? Deux tirages au
    /// sort, non.
    pub(crate) fn s_ecrit_comme(&self, autre: &Self) -> bool {
        // Le texte de débogage abrège un vecteur ou des octets, que porte un paramètre : les
        // littéraux se comparent à part.
        let litteraux = |expression: &Self| {
            let (mut valeurs, mut tirage) = (Vec::new(), false);
            (expression.clone()).visiter(&mut Vec::new(), &mut |e, _| match e {
                Self::Literal(valeur) => valeurs.push(valeur.clone()),
                Self::FunctionCall { name, .. } => {
                    tirage |= ["rand", "random"].contains(&name.to_lowercase().as_str());
                }
                _ => {}
            });
            (!tirage).then_some(valeurs)
        };
        std::mem::discriminant(self) == std::mem::discriminant(autre)
            && format!("{self:?}") == format!("{autre:?}")
            && litteraux(self).is_some_and(|valeurs| Some(valeurs) == litteraux(autre))
    }
}

/// An entry in a map projection.
#[derive(Debug, Clone)]
pub enum MapProjectionEntry {
    /// `.propertyName`: shorthand for `propertyName: base.propertyName`.
    PropertySelector(String),
    /// `key: expression`: explicit key-value pair.
    LiteralEntry(String, LogicalExpression),
    /// `.*`: include all properties of the base entity.
    AllProperties,
}

/// The kind of list predicate function.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListPredicateKind {
    /// all(x IN list WHERE pred): true if pred holds for every element.
    All,
    /// any(x IN list WHERE pred): true if pred holds for at least one element.
    Any,
    /// none(x IN list WHERE pred): true if pred holds for no element.
    None,
    /// single(x IN list WHERE pred): true if pred holds for exactly one element.
    Single,
}

/// Binary operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinaryOp {
    /// Equality comparison (=).
    Eq,
    /// Inequality comparison (<>).
    Ne,
    /// Less than (<).
    Lt,
    /// Less than or equal (<=).
    Le,
    /// Greater than (>).
    Gt,
    /// Greater than or equal (>=).
    Ge,

    /// Logical AND.
    And,
    /// Logical OR.
    Or,
    /// Logical XOR.
    Xor,

    /// Addition (+).
    Add,
    /// Subtraction (-).
    Sub,
    /// Multiplication (*).
    Mul,
    /// Division (/).
    Div,
    /// Modulo (%).
    Mod,

    /// String concatenation.
    Concat,
    /// String starts with.
    StartsWith,
    /// String ends with.
    EndsWith,
    /// String contains.
    Contains,

    /// Collection membership (IN).
    In,
    /// Pattern matching (LIKE).
    Like,
    /// Regex matching (=~).
    Regex,
    /// Power/exponentiation (^).
    Pow,
}

/// Unary operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnaryOp {
    /// Logical NOT.
    Not,
    /// Numeric negation.
    Neg,
    /// IS NULL check.
    IsNull,
    /// IS NOT NULL check.
    IsNotNull,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_simple_node_scan_plan() {
        let plan = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![ReturnItem {
                expression: LogicalExpression::Variable("n".into()),
                alias: None,
            }],
            distinct: false,
            input: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                variable: "n".into(),
                label: Some("Person".into()),
                input: None,
                pushdown_hint: None,
            })),
        }));

        // Verify structure
        if let LogicalOperator::Return(ret) = &plan.root {
            assert_eq!(ret.items.len(), 1);
            assert!(!ret.distinct);
            if let LogicalOperator::NodeScan(scan) = ret.input.as_ref() {
                assert_eq!(scan.variable, "n");
                assert_eq!(scan.label, Some("Person".into()));
            } else {
                panic!("Expected NodeScan");
            }
        } else {
            panic!("Expected Return");
        }
    }

    #[test]
    fn test_filter_plan() {
        let plan = LogicalPlan::new(LogicalOperator::Return(ReturnOp {
            items: vec![ReturnItem {
                expression: LogicalExpression::Property {
                    variable: "n".into(),
                    property: "name".into(),
                },
                alias: Some("name".into()),
            }],
            distinct: false,
            input: Box::new(LogicalOperator::Filter(FilterOp {
                predicate: LogicalExpression::Binary {
                    left: Box::new(LogicalExpression::Property {
                        variable: "n".into(),
                        property: "age".into(),
                    }),
                    op: BinaryOp::Gt,
                    right: Box::new(LogicalExpression::Literal(Value::Int64(30))),
                },
                input: Box::new(LogicalOperator::NodeScan(NodeScanOp {
                    variable: "n".into(),
                    label: Some("Person".into()),
                    input: None,
                    pushdown_hint: None,
                })),
                pushdown_hint: None,
            })),
        }));

        if let LogicalOperator::Return(ret) = &plan.root {
            if let LogicalOperator::Filter(filter) = ret.input.as_ref() {
                if let LogicalExpression::Binary { op, .. } = &filter.predicate {
                    assert_eq!(*op, BinaryOp::Gt);
                } else {
                    panic!("Expected Binary expression");
                }
            } else {
                panic!("Expected Filter");
            }
        } else {
            panic!("Expected Return");
        }
    }
}

// ═══════════════════════════════════════════════════════════════════════
//  LE VERROU STRUCTUREL
// ═══════════════════════════════════════════════════════════════════════

#[cfg(test)]
mod verrou_structurel {
    //! Ce module ne teste pas des CAS, il teste une PROPRIETE.
    //!
    //! `has_mutations` est derivee de `children()`. La derivation rend la
    //! classe « un operateur porte un sous-plan que la recursion ne visite
    //! pas » structurellement impossible — A UNE CONDITION : que
    //! `children()` ne mente pas lui-meme. C'est le seul point d'echec de
    //! l'approche, et c'est celui que ce module ferme.
    //!
    //! Il relit le source de `plan.rs` et verifie, VARIANTE PAR VARIANTE,
    //! que tout champ de type `LogicalOperator` — sous quelque forme que ce
    //! soit, `Box`, `Option<Box>`, `Vec`, cote droit de jointure, sous-plan
    //! de sous-requete — est bien rendu par `children()`. Une variante
    //! ajoutee demain avec un sous-plan que ni l'une ni l'autre ne voit fait
    //! ECHOUER ce test, et non passer la suite en silence.
    //!
    //! Analyse textuelle, donc faillible : elle est ecrite pour ECHOUER
    //! quand elle ne comprend pas, jamais pour passer. Les gardes
    //! d'anti-vacuite en tete de chaque test en sont la contrepartie.

    const SOURCE: &str = include_str!("plan.rs");

    /// Extrait le corps d'un bloc `entete { ... }` par comptage d'accolades.
    fn corps_de(entete: &str) -> String {
        let debut = SOURCE
            .find(entete)
            .unwrap_or_else(|| panic!("introuvable dans plan.rs : {entete}"));
        let apres = debut + entete.len();
        let reste = &SOURCE[apres..];
        let mut profondeur = 1usize;
        for (i, c) in reste.char_indices() {
            match c {
                '{' => profondeur += 1,
                '}' => {
                    profondeur -= 1;
                    if profondeur == 0 {
                        return reste[..i].to_string();
                    }
                }
                _ => {}
            }
        }
        panic!("accolade non fermee apres : {entete}");
    }

    /// Les variantes de l'enum : `(Variante, Some(StructOp))`.
    fn variantes() -> Vec<(String, Option<String>)> {
        let corps = corps_de("pub enum LogicalOperator {");
        let mut out = Vec::new();
        for ligne in corps.lines() {
            let l = ligne.trim();
            if l.starts_with("//") || l.starts_with("#[") || l.is_empty() {
                continue;
            }
            let Some(sans_virgule) = l.strip_suffix(',') else {
                continue;
            };
            if let Some((nom, reste)) = sans_virgule.split_once('(') {
                let Some(st) = reste.strip_suffix(')') else {
                    continue;
                };
                if nom.chars().next().is_some_and(char::is_uppercase) {
                    out.push((nom.to_string(), Some(st.to_string())));
                }
            } else if sans_virgule.chars().all(|c| c.is_alphanumeric())
                && sans_virgule.chars().next().is_some_and(char::is_uppercase)
            {
                out.push((sans_virgule.to_string(), None));
            }
        }
        out
    }

    /// Les champs d'une struct dont le TYPE mentionne `LogicalOperator`.
    fn champs_sous_plan(struct_op: &str) -> Vec<String> {
        let entete = format!("pub struct {struct_op} {{");
        if !SOURCE.contains(&entete) {
            return Vec::new();
        }
        let corps = corps_de(&entete);
        let mut out = Vec::new();
        for ligne in corps.lines() {
            let l = ligne.trim();
            if !l.starts_with("pub ") || !l.contains("LogicalOperator") {
                continue;
            }
            let sans = l.trim_start_matches("pub ");
            if let Some((nom, _typ)) = sans.split_once(':') {
                out.push(nom.trim().to_string());
            }
        }
        out
    }

    /// `corps` contient-il `op.<champ>` suivi d'un non-identifiant ?
    /// (`op.input` ne doit PAS satisfaire une recherche de `op.inputs`.)
    fn mentionne_champ(corps: &str, champ: &str) -> bool {
        let motif = format!("op.{champ}");
        let mut depuis = 0usize;
        while let Some(i) = corps[depuis..].find(&motif) {
            let fin = depuis + i + motif.len();
            let suivant = corps[fin..].chars().next();
            if !suivant.is_some_and(|c| c.is_alphanumeric() || c == '_') {
                return true;
            }
            depuis = fin;
        }
        false
    }

    #[test]
    fn children_ne_ment_pas() {
        let vars = variantes();
        assert!(
            vars.len() >= 40,
            "ANTI-VACUITE : seulement {} variantes reconnues, l'analyse du \
             source est cassee et ce test ne prouverait rien",
            vars.len()
        );
        let children = corps_de("pub fn children(&self) -> Vec<&LogicalOperator> {");

        let mut avec_enfants = 0usize;
        let mut fautes: Vec<String> = Vec::new();

        for (variante, struct_op) in &vars {
            let champs = struct_op
                .as_deref()
                .map(champs_sous_plan)
                .unwrap_or_default();
            let bras = format!("Self::{variante}(op) =>");
            let lie_op = children.contains(&bras);

            if champs.is_empty() {
                // Vraie feuille : `children()` ne doit lier aucun `op` pour
                // en tirer des enfants.
                if lie_op {
                    fautes.push(format!(
                        "{variante} : aucun champ de type LogicalOperator dans \
                         {struct_op:?}, mais children() en rend un — l'une des \
                         deux lectures est fausse"
                    ));
                }
                continue;
            }

            avec_enfants += 1;
            if !lie_op {
                fautes.push(format!(
                    "{variante} porte un sous-plan {champs:?} et children() le \
                     traite en FEUILLE : la recursion de has_mutations ne \
                     descendra jamais dedans. C'est la classe de defaut qui a \
                     produit deux ecritures fausses le 2026-08-24."
                ));
                continue;
            }
            // Le bras existe : il doit citer CHAQUE champ porteur.
            let debut = children.find(&bras).expect("bras present");
            let fin = children[debut..]
                .find(",\n")
                .map_or(children.len(), |o| debut + o);
            let texte_bras = &children[debut..fin];
            for champ in &champs {
                if !mentionne_champ(texte_bras, champ) {
                    fautes.push(format!(
                        "{variante} : le champ `{champ}` porte un sous-plan et \
                         n'apparait PAS dans le bras children() `{texte_bras}` \
                         — un sous-arbre entier est invisible"
                    ));
                }
            }
        }

        assert!(
            avec_enfants >= 30,
            "ANTI-VACUITE : seulement {avec_enfants} variantes a sous-plan \
             reconnues, l'analyse est cassee"
        );
        assert!(
            fautes.is_empty(),
            "children() ment, donc has_mutations() herite du mensonge :\n  - {}",
            fautes.join("\n  - ")
        );
    }

    /// Les champs d'une struct qui portent une expression, directement ou par une struct
    /// qui en porte une.
    fn champs_a_expression(struct_op: &str) -> Vec<String> {
        const PORTEURS: [&str; 6] = [
            "LogicalExpression",
            "<Projection>",
            "<ReturnItem>",
            "<SortKey>",
            "<AggregateExpr>",
            "<JoinCondition>",
        ];
        let entete = format!("pub struct {struct_op} {{");
        if !SOURCE.contains(&entete) {
            return Vec::new();
        }
        corps_de(&entete)
            .lines()
            .filter_map(|ligne| ligne.trim().strip_prefix("pub ")?.split_once(':'))
            .filter(|(_, type_)| PORTEURS.iter().any(|porteur| type_.contains(porteur)))
            .map(|(nom, _)| nom.trim().to_string())
            .collect()
    }

    /// `expressions()` cite chaque champ qui porte une expression : une variable lue dans
    /// un champ oublié passerait pour inconnue.
    #[test]
    fn expressions_ne_ment_pas() {
        let corps = corps_de("pub(crate) fn expressions(&self) -> Vec<&LogicalExpression> {");
        let mut porteurs = 0usize;
        let mut fautes: Vec<String> = Vec::new();
        for (variante, struct_op) in &variantes() {
            let champs = struct_op
                .as_deref()
                .map(champs_a_expression)
                .unwrap_or_default();
            if champs.is_empty() {
                continue;
            }
            porteurs += 1;
            let Some(debut) = corps.find(&format!("Self::{variante}(op) =>")) else {
                fautes.push(format!("{variante} : {champs:?}, aucun bras ne les rend"));
                continue;
            };
            // Le bras va jusqu'au suivant.
            let reste = &corps[debut + 6..];
            let bras = &reste[..reste.find("Self::").unwrap_or(reste.len())];
            for champ in &champs {
                if !mentionne_champ(bras, champ) {
                    fautes.push(format!("{variante} : le champ `{champ}` est oublié"));
                }
            }
        }
        assert!(
            porteurs >= 15,
            "ANTI-VACUITE : seulement {porteurs} variantes à expressions reconnues"
        );
        assert!(fautes.is_empty(), "  - {}", fautes.join("\n  - "));
    }

    /// `sur_la_ligne_mut` rend les mêmes sous-expressions que `sur_la_ligne`, dans le même
    /// ordre.
    #[test]
    fn sur_la_ligne_mut_rend_les_memes() {
        let compact = |corps: String| corps.split_whitespace().collect::<String>();
        let lecture = corps_de("pub(crate) fn sur_la_ligne(&self) -> Vec<&LogicalExpression> {");
        let ecriture =
            corps_de("pub(crate) fn sur_la_ligne_mut(&mut self) -> Vec<&mut LogicalExpression> {");
        assert_eq!(
            compact(
                ecriture
                    .replace("&mut **", "&**")
                    .replace("as_deref_mut()", "as_deref()")
                    .replace("iter_mut()", "iter()")
            ),
            compact(lecture)
        );
    }

    /// `children_mut` rend les mêmes enfants que `children`, dans le même ordre.
    #[test]
    fn children_mut_rend_les_memes() {
        let compact = |corps: String| corps.split_whitespace().collect::<String>();
        let lecture = corps_de("pub fn children(&self) -> Vec<&LogicalOperator> {");
        let ecriture =
            corps_de("pub(crate) fn children_mut(&mut self) -> Vec<&mut LogicalOperator> {");
        assert_eq!(
            compact(
                ecriture
                    .replace("&mut *", "&*")
                    .replace("as_deref_mut()", "as_deref()")
                    .replace("iter_mut()", "iter()")
            ),
            compact(lecture)
        );
    }

    /// Les mêmes encore, sur des plans : l'analyse du texte ne joue aucun bras.
    #[cfg(all(feature = "cypher", feature = "sparql"))]
    #[test]
    fn children_mut_atteint_chaque_operateur() {
        use super::LogicalOperator;
        use crate::query::translators::{cypher, gql, sparql};
        use std::collections::HashSet;
        use std::mem::{Discriminant, discriminant};
        use std::ptr::from_ref;

        fn comparer(op: &mut LogicalOperator, vus: &mut HashSet<Discriminant<LogicalOperator>>) {
            let lus: Vec<_> = op.children().into_iter().map(from_ref).collect();
            if !lus.is_empty() {
                vus.insert(discriminant(op));
            }
            let enfants = op.children_mut();
            let ecrits: Vec<_> = enfants.iter().map(|enfant| from_ref(&**enfant)).collect();
            assert_eq!(ecrits, lus);
            for enfant in enfants {
                comparer(enfant, vus);
            }
        }

        let mut plans = Vec::new();
        for requete in [
            "MATCH (a:A)-[r:R]->(b) WHERE a.k = 1 WITH DISTINCT a, count(b) AS n ORDER BY n SKIP 1 \
             LIMIT 2 UNWIND [1] AS u CREATE (a)-[:S]->(c:C) SET c.k = u SET c:D REMOVE c:C \
             RETURN c",
            "MATCH (a), (b) OPTIONAL MATCH p = shortestPath((a)-[*]-(b)) CALL { WITH a MATCH (a)-->(c) \
             RETURN c } MERGE (d:D) MERGE (a)-[:T]->(d) RETURN p UNION MATCH (p)-[r]-() DELETE r \
             DETACH DELETE p RETURN p",
        ] {
            plans.push(cypher::translate(requete).unwrap());
        }
        for requete in [
            "MATCH (a) RETURN a EXCEPT MATCH (a:A) RETURN a",
            "MATCH (a) RETURN a INTERSECT MATCH (a:A) RETURN a",
            "MATCH (a) RETURN a OTHERWISE MATCH (a:A) RETURN a",
            "MATCH (a) LET x = a.k RETURN x",
        ] {
            plans.push(gql::translate(requete).unwrap());
        }
        for requete in [
            "SELECT ?s WHERE { ?s ?p ?o MINUS { ?s <http://ex/a> ?o } }",
            "INSERT DATA { <http://ex/a> <http://ex/b> 1 }",
            "DELETE DATA { <http://ex/a> <http://ex/b> 1 }",
            "DELETE { ?s ?p 1 } INSERT { ?s ?p 2 } WHERE { ?s ?p 1 }",
        ] {
            plans.push(sparql::translate(requete).unwrap());
        }
        let mut vus = HashSet::new();
        for mut plan in plans {
            comparer(&mut plan.root, &mut vus);
        }
        assert!(vus.len() > 25, "{} opérateurs", vus.len());
    }

    /// `expressions_mut` rend les mêmes expressions qu'`expressions`, dans le même ordre.
    #[test]
    fn expressions_mut_rend_les_memes() {
        let compact = |corps: String| {
            corps
                .replace("&mut ", "&")
                .replace("iter_mut()", "iter()")
                .split_whitespace()
                .collect::<String>()
                .replace(['(', ')', ','], "")
        };
        let lecture = corps_de("pub(crate) fn expressions(&self) -> Vec<&LogicalExpression> {");
        let ecriture =
            corps_de("pub(crate) fn expressions_mut(&mut self) -> Vec<&mut LogicalExpression> {");
        assert_eq!(compact(ecriture), compact(lecture));
    }

    #[test]
    fn mute_par_lui_meme_n_a_pas_de_bras_attrape_tout() {
        let corps = corps_de(
            "fn mute_par_lui_meme(&self, catalogue: Option<&crate::catalog::Catalog>) -> bool {",
        );
        assert!(
            corps.contains("Self::CreateNode(_)"),
            "ANTI-VACUITE : le corps lu ne ressemble pas a la classification"
        );
        for joker in ["_ =>", "_ if", "| _ =>"] {
            assert!(
                !corps.contains(joker),
                "un bras attrape-tout ({joker}) rendrait `false` par defaut \
                 pour toute variante ajoutee — c'est-a-dire « lecture » pour \
                 un operateur dont personne n'a rien dit. L'exhaustivite sans \
                 joker est ce qui transforme l'oubli de classification en \
                 erreur de COMPILATION."
            );
        }
    }

    #[test]
    fn has_mutations_derive_bien_de_children() {
        let corps = corps_de(
            "pub fn mutations_avec(&self, catalogue: Option<&crate::catalog::Catalog>) -> bool {",
        );
        let compact: String = corps.chars().filter(|c| !c.is_whitespace()).collect();
        assert!(
            compact.contains("self.children()"),
            "la recursion doit DEMANDER ses enfants a children(), pas les \
             re-declarer arme par arme : c'est la re-declaration qui a menti \
             sur sept operateurs. Corps lu : {corps}"
        );
        assert!(
            compact.contains("mute_par_lui_meme"),
            "la derivation doit combiner la mutation PROPRE et celle des \
             enfants. Corps lu : {corps}"
        );
    }
}

/// Tests de couverture des accesseurs du plan logique : `CountExpr`, les
/// constructeurs de `LogicalPlan`, `children`, `has_mutations`,
/// `display_label` et `explain_tree`, qui n'étaient exercés que par les tests
/// d'intégration (mesuré : 510 lignes sur 743 jamais touchées par les tests
/// `--lib`).
#[cfg(test)]
mod tests_couverture_plan {
    use super::*;

    fn var(name: &str) -> LogicalExpression {
        LogicalExpression::Variable(name.into())
    }

    fn int(n: i64) -> LogicalExpression {
        LogicalExpression::Literal(Value::Int64(n))
    }

    fn prop(variable: &str, property: &str) -> LogicalExpression {
        LogicalExpression::Property {
            variable: variable.into(),
            property: property.into(),
        }
    }

    fn scan(variable: &str, label: Option<&str>) -> LogicalOperator {
        LogicalOperator::NodeScan(NodeScanOp {
            variable: variable.into(),
            label: label.map(str::to_string),
            input: None,
            pushdown_hint: None,
        })
    }

    fn boxed_scan(variable: &str) -> Box<LogicalOperator> {
        Box::new(scan(variable, None))
    }

    fn filter(predicate: LogicalExpression, hint: Option<PushdownHint>) -> LogicalOperator {
        LogicalOperator::Filter(FilterOp {
            predicate,
            input: boxed_scan("n"),
            pushdown_hint: hint,
        })
    }

    fn expand(
        direction: ExpandDirection,
        types: &[&str],
        min: u32,
        max: Option<u32>,
    ) -> LogicalOperator {
        LogicalOperator::Expand(ExpandOp {
            from_variable: "a".into(),
            to_variable: "b".into(),
            edge_variable: None,
            direction,
            edge_types: types.iter().map(|t| (*t).to_string()).collect(),
            min_hops: min,
            max_hops: max,
            repeated: false,
            input: boxed_scan("a"),
            path_alias: None,
            path_mode: PathMode::Walk,
            backwards: false,
        })
    }

    fn create_node(
        variable: &str,
        labels: &[&str],
        input: Option<Box<LogicalOperator>>,
    ) -> LogicalOperator {
        LogicalOperator::CreateNode(CreateNodeOp {
            variable: variable.into(),
            labels: labels.iter().map(|l| (*l).to_string()).collect(),
            properties: vec![],
            input,
        })
    }

    fn delete_node(variable: &str) -> LogicalOperator {
        LogicalOperator::DeleteNode(DeleteNodeOp {
            variable: variable.into(),
            detach: false,
            input: boxed_scan(variable),
        })
    }

    fn set_property(variable: &str, properties: &[&str]) -> LogicalOperator {
        LogicalOperator::SetProperty(SetPropertyOp {
            variable: variable.into(),
            properties: properties
                .iter()
                .map(|p| ((*p).to_string(), int(1)))
                .collect(),
            replace: false,
            is_edge: false,
            remove: false,
            input: boxed_scan(variable),
        })
    }

    fn aggregat(function: AggregateFunction, alias: Option<&str>) -> AggregateExpr {
        AggregateExpr {
            function,
            expression: None,
            expression2: None,
            distinct: false,
            alias: alias.map(str::to_string),
            percentile: None,
            separator: None,
        }
    }

    fn join(join_type: JoinType) -> LogicalOperator {
        LogicalOperator::Join(JoinOp {
            left: boxed_scan("a"),
            right: boxed_scan("b"),
            join_type,
            conditions: vec![],
        })
    }

    // --- CountExpr ---

    #[test]
    fn count_expr_litteral_rend_sa_valeur_partout() {
        let c = CountExpr::from(7usize);
        assert_eq!(c, CountExpr::Literal(7));
        assert_eq!(c.value(), 7);
        assert_eq!(c.try_value(), Ok(7));
        assert!((c.estimate() - 7.0).abs() < f64::EPSILON);
        assert_eq!(c.to_string(), "7");
        assert_eq!(c, 7usize);
        assert_ne!(c, 8usize);
    }

    #[test]
    fn count_expr_parametre_non_resolu() {
        let p = CountExpr::Parameter("limite".into());
        assert_eq!(
            p.try_value(),
            Err("Unresolved SKIP/LIMIT parameter: $limite".to_string())
        );
        assert!(
            (p.estimate() - 10.0).abs() < f64::EPSILON,
            "défaut raisonnable"
        );
        assert_eq!(p.to_string(), "$limite");
        assert_ne!(p, 10usize, "un paramètre n'est jamais égal à un entier");
    }

    #[test]
    #[should_panic(expected = "Unresolved parameter: $limite")]
    fn count_expr_value_sur_parametre_panique() {
        let _ = CountExpr::Parameter("limite".into()).value();
    }

    // --- LogicalPlan ---

    #[test]
    fn logical_plan_constructeurs_posent_les_drapeaux() {
        let normal = LogicalPlan::new(scan("n", None));
        assert!(!normal.explain && !normal.profile);
        let explain = LogicalPlan::explain(scan("n", None));
        assert!(explain.explain && !explain.profile);
        let profile = LogicalPlan::profile(scan("n", None));
        assert!(!profile.explain && profile.profile);
    }

    // --- has_mutations / children ---

    #[test]
    fn has_mutations_lecture_seule_contre_ecriture() {
        assert!(!scan("n", None).has_mutations());
        assert!(!filter(var("n"), None).has_mutations());
        assert!(!LogicalOperator::Empty.has_mutations());
        assert!(create_node("n", &["A"], None).has_mutations());
        assert!(delete_node("n").has_mutations());
        assert!(set_property("n", &["age"]).has_mutations());
    }

    #[test]
    fn has_mutations_remonte_depuis_un_enfant() {
        let lecture_sur_ecriture = LogicalOperator::Return(ReturnOp {
            items: vec![],
            distinct: false,
            input: Box::new(LogicalOperator::Limit(LimitOp {
                count: 1usize.into(),
                input: Box::new(delete_node("n")),
            })),
        });
        assert!(lecture_sur_ecriture.has_mutations());
    }

    #[test]
    fn children_selon_la_forme_de_l_operateur() {
        assert_eq!(scan("n", None).children().len(), 0, "feuille sans entrée");
        assert_eq!(LogicalOperator::Empty.children().len(), 0);

        let scan_chaine = LogicalOperator::NodeScan(NodeScanOp {
            variable: "m".into(),
            label: None,
            input: Some(boxed_scan("n")),
            pushdown_hint: None,
        });
        assert_eq!(
            scan_chaine.children().len(),
            1,
            "entrée optionnelle présente"
        );
        assert_eq!(
            create_node("n", &[], Some(boxed_scan("m")))
                .children()
                .len(),
            1
        );
        assert_eq!(
            filter(var("n"), None).children().len(),
            1,
            "entrée obligatoire"
        );
        assert_eq!(join(JoinType::Inner).children().len(), 2, "gauche + droite");

        let apply = LogicalOperator::Apply(ApplyOp {
            input: boxed_scan("a"),
            subplan: boxed_scan("b"),
            shared_variables: vec![],
            optional: false,
        });
        assert_eq!(apply.children().len(), 2, "entrée + sous-plan");

        let union = LogicalOperator::Union(UnionOp {
            inputs: vec![scan("a", None), scan("b", None), scan("c", None)],
        });
        assert_eq!(union.children().len(), 3);
    }

    // --- display_label ---

    #[test]
    fn display_label_scans_et_expand() {
        assert_eq!(scan("n", Some("Person")).display_label(), "n:Person");
        assert_eq!(scan("n", None).display_label(), "n:*");

        let sans_type = LogicalOperator::EdgeScan(EdgeScanOp {
            variable: "r".into(),
            edge_types: vec![],
            input: None,
        });
        assert_eq!(sans_type.display_label(), "r:*");
        let deux_types = LogicalOperator::EdgeScan(EdgeScanOp {
            variable: "r".into(),
            edge_types: vec!["A".into(), "B".into()],
            input: None,
        });
        assert_eq!(deux_types.display_label(), "r:A|B");

        assert_eq!(
            expand(ExpandDirection::Outgoing, &["KNOWS"], 1, Some(1)).display_label(),
            "(a)->[:KNOWS]->(b)"
        );
        assert_eq!(
            expand(ExpandDirection::Incoming, &[], 1, Some(1)).display_label(),
            "(a)<-[:*]<-(b)"
        );
        assert_eq!(
            expand(ExpandDirection::Both, &["A", "B"], 1, Some(1)).display_label(),
            "(a)--[:A|B]--(b)"
        );
    }

    #[test]
    fn display_label_filter_avec_chaque_indice_de_pushdown() {
        let pred = || LogicalExpression::Binary {
            left: Box::new(prop("n", "age")),
            op: BinaryOp::Gt,
            right: Box::new(int(30)),
        };
        assert_eq!(filter(pred(), None).display_label(), "n.age Gt 30");
        assert_eq!(
            filter(
                pred(),
                Some(PushdownHint::IndexLookup {
                    property: "age".into()
                })
            )
            .display_label(),
            "n.age Gt 30 [index: age]"
        );
        assert_eq!(
            filter(
                pred(),
                Some(PushdownHint::RangeScan {
                    property: "age".into()
                })
            )
            .display_label(),
            "n.age Gt 30 [range: age]"
        );
        assert_eq!(
            filter(pred(), Some(PushdownHint::LabelFirst)).display_label(),
            "n.age Gt 30 [label-first]"
        );
        assert_eq!(
            filter(pred(), Some(PushdownHint::SourceCap { count: 5 })).display_label(),
            "n.age Gt 30 [cap: 5]"
        );
    }

    #[test]
    fn display_label_projections_tri_et_pagination() {
        let project = LogicalOperator::Project(ProjectOp {
            projections: vec![
                Projection {
                    expression: prop("n", "name"),
                    alias: Some("nom".into()),
                },
                Projection {
                    expression: prop("n", "age"),
                    alias: None,
                },
            ],
            input: boxed_scan("n"),
            pass_through_input: false,
        });
        assert_eq!(project.display_label(), "nom, n.age");

        let retour = LogicalOperator::Return(ReturnOp {
            items: vec![
                ReturnItem {
                    expression: var("n"),
                    alias: Some("x".into()),
                },
                ReturnItem {
                    expression: LogicalExpression::FunctionCall {
                        name: "count".into(),
                        args: vec![var("n")],
                        distinct: false,
                    },
                    alias: None,
                },
            ],
            distinct: false,
            input: boxed_scan("n"),
        });
        assert_eq!(retour.display_label(), "x, count(n)");

        let tri = LogicalOperator::Sort(SortOp {
            keys: vec![
                SortKey {
                    expression: prop("n", "age"),
                    order: SortOrder::Ascending,
                    nulls: None,
                },
                SortKey {
                    expression: prop("n", "name"),
                    order: SortOrder::Descending,
                    nulls: None,
                },
            ],
            input: boxed_scan("n"),
        });
        assert_eq!(tri.display_label(), "n.age ASC, n.name DESC");

        let limite = LogicalOperator::Limit(LimitOp {
            count: 10usize.into(),
            input: boxed_scan("n"),
        });
        assert_eq!(limite.display_label(), "10");
        let saut = LogicalOperator::Skip(SkipOp {
            count: CountExpr::Parameter("p".into()),
            input: boxed_scan("n"),
        });
        assert_eq!(saut.display_label(), "$p");
        let distinct = LogicalOperator::Distinct(DistinctOp {
            input: boxed_scan("n"),
            columns: None,
        });
        assert_eq!(distinct.display_label(), "");
    }

    #[test]
    fn display_label_jointures_agregat_et_union() {
        assert_eq!(join(JoinType::Inner).display_label(), "Inner");
        assert_eq!(join(JoinType::Cross).display_label(), "Cross");

        let agregat = LogicalOperator::Aggregate(AggregateOp {
            group_by: vec![prop("n", "city"), var("k")],
            aggregates: vec![aggregat(AggregateFunction::Count, Some("c"))],
            input: boxed_scan("n"),
            having: None,
            semantics: AggregateSemantics::default(),
        });
        assert_eq!(agregat.display_label(), "group: [n.city, k]");

        let union = LogicalOperator::Union(UnionOp {
            inputs: vec![scan("a", None), scan("b", None), scan("c", None)],
        });
        assert_eq!(union.display_label(), "3 branches");

        let gauche = LogicalOperator::LeftJoin(LeftJoinOp {
            left: boxed_scan("a"),
            right: boxed_scan("b"),
            condition: None,
        });
        assert_eq!(gauche.display_label(), "");
    }

    #[test]
    fn display_label_mutations_et_feuilles() {
        assert_eq!(create_node("n", &["A", "B"], None).display_label(), "n:A:B");
        assert_eq!(delete_node("n").display_label(), "n");
        assert_eq!(set_property("n", &["age"]).display_label(), "n");

        let arete_anonyme = LogicalOperator::CreateEdge(CreateEdgeOp {
            variable: None,
            from_variable: "a".into(),
            to_variable: "b".into(),
            edge_type: "KNOWS".into(),
            properties: vec![],
            input: boxed_scan("a"),
        });
        assert_eq!(arete_anonyme.display_label(), "[?:KNOWS]");
        let arete_nommee = LogicalOperator::CreateEdge(CreateEdgeOp {
            variable: Some("r".into()),
            from_variable: "a".into(),
            to_variable: "b".into(),
            edge_type: "KNOWS".into(),
            properties: vec![],
            input: boxed_scan("a"),
        });
        assert_eq!(arete_nommee.display_label(), "[r:KNOWS]");

        let etiquette = LogicalOperator::AddLabel(AddLabelOp {
            variable: "n".into(),
            labels: vec!["A".into()],
            input: boxed_scan("n"),
        });
        assert_eq!(etiquette.display_label(), "n:A");

        let unwind = LogicalOperator::Unwind(UnwindOp {
            expression: LogicalExpression::List(vec![int(1)]),
            variable: "x".into(),
            ordinality_var: None,
            offset_var: None,
            input: boxed_scan("n"),
        });
        assert_eq!(unwind.display_label(), "x");

        assert_eq!(
            LogicalOperator::Empty.display_label(),
            "",
            "bras par défaut"
        );
    }

    // --- explain_tree ---

    #[test]
    fn explain_tree_indente_la_chaine_et_formate_chaque_operateur() {
        let arbre = LogicalOperator::Return(ReturnOp {
            items: vec![ReturnItem {
                expression: prop("n", "name"),
                alias: Some("nom".into()),
            }],
            distinct: true,
            input: Box::new(LogicalOperator::Limit(LimitOp {
                count: 10usize.into(),
                input: Box::new(LogicalOperator::Sort(SortOp {
                    keys: vec![SortKey {
                        expression: prop("n", "age"),
                        order: SortOrder::Descending,
                        nulls: None,
                    }],
                    input: Box::new(LogicalOperator::Filter(FilterOp {
                        predicate: LogicalExpression::Unary {
                            op: UnaryOp::Not,
                            operand: Box::new(var("x")),
                        },
                        pushdown_hint: Some(PushdownHint::IndexLookup {
                            property: "age".into(),
                        }),
                        input: Box::new(LogicalOperator::Expand(ExpandOp {
                            from_variable: "n".into(),
                            to_variable: "m".into(),
                            edge_variable: None,
                            direction: ExpandDirection::Outgoing,
                            edge_types: vec!["KNOWS".into()],
                            min_hops: 1,
                            max_hops: Some(3),
                            repeated: false,
                            input: Box::new(scan("n", Some("Person"))),
                            path_alias: None,
                            path_mode: PathMode::Walk,
                            backwards: false,
                        })),
                    })),
                })),
            })),
        });
        let attendu = "Return DISTINCT (n.name AS nom)\n\
                       \x20 Limit (10)\n\
                       \x20   Sort (n.age DESC)\n\
                       \x20     Filter (Not x) [index: age]\n\
                       \x20       Expand (n)->[:KNOWS*1..3]->(m)\n\
                       \x20         NodeScan (n:Person)\n";
        assert_eq!(arbre.explain_tree(), attendu);
    }

    #[test]
    fn explain_tree_sauts_de_l_expand() {
        // Sur une arête typée : le suffixe de sauts suit le type. (Sans type,
        // le joker `*` et le `*n` des sauts se collent en `[:**2]` ; rendu
        // existant, non modifié par ce lot de tests.)
        let ligne = |min, max| {
            expand(ExpandDirection::Both, &["T"], min, max)
                .explain_tree()
                .lines()
                .next()
                .expect("une ligne")
                .to_string()
        };
        assert_eq!(ligne(1, Some(1)), "Expand (a)--[:T]--(b)");
        assert_eq!(ligne(2, Some(2)), "Expand (a)--[:T*2]--(b)");
        assert_eq!(ligne(1, Some(3)), "Expand (a)--[:T*1..3]--(b)");
        assert_eq!(ligne(2, None), "Expand (a)--[:T*2..]--(b)");
    }

    #[test]
    fn explain_tree_agregat_projection_jointure_union() {
        let agregat = LogicalOperator::Aggregate(AggregateOp {
            group_by: vec![prop("n", "city")],
            aggregates: vec![
                aggregat(AggregateFunction::Count, Some("c")),
                aggregat(AggregateFunction::Sum, None),
            ],
            input: boxed_scan("n"),
            having: None,
            semantics: AggregateSemantics::default(),
        });
        assert_eq!(
            agregat.explain_tree(),
            "Aggregate (group: [n.city], aggs: [count(...) AS c, sum(...)])\n  NodeScan (n:*)\n"
        );

        let project = LogicalOperator::Project(ProjectOp {
            projections: vec![
                Projection {
                    expression: prop("n", "name"),
                    alias: Some("x".into()),
                },
                Projection {
                    expression: int(1),
                    alias: None,
                },
            ],
            input: boxed_scan("n"),
            pass_through_input: false,
        });
        assert_eq!(
            project.explain_tree(),
            "Project (n.name AS x, 1)\n  NodeScan (n:*)\n"
        );

        assert_eq!(
            join(JoinType::Inner).explain_tree(),
            "Join (Inner)\n  NodeScan (a:*)\n  NodeScan (b:*)\n"
        );

        let union = LogicalOperator::Union(UnionOp {
            inputs: vec![scan("a", None), scan("b", None)],
        });
        assert_eq!(
            union.explain_tree(),
            "Union (2 branches)\n  NodeScan (a:*)\n  NodeScan (b:*)\n"
        );

        let gauche_sans = LogicalOperator::LeftJoin(LeftJoinOp {
            left: boxed_scan("a"),
            right: boxed_scan("b"),
            condition: None,
        });
        assert!(gauche_sans.explain_tree().starts_with("LeftJoin\n"));
        let gauche_avec = LogicalOperator::LeftJoin(LeftJoinOp {
            left: boxed_scan("a"),
            right: boxed_scan("b"),
            condition: Some(var("c")),
        });
        assert!(
            gauche_avec
                .explain_tree()
                .starts_with("LeftJoin (condition: ")
        );

        let apply = LogicalOperator::Apply(ApplyOp {
            input: boxed_scan("a"),
            subplan: boxed_scan("b"),
            shared_variables: vec![],
            optional: false,
        });
        assert_eq!(
            apply.explain_tree(),
            "Apply\n  NodeScan (a:*)\n  NodeScan (b:*)\n"
        );
    }

    #[test]
    fn explain_tree_pagination_distinct_unwind_et_scan_d_aretes() {
        let saut = LogicalOperator::Skip(SkipOp {
            count: CountExpr::Parameter("s".into()),
            input: Box::new(LogicalOperator::Distinct(DistinctOp {
                input: Box::new(LogicalOperator::Unwind(UnwindOp {
                    expression: var("l"),
                    variable: "x".into(),
                    ordinality_var: None,
                    offset_var: None,
                    input: Box::new(LogicalOperator::EdgeScan(EdgeScanOp {
                        variable: "r".into(),
                        edge_types: vec!["A".into(), "B".into()],
                        input: None,
                    })),
                })),
                columns: None,
            })),
        });
        assert_eq!(
            saut.explain_tree(),
            "Skip ($s)\n  Distinct\n    Unwind (x)\n      EdgeScan (r:A|B)\n"
        );
    }

    #[test]
    fn explain_tree_mutations() {
        assert_eq!(
            create_node("n", &["A", "B"], None).explain_tree(),
            "CreateNode (n:A:B)\n"
        );
        assert_eq!(
            create_node("n", &["A"], Some(boxed_scan("m"))).explain_tree(),
            "CreateNode (n:A)\n  NodeScan (m:*)\n"
        );
        assert_eq!(
            delete_node("n").explain_tree(),
            "DeleteNode (n)\n  NodeScan (n:*)\n"
        );
        assert_eq!(
            set_property("n", &["age", "name"]).explain_tree(),
            "SetProperty (n.age, n.name)\n  NodeScan (n:*)\n"
        );
        let etiquette = LogicalOperator::AddLabel(AddLabelOp {
            variable: "n".into(),
            labels: vec!["A".into(), "B".into()],
            input: boxed_scan("n"),
        });
        assert_eq!(
            etiquette.explain_tree(),
            "AddLabel (n:A:B)\n  NodeScan (n:*)\n"
        );

        let arete = LogicalOperator::CreateEdge(CreateEdgeOp {
            variable: None,
            from_variable: "a".into(),
            to_variable: "b".into(),
            edge_type: "KNOWS".into(),
            properties: vec![],
            input: boxed_scan("a"),
        });
        assert_eq!(
            arete.explain_tree(),
            "CreateEdge (a)-[?:KNOWS]->(b)\n  NodeScan (a:*)\n"
        );
        assert_eq!(LogicalOperator::Empty.explain_tree(), "Empty\n");
    }

    #[test]
    fn fmt_expr_couvre_les_formes_lisibles_et_le_repli_debug() {
        assert_eq!(fmt_expr(&var("n")), "n");
        assert_eq!(fmt_expr(&prop("n", "age")), "n.age");
        assert_eq!(fmt_expr(&int(30)), "30");
        assert_eq!(
            fmt_expr(&LogicalExpression::Binary {
                left: Box::new(var("a")),
                op: BinaryOp::Add,
                right: Box::new(int(1)),
            }),
            "a Add 1"
        );
        assert_eq!(
            fmt_expr(&LogicalExpression::Unary {
                op: UnaryOp::Neg,
                operand: Box::new(var("a")),
            }),
            "Neg a"
        );
        assert_eq!(
            fmt_expr(&LogicalExpression::FunctionCall {
                name: "size".into(),
                args: vec![var("l"), int(2)],
                distinct: false,
            }),
            "size(l, 2)"
        );
        assert!(
            fmt_expr(&LogicalExpression::List(vec![int(1)])).starts_with("List("),
            "repli sur Debug pour les autres formes"
        );
    }
}
