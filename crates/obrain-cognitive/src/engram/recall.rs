//! Recall engine, warmup selection, and reconsolidation.
//!
//! This module implements a two-path recall mechanism:
//! 1. **Direct recall** — find engrams whose ensemble contains the cue nodes.
//! 2. **Hopfield recall** — Modern Hopfield attention: `softmax(β × P^T × q) × P`
//!    with per-engram precision β. Falls back to VectorIndex if no patterns are
//!    loaded in the Hopfield matrix.
//!
//! Results are merged, deduplicated, and ranked by a combined confidence score.
//!
//! The [`WarmupSelector`] adds MMR-based diversity to avoid returning a cluster
//! of near-identical engrams. [`reconsolidate`] handles memory updating when
//! prediction error triggers ensemble modification.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use obrain_common::types::NodeId;
use serde::{Deserialize, Serialize};

use super::hopfield::{self, MmrResult, PatternMatrix};
use super::position::{PosError, PosIndex, PositionProvider};
use super::spectral::SpectralEncoder;
use super::store::EngramStore;
use super::traits::VectorIndex;
use super::types::{Engram, EngramId};

// ---------------------------------------------------------------------------
// RecallResult
// ---------------------------------------------------------------------------

/// Échelle de quantification des poids d'ensemble fractionnaires.
///
/// 1024 donne trois chiffres significatifs à un poids de `[0, 1]` : un membre
/// qui pèse 0,0009 est encore représenté (1), là où l'arrondi entier l'aurait
/// supprimé. Le théorème d'exactitude reste valable — la moyenne pondérée est
/// invariante par changement d'échelle commune, et la somme reste très en deçà
/// de la borne `2^29` des poids entiers.
pub const ECHELLE_POIDS: f64 = 1024.0;

/// Convertit un poids fractionnaire en entier NON NÉGATIF.
///
/// Le résultat est saturé à `2^29 - 1` : au-delà, la somme des poids ne tiendrait
/// plus dans l'hypothèse du théorème d'exactitude. Un poids aussi grand ne se
/// produit pas dans les données réelles (ce sont des parts d'épisodes), mais la
/// saturation est ici préférée à un `as u32` qui, lui, enveloppe silencieusement
/// (`1e30 as u32` rend `u32::MAX` sans le dire, `-1.0 as u32` rend `0`).
pub fn poids_entier(w: f64) -> u32 {
    let q = (w * ECHELLE_POIDS).round();
    if !q.is_finite() || q <= 0.0 {
        return 0;
    }
    q.min((1u32 << 29) as f64 - 1.0) as u32
}

/// A single recall result with its confidence score and the retrieved engram.
#[derive(Debug, Clone)]
pub struct RecallResult {
    /// The identifier of the recalled engram.
    pub engram_id: EngramId,
    /// Combined confidence score in [0.0, 1.0].
    pub confidence: f64,
    /// The retrieved engram data.
    pub engram: Engram,
}

// ---------------------------------------------------------------------------
// Diagnostic d'ambiguïté : ensemble imbriqué expliquant les mêmes indices
// ---------------------------------------------------------------------------

/// Deux candidats dont l'un contient l'autre et qui expliquent **exactement les
/// mêmes indices observés**.
///
/// # Ce que ce diagnostic dit, et ce qu'il ne dit pas
///
/// Il dit : « pour ces indices-là, un ensemble IMBRIQUÉ rend le même compte que
/// l'ensemble plus large — les deux sont compatibles avec ce qui a été observé ».
/// Il ne dit **pas** lequel est la bonne réponse, et il ne modifie ni le
/// classement ni la liste rendue.
///
/// # Pourquoi aucune fusion n'est appliquée
///
/// Décider que le petit est une version ANTÉRIEURE du grand demande une preuve
/// de filiation ORIENTÉE. Le chemin de formation observé n'en produit pas : des
/// `source_episodes` identiques indiqueraient seulement des sources communes,
/// ce qui n'atteste pas l'antériorité, et le renseignement de ce champ n'est pas
/// fait par le producteur actuel (mesuré : vide sur tous les engrammes formés
/// par `open_substrate_observed`). Effondrer le fragment sur un score, une
/// inclusion d'ensembles ou une provenance non produite serait une inférence
/// déguisée en preuve ; le diagnostic la laisse donc visible au lieu de la
/// masquer.
///
/// Le diagnostic est VOLONTAIREMENT agnostique de la provenance : il signale
/// toute paire imbriquée expliquant les mêmes indices, qu'elle soit une étape ou
/// une mémoire réellement indépendante — précisément parce que le signal ne peut
/// pas les distinguer. L'indépendance, elle, est préservée par le fait qu'il ne
/// RETIRE jamais un candidat : la liste rendue est intacte.
#[derive(Debug, Clone, PartialEq)]
pub struct AmbiguiteImbriquee {
    /// Le plus PETIT des deux ensembles (celui qui gagne aujourd'hui sur un
    /// indice partiel à cause du biais `recouvrement / |ensemble|`).
    pub fragment: EngramId,
    /// Le plus GRAND, qui explique les mêmes indices.
    pub complet: EngramId,
    /// Les indices observés que les DEUX ensembles contiennent (non vide).
    pub indices_communs: Vec<NodeId>,
    /// Rang du fragment dans la liste rendue (0 = premier).
    pub rang_fragment: usize,
    /// Rang du complet dans la liste rendue.
    pub rang_complet: usize,
}

/// Repère, dans une liste de résultats DÉJÀ bornée, les paires imbriquées qui
/// expliquent exactement les mêmes indices.
///
/// Coût : un PRÉCALCUL `O(k · (|ensemble| + |indices|))` — un ensemble de
/// membres puis son intersection avec les indices, PAR candidat — puis
/// `O(k² · (|ensemble| + |indices|))` de comparaisons paires sur ces ensembles
/// déjà construits (`is_subset` + comparaison d'intersections). Aucun accès au
/// store, aucun clone d'engramme, aucune modification du classement. Les
/// anciennes API sont inchangées : ce diagnostic est un appel SÉPARÉ sur les
/// résultats obtenus.
pub fn diagnostiquer_imbrications(
    cues: &[NodeId],
    resultats: &[RecallResult],
) -> Vec<AmbiguiteImbriquee> {
    let indices: HashSet<NodeId> = cues.iter().copied().collect();

    // PRÉCALCUL — une fois par candidat, pas par paire. Ce sont ces constructions
    // (ensembles de membres, puis intersection avec les indices) qui dominent le
    // coût réel ; les décrire « O(k² · |indices|) » les omettait.
    let membres: Vec<HashSet<NodeId>> = resultats
        .iter()
        .map(|r| r.engram.node_ids().into_iter().collect())
        .collect();
    let expliques: Vec<HashSet<NodeId>> = membres
        .iter()
        .map(|m| m.intersection(&indices).copied().collect())
        .collect();

    let mut ambiguites: Vec<AmbiguiteImbriquee> = Vec::new();
    for i in 0..resultats.len() {
        for j in (i + 1)..resultats.len() {
            let (petit, grand, rang_petit, rang_grand) =
                if membres[i].len() < membres[j].len() && membres[i].is_subset(&membres[j]) {
                    (i, j, i, j)
                } else if membres[j].len() < membres[i].len() && membres[j].is_subset(&membres[i]) {
                    (j, i, j, i)
                } else {
                    continue;
                };
            // Le signal ne vaut que si les deux expliquent EXACTEMENT la même
            // chose : sur un indice que seul le grand contient, il n'y a pas
            // d'ambiguïté — le grand est simplement mieux informé.
            if expliques[petit].is_empty() || expliques[petit] != expliques[grand] {
                continue;
            }
            let mut communs: Vec<NodeId> = expliques[petit].iter().copied().collect();
            communs.sort_unstable();
            ambiguites.push(AmbiguiteImbriquee {
                fragment: resultats[petit].engram.id,
                complet: resultats[grand].engram.id,
                indices_communs: communs,
                rang_fragment: rang_petit,
                rang_complet: rang_grand,
            });
        }
    }
    ambiguites
}
// ---------------------------------------------------------------------------
// RecallEngine
// ---------------------------------------------------------------------------

/// The recall engine combines direct and spectral retrieval paths.
#[derive(Debug)]
pub struct RecallEngine {
    /// Weight given to the direct (overlap) path vs. spectral path.
    direct_weight: f64,
    /// Cached Hopfield pattern matrix, keyed by `(store revision, dimension)`.
    ///
    /// Rebuilding it per call cost 79-85% of the whole recall path and spiked to
    /// 4.8 ms at n=2000 (see `PatternMatrix::from_store`). The cache is
    /// invalidated whenever [`EngramStore::revision`] changes, so a mutation can
    /// never be served from stale derived state.
    matrix_cache: parking_lot::Mutex<Option<(u64, usize, Arc<PatternMatrix>)>>,
    /// Cached position index, keyed by `(store revision, provider id, dimension)`.
    ///
    /// Same invalidation discipline as `matrix_cache`: derived state is rebuilt
    /// when and only when the store changes.
    position_cache: parking_lot::Mutex<Option<(u64, usize, usize, Arc<PosIndex>)>>,
}

impl RecallEngine {
    /// Creates a new recall engine with default weights (0.6 direct, 0.4 spectral).
    pub fn new() -> Self {
        Self {
            direct_weight: 0.6,
            matrix_cache: parking_lot::Mutex::new(None),
            position_cache: parking_lot::Mutex::new(None),
        }
    }

    /// Builds (or reuses) the position index for the store's current state.
    ///
    /// `provider_id` distinguishes providers: two different feature spaces must
    /// never share a cached index.
    fn position_index(
        &self,
        store: &EngramStore,
        provider: &dyn PositionProvider,
        provider_id: usize,
        dim: usize,
    ) -> Result<Arc<PosIndex>, PosError> {
        let revision = store.revision();
        {
            let guard = self.position_cache.lock();
            if let Some((rev, pid, d, index)) = guard.as_ref()
                && *rev == revision
                && *pid == provider_id
                && *d == dim
            {
                return Ok(Arc::clone(index));
            }
        }
        let mut index = PosIndex::new(dim)?;
        let mut failure: Option<PosError> = None;
        store.for_each(|engram| {
            if failure.is_some() {
                return;
            }
            // ── LES POIDS FRACTIONNAIRES NE DOIVENT PAS DISPARAÎTRE ──────────
            // Le théorème d'exactitude veut des ENTIERS non négatifs ; les poids
            // d'ensemble réels sont des FRACTIONS (`node_episodes / total`,
            // formation.rs). Les arrondir tels quels (`w.round() as u32`) faisait
            // tomber tout membre de poids < 0,5 à ZÉRO, donc le retirait du
            // centroïde — et un engramme dont TOUS les membres sont sous 0,5
            // disparaissait entièrement de l'index de position, sans erreur ni
            // compteur (mesuré : engramme à poids 0,4 absent des hits).
            // On quantifie donc sur une échelle qui conserve la résolution, et on
            // REFUSE un poids négatif ou non fini au lieu de le coercer.
            let mut membres: Vec<(NodeId, u32)> = Vec::with_capacity(engram.ensemble.len());
            let mut mauvais_poids: Option<PosError> = None;
            for (nid, w) in &engram.ensemble {
                if !w.is_finite() || *w < 0.0 {
                    mauvais_poids = Some(PosError::Negative(*nid));
                    break;
                }
                let p = poids_entier(*w);
                if p > 0 {
                    membres.push((*nid, p));
                }
            }
            if let Some(e) = mauvais_poids {
                failure = Some(e);
                return;
            }
            if membres.is_empty() {
                return;
            }
            if let Err(e) = index.insert(engram.id, &membres, provider) {
                failure = Some(e);
            }
        });
        if let Some(e) = failure {
            return Err(e);
        }
        let index = Arc::new(index);
        *self.position_cache.lock() = Some((revision, provider_id, dim, Arc::clone(&index)));
        Ok(index)
    }

    /// Returns the Hopfield pattern matrix for the store's current state.
    ///
    /// Rebuilds only when the store revision or the requested dimension changed.
    fn pattern_matrix(&self, store: &EngramStore, dim: usize) -> Arc<PatternMatrix> {
        let revision = store.revision();
        {
            let guard = self.matrix_cache.lock();
            if let Some((rev, d, matrix)) = guard.as_ref()
                && *rev == revision
                && *d == dim
            {
                return Arc::clone(matrix);
            }
        }
        let matrix = Arc::new(PatternMatrix::from_store(store, dim));
        *self.matrix_cache.lock() = Some((revision, dim, Arc::clone(&matrix)));
        matrix
    }

    /// Recall engrams matching the given cue nodes.
    ///
    /// # Two-path recall
    /// 1. **Direct**: finds engrams whose ensemble contains any of the cue nodes
    ///    and scores them by overlap fraction.
    /// 2. **Hopfield**: encodes cues as a spectral vector and uses Modern Hopfield
    ///    retrieval (`softmax(β × P^T × q)`) with per-engram precision β.
    ///    Falls back to VectorIndex nearest-neighbor if no Hopfield patterns are loaded.
    ///
    /// Results are merged by engram ID, deduplicated, and sorted by descending
    /// confidence.
    pub fn recall(
        &self,
        store: &EngramStore,
        cues: &[NodeId],
        vector_index: &dyn VectorIndex,
        spectral: &SpectralEncoder,
        k: usize,
    ) -> Vec<RecallResult> {
        self.recall_inner(store, cues, vector_index, spectral, k, None)
            .ok()
            .flatten()
            .unwrap_or_default()
    }

    /// Recall with a **third path**: position proximity between engrams.
    ///
    /// The existing two paths cannot generalise positionally: the direct path
    /// needs shared nodes, and the spectral path hashes node ids, so two engrams
    /// with disjoint ensembles are orthogonal by construction. Aggregating a node
    /// *position* over each engram's members and comparing centroids is what makes
    /// "a different engram, in the same place" retrievable at all.
    ///
    /// `position_weight` is taken out of the total: the three weights are
    /// renormalised so the confidence stays in `[0, 1]`. With
    /// `position_weight = 0` the result is identical to [`Self::recall`].
    ///
    /// Returns `Err` when the provider cannot supply a member's position - a
    /// silent zero would look like "nothing similar", which is a different claim.
    #[allow(clippy::too_many_arguments)] // API publique : chaque paramètre est un réglage distinct du rappel
    pub fn recall_with_position(
        &self,
        store: &EngramStore,
        cues: &[NodeId],
        vector_index: &dyn VectorIndex,
        spectral: &SpectralEncoder,
        k: usize,
        provider: &dyn PositionProvider,
        provider_id: usize,
        position_weight: f64,
    ) -> Result<Vec<RecallResult>, PosError> {
        if position_weight <= 0.0 {
            return self
                .recall_inner(store, cues, vector_index, spectral, k, None)
                .map(|v| v.unwrap_or_default());
        }
        self.recall_inner(
            store,
            cues,
            vector_index,
            spectral,
            k,
            Some((provider, provider_id, position_weight)),
        )
        .map(|v| v.unwrap_or_default())
    }

    #[allow(clippy::too_many_arguments)]
    fn recall_inner(
        &self,
        store: &EngramStore,
        cues: &[NodeId],
        vector_index: &dyn VectorIndex,
        spectral: &SpectralEncoder,
        k: usize,
        position: Option<(&dyn PositionProvider, usize, f64)>,
    ) -> Result<Option<Vec<RecallResult>>, PosError> {
        if cues.is_empty() || k == 0 {
            return Ok(Some(Vec::new()));
        }

        let cue_set: HashSet<NodeId> = cues.iter().copied().collect();

        // -- Path 1: Direct recall via node overlap --
        let mut scores: HashMap<EngramId, [f64; 3]> = HashMap::new(); // direct, hopfield, position

        for &cue in cues {
            for engram_id in store.find_by_node(cue) {
                if let Some(engram) = store.get(engram_id) {
                    let overlap = engram
                        .ensemble
                        .iter()
                        .filter(|(nid, _)| cue_set.contains(nid))
                        .count();
                    let total = engram.ensemble.len().max(1);
                    let overlap_score = overlap as f64 / total as f64;

                    let entry = scores.entry(engram_id).or_insert([0.0; 3]);
                    // Take the best overlap score across cue lookups.
                    if overlap_score > entry[0] {
                        entry[0] = overlap_score;
                    }
                }
            }
        }

        // -- Path 2: Modern Hopfield retrieval (replaces basic VectorIndex lookup) --
        let cue_ensemble: Vec<(NodeId, f64)> = cues.iter().map(|&nid| (nid, 1.0)).collect();
        let query_vec = spectral.encode(&cue_ensemble);
        let dim = spectral.dimensions();

        // Hopfield pattern matrix, cached against the store revision.
        let matrix = self.pattern_matrix(store, dim);

        if !matrix.is_empty() {
            // Use Modern Hopfield attention: softmax(β × P^T × q)
            let hopfield_results = hopfield::hopfield_retrieve(&matrix, &query_vec, store, k * 2);
            for hr in &hopfield_results {
                let entry = scores.entry(hr.engram_id).or_insert([0.0; 3]);
                // Attention weight is already in [0, 1] and sums to 1 — use it
                // as the "spectral" score. Scale by the number of patterns so
                // that a dominant Hopfield match produces a score close to 1.0.
                let hopfield_score = (hr.attention_weight * matrix.len() as f64).min(1.0);
                if hopfield_score > entry[1] {
                    entry[1] = hopfield_score;
                }
            }
        } else {
            // Fallback: no spectral signatures indexed → use VectorIndex (Phase 1 compat)
            let spectral_results = vector_index.nearest(&query_vec, k * 2);
            for (id_str, distance) in &spectral_results {
                if let Ok(raw_id) = id_str.parse::<u64>() {
                    let engram_id = EngramId(raw_id);
                    let similarity = (1.0 - distance).clamp(0.0, 1.0);
                    let entry = scores.entry(engram_id).or_insert([0.0; 3]);
                    if similarity > entry[1] {
                        entry[1] = similarity;
                    }
                }
            }
        }

        // -- Path 3: position proximity (optional) --
        let mut position_weight = 0.0;
        if let Some((provider, provider_id, weight)) = position {
            let dim = match provider.position(cues[0]) {
                Some(p) if !p.is_empty() => p.len(),
                _ => 0,
            };
            if dim > 0 {
                let index = self.position_index(store, provider, provider_id, dim)?;
                let query: Vec<(NodeId, u32)> = cues.iter().map(|&n| (n, 1u32)).collect();
                let mut scratch: Vec<f32> = Vec::new();
                let mut hits: Vec<(EngramId, f32)> = Vec::new();
                index.top_k_exact(&query, provider, k * 2, &mut scratch, &mut hits, None)?;
                // ── LA VOIE POSITION NE PÈSE QUE SI ELLE APPORTE UNE PREUVE ──
                // Défaut mesuré : `position_weight` était posé dès que `dim > 0`,
                // donc même quand l'index ne rendait AUCUN hit (index vide,
                // provider incomplet, engrammes membres absents). La
                // renormalisation divisait alors toutes les confiances
                // historiques par (1 + w) sans qu'aucune information de position
                // n'ait servi : mesuré, une confiance de 1.0 tombait à 0.6667
                // alors que le classement direct était identique. Une voie qui
                // n'a rien trouvé ne doit pas affaiblir celles qui ont trouvé.
                let mut apporte = false;
                for (engram_id, d2) in hits {
                    // Monotone, bounded, and 1.0 for an exact position match.
                    let similarity = 1.0 / (1.0 + f64::from(d2).sqrt());
                    let entry = scores.entry(engram_id).or_insert([0.0; 3]);
                    if similarity > entry[2] {
                        entry[2] = similarity;
                    }
                    apporte = true;
                }
                if apporte {
                    position_weight = weight;
                }
            }
        }

        // -- Merge and rank --
        // The weights are renormalised so `confidence` stays in [0, 1] whatever
        // the caller chose. With `position_weight == 0` this is bit-for-bit the
        // historical behaviour: direct_weight + (1 - direct_weight) = 1.
        let raw_total = self.direct_weight + (1.0 - self.direct_weight) + position_weight;
        let w_direct = self.direct_weight / raw_total;
        let w_spectral = (1.0 - self.direct_weight) / raw_total;
        let w_position = position_weight / raw_total;
        let mut results: Vec<RecallResult> = scores
            .into_iter()
            .filter_map(|(engram_id, s)| {
                let engram = store.get(engram_id)?;
                let confidence =
                    (w_direct * s[0] + w_spectral * s[1] + w_position * s[2]).clamp(0.0, 1.0);
                Some(RecallResult {
                    engram_id,
                    confidence,
                    engram,
                })
            })
            .collect();

        results.sort_by(|a, b| {
            b.confidence
                .partial_cmp(&a.confidence)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        results.truncate(k);
        Ok(Some(results))
    }
}

impl Default for RecallEngine {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// WarmupConfig + WarmupSelector
// ---------------------------------------------------------------------------

/// Configuration for warmup engram selection.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WarmupConfig {
    /// Maximum number of engrams to return.
    pub max_engrams: usize,
    /// MMR diversity parameter: 1.0 = pure relevance, 0.0 = pure diversity.
    pub diversity_lambda: f64,
    /// Minimum engram strength required for inclusion.
    pub min_strength: f64,
}

impl Default for WarmupConfig {
    fn default() -> Self {
        Self {
            max_engrams: 5,
            diversity_lambda: 0.7,
            min_strength: 0.3,
        }
    }
}

/// An activated engram selected for context warm-up.
///
/// The dominant engram is enriched with full detail, while secondaries
/// carry only a condensed summary of their ensemble.
#[derive(Debug, Clone)]
pub struct ActivatedEngram {
    /// The engram identifier.
    pub engram_id: EngramId,
    /// Relevance score from the selection pipeline.
    pub relevance: f64,
    /// MMR score at selection time.
    pub mmr_score: f64,
    /// The full engram data.
    pub engram: Engram,
    /// Whether this is the dominant (highest-activation) engram.
    pub is_dominant: bool,
    /// Summary: for the dominant this is `DetailLevel::Full`, for secondaries
    /// it is `DetailLevel::Summary` with a condensed representation.
    pub detail: DetailLevel,
}

/// Detail level for an activated engram in the warm-up context.
#[derive(Debug, Clone)]
pub enum DetailLevel {
    /// Full detail — all ensemble nodes with weights.
    Full,
    /// Condensed summary — only the top-N contributing nodes.
    Summary {
        /// The top contributing nodes (sorted by weight descending).
        top_nodes: Vec<(NodeId, f64)>,
    },
}

/// Selects diverse, relevant engrams for context warm-up using the full
/// Hopfield → softmax_compete → MMR pipeline.
#[derive(Debug)]
pub struct WarmupSelector;

impl WarmupSelector {
    /// Select warmup engrams using the full Phase 3 pipeline.
    ///
    /// # Pipeline
    /// 1. **Hopfield retrieve** — top-K candidates via Modern Hopfield attention
    /// 2. **Softmax compete** — lateral inhibition eliminates weak candidates (threshold 0.15)
    /// 3. **MMR** — Max Marginal Relevance ensures diversity (λ=0.7)
    /// 4. **Truncate** — limit to budget
    /// 5. **Enrich** — dominant in detail, secondaries in summary
    ///
    /// Falls back to the basic recall path when no spectral signatures are available
    /// (Phase 1 backward compatibility).
    pub fn select_warmup_engrams(
        store: &EngramStore,
        cues: &[NodeId],
        vector_index: &dyn VectorIndex,
        spectral: &SpectralEncoder,
        config: &WarmupConfig,
    ) -> Vec<ActivatedEngram> {
        if cues.is_empty() || config.max_engrams == 0 {
            return Vec::new();
        }

        let budget = config.max_engrams;
        let dim = spectral.dimensions();

        // `select_warmup_engrams` is a free function, so it has no engine to
        // cache against: it rebuilds once per call. That is now O(n) rather than
        // the old O(n^2), and it no longer clones the store, so the rebuild is
        // cheap - but unlike `recall()` it is not free. Making it a method (or
        // threading an engine through) would remove that last rebuild.
        let matrix = PatternMatrix::from_store(store, dim);

        // Encode query from cues.
        let cue_ensemble: Vec<(NodeId, f64)> = cues.iter().map(|&nid| (nid, 1.0)).collect();
        let query_vec = spectral.encode(&cue_ensemble);

        if !matrix.is_empty() {
            // --- Phase 3 pipeline: Hopfield → softmax → MMR → truncate → enrich ---

            // Step 1: Hopfield retrieve top-K candidates (3× budget for headroom).
            let candidates = hopfield::hopfield_retrieve(&matrix, &query_vec, store, budget * 3);

            if candidates.is_empty() {
                return Vec::new();
            }

            // Filter by minimum strength before competition.
            let candidates: Vec<_> = candidates
                .into_iter()
                .filter(|c| c.engram.strength >= config.min_strength)
                .collect();

            if candidates.is_empty() {
                return Vec::new();
            }

            // Step 2: Softmax competitive activation with lateral inhibition.
            let competed = hopfield::softmax_compete(&candidates, 0.15);

            if competed.is_empty() {
                return Vec::new();
            }

            // Step 3: MMR for diversity.
            let mmr_results = hopfield::max_marginal_relevance(&competed, config.diversity_lambda);

            // Step 4: Truncate to budget.
            let truncated: Vec<_> = mmr_results.into_iter().take(budget).collect();

            // Step 5: Enrich — dominant gets full detail, secondaries get summary.
            enrich_with_background(truncated)
        } else {
            // --- Fallback: Phase 1 compatible path (no spectral signatures) ---
            let engine = RecallEngine::new();
            let recall_results = engine.recall(store, cues, vector_index, spectral, budget * 3);

            let filtered: Vec<_> = recall_results
                .into_iter()
                .filter(|r| r.engram.strength >= config.min_strength)
                .take(budget)
                .collect();

            // Convert to ActivatedEngram with first as dominant.
            filtered
                .into_iter()
                .enumerate()
                .map(|(i, r)| {
                    let is_dominant = i == 0;
                    ActivatedEngram {
                        engram_id: r.engram_id,
                        relevance: r.confidence,
                        mmr_score: r.confidence,
                        engram: r.engram.clone(),
                        is_dominant,
                        detail: if is_dominant {
                            DetailLevel::Full
                        } else {
                            make_summary(&r.engram)
                        },
                    }
                })
                .collect()
        }
    }
}

/// Enrich MMR results: dominant engram gets full detail, secondaries get condensed summary.
fn enrich_with_background(results: Vec<MmrResult>) -> Vec<ActivatedEngram> {
    results
        .into_iter()
        .map(|r| {
            let detail = if r.is_dominant {
                DetailLevel::Full
            } else {
                make_summary(&r.engram)
            };
            ActivatedEngram {
                engram_id: r.engram_id,
                relevance: r.relevance,
                mmr_score: r.mmr_score,
                engram: r.engram,
                is_dominant: r.is_dominant,
                detail,
            }
        })
        .collect()
}

/// Create a summary detail level from an engram — top 3 contributing nodes.
fn make_summary(engram: &Engram) -> DetailLevel {
    const SUMMARY_TOP_N: usize = 3;
    let mut top: Vec<(NodeId, f64)> = engram.ensemble.clone();
    top.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    top.truncate(SUMMARY_TOP_N);
    DetailLevel::Summary { top_nodes: top }
}

// ---------------------------------------------------------------------------
// Reconsolidation
// ---------------------------------------------------------------------------

/// Reconsolidate an engram by merging new nodes into its ensemble.
///
/// When a prediction error exceeds the given threshold, the engram's ensemble
/// is updated to incorporate the new evidence. This models memory reconsolidation
/// — the process by which recalled memories become labile and are re-stored
/// with modifications.
///
/// # Parameters
/// - `engram`: The engram to reconsolidate (modified in place).
/// - `new_nodes`: New node IDs to potentially merge into the ensemble.
/// - `prediction_error`: Magnitude of the prediction error that triggered reconsolidation.
///
/// # Behavior
/// - If `prediction_error <= RECONSOLIDATION_THRESHOLD`, no changes are made.
/// - New nodes not already in the ensemble are added with a weight proportional
///   to the prediction error.
/// - Existing node weights are slightly decayed to make room for new information.
/// - Strength is boosted (successful recall + reconsolidation = reinforcement).
#[allow(dead_code)]
pub fn reconsolidate(engram: &mut Engram, new_nodes: &[NodeId], prediction_error: f64) {
    const RECONSOLIDATION_THRESHOLD: f64 = 0.1;
    const DECAY_FACTOR: f64 = 0.95;
    const MAX_NEW_WEIGHT: f64 = 0.8;
    const STRENGTH_BOOST: f64 = 0.05;

    if !prediction_error.is_finite() || prediction_error < 0.0 {
        // Observation invalide : ne PAS transformer en état cognitif persistant.
        return;
    }
    if prediction_error <= RECONSOLIDATION_THRESHOLD {
        // Sub-threshold: just boost strength for successful recall.
        engram.strength = (engram.strength + STRENGTH_BOOST).min(1.0);
        return;
    }

    // Decay existing weights to make room for new information.
    for (_nid, weight) in &mut engram.ensemble {
        *weight *= DECAY_FACTOR;
    }

    // Add new nodes that are not already in the ensemble. On vérifie l'ensemble
    // COURANT (pas un HashSet précalculé) : une observation [C, C] n'ajoute C
    // qu'une seule fois.
    let new_weight = (prediction_error * 0.5).min(MAX_NEW_WEIGHT);
    for &node_id in new_nodes {
        if !engram.ensemble.iter().any(|(n, _)| *n == node_id) {
            engram.ensemble.push((node_id, new_weight));
        }
    }

    // Boost strength: reconsolidation reinforces the memory.
    engram.strength = (engram.strength + STRENGTH_BOOST).min(1.0);

    // Increment recall count (reconsolidation counts as a recall).
    engram.recall_count += 1;
}

/// Revision NON MONOTONE d un engramme a partir d une observation independante.
///
/// Contrairement a `reconsolidate` (purement ADDITIVE), cette revision ALIGNE
/// l ensemble sur l observation : les noeuds ABSENTS sont decroisses (puis
/// RETIRES sous un plancher), les noeuds observes sont renforces. La vitesse
/// d alignement suit l erreur de prediction (erreur forte = adaptation forte).
/// L historique (strength, recall_count) est preserve ; aucune categorie fixe.
/// BRIQUE INTERNE : suppose des parametres deja valides (voir
/// `EngramManager::revise_adaptive_with`). Non re-exportee publiquement.
#[allow(dead_code)]
pub(crate) fn reconsolidate_adaptive(
    engram: &mut Engram,
    observed: &[NodeId],
    prediction_error: f64,
    scope: super::types::ObservationScope,
    params: super::types::AdaptiveRevisionParams,
) {
    use super::types::ObservationScope;
    if !prediction_error.is_finite() || prediction_error < 0.0 {
        return;
    }
    let lr = (params.lr_base + prediction_error * params.lr_error_gain).clamp(0.0, params.lr_max);
    // DEDUPLICATION de l observation : deux occurrences du MEME NodeId ne
    // doivent pas provoquer un DOUBLE renforcement des poids.
    let mut observed_uniq: Vec<NodeId> = Vec::new();
    for &n in observed {
        if !observed_uniq.contains(&n) {
            observed_uniq.push(n);
        }
    }
    // DECROISSANCE seulement si l observation est COMPLETE. Sous observation
    // PARTIELLE, l absence n est PAS une preuve de disparition : on PRESERVE.
    if scope == ObservationScope::DeclaredComplete {
        for (nid, w) in &mut engram.ensemble {
            if !observed_uniq.contains(nid) {
                *w *= 1.0 - lr;
            }
        }
    }
    // Renforcement / ajout des noeuds OBSERVES (dans les deux portees).
    for &nid in &observed_uniq {
        match engram.ensemble.iter_mut().find(|(n, _)| *n == nid) {
            Some((_, w)) => *w = (*w * (1.0 - lr) + lr).min(1.0),
            None => engram.ensemble.push((nid, lr.max(0.1))),
        }
    }
    // RETRAIT sous plancher : seulement quand l absence est une PREUVE.
    if scope == ObservationScope::DeclaredComplete {
        engram.ensemble.retain(|(_, w)| *w >= params.floor);
    }
    engram.strength = (engram.strength + 0.05).min(1.0);
    engram.recall_count += 1;
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Cosine similarity between two vectors. Returns 0.0 for empty or zero-norm vectors.
#[allow(dead_code)]
fn cosine_similarity(a: &[f64], b: &[f64]) -> f64 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let dot: f64 = a.iter().zip(b.iter()).map(|(x, y)| x * y).sum();
    let norm_a: f64 = a.iter().map(|x| x * x).sum::<f64>().sqrt();
    let norm_b: f64 = b.iter().map(|x| x * x).sum::<f64>().sqrt();
    if norm_a == 0.0 || norm_b == 0.0 {
        return 0.0;
    }
    dot / (norm_a * norm_b)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
#[cfg(test)]
impl RecallEngine {
    fn with_direct_weight(mut self, w: f64) -> Self {
        self.direct_weight = w;
        self
    }
}

mod tests {
    // Module de test : import global idiomatique.
    #[allow(clippy::wildcard_imports)]
    use super::*;
    use crate::engram::traits::InMemoryVectorIndex;

    #[allow(dead_code)]
    fn make_store_and_index() -> (EngramStore, InMemoryVectorIndex, SpectralEncoder) {
        let store = EngramStore::new(None);
        let index = InMemoryVectorIndex::new();
        let spectral = SpectralEncoder::new();

        // Insert a few engrams.
        for i in 1..=5u64 {
            let id = store.next_id();
            let nodes: Vec<(NodeId, f64)> =
                (i..i + 3).map(|n| (NodeId(n), 1.0 / n as f64)).collect();
            let mut engram = Engram::new(id, nodes.clone());
            engram.strength = 0.5 + (i as f64) * 0.05;

            // Index the spectral signature.
            let sig = spectral.encode(&nodes);
            engram.spectral_signature.clone_from(&sig);
            index.upsert(&id.0.to_string(), &sig);

            store.insert(engram);
        }

        (store, index, spectral)
    }

    #[test]
    fn recall_finds_direct_matches() {
        let (store, index, spectral) = make_store_and_index();
        let engine = RecallEngine::new();

        // Cue with NodeId(2) — should match engrams containing node 2.
        let results = engine.recall(&store, &[NodeId(2)], &index, &spectral, 10);
        assert!(!results.is_empty(), "résultat attendu non vide");

        // All results should have non-negative confidence.
        for r in &results {
            assert!(r.confidence >= 0.0);
        }
    }

    #[test]
    fn recall_returns_sorted_by_confidence() {
        let (store, index, spectral) = make_store_and_index();
        let engine = RecallEngine::new();

        let results = engine.recall(&store, &[NodeId(2), NodeId(3)], &index, &spectral, 10);
        for window in results.windows(2) {
            assert!(window[0].confidence >= window[1].confidence);
        }
    }

    #[test]
    fn recall_respects_k_limit() {
        let (store, index, spectral) = make_store_and_index();
        let engine = RecallEngine::new();

        let results = engine.recall(&store, &[NodeId(2)], &index, &spectral, 2);
        assert!(results.len() <= 2);
    }

    #[test]
    fn recall_empty_cues_returns_empty() {
        let (store, index, spectral) = make_store_and_index();
        let engine = RecallEngine::new();
        let results = engine.recall(&store, &[], &index, &spectral, 10);
        assert!(results.is_empty(), "résultat attendu vide");
    }

    #[test]
    fn warmup_selector_respects_min_strength() {
        let (store, index, spectral) = make_store_and_index();
        let config = WarmupConfig {
            max_engrams: 10,
            diversity_lambda: 0.7,
            min_strength: 0.7, // Only the strongest engrams.
        };

        let results =
            WarmupSelector::select_warmup_engrams(&store, &[NodeId(3)], &index, &spectral, &config);
        for r in &results {
            assert!(r.engram.strength >= config.min_strength);
        }
    }

    #[test]
    fn warmup_selector_limits_count() {
        let (store, index, spectral) = make_store_and_index();
        let config = WarmupConfig {
            max_engrams: 2,
            diversity_lambda: 0.7,
            min_strength: 0.0,
        };

        let results =
            WarmupSelector::select_warmup_engrams(&store, &[NodeId(3)], &index, &spectral, &config);
        assert!(results.len() <= 2);
    }

    #[test]
    fn reconsolidate_below_threshold_only_boosts_strength() {
        let id = EngramId(1);
        let mut engram = Engram::new(id, vec![(NodeId(1), 1.0), (NodeId(2), 0.5)]);
        let old_strength = engram.strength;
        let old_ensemble_len = engram.ensemble.len();

        reconsolidate(&mut engram, &[NodeId(99)], 0.05);

        assert!(engram.strength > old_strength);
        assert_eq!(engram.ensemble.len(), old_ensemble_len); // No new nodes added.
    }

    #[test]
    fn reconsolidate_above_threshold_adds_nodes() {
        let id = EngramId(1);
        let mut engram = Engram::new(id, vec![(NodeId(1), 1.0), (NodeId(2), 0.5)]);

        reconsolidate(&mut engram, &[NodeId(99), NodeId(100)], 0.5);

        let node_ids: Vec<NodeId> = engram.ensemble.iter().map(|(nid, _)| *nid).collect();
        assert!(node_ids.contains(&NodeId(99)));
        assert!(node_ids.contains(&NodeId(100)));
        assert_eq!(engram.recall_count, 1);
    }

    #[test]
    fn reconsolidate_does_not_duplicate_existing_nodes() {
        let id = EngramId(1);
        let mut engram = Engram::new(id, vec![(NodeId(1), 1.0), (NodeId(2), 0.5)]);

        reconsolidate(&mut engram, &[NodeId(1), NodeId(99)], 0.5);

        let count_node1 = engram
            .ensemble
            .iter()
            .filter(|(nid, _)| *nid == NodeId(1))
            .count();
        assert_eq!(count_node1, 1); // Not duplicated.
    }

    #[test]
    fn reconsolidate_observation_invalide_ne_modifie_pas_l_etat() {
        let id = EngramId(1);
        let original = Engram::new(id, vec![(NodeId(1), 1.0), (NodeId(2), 0.5)]);

        // Erreur de prédiction NaN : observation invalide, AUCUNE transformation.
        let mut nan = original.clone();
        reconsolidate(&mut nan, &[NodeId(99)], f64::NAN);
        assert_eq!(nan.ensemble, original.ensemble, "NaN : ensemble inchangé");
        assert_eq!(nan.strength, original.strength, "NaN : force inchangée");
        assert_eq!(
            nan.recall_count, original.recall_count,
            "NaN : compteur inchangé"
        );

        // Erreur de prédiction négative : même garde, aucune transformation.
        let mut neg = original.clone();
        reconsolidate(&mut neg, &[NodeId(99)], -0.5);
        assert_eq!(
            neg.ensemble, original.ensemble,
            "négative : ensemble inchangé"
        );
        assert_eq!(
            neg.strength, original.strength,
            "négative : force inchangée"
        );
        assert_eq!(
            neg.recall_count, original.recall_count,
            "négative : compteur inchangé"
        );
    }

    #[test]
    fn cosine_similarity_identical_vectors() {
        let v = vec![1.0, 2.0, 3.0];
        let sim = cosine_similarity(&v, &v);
        assert!((sim - 1.0).abs() < 1e-10);
    }

    #[test]
    fn cosine_similarity_orthogonal_vectors() {
        let a = vec![1.0, 0.0];
        let b = vec![0.0, 1.0];
        let sim = cosine_similarity(&a, &b);
        assert!(sim.abs() < 1e-10);
    }

    // -- warmup_pipeline end-to-end test --

    #[test]
    fn warmup_pipeline_end_to_end() {
        use web_time::Instant;

        let store = EngramStore::new(None);
        let index = InMemoryVectorIndex::new();
        let spectral = SpectralEncoder::new();
        let _dim = spectral.dimensions();

        // Create 50 engrams with spectral signatures for the Hopfield path.
        // Group them into clusters to test diversity:
        //   - Cluster A (25 engrams): nodes 1..=3, high overlap
        //   - Cluster B (15 engrams): nodes 50..=52, different region
        //   - Cluster C (10 engrams): nodes 100..=102, another region
        for i in 0..50u64 {
            let id = store.next_id();
            let nodes: Vec<(NodeId, f64)> = if i < 25 {
                // Cluster A: variations around nodes 1-3
                vec![
                    (NodeId(1), 1.0),
                    (NodeId(2), 0.8 + (i as f64) * 0.005),
                    (NodeId(3), 0.5),
                ]
            } else if i < 40 {
                // Cluster B
                vec![
                    (NodeId(50), 1.0),
                    (NodeId(51), 0.7 + (i as f64) * 0.005),
                    (NodeId(52), 0.4),
                ]
            } else {
                // Cluster C
                vec![
                    (NodeId(100), 1.0),
                    (NodeId(101), 0.6 + (i as f64) * 0.005),
                    (NodeId(102), 0.3),
                ]
            };

            let mut engram = Engram::new(id, nodes.clone());
            engram.strength = 0.5 + (i as f64) * 0.008;
            let sig = spectral.encode(&nodes);
            engram.spectral_signature = sig.clone();
            engram.precision = 2.0 + (i as f64) * 0.1;
            index.upsert(&id.0.to_string(), &sig);
            store.insert(engram);
        }

        assert_eq!(store.count(), 50);

        let config = WarmupConfig {
            max_engrams: 3,
            diversity_lambda: 0.7,
            min_strength: 0.3,
        };

        // Query with cues from cluster A.
        let cues = vec![NodeId(1), NodeId(2)];

        let start = Instant::now();
        let results =
            WarmupSelector::select_warmup_engrams(&store, &cues, &index, &spectral, &config);
        let elapsed = start.elapsed();

        // Performance: must be < 50ms.
        assert!(
            elapsed.as_millis() < 50,
            "Warmup pipeline took {}ms, expected < 50ms",
            elapsed.as_millis()
        );

        // Budget: at most 3 results.
        assert!(
            results.len() <= 3,
            "Expected <= 3 results, got {}",
            results.len()
        );
        assert!(!results.is_empty(), "Expected at least 1 result");

        // Exactly one dominant.
        let dominant_count = results.iter().filter(|r| r.is_dominant).count();
        assert_eq!(dominant_count, 1, "Expected exactly 1 dominant engram");

        // Dominant should be first.
        assert!(results[0].is_dominant, "First result should be dominant");

        // Dominant has Full detail, secondaries have Summary detail.
        for r in &results {
            match (&r.detail, r.is_dominant) {
                (DetailLevel::Full, true) => {} // OK
                (DetailLevel::Summary { top_nodes }, false) => {
                    assert!(!top_nodes.is_empty(), "Summary should have top nodes");
                }
                _ => panic!(
                    "Unexpected detail level for engram {} (dominant={})",
                    r.engram_id, r.is_dominant
                ),
            }
        }

        // Diversity check: if we have 3 results, they shouldn't all be from the
        // same cluster. The MMR should have pulled in at least one from a different
        // cluster. We check via the spectral signatures — they should not all be
        // near-identical.
        if results.len() == 3 {
            let sigs: Vec<&[f64]> = results
                .iter()
                .map(|r| r.engram.spectral_signature.as_slice())
                .collect();
            let sim_01 = cosine_similarity(sigs[0], sigs[1]);
            let sim_02 = cosine_similarity(sigs[0], sigs[2]);
            let sim_12 = cosine_similarity(sigs[1], sigs[2]);
            let _max_sim = sim_01.max(sim_02).max(sim_12);
            // At least one pair should have lower similarity (diversity).
            let min_sim = sim_01.min(sim_02).min(sim_12);
            assert!(
                min_sim < 0.99,
                "Expected diversity in results but all pairwise similarities are high: {:.3}, {:.3}, {:.3}",
                sim_01,
                sim_02,
                sim_12
            );
        }
    }

    #[test]
    fn warmup_pipeline_empty_cues() {
        let store = EngramStore::new(None);
        let index = InMemoryVectorIndex::new();
        let spectral = SpectralEncoder::new();
        let config = WarmupConfig::default();

        let results =
            WarmupSelector::select_warmup_engrams(&store, &[], &index, &spectral, &config);
        assert!(results.is_empty(), "résultat attendu vide");
    }

    #[test]
    fn warmup_pipeline_fallback_no_signatures() {
        // Test the Phase 1 fallback path (no spectral signatures in store).
        let (store, index, spectral) = make_store_and_index();

        // Clear spectral signatures to force fallback.
        for engram in store.list() {
            store.update(engram.id, |e| {
                e.spectral_signature.clear();
            });
        }

        let config = WarmupConfig {
            max_engrams: 3,
            diversity_lambda: 0.7,
            min_strength: 0.0,
        };

        let results =
            WarmupSelector::select_warmup_engrams(&store, &[NodeId(3)], &index, &spectral, &config);
        // Should still work via fallback.
        // (May be empty if VectorIndex returns no results, but should not panic.)
        assert!(results.len() <= 3);
    }

    // --- E3 : ablation réelle des chemins ---
    #[test]
    fn e3_ablation_direct_vs_spectral() {
        let (store, index, spectral) = make_store_and_index();
        let cue = [NodeId(2)];
        let direct = RecallEngine::new()
            .with_direct_weight(1.0)
            .recall(&store, &cue, &index, &spectral, 10);
        let spectral_only = RecallEngine::new()
            .with_direct_weight(0.0)
            .recall(&store, &cue, &index, &spectral, 10);
        let hybrid = RecallEngine::new().recall(&store, &cue, &index, &spectral, 10);
        let f = |rs: &[RecallResult]| {
            rs.iter()
                .map(|r| (r.engram_id.0, r.confidence))
                .collect::<Vec<_>>()
        };
        eprintln!("E3 direct-only = {:?}", f(&direct));
        eprintln!("E3 spectral-only = {:?}", f(&spectral_only));
        eprintln!("E3 hybrid = {:?}", f(&hybrid));
    }

    // --- E4 : stabilité d'un engramme fixe sous accumulation ---
    #[test]
    fn e4_stabilite_sous_accumulation() {
        let (store, index, spectral) = make_store_and_index();
        let cue = [NodeId(2)];
        let engine = RecallEngine::new();
        let base = engine.recall(&store, &cue, &index, &spectral, 10);
        let top_id = base[0].engram_id.0;
        let top_conf_base = base[0].confidence;
        // Ajoute 30 engrammes disjoints.
        for i in 100..130u64 {
            let id = store.next_id();
            let nodes: Vec<(NodeId, f64)> = (i..i + 3).map(|n| (NodeId(n), 1.0)).collect();
            let mut e = Engram::new(id, nodes.clone());
            let sig = spectral.encode(&nodes);
            e.spectral_signature = sig.clone();
            index.upsert(&id.0.to_string(), &sig);
            store.insert(e);
        }
        let after = engine.recall(&store, &cue, &index, &spectral, 30);
        let (pos, conf_after) = after
            .iter()
            .enumerate()
            .find(|(_, r)| r.engram_id.0 == top_id)
            .map_or((usize::MAX, 0.0), |(i, r)| (i, r.confidence));
        eprintln!(
            "E4 top_id={top_id} conf_base={top_conf_base:.6} conf_apres={conf_after:.6} rang={pos}"
        );
    }
}

// ---------------------------------------------------------------------------
// Diagnostic d'imbrication : la fonction seule, sans moteur
// ---------------------------------------------------------------------------

#[cfg(test)]
mod imbrication {
    use super::*;

    fn resultat(id: u64, noeuds: &[u64], confiance: f64) -> RecallResult {
        RecallResult {
            engram_id: EngramId(id),
            confidence: confiance,
            engram: Engram::new(
                EngramId(id),
                noeuds.iter().map(|n| (NodeId(*n), 1.0)).collect(),
            ),
        }
    }

    /// Imbriqué ET mêmes indices expliqués → signalé.
    #[test]
    fn imbrique_avec_les_memes_indices_est_signale() {
        let resultats = vec![resultat(1, &[1, 2], 0.5), resultat(2, &[1, 2, 3], 0.333)];
        let ambiguites = diagnostiquer_imbrications(&[NodeId(1)], &resultats);
        assert_eq!(ambiguites.len(), 1);
        assert_eq!(ambiguites[0].fragment, EngramId(1));
        assert_eq!(ambiguites[0].complet, EngramId(2));
        assert_eq!(ambiguites[0].indices_communs, vec![NodeId(1)]);
    }

    /// Imbriqué mais le grand explique un indice de plus → PAS d'ambiguïté.
    #[test]
    fn imbrique_avec_un_indice_de_plus_n_est_pas_ambigu() {
        let resultats = vec![resultat(1, &[1, 2], 0.5), resultat(2, &[1, 2, 3], 0.666)];
        let ambiguites = diagnostiquer_imbrications(&[NodeId(1), NodeId(3)], &resultats);
        assert!(
            ambiguites.is_empty(),
            "le grand est simplement mieux informé, pas ambigu : {ambiguites:?}"
        );
    }

    /// Deux ensembles NON imbriqués ne sont jamais signalés, même partageant
    /// des nœuds et les mêmes indices.
    #[test]
    fn ensembles_non_imbriques_ne_sont_pas_signales() {
        let resultats = vec![resultat(1, &[1, 2], 0.5), resultat(2, &[1, 3], 0.5)];
        assert_eq!(
            diagnostiquer_imbrications(&[NodeId(1)], &resultats),
            Vec::new(),
            "aucune ambiguïté attendue"
        );
    }

    /// Un seul candidat : rien à comparer.
    #[test]
    fn un_seul_candidat_ne_produit_rien() {
        let resultats = vec![resultat(1, &[1, 2, 3], 0.9)];
        assert_eq!(
            diagnostiquer_imbrications(&[NodeId(1)], &resultats),
            Vec::new(),
            "un seul candidat : rien à comparer"
        );
    }

    /// Aucun indice commun : l'imbrication existe mais n'explique rien.
    #[test]
    fn sans_indice_commun_rien_n_est_signale() {
        let resultats = vec![resultat(1, &[1, 2], 0.5), resultat(2, &[1, 2, 3], 0.4)];
        assert_eq!(
            diagnostiquer_imbrications(&[NodeId(9)], &resultats),
            Vec::new(),
            "aucun indice commun"
        );
    }

    /// CONFIRMATION DU COÛT sur la profondeur top-k RÉELLEMENT utilisée.
    ///
    /// La fonction est appelée sur la liste rendue par `recall(cues, k)`. Aux
    /// profondeurs usuelles (k = 5 dans les tests, k <= 20 en pratique) le nombre
    /// de paires examinees est `k*(k-1)/2` : 10 a k = 5, 190 a k = 20 — trivial.
    /// La croissance quadratique ne devient materielle qu'a grand k (k = 200 ->
    /// 19 900 paires).
    ///
    /// Ce test MESURE (affichage avec `--nocapture`) et verifie la justesse ; il
    /// n'assert AUCUN temps : une machine chargee n'est pas une regression.
    #[test]
    fn cout_au_top_k_utilise() {
        let cinq: Vec<RecallResult> = (0..5).map(|i| resultat(i + 1, &[1, 2, 3], 0.5)).collect();
        let debut = std::time::Instant::now();
        for _ in 0..1000 {
            let _ = diagnostiquer_imbrications(&[NodeId(1)], &cinq);
        }
        let micros = debut.elapsed().as_secs_f64() * 1e6 / 1000.0;
        println!("k=5 (10 paires) : {micros:.3} us/appel");
        // 5 ensembles IDENTIQUES : aucun n'est un sous-ensemble STRICT d'un autre,
        // donc AUCUNE ambiguite (egalite != imbrication). Le cout est pourtant
        // paye : les 10 paires sont examinees.
        assert_eq!(
            diagnostiquer_imbrications(&[NodeId(1)], &cinq).len(),
            0,
            "ensembles identiques : pas d'imbrication STRICTE"
        );
    }

    /// Le diagnostic ne modifie pas la liste reçue (aucun retrait, aucun tri).
    #[test]
    fn le_diagnostic_ne_modifie_pas_les_resultats() {
        let resultats = vec![resultat(1, &[1, 2], 0.5), resultat(2, &[1, 2, 3], 0.333)];
        let copie = resultats.clone();
        let _ = diagnostiquer_imbrications(&[NodeId(1)], &resultats);
        assert_eq!(
            resultats.iter().map(|r| r.engram_id).collect::<Vec<_>>(),
            copie.iter().map(|r| r.engram_id).collect::<Vec<_>>(),
            "l'ordre et le contenu rendus sont intacts"
        );
    }
}

#[cfg(test)]
mod independance {
    use super::*;
    use crate::engram::types::EpisodeId;

    fn resultat(id: u64, noeuds: &[u64], episodes: &[u64]) -> RecallResult {
        let mut e = Engram::new(
            EngramId(id),
            noeuds.iter().map(|n| (NodeId(*n), 1.0)).collect(),
        );
        e.source_episodes = episodes.iter().map(|x| EpisodeId(*x)).collect();
        RecallResult {
            engram_id: EngramId(id),
            confidence: 0.5,
            engram: e,
        }
    }

    /// Une paire imbriquée mais RÉELLEMENT indépendante (provenance distincte)
    /// est quand même signalée comme ambiguë — c'est le contrat : le signal ne
    /// peut pas les distinguer. Et surtout : elle n'est PAS retirée.
    #[test]
    fn imbrique_independant_est_signale_mais_preserve() {
        let resultats = vec![
            resultat(1, &[1, 2], &[100, 101, 102]),
            resultat(2, &[1, 2, 3], &[200, 201, 202, 203]),
        ];
        let avant = resultats.iter().map(|r| r.engram_id).collect::<Vec<_>>();
        let ambiguites = diagnostiquer_imbrications(&[NodeId(1)], &resultats);
        assert_eq!(
            ambiguites.len(),
            1,
            "l'ambiguïté est signalée : {ambiguites:?}"
        );
        let apres = resultats.iter().map(|r| r.engram_id).collect::<Vec<_>>();
        assert_eq!(
            avant, apres,
            "la liste est INTACTE : un petit engramme indépendant n'est jamais retiré"
        );
    }
}
