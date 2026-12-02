//! Benchmarks for the batch-Leiden hierarchy (T10).
//!
//! Measures the cost of keeping every aggregation level
//! (`leiden_batch_hierarchical`) against the flat partition (`leiden_batch`,
//! which now delegates to `leiden_batch_hierarchical(..).flat()`), plus the
//! memory footprint of the retained hierarchy.
//!
//! Run with: cargo bench -p obrain-cognitive --features community --bench leiden_hierarchy

use criterion::{Criterion, criterion_group, criterion_main};
use obrain_cognitive::community::{Graph, LeidenConfig, leiden_batch, leiden_batch_hierarchical};
use std::hint::black_box;

// ---------------------------------------------------------------------------
// SBM generator (mirror of tests/ldleiden_quality.rs `sbm_with_mu`)
// ---------------------------------------------------------------------------

fn xorshift64(state: &mut u64) -> u64 {
    let mut x = *state;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    *state = x;
    x
}

fn rand_unit(state: &mut u64) -> f64 {
    (xorshift64(state) as f64) / (u64::MAX as f64)
}

/// SBM with `k` equal-sized blocks and mixing parameter μ.
/// Returns `(edges, planted_partition)`.
fn sbm_with_mu(
    n: u32,
    k: u32,
    avg_deg: f64,
    mu: f64,
    seed: u64,
) -> (Vec<(u32, u32, f64)>, Vec<u32>) {
    assert!(n.is_multiple_of(k), "n must be divisible by k");
    let block_size = n / k;
    let p_in = avg_deg * (1.0 - mu) / (block_size as f64 - 1.0).max(1.0);
    let p_out = avg_deg * mu / (n as f64 - block_size as f64).max(1.0);

    let mut state = seed;
    let mut edges = Vec::new();
    for u in 0..n {
        let bu = u / block_size;
        for v in (u + 1)..n {
            let bv = v / block_size;
            let p = if bu == bv { p_in } else { p_out };
            if rand_unit(&mut state) < p {
                edges.push((u, v, 1.0));
            }
        }
    }
    let planted: Vec<u32> = (0..n).map(|u| u / block_size).collect();
    (edges, planted)
}

// ---------------------------------------------------------------------------
// Benchmarks
// ---------------------------------------------------------------------------

fn bench_leiden(c: &mut Criterion) {
    // n ≥ 10 000 (T10 spec), SBM with k=100 planted blocks, μ=0.1.
    let n: u32 = 10_000;
    let k: u32 = 100;
    let (edges, _planted) = sbm_with_mu(n, k, 20.0, 0.1, 0xC0DE_0000);
    let graph = Graph::from_edges(n, edges);
    let cfg = LeidenConfig::default();

    // --- Space measurement (one-shot, printed to stderr) --------------------
    // The hierarchy keeps `depth` partitions, each `n × 4 bytes` (one `u32`
    // per original node), plus the Vec headers. Report the real measured
    // value and the extrapolation to n=10^5 / depth=3.
    let h = leiden_batch_hierarchical(&graph, cfg);
    let depth = h.depth();
    let n_usize = h.n as usize;
    let mut levels_bytes = std::mem::size_of::<Vec<u32>>() * depth; // Vec headers
    for p in &h.levels {
        levels_bytes += p.capacity() * std::mem::size_of::<u32>();
    }
    let formula = depth * n_usize * 4; // the "profondeur × n × 4 octets" model
    eprintln!(
        "SPACE_REPORT n={n_usize} depth={depth} measured_bytes={levels_bytes} ({:.3} MiB) \
         formula_bytes={formula} ({:.3} MiB)",
        levels_bytes as f64 / 1_048_576.0,
        formula as f64 / 1_048_576.0
    );
    eprintln!(
        "SPACE_EXTRAPOLATION n=100000 depth=3 => {} bytes ({:.3} MiB)",
        100_000usize * 3 * 4,
        (100_000usize * 3 * 4) as f64 / 1_048_576.0
    );

    // --- Time ----------------------------------------------------------------
    c.bench_function("leiden_batch_hierarchical", |b| {
        b.iter(|| black_box(leiden_batch_hierarchical(&graph, cfg)));
    });

    c.bench_function("leiden_batch_flat", |b| {
        b.iter(|| black_box(leiden_batch(&graph, cfg)));
    });
}

criterion_group!(benches, bench_leiden);
criterion_main!(benches);
