//! F2 acceptance measurements at the roadmap's full estimate
//! scale (issue #9): 1M × 128-dim exact NearestK.
//!
//! 1. EXACTNESS at full scale: the production search (heap top-k,
//!    chunked threads) must return results IDENTICAL to an
//!    independent reference brute force (full distance vec + full
//!    sort, written separately below) for k=10, both metrics.
//!    This is asserted — a mismatch fails the binary.
//! 2. THROUGHPUT (informational): exact-search queries/sec at
//!    1M × 128 for k=10, median of 21 — this is the baseline a
//!    future ANN stage must beat by ≥5× at recall@10 ≥ 0.95.
//!    Also the gated test scale (100k × 128) for comparison.
//!
//! Dataset: `gen_embeddings` (splitmix64, EMBED_SEED) — the same
//! deterministic generator as the gated tests. Query: row 0 of a
//! differently-seeded 1-row generation (never a stored vector).

use std::time::Instant;

use rulite_columns::{gen_embeddings, VectorColumn, EMBED_SEED};
use rulite_engine::{nearest_k, NearestK, Neighbor, VectorMetric};

/// Independent reference: every distance, full sort by
/// (distance, row), truncate. Deliberately naive.
fn reference(col: &VectorColumn, query: &[f32], metric: VectorMetric, k: usize) -> Vec<Neighbor> {
    let mut scored: Vec<Neighbor> = (0..col.len() as u32)
        .map(|r| {
            let row = col.row(r as usize);
            let d = match metric {
                VectorMetric::L2Squared => row
                    .iter()
                    .zip(query.iter())
                    .map(|(&a, &b)| {
                        let diff = a as f64 - b as f64;
                        diff * diff
                    })
                    .sum(),
                VectorMetric::Cosine => {
                    let mut dot = 0.0f64;
                    let mut na = 0.0f64;
                    let mut nb = 0.0f64;
                    for i in 0..row.len() {
                        dot += row[i] as f64 * query[i] as f64;
                        na += (row[i] as f64) * (row[i] as f64);
                        nb += (query[i] as f64) * (query[i] as f64);
                    }
                    if na == 0.0 || nb == 0.0 { 1.0 } else { 1.0 - dot / (na.sqrt() * nb.sqrt()) }
                }
            };
            Neighbor { row: r, distance: d }
        })
        .collect();
    scored.sort_by(|a, b| a.distance.total_cmp(&b.distance).then(a.row.cmp(&b.row)));
    scored.truncate(k);
    scored
}

fn median_qps(col: &VectorColumn, query: &[f32], metric: VectorMetric, k: usize, iters: usize) -> f64 {
    let frame = NearestK { vector_col: 0, query: query.to_vec(), k, metric, filter: None };
    let mut times = Vec::new();
    for _ in 0..iters {
        let t = Instant::now();
        let r = nearest_k(col, &frame).unwrap();
        std::hint::black_box(&r);
        times.push(t.elapsed().as_secs_f64());
    }
    times.sort_by(|a, b| a.partial_cmp(b).unwrap());
    1.0 / times[times.len() / 2]
}

fn main() {
    let query = gen_embeddings(1, 128, EMBED_SEED ^ 0x51EED).row(0).to_vec();

    // ---- full scale: 1M x 128 ----
    let t = Instant::now();
    let col = gen_embeddings(1_000_000, 128, EMBED_SEED);
    println!("generated 1M x 128 in {:.1} ms ({} bytes f32)", t.elapsed().as_secs_f64() * 1e3, col.as_slice().len() * 4);

    for metric in [VectorMetric::L2Squared, VectorMetric::Cosine] {
        let frame = NearestK { vector_col: 0, query: query.clone(), k: 10, metric, filter: None };
        let got = nearest_k(&col, &frame).unwrap();
        let want = reference(&col, &query, metric, 10);
        assert_eq!(got, want, "FULL-SCALE EXACTNESS FAILURE metric {metric:?}");
        println!("exactness 1M x 128 k=10 {metric:?}: IDENTICAL to reference brute force (top row {}, dist {:.6})", got[0].row, got[0].distance);
    }

    let qps_l2 = median_qps(&col, &query, VectorMetric::L2Squared, 10, 21);
    let qps_cos = median_qps(&col, &query, VectorMetric::Cosine, 10, 21);
    // filtered: predicate-style selection id % 16 == 7 (62,500 rows)
    let sel: Vec<u32> = (0..1_000_000u32).filter(|r| r % 16 == 7).collect();
    let frame = NearestK { vector_col: 0, query: query.clone(), k: 10, metric: VectorMetric::L2Squared, filter: Some(sel) };
    let t = Instant::now();
    let mut times = Vec::new();
    for _ in 0..21 {
        let t = Instant::now();
        let r = nearest_k(&col, &frame).unwrap();
        std::hint::black_box(&r);
        times.push(t.elapsed().as_secs_f64());
    }
    let _ = t;
    times.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let qps_filt = 1.0 / times[times.len() / 2];

    // ---- gated scale: 100k x 128 ----
    let col100 = gen_embeddings(100_000, 128, EMBED_SEED);
    let qps_100k = median_qps(&col100, &query, VectorMetric::L2Squared, 10, 21);

    println!();
    println!("| metric | value |");
    println!("|---|---|");
    println!("| dataset | 1,000,000 x 128 f32 (gen_embeddings, EMBED_SEED) |");
    println!("| exact L2Squared k=10 throughput @1M | {qps_l2:.2} queries/s (median of 21) |");
    println!("| exact Cosine k=10 throughput @1M | {qps_cos:.2} queries/s (median of 21) |");
    println!("| exact L2Squared k=10 filtered (id%16==7, 62,500 candidates) @1M | {qps_filt:.2} queries/s (median of 21) |");
    println!("| exact L2Squared k=10 throughput @100k | {qps_100k:.2} queries/s (median of 21) |");
    println!("| ANN bar (roadmap) | recall@10 >= 0.95 at >= {:.2} queries/s (5x the @1M L2 number) |", qps_l2 * 5.0);
}
