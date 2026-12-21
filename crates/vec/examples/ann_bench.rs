//! Reproducible `#102` Slice 3 recall/throughput benchmark at 128 and 768 dims
//! on `rulite-vec::Collection` (exact default vs opt-in HNSW `search_ann`,
//! including Slice 2 delete+upsert+insert composition and Rul-filtered search).
//!
//! Rotates across all 32 queries during throughput timing to avoid single-query
//! L2/L3 cache bias.
//!
//! Usage:
//!   RUSTFLAGS="-C target-cpu=native" cargo run --release -p rulite-vec --example ann_bench

use std::collections::HashSet;
use std::time::Instant;

use rulite_columns::SplitMix64;
use rulite_vec::{splitmix_vector, HnswConfig, MetaFilter, Metric, Predicate, VecStore};

fn gen_clustered(
    n: usize,
    dim: usize,
    clusters: usize,
    sigma: f32,
    center_seed: u64,
    point_seed: u64,
) -> Vec<Vec<f32>> {
    let centers: Vec<Vec<f32>> = (0..clusters)
        .map(|c| splitmix_vector(center_seed.wrapping_add(c as u64), dim))
        .collect();
    let mut rng = SplitMix64(point_seed ^ 0x9E37_79B9_7F4A_7C15);
    let mut next_open01 = || -> f64 {
        let v = (rng.next_u64() >> 11) as f64 / (1u64 << 53) as f64;
        (1.0 - v).max(1e-12)
    };
    (0..n)
        .map(|i| {
            let center = &centers[i % clusters];
            let mut v = vec![0.0f32; dim];
            let mut j = 0;
            while j < dim {
                let u1 = next_open01();
                let u2 = next_open01();
                let r = (-2.0 * u1.ln()).sqrt();
                let theta = 2.0 * std::f64::consts::PI * u2;
                v[j] = center[j] + (r * theta.cos()) as f32 * sigma;
                if j + 1 < dim {
                    v[j + 1] = center[j + 1] + (r * theta.sin()) as f32 * sigma;
                }
                j += 2;
            }
            v
        })
        .collect()
}

fn median_qps(mut secs: Vec<f64>) -> f64 {
    secs.sort_by(|a, b| a.total_cmp(b));
    1.0 / secs[secs.len() / 2]
}

fn bench_dim(n: usize, dim: usize, clusters: usize, sigma: f32, metric: Metric) {
    let tag = match metric {
        Metric::L2Squared => "l2",
        Metric::Cosine => "cos",
    };
    let dir = std::env::temp_dir().join(format!(
        "rulite_vec_ann_bench_{tag}_{dim}_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let vecs = gen_clustered(n, dim, clusters, sigma, 0xC105_0000 + dim as u64, 0x1111);
    let queries = gen_clustered(32, dim, clusters, sigma, 0xC105_0000 + dim as u64, 0x9999);

    let mut store = VecStore::open(&dir).unwrap();
    let col = store
        .create_collection("emb", dim, metric, &["cat"])
        .unwrap();
    for (i, v) in vecs.iter().enumerate() {
        col.insert(i as u64 + 1, v, &[(i % 16) as f64]).unwrap();
    }
    col.flush().unwrap();

    let stats = col
        .build_hnsw(HnswConfig {
            m: 16,
            ef_construction: 200,
            seed: 0x4E57_5EED,
        })
        .unwrap();

    // Apply 250 live Slice 2 mutations (100 deletes + 50 upserts + 100 delta inserts) after build_hnsw.
    for i in 1..=100u64 {
        assert!(col.delete(i).unwrap());
    }
    let upsert_vecs = gen_clustered(50, dim, clusters, sigma, 0xC105_0000 + dim as u64, 0x6666);
    for (i, v) in upsert_vecs.iter().enumerate() {
        col.upsert((101 + i) as u64, v, &[((i + 3) % 16) as f64])
            .unwrap();
    }
    let delta_vecs = gen_clustered(100, dim, clusters, sigma, 0xC105_0000 + dim as u64, 0x7777);
    for (i, v) in delta_vecs.iter().enumerate() {
        col.insert((n + i + 1) as u64, v, &[(i % 16) as f64])
            .unwrap();
    }
    col.flush().unwrap();
    assert!(col.has_fresh_hnsw());

    let exact_all: Vec<Vec<rulite_vec::Hit>> = queries
        .iter()
        .map(|q| col.search(q, 10, None).unwrap())
        .collect();

    // Rotate across all 32 queries to avoid single-query L2/L3 cache bias.
    let mut exact_secs = Vec::new();
    for q in &queries {
        let t = Instant::now();
        let r = col.search(q, 10, None).unwrap();
        std::hint::black_box(&r);
        exact_secs.push(t.elapsed().as_secs_f64());
    }
    let qps_exact = median_qps(exact_secs);

    println!(
        "\n=== rulite-vec Slice 3 ({metric:?}, {n} x {dim} synthetic well-separated {clusters}-cluster Gaussian, sigma={sigma}, +100 del/+50 upsert/+100 delta, 32-query rotating median) ==="
    );
    println!(
        "HNSW build: {:.1} ms | index: {:.2} MiB ({:.1} B/vec) | exact default: {:.1} q/s",
        stats.build_ms,
        stats.memory_bytes as f64 / (1024.0 * 1024.0),
        stats.bytes_per_vector,
        qps_exact
    );

    for ef in [32usize, 64, 128, 256] {
        let mut hits = 0usize;
        let mut secs = Vec::new();
        for (i, q) in queries.iter().enumerate() {
            let t = Instant::now();
            let ann = col.search_ann(q, 10, ef, None).unwrap();
            secs.push(t.elapsed().as_secs_f64());
            let want: HashSet<u64> = exact_all[i].iter().map(|h| h.id).collect();
            hits += ann.iter().filter(|h| want.contains(&h.id)).count();
            for h in &ann {
                if let Some(eh) = exact_all[i].iter().find(|e| e.id == h.id) {
                    assert_eq!(h.distance.to_bits(), eh.distance.to_bits());
                }
            }
        }
        let recall = hits as f64 / (queries.len() * 10) as f64;
        let qps = median_qps(secs);
        println!(
            "  ef={ef:>3}: recall@10={recall:.3} | {qps:>8.1} q/s ({:.1}x exact)",
            qps / qps_exact
        );
    }

    // Filtered benchmarks: BOTH 6.25% selective (cost-based exact fallback) AND 50% dense (filtered HNSW).
    for (label, pred, thr) in [
        ("cat==7, 6.25% sel", Predicate::Eq, 7.0),
        ("cat>=8, 50.0% sel", Predicate::Ge, 8.0),
    ] {
        let filt = [MetaFilter {
            column: "cat".into(),
            pred,
            threshold: thr,
        }];
        let mut f_hits = 0usize;
        let mut f_exact_secs = Vec::new();
        let mut f_ann_secs = Vec::new();
        for q in queries.iter().take(16) {
            let te = Instant::now();
            let want = col.search(q, 10, Some(&filt)).unwrap();
            f_exact_secs.push(te.elapsed().as_secs_f64());
            let ta = Instant::now();
            let ann = col.search_ann(q, 10, 64, Some(&filt)).unwrap();
            f_ann_secs.push(ta.elapsed().as_secs_f64());
            let wset: HashSet<u64> = want.iter().map(|h| h.id).collect();
            f_hits += ann.iter().filter(|h| wset.contains(&h.id)).count();
        }
        let fq_exact = median_qps(f_exact_secs);
        let fq_ann = median_qps(f_ann_secs);
        println!(
            "  Rul-filtered ({label}) ef=64: recall@10={:.3} | ann={fq_ann:.1} q/s vs exact={fq_exact:.1} q/s ({:.2}x)",
            f_hits as f64 / 160.0,
            fq_ann / fq_exact
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

fn main() {
    bench_dim(50_000, 128, 64, 0.25, Metric::L2Squared);
    bench_dim(50_000, 128, 64, 0.25, Metric::Cosine);
    bench_dim(20_000, 768, 64, 0.25, Metric::L2Squared);
}
