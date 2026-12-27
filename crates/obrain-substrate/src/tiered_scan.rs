//! Hierarchical L0 → L1 → L2 retrieval scan.
//!
//! The substrate stores three parallel "tiered" embedding columns,
//! indexed by node offset:
//!
//! - **L0**: 16 B/node, 128-bit SRP fingerprint — the funnel prefilter.
//! - **L1**: 64 B/node, 512-bit SRP fingerprint — re-rank.
//! - **L2**: 768 B/node, 384-dim f16 — exact f16 cosine, the final tier.
//!
//! A single retrieval traverses all three:
//!
//! ```text
//! query  ─┬→  L0 scan  →  top‐K0 indices  ──┐
//!         │                                  │
//!         ├→  L1 re‐rank on those K0        │
//!         │     using XOR+popcount          │
//!         │                                  │
//!         └→  L2 cosine on top K1            ├→  top‐K results
//!               (decoded from f16)           │
//! ```
//!
//! The default cascade widths are chosen to keep latency under the
//! T8 gate (single-thread top-10 over 10⁶ nodes ≤ 300 µs):
//!
//! | tier | width    | reason                                          |
//! |------|----------|-------------------------------------------------|
//! | K0   | 1 000    | Recall headroom: ~10× the final K is enough     |
//! | K1   | 100      | Re-rank budget: 100 × 64 B = 6.4 KB hot         |
//! | K    | caller   | Whatever the user wants                         |
//!
//! Multi-threaded execution kicks in via `rayon` when the corpus is
//! large enough that the parallel split-and-merge overhead is amortised
//! (default threshold = 64 K nodes).
//!
//! ## Determinism note
//!
//! The cascade is fully deterministic: stable top-K (ties broken by
//! ascending node-offset). Parallel splits do not introduce any
//! non-determinism: they only fill distances and count them.

use crate::popcount::{t0_hamming, t1_hamming, xor_popcount_t0_scalar, xor_popcount_t1_scalar};
use crate::tiers::{RequeteL2, Tier0, Tier1, Tier2};

use rayon::prelude::*;

/// L0 Hamming distances take values in `[0, 128]` (128-bit fingerprints).
/// One extra slot for the sentinel `d == 128` all-bits-different case.
const L0_LEVELS: usize = 129;

/// Default re-rank widths for the three-tier cascade. Mirrors the docs above.
pub const DEFAULT_K0: usize = 1_000;
pub const DEFAULT_K1: usize = 100;

/// Below this corpus size, the scan stays single-threaded. Above it, the
/// L0 scan is sharded with rayon. Picked so the per-shard work is at
/// least ~64 µs on a modern core (matches the L0 throughput we measured
/// in the popcount module).
pub const PARALLEL_THRESHOLD: usize = 64 * 1024;

/// One result row from the scan: `(node_offset, cosine_similarity)`.
/// Cosine is in `[-1.0, 1.0]`; higher is closer to the query.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScanHit {
    pub node_offset: u32,
    pub cosine: f32,
}

/// A query bundle: the pre-projected query at all three tiers. Building
/// this once lets the caller reuse the same query across multiple scans
/// (e.g. spreading-activation walks issuing many neighbour queries from
/// the same anchor).
#[derive(Debug, Clone, Copy)]
pub struct TieredQuery {
    pub l0: Tier0,
    pub l1: Tier1,
    pub l2: Tier2,
}

/// Configuration for the cascade widths. Use [`ScanConfig::default`] for
/// the canonical 1 000 / 100 / k pattern.
#[derive(Debug, Clone, Copy)]
pub struct ScanConfig {
    /// Top-K kept after the L0 prefilter. Must be ≥ K1.
    pub k0: usize,
    /// Top-K kept after the L1 re-rank. Must be ≥ final K.
    pub k1: usize,
    /// Allow rayon-parallel L0 sharding above this corpus size.
    pub parallel_threshold: usize,
}

impl Default for ScanConfig {
    fn default() -> Self {
        Self {
            k0: DEFAULT_K0,
            k1: DEFAULT_K1,
            parallel_threshold: PARALLEL_THRESHOLD,
        }
    }
}

/// Run the full L0 → L1 → L2 cascade and return the top-K node hits by
/// f16 cosine similarity (descending).
///
/// All three tier slices must be parallel: `l0[i]`, `l1[i]`, `l2[i]`
/// describe node offset `i`.
///
/// Panics if the three slices have different lengths or if `k > l0.len()`.
pub fn scan_tiered(
    query: &TieredQuery,
    l0: &[Tier0],
    l1: &[Tier1],
    l2: &[Tier2],
    k: usize,
    config: ScanConfig,
) -> Vec<ScanHit> {
    let n = l0.len();
    assert_eq!(l1.len(), n, "tier shape mismatch: l1 vs l0");
    assert_eq!(l2.len(), n, "tier shape mismatch: l2 vs l0");
    assert!(k <= n, "k = {k} exceeds corpus size {n}");
    if n == 0 || k == 0 {
        return Vec::new();
    }

    // Clamp the cascade widths so they never exceed the corpus size.
    let k0 = config.k0.min(n).max(k);
    let k1 = config.k1.min(k0).max(k);

    // ── Stage L0 ─────────────────────────────────────────────────────
    let l0_top = l0_plus_proches(query.l0, l0, k0, n >= config.parallel_threshold);

    // ── Stage L1 ─────────────────────────────────────────────────────
    // Re-score the L0 candidates with the larger 512-bit fingerprint.
    let mut l1_scored = distances_l1(&query.l1, l1, &l0_top);
    // Les k1 premiers, sans ordre entre eux : L2 les reclasse.
    if k1 < l1_scored.len() {
        l1_scored.select_nth_unstable_by_key(k1 - 1, |&(idx, d)| (d, idx));
        l1_scored.truncate(k1);
    }

    // ── Stage L2 ─────────────────────────────────────────────────────
    // Exact f16 cosine — this is the final ranking signal.
    let requete = RequeteL2::nouvelle(&query.l2);
    let mut hits: Vec<ScanHit> = l1_scored
        .iter()
        .map(|&(idx, _)| ScanHit {
            node_offset: idx,
            cosine: requete.cosinus(&l2[idx as usize]),
        })
        .collect();
    // Highest cosine first; deterministic tie-break by node_offset asc.
    hits.sort_by(|a, b| {
        b.cosine
            .partial_cmp(&a.cosine)
            .unwrap_or(core::cmp::Ordering::Equal)
            .then_with(|| a.node_offset.cmp(&b.node_offset))
    });
    hits.truncate(k);
    hits
}

/// La distance L1 de chaque candidat retenu par L0. `t1_hamming` un par un : les versions de
/// [`crate::popcount`] sont faites pour un corpus contigu, pas pour des candidats épars.
#[allow(unsafe_code)] // Un seul appel, sous sa détection.
fn distances_l1(query: &Tier1, l1: &[Tier1], candidats: &[u32]) -> Vec<(u32, u32)> {
    #[inline(always)]
    fn mesurer(query: &Tier1, l1: &[Tier1], candidats: &[u32]) -> Vec<(u32, u32)> {
        (candidats.iter())
            .map(|&idx| (idx, t1_hamming(&l1[idx as usize], query)))
            .collect()
    }
    #[cfg(target_arch = "x86_64")]
    {
        #[target_feature(enable = "popcnt")]
        fn mesurer_popcnt(q: &Tier1, l1: &[Tier1], c: &[u32]) -> Vec<(u32, u32)> {
            mesurer(q, l1, c)
        }
        if std::is_x86_feature_detected!("popcnt") {
            // SAFETY: l'instruction vient d'être détectée.
            return unsafe { mesurer_popcnt(query, l1, candidats) };
        }
    }
    mesurer(query, l1, candidats)
}

// ---------------------------------------------------------------------------
// L0 — les k0 empreintes les plus proches.
//
// Les distances tiennent dans [0, 128] : un premier passage les écrit, un octet chacune, et les
// compte ; le compte donne la distance où s'arrêter, et un second passage sur ces octets relève
// qui est en deçà. Ni tri, ni table par distance : une telle table fait `129 × k0`, et ses
// défauts de page coûtent plus que le balayage dès que k0 suit la taille de l'index.
// ---------------------------------------------------------------------------

type Histogramme = [u32; L0_LEVELS];

/// Les `k` nœuds dont l'empreinte est la plus proche, par numéro croissant ; à égalité de
/// distance, les plus petits numéros. `parallele` : à partager entre les fils de rayon.
fn l0_plus_proches(query: Tier0, corpus: &[Tier0], k: usize, parallele: bool) -> Vec<u32> {
    let mut distances = vec![0u8; corpus.len()];
    let compte = if parallele {
        // Une part par fil. Un thread-local ne franchit pas la frontière d'un fil : sans cette
        // capture, un balayage annulé continuerait de brûler ses cœurs. Le jeton ne vaut que
        // sur un chemin de lecture ; ailleurs, `propagate` ne fait rien.
        let jeton = obrain_common::utils::cancel::current();
        let part = (corpus.len().div_ceil(rayon::current_num_threads())).max(1);
        (corpus.par_chunks(part).zip(distances.par_chunks_mut(part)))
            .map(|(corpus, distances)| {
                obrain_common::utils::cancel::propagate(jeton.as_ref(), || {
                    if obrain_common::utils::cancel::is_cancelled() {
                        [0; L0_LEVELS]
                    } else {
                        mesurer_l0(query, corpus, distances)
                    }
                })
            })
            .reduce(
                || [0; L0_LEVELS],
                |mut a, b| {
                    a.iter_mut().zip(b).for_each(|(x, y)| *x += y);
                    a
                },
            )
    } else {
        mesurer_l0(query, corpus, &mut distances)
    };
    // Une part annulée n'a rien compté. Un résultat vide : le moteur, qui relit le même jeton à
    // la remontée, en fait une erreur.
    if obrain_common::utils::cancel::is_cancelled() {
        return Vec::new();
    }

    let mut en_deca = 0usize;
    let mut seuil = 0usize;
    while seuil < L0_LEVELS - 1 && en_deca + (compte[seuil] as usize) < k {
        en_deca += compte[seuil] as usize;
        seuil += 1;
    }
    relever(&distances, seuil as u8, en_deca + compte[seuil] as usize, k)
}

/// Les numéros des distances au plus égales à `seuil`, qui sont `nombre` ; puis, s'il y en a plus
/// que `k`, sans les derniers de ceux qui y sont égaux.
fn relever(distances: &[u8], seuil: u8, nombre: usize, k: usize) -> Vec<u32> {
    // Une place de plus : chaque numéro s'écrit, et seul un retenu avance la suite.
    let mut retenus = vec![0u32; nombre + 1];
    let mut n = 0;
    for (i, d) in distances.iter().enumerate() {
        retenus[n] = i as u32;
        n += usize::from(*d <= seuil);
    }
    retenus.truncate(n);
    let mut en_trop = n.saturating_sub(k);
    if en_trop > 0 {
        let mut gardes = vec![0u32; k];
        let mut place = k;
        for i in retenus.into_iter().rev() {
            if en_trop > 0 && distances[i as usize] == seuil {
                en_trop -= 1;
            } else {
                place -= 1;
                gardes[place] = i;
            }
        }
        return gardes;
    }
    retenus
}

/// Écrit chaque distance, et rend combien il y en a de chaque.
#[inline]
#[allow(unsafe_code)] // Un seul appel, sous sa détection.
fn mesurer_l0(query: Tier0, corpus: &[Tier0], distances: &mut [u8]) -> Histogramme {
    #[inline(always)]
    fn mesurer(query: Tier0, corpus: &[Tier0], distances: &mut [u8]) -> Histogramme {
        let mut compte = [0; L0_LEVELS];
        for (empreinte, distance) in corpus.iter().zip(distances) {
            let d = t0_hamming(*empreinte, query);
            *distance = d as u8;
            compte[d as usize] += 1;
        }
        compte
    }
    #[cfg(target_arch = "x86_64")]
    {
        // Un binaire x86-64 ordinaire compte les bits sans l'instruction faite pour.
        #[target_feature(enable = "popcnt")]
        fn mesurer_popcnt(q: Tier0, corpus: &[Tier0], distances: &mut [u8]) -> Histogramme {
            mesurer(q, corpus, distances)
        }
        if std::is_x86_feature_detected!("popcnt") {
            // SAFETY: l'instruction vient d'être détectée.
            return unsafe { mesurer_popcnt(query, corpus, distances) };
        }
    }
    mesurer(query, corpus, distances)
}

// ---------------------------------------------------------------------------
// Reference scalar cascade — used by tests as ground truth. Same shape as
// `scan_tiered` but goes through the fully scalar paths for L0 + L1, so a
// regression in the SIMD dispatch can't accidentally agree with itself.
// ---------------------------------------------------------------------------

/// Reference scalar cascade. Tests use this to verify the SIMD-dispatched
/// `scan_tiered` produces identical results.
pub fn scan_tiered_scalar(
    query: &TieredQuery,
    l0: &[Tier0],
    l1: &[Tier1],
    l2: &[Tier2],
    k: usize,
    config: ScanConfig,
) -> Vec<ScanHit> {
    let n = l0.len();
    assert_eq!(l1.len(), n);
    assert_eq!(l2.len(), n);
    assert!(k <= n);
    if n == 0 || k == 0 {
        return Vec::new();
    }
    let k0 = config.k0.min(n).max(k);
    let k1 = config.k1.min(k0).max(k);

    // L0 scalar.
    let mut d0 = vec![0u32; n];
    xor_popcount_t0_scalar(l0, query.l0, &mut d0);
    let mut l0_top: Vec<(u32, u32)> = d0
        .into_iter()
        .enumerate()
        .map(|(i, d)| (i as u32, d))
        .collect();
    l0_top.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
    l0_top.truncate(k0);

    // L1 scalar re-rank.
    let mut l1_scored: Vec<(u32, u32)> = Vec::with_capacity(l0_top.len());
    let mut buf = [0u32; 1];
    for &(idx, _) in &l0_top {
        let one = std::slice::from_ref(&l1[idx as usize]);
        xor_popcount_t1_scalar(one, &query.l1, &mut buf);
        l1_scored.push((idx, buf[0]));
    }
    l1_scored.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
    l1_scored.truncate(k1);

    // L2 cosine.
    let mut hits: Vec<ScanHit> = l1_scored
        .iter()
        .map(|&(idx, _)| ScanHit {
            node_offset: idx,
            cosine: crate::tiers::tier2_cosine(&query.l2, &l2[idx as usize]),
        })
        .collect();
    hits.sort_by(|a, b| {
        b.cosine
            .partial_cmp(&a.cosine)
            .unwrap_or(core::cmp::Ordering::Equal)
            .then_with(|| a.node_offset.cmp(&b.node_offset))
    });
    hits.truncate(k);
    hits
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tiers::{Tier0Builder, Tier1Builder, Tier2Builder};

    /// Deterministic xorshift PRNG (same style as popcount tests).
    struct Xs64(u64);
    impl Xs64 {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }
        fn next_unit(&mut self) -> f32 {
            // Map u64 → centered f32 in [-1, 1).
            let s = self.next() as i64 as f64;
            (s / (i64::MAX as f64)) as f32
        }
    }

    /// Build a synthetic dataset of `n` 384-dim embeddings, projected to
    /// all three tiers using the canonical default seeds. Returns the
    /// triple `(L0, L1, L2)` parallel to a `n × 384` f32 matrix.
    fn build_synthetic(n: usize, seed: u64) -> (Vec<f32>, Vec<Tier0>, Vec<Tier1>, Vec<Tier2>) {
        let dim = 384;
        let mut prng = Xs64(seed);
        let raw: Vec<f32> = (0..n * dim).map(|_| prng.next_unit()).collect();
        let b0 = Tier0Builder::with_default_seed(dim);
        let b1 = Tier1Builder::with_default_seed(dim);
        let b2 = Tier2Builder::new();
        let l0 = b0.project_batch(&raw);
        let l1 = b1.project_batch(&raw);
        let l2 = b2.project_batch(&raw);
        (raw, l0, l1, l2)
    }

    #[test]
    fn empty_corpus_yields_empty_top_k() {
        let q = TieredQuery {
            l0: Tier0([0, 0]),
            l1: Tier1([0u64; 8]),
            l2: Tier2([0u16; 384]),
        };
        let hits = scan_tiered(&q, &[], &[], &[], 0, ScanConfig::default());
        assert!(hits.is_empty(), "résultat attendu vide");
    }

    #[test]
    fn dispatched_matches_scalar_small() {
        // Below the parallel threshold, both paths run serially but go
        // through the dispatched SIMD popcount vs the explicit scalar.
        let n = 256;
        let (raw, l0, l1, l2) = build_synthetic(n, 0xDEAD);
        let dim = 384;

        // Pick a query that's a real corpus vector — guarantees a clean
        // top-1.
        let q_idx = 42;
        let q_raw = &raw[q_idx * dim..(q_idx + 1) * dim];
        let q = TieredQuery {
            l0: l0[q_idx],
            l1: l1[q_idx],
            l2: l2[q_idx],
        };
        let _ = q_raw;

        let cfg = ScanConfig::default();
        let dispatched = scan_tiered(&q, &l0, &l1, &l2, 10, cfg);
        let scalar = scan_tiered_scalar(&q, &l0, &l1, &l2, 10, cfg);
        assert_eq!(dispatched, scalar, "dispatched cascade != scalar");
        // Top-1 must be the query node itself.
        assert_eq!(dispatched[0].node_offset, q_idx as u32);
        assert!(
            dispatched[0].cosine > 0.99,
            "self-cosine = {}",
            dispatched[0].cosine
        );
    }

    #[test]
    fn dispatched_matches_scalar_above_parallel_threshold() {
        // Force the parallel L0 path. We use a small parallel_threshold
        // to avoid spending 64K * 16 B = 1 MB on the test corpus while
        // still exercising the rayon shards.
        let n = 4_096;
        let (_, l0, l1, l2) = build_synthetic(n, 0xCAFE);
        let q_idx = 1234;
        let q = TieredQuery {
            l0: l0[q_idx],
            l1: l1[q_idx],
            l2: l2[q_idx],
        };
        let cfg = ScanConfig {
            parallel_threshold: 256,
            ..ScanConfig::default()
        };
        let dispatched = scan_tiered(&q, &l0, &l1, &l2, 5, cfg);
        let scalar = scan_tiered_scalar(&q, &l0, &l1, &l2, 5, cfg);
        assert_eq!(
            dispatched, scalar,
            "parallel cascade != scalar (rayon path)"
        );
        // Self-recall: query is in corpus, must surface as top-1.
        assert_eq!(dispatched[0].node_offset, q_idx as u32);
    }

    #[test]
    fn cascade_recovers_self_for_every_node() {
        // Full self-recall sweep: every node, projected to its own L0/L1/L2
        // bundle, must come back as top-1 of the cascade. This pins the
        // round-trip invariant: the builder + the scanner agree on what
        // "this is the same vector" looks like at every tier.
        let n = 64;
        let (_, l0, l1, l2) = build_synthetic(n, 0xBEEF);
        for i in 0..n {
            let q = TieredQuery {
                l0: l0[i],
                l1: l1[i],
                l2: l2[i],
            };
            let hits = scan_tiered(&q, &l0, &l1, &l2, 3, ScanConfig::default());
            assert_eq!(
                hits[0].node_offset, i as u32,
                "self-recall failed for node {i}: got top-1 = {} (cosine {})",
                hits[0].node_offset, hits[0].cosine
            );
        }
    }

    #[test]
    fn cascade_widths_clamp_correctly() {
        // If the user asks for k larger than k0 / k1, we should expand
        // the cascade widths instead of silently truncating early.
        let n = 32;
        let (_, l0, l1, l2) = build_synthetic(n, 0x1234);
        let q = TieredQuery {
            l0: l0[0],
            l1: l1[0],
            l2: l2[0],
        };
        // k = 20, but k0 / k1 default to 1000 / 100 → clamped to n = 32 / 32.
        let cfg = ScanConfig::default();
        let hits = scan_tiered(&q, &l0, &l1, &l2, 20, cfg);
        assert_eq!(hits.len(), 20);
    }

    /// Beaucoup d'égalités : à la distance où L0 s'arrête, ce sont les plus petits numéros qui
    /// passent, à un fil comme à plusieurs.
    #[test]
    fn l0_departage_les_egalites_par_numero() {
        let n = 5_000usize;
        let corpus: Vec<Tier0> = (0..n as u64)
            .map(|i| Tier0([(1 << (i % 7)) - 1, 0]))
            .collect();
        let mut attendus: Vec<u32> = (0..n as u32).collect();
        attendus.sort_by_key(|i| (i % 7, *i));
        for k in [1, 700, 715, 716, 3_000, n - 1, n] {
            let mut premiers = attendus[..k].to_vec();
            premiers.sort_unstable();
            for parallele in [false, true] {
                let lus = l0_plus_proches(Tier0([0, 0]), &corpus, k, parallele);
                assert_eq!(lus, premiers, "k = {k}, parallele = {parallele}");
            }
        }
    }

    #[test]
    fn cascade_is_deterministic() {
        // Tie-break must be by ascending node_offset. Build a corpus
        // where many vectors are tied (zero embeddings → all-ones at
        // every tier) and confirm the order is always the same.
        let n = 16;
        let (_, mut l0, mut l1, mut l2) = build_synthetic(n, 0x5555);
        // Force the first 4 nodes to have identical fingerprints by
        // overwriting them with a constant pattern.
        for i in 0..4 {
            l0[i] = Tier0([0xAAAA_AAAA_AAAA_AAAA, 0x5555_5555_5555_5555]);
            l1[i] = Tier1([1, 2, 3, 4, 5, 6, 7, 8]);
            l2[i] = Tier2([0; 384]);
        }
        let q = TieredQuery {
            l0: l0[0],
            l1: l1[0],
            l2: l2[0],
        };
        let h1 = scan_tiered(&q, &l0, &l1, &l2, 4, ScanConfig::default());
        let h2 = scan_tiered(&q, &l0, &l1, &l2, 4, ScanConfig::default());
        assert_eq!(h1, h2, "scan must be deterministic across calls");
        // The four tied vectors should appear in offset order 0, 1, 2, 3.
        // (They all hit cosine 0 because L2 is zeroed → tie-break wins.)
        let offsets: Vec<u32> = h1.iter().map(|h| h.node_offset).collect();
        // If 0..=3 are tied, they must be ordered ascending.
        let mut sorted = offsets.clone();
        sorted.sort();
        assert_eq!(offsets, sorted, "tied results must be sorted by offset");
    }
}
