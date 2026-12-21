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
