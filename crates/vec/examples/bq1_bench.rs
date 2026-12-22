//! Reproducible same-host benchmark comparing `Exact` vs `Sq8` vs `Sq4` vs `Bq1`
//! (`RULQ1` zero-copy mmap + `QuantScratch` hot search, issue #369).
//!
//! Run:
//!   RUSTFLAGS="-C target-cpu=native" cargo run --release -p rulite-vec --example bq1_bench

use std::collections::HashSet;
use std::path::PathBuf;
use std::time::Instant;

use rulite_columns::{gen_embeddings, SplitMix64, EMBED_SEED};
use rulite_vec::{
    Hit, MetaFilter, Metric, MmapVecStore, Neighbor, Predicate, QuantBuildMode, QuantCodec,
    QuantScratch, VecStore,
};

fn gen_clustered(n: usize, dim: usize, clusters: usize, sigma: f32) -> Vec<f32> {
    let centers = gen_embeddings(clusters, dim, EMBED_SEED ^ 0xB017_0768);
    let mut rng = SplitMix64(EMBED_SEED ^ 0x9E37_79B9_7F4A_7C15);
    let mut next_open01 = || -> f64 {
        let v = (rng.next_u64() >> 11) as f64 / (1u64 << 53) as f64;
        (1.0 - v).max(1e-12)
    };
    let mut data = Vec::with_capacity(n * dim);
    let mut buf = vec![0.0f32; dim];
    for i in 0..n {
        let c = centers.row(i % clusters);
        let mut j = 0;
        while j < dim {
            let u1 = next_open01();
            let u2 = next_open01();
            let r = (-2.0 * u1.ln()).sqrt();
            let th = 2.0 * std::f64::consts::PI * u2;
            buf[j] = c[j] + (r * th.cos()) as f32 * sigma;
            if j + 1 < dim {
                buf[j + 1] = c[j + 1] + (r * th.sin()) as f32 * sigma;
            }
            j += 2;
        }
        data.extend_from_slice(&buf);
    }
    data
}

fn percentile_ms(samples: &mut [f64], pct: f64) -> f64 {
    samples.sort_by(|a, b| a.total_cmp(b));
    let idx = (((samples.len() - 1) as f64) * pct).round() as usize;
    samples[idx]
}

fn bench_shape(n: usize, dim: usize, tag: &str) {
    let dir = PathBuf::from(format!(
        "/tmp/rulite_bq1_bench_{tag}_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let data = gen_clustered(n, dim, 64, 0.25);
    {
        let mut store = VecStore::open(&dir).unwrap();
        let col = store
            .create_collection("vecs", dim, Metric::Cosine, &["bucket"])
            .unwrap();
        for i in 0..n {
            col.insert(
                (i + 1) as u64,
                &data[i * dim..(i + 1) * dim],
                &[((i / 64) % 8) as f64],
            )
            .unwrap();
        }
        col.flush().unwrap();
    }

    let queries: Vec<&[f32]> = (0..16)
        .map(|qi| {
            let r = ((qi * 6_151) + 17) % n;
            &data[r * dim..(r + 1) * dim]
        })
        .collect();
    let filter = [MetaFilter {
        column: "bucket".to_string(),
        pred: Predicate::Eq,
        threshold: 3.0,
    }];

    let mstore = MmapVecStore::open(&dir).unwrap();
    let mcol = mstore.collection("vecs").unwrap();

    let t_ex = Instant::now();
    let oracle_un: Vec<Vec<Hit>> = queries
        .iter()
        .map(|q| mcol.search(q, 10, None).unwrap())
        .collect();
    let oracle_un_ms = t_ex.elapsed().as_secs_f64() * 1000.0 / queries.len() as f64;

    let t_exf = Instant::now();
    let oracle_f: Vec<Vec<Hit>> = queries
        .iter()
        .map(|q| mcol.search(q, 10, Some(&filter)).unwrap())
        .collect();
    let oracle_f_ms = t_exf.elapsed().as_secs_f64() * 1000.0 / queries.len() as f64;

    let pstats = mcol.persist_ann(QuantBuildMode::All).unwrap();
    drop(mcol);
    drop(mstore);

    println!("\n=== {tag} ({n} x {dim} Cosine, clustered 64, σ=0.25, k=10, 12.5% filter) ===");
    println!(
        "Raw f32 .vec: {:.2} MiB ({} B/vec)",
        (n * dim * 4) as f64 / 1_048_576.0,
        dim * 4
    );
    println!("Exact oracle: unfilt avg={oracle_un_ms:.3} ms | filt avg={oracle_f_ms:.3} ms");

    for (name, mode, codec, rerank_k, disk_bytes) in [
        (
            "Sq8",
            QuantBuildMode::Sq8Only,
            QuantCodec::Sq8,
            48usize,
            pstats.sq8_disk_bytes,
        ),
        (
            "Sq4",
            QuantBuildMode::Sq4Only,
            QuantCodec::Sq4,
            96usize,
            pstats.sq4_disk_bytes,
        ),
        (
            "Bq1-Asym",
            QuantBuildMode::Bq1Only,
            QuantCodec::Bq1,
            200usize,
            pstats.bq1_disk_bytes,
        ),
        (
            "Bq1-Asym",
            QuantBuildMode::Bq1Only,
            QuantCodec::Bq1,
            512usize,
            pstats.bq1_disk_bytes,
        ),
    ] {
        let mstore = MmapVecStore::open(&dir).unwrap();
        let mcol = mstore.collection("vecs").unwrap();
        let lstats = mcol.load_persisted_ann(mode).unwrap().unwrap();

        let mut scratch = QuantScratch::with_capacity_and_rows(dim, rerank_k, n);
        let mut rows_buf = Vec::with_capacity(n / 4);
        let mut out_nbs: Vec<Neighbor> = Vec::with_capacity(16);
        let mut out_hits: Vec<Hit> = Vec::with_capacity(16);

        // Warmup
        for _ in 0..3 {
            for q in &queries {
                mcol.search_hot_with_scratch(
                    q,
                    10,
                    codec,
                    rerank_k,
                    &mut scratch,
                    &mut out_nbs,
                    &mut out_hits,
                )
                .unwrap();
            }
        }
        let cap_before = scratch.capacity_bytes();

        let mut un_ms = Vec::with_capacity(queries.len() * 3);
        let mut f_ms = Vec::with_capacity(queries.len() * 3);
        let (mut hits_un, mut hits_f) = (0usize, 0usize);
        for rep in 0..3 {
            for (qi, q) in queries.iter().enumerate() {
                let t0 = Instant::now();
                mcol.search_hot_with_scratch(
                    q,
                    10,
                    codec,
                    rerank_k,
                    &mut scratch,
                    &mut out_nbs,
                    &mut out_hits,
                )
                .unwrap();
                un_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
                if rep == 0 {
                    let want: HashSet<u64> = oracle_un[qi].iter().map(|h| h.id).collect();
                    hits_un += out_hits.iter().filter(|h| want.contains(&h.id)).count();
                }

                let t1 = Instant::now();
                mcol.search_hot_filtered_with_scratch(
                    q,
                    10,
                    codec,
                    rerank_k,
                    Some(&filter),
                    &mut rows_buf,
                    &mut scratch,
                    &mut out_nbs,
                    &mut out_hits,
                )
                .unwrap();
                f_ms.push(t1.elapsed().as_secs_f64() * 1000.0);
                if rep == 0 {
                    let want: HashSet<u64> = oracle_f[qi].iter().map(|h| h.id).collect();
                    hits_f += out_hits.iter().filter(|h| want.contains(&h.id)).count();
                }
            }
        }
        assert_eq!(scratch.capacity_bytes(), cap_before);
        let rec_un = hits_un as f64 / (queries.len() * 10) as f64;
        let rec_f = hits_f as f64 / (queries.len() * 10) as f64;
        let ratio = (n * dim * 4) as f64 / disk_bytes as f64;
        println!(
            "{name} (rk={rerank_k}): disk={:.2} MiB ({ratio:.2}x smaller) | cold_load={:.3} ms | heap={:.1} KiB | unfilt p50={:.3} p99={:.3} ms (rec={rec_un:.4}) | filt p50={:.3} p99={:.3} ms (rec={rec_f:.4})",
            disk_bytes as f64 / 1_048_576.0,
            lstats.load_ms,
            lstats.heap_bytes as f64 / 1024.0,
            percentile_ms(&mut un_ms, 0.50),
            percentile_ms(&mut un_ms, 0.99),
            percentile_ms(&mut f_ms, 0.50),
            percentile_ms(&mut f_ms, 0.99),
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

fn main() {
    bench_shape(100_000, 128, "100k_128");
    bench_shape(100_000, 768, "100k_768");
}
