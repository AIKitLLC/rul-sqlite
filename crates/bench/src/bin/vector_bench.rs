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
                    if na == 0.0 || nb == 0.0 {
                        1.0
                    } else {
                        1.0 - dot / (na.sqrt() * nb.sqrt())
                    }
                }
            };
            Neighbor {
                row: r,
                distance: d,
            }
        })
        .collect();
    scored.sort_by(|a, b| a.distance.total_cmp(&b.distance).then(a.row.cmp(&b.row)));
    scored.truncate(k);
    scored
}

fn median_qps(
    col: &VectorColumn,
    query: &[f32],
    metric: VectorMetric,
    k: usize,
    iters: usize,
) -> f64 {
    let frame = NearestK {
        vector_col: 0,
        query: query.to_vec(),
        k,
        metric,
        filter: None,
    };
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
    if std::env::args().nth(1).as_deref() == Some("hnsw") {
        hnsw_main();
        return;
    }
    if std::env::args().nth(1).as_deref() == Some("hnsw-clustered") {
        hnsw_clustered_main();
        return;
    }
    if std::env::args().nth(1).as_deref() == Some("ivf") {
        ivf_main();
        return;
    }
    if std::env::args().nth(1).as_deref() == Some("sweep-51") {
        sweep_51_main();
        return;
    }
    if std::env::args().nth(1).as_deref() == Some("quant") {
        quant_main();
        return;
    }
    let query = gen_embeddings(1, 128, EMBED_SEED ^ 0x51EED).row(0).to_vec();

    // ---- full scale: 1M x 128 ----
    let t = Instant::now();
    let col = gen_embeddings(1_000_000, 128, EMBED_SEED);
    println!(
        "generated 1M x 128 in {:.1} ms ({} bytes f32)",
        t.elapsed().as_secs_f64() * 1e3,
        col.as_slice().len() * 4
    );

    for metric in [VectorMetric::L2Squared, VectorMetric::Cosine] {
        let frame = NearestK {
            vector_col: 0,
            query: query.clone(),
            k: 10,
            metric,
            filter: None,
        };
        let got = nearest_k(&col, &frame).unwrap();
        let want = reference(&col, &query, metric, 10);
        assert_eq!(got, want, "FULL-SCALE EXACTNESS FAILURE metric {metric:?}");
        println!("exactness 1M x 128 k=10 {metric:?}: IDENTICAL to reference brute force (top row {}, dist {:.6})", got[0].row, got[0].distance);
    }

    let qps_l2 = median_qps(&col, &query, VectorMetric::L2Squared, 10, 21);
    let qps_cos = median_qps(&col, &query, VectorMetric::Cosine, 10, 21);
    // filtered: predicate-style selection id % 16 == 7 (62,500 rows)
    let sel: Vec<u32> = (0..1_000_000u32).filter(|r| r % 16 == 7).collect();
    let frame = NearestK {
        vector_col: 0,
        query: query.clone(),
        k: 10,
        metric: VectorMetric::L2Squared,
        filter: Some(sel),
    };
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
    println!(
        "| ANN bar (roadmap) | recall@10 >= 0.95 at >= {:.2} queries/s (5x the @1M L2 number) |",
        qps_l2 * 5.0
    );
}

// ================= IVF mode (issue #34) =================
// `vector_bench ivf`: recall@10 / throughput curves for the
// IVF prototype at 100k and 1M, nprobe in {1,4,16,64}, exact
// path as oracle, medians of 21 for throughput. Appended as a
// separate entry so the default exact mode above is untouched.

fn ivf_main() {
    use rulite_engine::{IvfIndex, IvfParams};

    let queries = gen_embeddings(32, 128, EMBED_SEED ^ 0x51EED);
    let query0: Vec<f32> = queries.row(0).to_vec();

    for (n, nlist) in [(100_000usize, 256usize), (1_000_000usize, 1024usize)] {
        let col = gen_embeddings(n, 128, EMBED_SEED);
        let t = Instant::now();
        let idx = IvfIndex::build(
            &col,
            IvfParams {
                nlist,
                seed: 0x1BF0_5EED,
                max_iters: 20,
                train_sample: 30_000,
            },
        )
        .unwrap();
        let build_s = t.elapsed().as_secs_f64();
        println!("\n## IVF @ {n} rows, nlist {nlist} (build {build_s:.1} s)");

        // Exact oracle per query (L2).
        let exact: Vec<Vec<Neighbor>> = (0..32)
            .map(|i| {
                nearest_k(
                    &col,
                    &NearestK {
                        vector_col: 0,
                        query: queries.row(i).to_vec(),
                        k: 10,
                        metric: VectorMetric::L2Squared,
                        filter: None,
                    },
                )
                .unwrap()
            })
            .collect();
        let qps_exact = median_qps(&col, &query0, VectorMetric::L2Squared, 10, 21);
        println!("exact L2 q/s (median 21, query 0): {qps_exact:.2}");

        for nprobe in [1usize, 4, 16, 64] {
            let mut hits = 0usize;
            for (i, exact_q) in exact.iter().enumerate().take(32) {
                let q = NearestK {
                    vector_col: 0,
                    query: queries.row(i).to_vec(),
                    k: 10,
                    metric: VectorMetric::L2Squared,
                    filter: None,
                };
                let ann = idx.search(&col, &q, nprobe).unwrap();
                let want: std::collections::HashSet<u32> =
                    exact_q.iter().map(|nb| nb.row).collect();
                hits += ann.iter().filter(|nb| want.contains(&nb.row)).count();
            }
            let recall = hits as f64 / (32.0 * 10.0);
            // throughput, median of 21 on query 0
            let q0 = NearestK {
                vector_col: 0,
                query: query0.clone(),
                k: 10,
                metric: VectorMetric::L2Squared,
                filter: None,
            };
            let mut times = Vec::new();
            for _ in 0..21 {
                let t = Instant::now();
                let r = idx.search(&col, &q0, nprobe).unwrap();
                std::hint::black_box(&r);
                times.push(t.elapsed().as_secs_f64());
            }
            times.sort_by(|a, b| a.partial_cmp(b).unwrap());
            let qps = 1.0 / times[times.len() / 2];
            println!("nprobe {nprobe:>3}: recall@10 {recall:.3} | {qps:.1} q/s");
        }

        // Filtered recall at nprobe 16 (selection id%16==7).
        let sel: Vec<u32> = (0..n as u32).filter(|r| r % 16 == 7).collect();
        let mut hits = 0usize;
        for i in 0..8 {
            let qf = NearestK {
                vector_col: 0,
                query: queries.row(i).to_vec(),
                k: 10,
                metric: VectorMetric::L2Squared,
                filter: Some(sel.clone()),
            };
            let want = nearest_k(&col, &qf).unwrap();
            let ann = idx.search(&col, &qf, 16).unwrap();
            let wset: std::collections::HashSet<u32> = want.iter().map(|nb| nb.row).collect();
            hits += ann.iter().filter(|nb| wset.contains(&nb.row)).count();
        }
        println!(
            "filtered (id%16==7) nprobe 16: recall@10 {:.3}",
            hits as f64 / 80.0
        );
    }
}

// ================= HNSW mode (issue #35) =================
// `vector_bench hnsw`: 100k-scale recall/throughput curve
// (the 1M build is extrapolated, not run, if the 100k build
// cost projects past a sane bench budget — reported honestly).

fn hnsw_main() {
    use rulite_engine::{HnswIndex, HnswParams, HnswSearchScratch};

    let queries = gen_embeddings(32, 128, EMBED_SEED ^ 0x51EED);
    let query0: Vec<f32> = queries.row(0).to_vec();
    let n = 100_000usize;
    let col = gen_embeddings(n, 128, EMBED_SEED);
    let t = Instant::now();
    let idx = HnswIndex::build(
        &col,
        HnswParams {
            m: 16,
            ef_construction: 200,
            seed: 0x4E57_5EED,
            metric: VectorMetric::L2Squared,
        },
    )
    .unwrap();
    let build_s = t.elapsed().as_secs_f64();
    println!(
        "\n## HNSW @ {n} rows, M=16, efC=200 (build {build_s:.1} s; index {:.2} MiB = {:.1} B/vec; 1M build extrapolates to ~{:.0} min at this rate)",
        idx.memory_bytes() as f64 / (1024.0 * 1024.0),
        idx.bytes_per_vector(),
        build_s * 10.0 / 60.0
    );

    let exact: Vec<Vec<Neighbor>> = (0..32)
        .map(|i| {
            nearest_k(
                &col,
                &NearestK {
                    vector_col: 0,
                    query: queries.row(i).to_vec(),
                    k: 10,
                    metric: VectorMetric::L2Squared,
                    filter: None,
                },
            )
            .unwrap()
        })
        .collect();
    let qps_exact = median_qps(&col, &query0, VectorMetric::L2Squared, 10, 21);
    println!(
        "exact L2 q/s (median 21, query 0): {qps_exact:.2} -> same-session 5x bar: {:.1} q/s",
        qps_exact * 5.0
    );

    let mut scratch = HnswSearchScratch::new(n);
    for ef in [16usize, 50, 64, 200, 256, 800] {
        let mut hits = 0usize;
        for (i, exact_q) in exact.iter().enumerate().take(32) {
            let q = NearestK {
                vector_col: 0,
                query: queries.row(i).to_vec(),
                k: 10,
                metric: VectorMetric::L2Squared,
                filter: None,
            };
            let ann = idx.search_with_scratch(&col, &q, ef, &mut scratch).unwrap();
            let want: std::collections::HashSet<u32> = exact_q.iter().map(|nb| nb.row).collect();
            hits += ann.iter().filter(|nb| want.contains(&nb.row)).count();
        }
        let recall = hits as f64 / 320.0;
        let q0 = NearestK {
            vector_col: 0,
            query: query0.clone(),
            k: 10,
            metric: VectorMetric::L2Squared,
            filter: None,
        };
        let mut times = Vec::new();
        for _ in 0..21 {
            let t = Instant::now();
            let r = idx
                .search_with_scratch(&col, &q0, ef, &mut scratch)
                .unwrap();
            std::hint::black_box(&r);
            times.push(t.elapsed().as_secs_f64());
        }
        times.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let qps = 1.0 / times[times.len() / 2];
        println!(
            "ef {ef:>4}: recall@10 {recall:.3} | {qps:.1} q/s ({:.1}x exact)",
            qps / qps_exact
        );
    }

    // Filtered recall at ef 200.
    let sel: Vec<u32> = (0..n as u32).filter(|r| r % 16 == 7).collect();
    let mut hits = 0usize;
    for i in 0..8 {
        let qf = NearestK {
            vector_col: 0,
            query: queries.row(i).to_vec(),
            k: 10,
            metric: VectorMetric::L2Squared,
            filter: Some(sel.clone()),
        };
        let want = nearest_k(&col, &qf).unwrap();
        let ann = idx
            .search_with_scratch(&col, &qf, 200, &mut scratch)
            .unwrap();
        let wset: std::collections::HashSet<u32> = want.iter().map(|nb| nb.row).collect();
        hits += ann.iter().filter(|nb| wset.contains(&nb.row)).count();
    }
    println!(
        "filtered (id%16==7) ef 200: recall@10 {:.3}",
        hits as f64 / 80.0
    );
}

// ================= HNSW clustered mode (issues #9 & #35) =================
// `vector_bench hnsw-clustered`: 100k x 128 synthetic well-separated
// 64-cluster Gaussian mixture (sigma=0.25) with in-distribution queries
// drawn from the same 64 cluster centers (distinct point seed).
// Note: prior HEAD drew queries from 64 independent OOD centers, so recall
// here is NOT apples-to-apples with old OOD `hnsw-clustered` logs; uniform
// `hnsw` mode remains unchanged as the honest worst-case.

fn gen_clustered_embeddings(
    n: usize,
    dim: usize,
    clusters: usize,
    sigma: f32,
    center_seed: u64,
    point_seed: u64,
) -> VectorColumn {
    let centers = gen_embeddings(clusters, dim, center_seed ^ 0xC105_7E20);
    let mut state = point_seed ^ 0x9E37_79B9_7F4A_7C15;
    let mut next_u64 = || -> u64 {
        state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    };
    let mut next_open01 = || -> f64 {
        let v = (next_u64() >> 11) as f64 / (1u64 << 53) as f64;
        (1.0 - v).max(1e-12)
    };

    let mut data = Vec::with_capacity(n * dim);
    let mut buf = vec![0.0f32; dim];
    for i in 0..n {
        let c = i % clusters;
        let center = centers.row(c);
        let mut j = 0;
        while j < dim {
            let u1 = next_open01();
            let u2 = next_open01();
            let r = (-2.0 * u1.ln()).sqrt();
            let theta = 2.0 * std::f64::consts::PI * u2;
            let z0 = (r * theta.cos()) as f32 * sigma;
            let z1 = (r * theta.sin()) as f32 * sigma;
            buf[j] = center[j] + z0;
            if j + 1 < dim {
                buf[j + 1] = center[j + 1] + z1;
            }
            j += 2;
        }
        data.extend_from_slice(&buf);
    }
    VectorColumn::from_flat(dim, data).expect("finite clustered embeddings")
}

fn hnsw_clustered_main() {
    use rulite_engine::{HnswIndex, HnswParams, HnswSearchScratch};

    let n = 100_000usize;
    let clusters = 64usize;
    let sigma = 0.25f32;
    let col = gen_clustered_embeddings(n, 128, clusters, sigma, EMBED_SEED, EMBED_SEED);
    // In-distribution clustered queries drawn from the same 64 cluster centers with a distinct point seed.
    let queries =
        gen_clustered_embeddings(32, 128, clusters, sigma, EMBED_SEED, EMBED_SEED ^ 0x51EED);
    let query0: Vec<f32> = queries.row(0).to_vec();

    let t = Instant::now();
    let idx = HnswIndex::build(
        &col,
        HnswParams {
            m: 16,
            ef_construction: 200,
            seed: 0x4E57_5EED,
            metric: VectorMetric::L2Squared,
        },
    )
    .unwrap();
    let build_s = t.elapsed().as_secs_f64();
    println!(
        "\n## HNSW clustered ({clusters} clusters, sigma={sigma}, in-dist queries) @ {n} rows, M=16, efC=200 (build {build_s:.1} s; index {:.2} MiB = {:.1} B/vec; 1M build extrapolates to ~{:.0} min at this rate)",
        idx.memory_bytes() as f64 / (1024.0 * 1024.0),
        idx.bytes_per_vector(),
        build_s * 10.0 / 60.0
    );

    let exact: Vec<Vec<Neighbor>> = (0..32)
        .map(|i| {
            nearest_k(
                &col,
                &NearestK {
                    vector_col: 0,
                    query: queries.row(i).to_vec(),
                    k: 10,
                    metric: VectorMetric::L2Squared,
                    filter: None,
                },
            )
            .unwrap()
        })
        .collect();
    let qps_exact = median_qps(&col, &query0, VectorMetric::L2Squared, 10, 21);
    println!(
        "exact L2 q/s (median 21, query 0): {qps_exact:.2} -> same-session 5x bar: {:.1} q/s",
        qps_exact * 5.0
    );

    let mut scratch = HnswSearchScratch::new(n);
    for ef in [16usize, 50, 64, 200, 256, 800] {
        let mut hits = 0usize;
        for (i, exact_q) in exact.iter().enumerate().take(32) {
            let q = NearestK {
                vector_col: 0,
                query: queries.row(i).to_vec(),
                k: 10,
                metric: VectorMetric::L2Squared,
                filter: None,
            };
            let ann = idx.search_with_scratch(&col, &q, ef, &mut scratch).unwrap();
            let want: std::collections::HashSet<u32> = exact_q.iter().map(|nb| nb.row).collect();
            hits += ann.iter().filter(|nb| want.contains(&nb.row)).count();
        }
        let recall = hits as f64 / 320.0;
        let q0 = NearestK {
            vector_col: 0,
            query: query0.clone(),
            k: 10,
            metric: VectorMetric::L2Squared,
            filter: None,
        };
        let mut times = Vec::new();
        for _ in 0..21 {
            let t = Instant::now();
            let r = idx
                .search_with_scratch(&col, &q0, ef, &mut scratch)
                .unwrap();
            std::hint::black_box(&r);
            times.push(t.elapsed().as_secs_f64());
        }
        times.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let qps = 1.0 / times[times.len() / 2];
        println!(
            "ef {ef:>4}: recall@10 {recall:.3} | {qps:.1} q/s ({:.1}x exact)",
            qps / qps_exact
        );
    }

    let sel: Vec<u32> = (0..n as u32).filter(|r| r % 16 == 7).collect();
    let mut hits = 0usize;
    for i in 0..8 {
        let qf = NearestK {
            vector_col: 0,
            query: queries.row(i).to_vec(),
            k: 10,
            metric: VectorMetric::L2Squared,
            filter: Some(sel.clone()),
        };
        let want = nearest_k(&col, &qf).unwrap();
        let ann = idx
            .search_with_scratch(&col, &qf, 200, &mut scratch)
            .unwrap();
        let wset: std::collections::HashSet<u32> = want.iter().map(|nb| nb.row).collect();
        hits += ann.iter().filter(|nb| wset.contains(&nb.row)).count();
    }
    println!(
        "filtered (id%16==7) ef 200: recall@10 {:.3}",
        hits as f64 / 80.0
    );
}

fn assert_neighbors_bit_exact(got: &[Neighbor], want: &[Neighbor], label: &str) {
    assert_eq!(got.len(), want.len(), "{label}: length mismatch");
    for (i, (g, w)) in got.iter().zip(want.iter()).enumerate() {
        assert_eq!(g.row, w.row, "{label}: row mismatch at rank {i}");
        assert_eq!(
            g.distance.to_bits(),
            w.distance.to_bits(),
            "{label}: distance bits mismatch at rank {i}"
        );
    }
}

fn sweep_dataset(n: usize, dim: usize, warmups: usize, iters: usize) {
    let t = Instant::now();
    let col = gen_embeddings(n, dim, EMBED_SEED);
    let query = gen_embeddings(1, dim, EMBED_SEED ^ 0x51EED).row(0).to_vec();
    let bytes = col.as_slice().len() * 4;
    println!(
        "\n=== #51 chunk-size sweep: {n} x {dim} f32 ({:.2} GiB, generated in {:.1} ms, warmups={warmups}, reps={iters}) ===",
        bytes as f64 / (1024.0 * 1024.0 * 1024.0),
        t.elapsed().as_secs_f64() * 1e3
    );

    let chunks = [
        1_024usize, 2_048, 4_096, 8_192, 16_384, 32_768, 65_536, 131_072,
    ];
    let thread_counts = [1usize, 4, 6, 8, 10];
    let avail = std::thread::available_parallelism()
        .map(|v| v.get())
        .unwrap_or(1);

    for metric in [VectorMetric::L2Squared, VectorMetric::Cosine] {
        let frame = NearestK {
            vector_col: 0,
            query: query.clone(),
            k: 10,
            metric,
            filter: None,
        };
        let oracle = rulite_index::vector::nearest_k_with_schedule(&col, &frame, 1, n).unwrap();
        let default_res = nearest_k(&col, &frame).unwrap();
        assert_neighbors_bit_exact(
            &default_res,
            &oracle,
            &format!("{n}x{dim} {metric:?} default"),
        );

        println!(
            "\n--- {n} x {dim} {metric:?} (chunk sweep @ threads=6; oracle top row={}, dist={:.6}) ---",
            oracle[0].row, oracle[0].distance
        );
        println!("| threads | target_chunk | chunk_MiB | median_ms | q/s | exact |");
        println!("|---:|---:|---:|---:|---:|:---:|");

        let mut best_chunk = 16_384usize;
        let mut best_ms = f64::INFINITY;
        for &chunk in &chunks {
            let mut times = Vec::with_capacity(iters);
            for w in 0..(warmups + iters) {
                let t0 = Instant::now();
                let got =
                    rulite_index::vector::nearest_k_with_schedule(&col, &frame, 6, chunk).unwrap();
                let dt = t0.elapsed().as_secs_f64();
                if w == 0 {
                    assert_neighbors_bit_exact(
                        &got,
                        &oracle,
                        &format!("{n}x{dim} {metric:?} t=6 chunk={chunk}"),
                    );
                }
                std::hint::black_box(&got);
                if w >= warmups {
                    times.push(dt);
                }
            }
            times.sort_by(|a, b| a.partial_cmp(b).unwrap());
            let med_s = times[times.len() / 2];
            let med_ms = med_s * 1e3;
            let qps = 1.0 / med_s;
            let chunk_mib = (chunk * dim * 4) as f64 / (1024.0 * 1024.0);
            println!("| 6 | {chunk} | {chunk_mib:.2} | {med_ms:.2} | {qps:.2} | PASS |");
            if med_ms < best_ms {
                best_ms = med_ms;
                best_chunk = chunk;
            }
        }

        println!(
            "\n--- {n} x {dim} {metric:?} (thread sweep @ best_chunk={best_chunk} and default=16384; avail={avail}) ---"
        );
        println!("| threads | target_chunk | median_ms | q/s | exact |");
        println!("|---:|---:|---:|---:|:---:|");
        let mut test_chunks = vec![best_chunk];
        if best_chunk != 16_384 {
            test_chunks.push(16_384);
        }
        for &chunk in &test_chunks {
            for &th in &thread_counts {
                if th > avail {
                    continue;
                }
                let mut times = Vec::with_capacity(iters);
                for w in 0..(warmups + iters) {
                    let t0 = Instant::now();
                    let got =
                        rulite_index::vector::nearest_k_with_schedule(&col, &frame, th, chunk)
                            .unwrap();
                    let dt = t0.elapsed().as_secs_f64();
                    if w == 0 {
                        assert_neighbors_bit_exact(
                            &got,
                            &oracle,
                            &format!("{n}x{dim} {metric:?} t={th} chunk={chunk}"),
                        );
                    }
                    std::hint::black_box(&got);
                    if w >= warmups {
                        times.push(dt);
                    }
                }
                times.sort_by(|a, b| a.partial_cmp(b).unwrap());
                let med_s = times[times.len() / 2];
                println!(
                    "| {th} | {chunk} | {:.2} | {:.2} | PASS |",
                    med_s * 1e3,
                    1.0 / med_s
                );
            }
        }
    }
}

fn sweep_51_main() {
    sweep_dataset(1_000_000, 128, 3, 15);
    sweep_dataset(1_000_000, 768, 2, 9);
}

// ================= Direct-SIMD SQ4 / SQ8 + Adaptive Probe mode (issues #9 & #35) =================
fn exact_f64_distance(metric: VectorMetric, a: &[f32], b: &[f32]) -> f64 {
    match metric {
        VectorMetric::L2Squared => {
            let mut acc = 0.0f64;
            for i in 0..a.len() {
                let d = a[i] as f64 - b[i] as f64;
                acc += d * d;
            }
            acc
        }
        VectorMetric::Cosine => {
            let (mut dot, mut na, mut nb) = (0.0f64, 0.0f64, 0.0f64);
            for i in 0..a.len() {
                let (x, y) = (a[i] as f64, b[i] as f64);
                dot += x * y;
                na += x * x;
                nb += y * y;
            }
            if na == 0.0 || nb == 0.0 {
                1.0
            } else {
                1.0 - dot / (na.sqrt() * nb.sqrt())
            }
        }
    }
}

fn verify_ann_hits(
    col: &rulite_columns::VectorColumn,
    query: &[f32],
    metric: VectorMetric,
    hits: &[Neighbor],
    k: usize,
    filter_mod16_eq7: bool,
    tag: &str,
) {
    assert_eq!(
        hits.len(),
        k,
        "{tag}: expected {k} hits, got {}",
        hits.len()
    );
    for (i, nb) in hits.iter().enumerate() {
        if filter_mod16_eq7 {
            assert_eq!(
                nb.row % 16,
                7,
                "{tag}: filtered hit row {} violates predicate",
                nb.row
            );
        }
        let d = exact_f64_distance(metric, col.row(nb.row as usize), query);
        assert_eq!(
            nb.distance.to_bits(),
            d.to_bits(),
            "{tag}: rank {i} row {} distance bits differ from exact f64",
            nb.row
        );
        if i > 0 {
            let prev = &hits[i - 1];
            let ord = prev
                .distance
                .total_cmp(&nb.distance)
                .then(prev.row.cmp(&nb.row));
            assert!(
                ord == std::cmp::Ordering::Less,
                "{tag}: non-strict order/duplicate at rank {i}: prev=({},{}) cur=({},{})",
                prev.distance,
                prev.row,
                nb.distance,
                nb.row
            );
        }
    }
}

fn quant_main() {
    use rulite_engine::{probe_data_shape, Sq4Index, Sq8Index};

    let n = 1_000_000usize;
    let dim = 128usize;
    let nq = 32usize;
    let warmups = 2usize;
    let queries = gen_embeddings(nq + warmups, dim, EMBED_SEED ^ 0x51EED);
    let dump_oracle_path = std::env::args().skip_while(|a| a != "--dump-oracle").nth(1);

    let med_qps = |mut v: Vec<f64>| -> f64 {
        v.sort_by(|a, b| a.total_cmp(b));
        let mid = v.len() / 2;
        let med_s = if v.len() % 2 == 1 {
            v[mid]
        } else {
            0.5 * (v[mid - 1] + v[mid])
        };
        1.0 / med_s
    };

    for (ds_idx, (label, col, qset)) in [
        (
            "1M x 128 uniform [-1,1)^128 (exact #9 dataset)",
            gen_embeddings(n, dim, EMBED_SEED),
            queries,
        ),
        (
            "1M x 128 synthetic 64-cluster Gaussian (sigma=0.25, in-dist)",
            gen_clustered_embeddings(n, dim, 64, 0.25, EMBED_SEED, EMBED_SEED),
            gen_clustered_embeddings(
                nq + warmups,
                dim,
                64,
                0.25,
                EMBED_SEED,
                EMBED_SEED ^ 0x51EED,
            ),
        ),
        (
            "100k x 768 uniform [-1,1)^768 (high-dim validation)",
            gen_embeddings(100_000, 768, EMBED_SEED ^ 0x768),
            gen_embeddings(nq + warmups, 768, EMBED_SEED ^ 0x768 ^ 0x51EED),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let raw_mib = (col.len() * col.dim() * 4) as f64 / (1024.0 * 1024.0);
        println!("\n============================================================");
        println!("## Quantized Direct-SIMD Rotated-Interleaved Bench: {label} (raw f32={raw_mib:.1} MiB)");
        for metric in [VectorMetric::L2Squared, VectorMetric::Cosine] {
            let tp = Instant::now();
            let shape = probe_data_shape(&col, metric);
            let probe_ms = tp.elapsed().as_secs_f64() * 1e3;

            let t4 = Instant::now();
            let sq4 = Sq4Index::build(&col, metric).unwrap();
            let b4_ms = t4.elapsed().as_secs_f64() * 1e3;

            let t8 = Instant::now();
            let sq8 = Sq8Index::build(&col, metric).unwrap();
            let b8_ms = t8.elapsed().as_secs_f64() * 1e3;

            // Warmup all backends on dedicated warmup queries (excluded from timing & recall).
            for wi in 0..warmups {
                let qw = NearestK {
                    vector_col: 0,
                    query: qset.row(nq + wi).to_vec(),
                    k: 10,
                    metric,
                    filter: None,
                };
                std::hint::black_box(nearest_k(&col, &qw).unwrap());
                std::hint::black_box(sq4.search(&col, &qw, 64).unwrap());
                std::hint::black_box(sq8.search(&col, &qw, 32).unwrap());
            }

            // Rotated interleaved order per query separating same-codec scans:
            // slot order [exact, sq4(64), sq8(32), sq4(128), sq8(64)] rotated by `qi % 5`.
            let mut exact_secs = Vec::with_capacity(nq);
            let mut sq4_64_secs = Vec::with_capacity(nq);
            let mut sq4_128_secs = Vec::with_capacity(nq);
            let mut sq8_32_secs = Vec::with_capacity(nq);
            let mut sq8_64_secs = Vec::with_capacity(nq);
            let (mut hits4_64, mut hits4_128, mut hits8_32, mut hits8_64) =
                (0usize, 0usize, 0usize, 0usize);
            let mut oracle_q0 = Vec::new();

            for qi in 0..nq {
                let q = NearestK {
                    vector_col: 0,
                    query: qset.row(qi).to_vec(),
                    k: 10,
                    metric,
                    filter: None,
                };
                let mut exact_q = Vec::new();
                let mut r4_64 = Vec::new();
                let mut r4_128 = Vec::new();
                let mut r8_32 = Vec::new();
                let mut r8_64 = Vec::new();
                for s in 0..5 {
                    match (qi + s) % 5 {
                        0 => {
                            let t = Instant::now();
                            exact_q = nearest_k(&col, &q).unwrap();
                            exact_secs.push(t.elapsed().as_secs_f64());
                        }
                        1 => {
                            let t = Instant::now();
                            r4_64 = sq4.search(&col, &q, 64).unwrap();
                            sq4_64_secs.push(t.elapsed().as_secs_f64());
                        }
                        2 => {
                            let t = Instant::now();
                            r8_32 = sq8.search(&col, &q, 32).unwrap();
                            sq8_32_secs.push(t.elapsed().as_secs_f64());
                        }
                        3 => {
                            let t = Instant::now();
                            r4_128 = sq4.search(&col, &q, 128).unwrap();
                            sq4_128_secs.push(t.elapsed().as_secs_f64());
                        }
                        _ => {
                            let t = Instant::now();
                            r8_64 = sq8.search(&col, &q, 64).unwrap();
                            sq8_64_secs.push(t.elapsed().as_secs_f64());
                        }
                    }
                }

                // Cross-check qi == 0 exact against independent reference() (correctness before speed).
                if qi == 0 && ds_idx == 2 {
                    let ref_q = reference(&col, &q.query, metric, 10);
                    assert_neighbors_bit_exact(&exact_q, &ref_q, "quant reference qi=0");
                }
                verify_ann_hits(&col, &q.query, metric, &r4_64, 10, false, "SQ4 R=64");
                verify_ann_hits(&col, &q.query, metric, &r4_128, 10, false, "SQ4 R=128");
                verify_ann_hits(&col, &q.query, metric, &r8_32, 10, false, "SQ8 R=32");
                verify_ann_hits(&col, &q.query, metric, &r8_64, 10, false, "SQ8 R=64");

                let want: std::collections::HashSet<u32> =
                    exact_q.iter().map(|nb| nb.row).collect();
                hits4_64 += r4_64.iter().filter(|nb| want.contains(&nb.row)).count();
                hits4_128 += r4_128.iter().filter(|nb| want.contains(&nb.row)).count();
                hits8_32 += r8_32.iter().filter(|nb| want.contains(&nb.row)).count();
                hits8_64 += r8_64.iter().filter(|nb| want.contains(&nb.row)).count();

                if qi == 0 && ds_idx == 0 && metric == VectorMetric::L2Squared {
                    oracle_q0 = r8_32;
                }
            }

            let qps_exact = med_qps(exact_secs);
            let qps4_64 = med_qps(sq4_64_secs);
            let qps4_128 = med_qps(sq4_128_secs);
            let qps8_32 = med_qps(sq8_32_secs);
            let qps8_64 = med_qps(sq8_64_secs);

            println!(
                "\n[{metric:?}] probe={probe_ms:.2}ms ({:?}, contrast={:.2}, lid={:.1}, outlier={:.2})",
                shape.regime, shape.cluster_contrast, shape.est_lid, shape.outlier_ratio
            );
            println!(
                "  exact rotated-32 med: {qps_exact:.2} q/s -> 5x bar: {:.2} q/s | SQ4 build={b4_ms:.1}ms (+{:.1} MiB, {:.1} B/vec) | SQ8 build={b8_ms:.1}ms (+{:.1} MiB, {:.1} B/vec)",
                qps_exact * 5.0,
                sq4.memory_bytes() as f64 / (1024.0 * 1024.0),
                sq4.bytes_per_vector(),
                sq8.memory_bytes() as f64 / (1024.0 * 1024.0),
                sq8.bytes_per_vector(),
            );
            for (tag, rec, qps) in [
                ("SQ4 R= 64", hits4_64 as f64 / (nq * 10) as f64, qps4_64),
                ("SQ4 R=128", hits4_128 as f64 / (nq * 10) as f64, qps4_128),
                ("SQ8 R= 32", hits8_32 as f64 / (nq * 10) as f64, qps8_32),
                ("SQ8 R= 64", hits8_64 as f64 / (nq * 10) as f64, qps8_64),
            ] {
                println!(
                    "  {tag}: recall@10={rec:.3} | {qps:>7.1} q/s ({:.2}x exact) {}",
                    qps / qps_exact,
                    if rec >= 0.95 && qps >= qps_exact * 5.0 {
                        "<<< CLEARS #9 5x BAR >>>"
                    } else {
                        ""
                    }
                );
            }

            // Also test 6.25% filtered search (`row % 16 == 7`, 62,500 candidates) on 1M uniform dataset.
            if ds_idx == 0 {
                let sel: Vec<u32> = (0..n as u32).filter(|r| r % 16 == 7).collect();
                let mut ex_f = Vec::with_capacity(16);
                let mut s8_f = Vec::with_capacity(16);
                let mut s4_f = Vec::with_capacity(16);
                let (mut h8, mut h4) = (0usize, 0usize);
                for qi in 0..16 {
                    let q = NearestK {
                        vector_col: 0,
                        query: qset.row(qi).to_vec(),
                        k: 10,
                        metric,
                        filter: Some(sel.clone()),
                    };
                    let mut ex = Vec::new();
                    let mut r8 = Vec::new();
                    let mut r4 = Vec::new();
                    for s in 0..3 {
                        match (qi + s) % 3 {
                            0 => {
                                let t = Instant::now();
                                ex = nearest_k(&col, &q).unwrap();
                                ex_f.push(t.elapsed().as_secs_f64());
                            }
                            1 => {
                                let t = Instant::now();
                                r8 = sq8.search(&col, &q, 32).unwrap();
                                s8_f.push(t.elapsed().as_secs_f64());
                            }
                            _ => {
                                let t = Instant::now();
                                r4 = sq4.search(&col, &q, 64).unwrap();
                                s4_f.push(t.elapsed().as_secs_f64());
                            }
                        }
                    }
                    verify_ann_hits(&col, &q.query, metric, &r8, 10, true, "filtered SQ8 R=32");
                    verify_ann_hits(&col, &q.query, metric, &r4, 10, true, "filtered SQ4 R=64");
                    let want: std::collections::HashSet<u32> = ex.iter().map(|nb| nb.row).collect();
                    h8 += r8.iter().filter(|nb| want.contains(&nb.row)).count();
                    h4 += r4.iter().filter(|nb| want.contains(&nb.row)).count();
                }
                let qe = med_qps(ex_f);
                let q8 = med_qps(s8_f);
                let q4 = med_qps(s4_f);
                println!(
                    "  [6.25% filtered, 62.5k cands] exact={qe:.1} q/s | SQ8 R=32: rec={:.3}, {q8:.1} q/s ({:.2}x) | SQ4 R=64: rec={:.3}, {q4:.1} q/s ({:.2}x)",
                    h8 as f64 / 160.0,
                    q8 / qe,
                    h4 as f64 / 160.0,
                    q4 / qe,
                );
            }

            if ds_idx == 0 && metric == VectorMetric::L2Squared {
                if let Some(path) = &dump_oracle_path {
                    let mut out = String::new();
                    for nb in &oracle_q0 {
                        out.push_str(&format!(
                            "{} {:016x} {:.17e}\n",
                            nb.row,
                            nb.distance.to_bits(),
                            nb.distance
                        ));
                    }
                    std::fs::write(path, out).unwrap();
                }
            }
        }
    }
}
