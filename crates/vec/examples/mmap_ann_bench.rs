//! Reproducible disk-resident `MmapCollection` ANN benchmark (`1M × 768` = `2,929.7 MiB`
//! / `2.86 GiB` `.vec` on disk, issues #9, #102, #111).
//!
//! Usage:
//!   # 1. Build store once (or reuse existing dir):
//!   cargo run --release -p rulite-vec --example mmap_ann_bench -- \
//!     --dir /tmp/rulite_vec_1m768 --rows 1000000 --dim 768 --mode build
//!   # 2. Rotated-interleaved exact vs SQ8 vs SQ4 mmap benchmark:
//!   RUSTFLAGS="-C target-cpu=native" cargo run --release -p rulite-vec --example mmap_ann_bench -- \
//!     --dir /tmp/rulite_vec_1m768 --mode interleaved
//!   # 3. Isolated RSS/footprint check via `/usr/bin/time -l`:
//!   RUSTFLAGS="-C target-cpu=native" /usr/bin/time -l target/release/examples/mmap_ann_bench \
//!     --dir /tmp/rulite_vec_1m768 --mode isolated-sq8

use std::collections::HashSet;
use std::path::PathBuf;
use std::time::Instant;

use rulite_vec::{
    splitmix_vector, AnnPolicy, Metric, QuantBuildMode, QuantCodec, SearchBackend, VecStore,
};

fn arg_val(args: &[String], flag: &str) -> Option<String> {
    args.windows(2).find(|w| w[0] == flag).map(|w| w[1].clone())
}

fn med_qps(mut secs: Vec<f64>) -> f64 {
    secs.sort_by(|a, b| a.total_cmp(b));
    let mid = secs.len() / 2;
    let med = if secs.len() % 2 == 1 {
        secs[mid]
    } else {
        0.5 * (secs[mid - 1] + secs[mid])
    };
    1.0 / med
}

fn exact_dist(metric: Metric, a: &[f32], b: &[f32]) -> f64 {
    match metric {
        Metric::L2Squared => {
            let mut acc = 0.0f64;
            for i in 0..a.len() {
                let d = a[i] as f64 - b[i] as f64;
                acc += d * d;
            }
            acc
        }
        Metric::Cosine => {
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

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let dir =
        PathBuf::from(arg_val(&args, "--dir").unwrap_or_else(|| "/tmp/rulite_mmap_ann".into()));
    let rows: usize = arg_val(&args, "--rows")
        .and_then(|s| s.parse().ok())
        .unwrap_or(1_000_000);
    let dim: usize = arg_val(&args, "--dim")
        .and_then(|s| s.parse().ok())
        .unwrap_or(768);
    let nq: usize = arg_val(&args, "--queries")
        .and_then(|s| s.parse().ok())
        .unwrap_or(16)
        .max(1);
    let metric = match arg_val(&args, "--metric").as_deref() {
        Some("cosine") | Some("cos") => Metric::Cosine,
        _ => Metric::L2Squared,
    };
    let mode = arg_val(&args, "--mode").unwrap_or_else(|| "interleaved".into());

    if mode == "build" {
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let t0 = Instant::now();
        let mut store = VecStore::open(&dir).unwrap();
        let col = store
            .create_collection("emb", dim, metric, &["bucket"])
            .unwrap();
        for i in 0..rows {
            let v = splitmix_vector(0x5EED_7680u64.wrapping_add(i as u64), dim);
            col.insert((i as u64) + 1, &v, &[(i % 16) as f64]).unwrap();
        }
        col.flush().unwrap();
        let dt = t0.elapsed().as_secs_f64();
        println!(
            "built {rows} x {dim} ({metric:?}) store at {} in {dt:.2}s (raw vec = {:.1} MiB)",
            dir.display(),
            (rows * dim * 4) as f64 / (1024.0 * 1024.0)
        );
        return;
    }

    let t_open = Instant::now();
    let mstore = VecStore::open_mmap(&dir).unwrap();
    let mcol = mstore.collection("emb").unwrap();
    let open_ms = t_open.elapsed().as_secs_f64() * 1e3;
    let n = mcol.len();
    let d = mcol.dim();
    let m = mcol.metric();
    assert!(mcol.is_vec_mapped(), "expected memory-mapped .vec column");

    let warmups = 2usize;
    let queries: Vec<Vec<f32>> = (0..(nq + warmups))
        .map(|qi| splitmix_vector(0xCAFE_7680u64.wrapping_add(qi as u64), d))
        .collect();

    match mode.as_str() {
        "isolated-exact" => {
            for qw in &queries[nq..] {
                std::hint::black_box(mcol.search(qw, 10, None).unwrap());
            }
            let mut secs = Vec::with_capacity(nq);
            for q in &queries[..nq] {
                let t = Instant::now();
                let hits = mcol.search(q, 10, None).unwrap();
                secs.push(t.elapsed().as_secs_f64());
                std::hint::black_box(&hits);
            }
            println!(
                "isolated-exact {n}x{d} ({m:?}) open={open_ms:.2}ms med_qps={:.2}",
                med_qps(secs)
            );
        }
        "isolated-sq8" | "isolated-sq4" => {
            let (qmode, codec, rerank_k) = if mode == "isolated-sq8" {
                (QuantBuildMode::Sq8Only, QuantCodec::Sq8, 32usize)
            } else {
                (QuantBuildMode::Sq4Only, QuantCodec::Sq4, 64usize)
            };
            let stats = mcol.build_ann(qmode).unwrap();
            let pol = AnnPolicy::fast_95()
                .force(SearchBackend::QuantizedScan { codec })
                .with_rerank(rerank_k);
            for qw in &queries[nq..] {
                std::hint::black_box(mcol.search_with_policy(qw, 10, pol, None).unwrap());
            }
            let mut secs = Vec::with_capacity(nq);
            for q in &queries[..nq] {
                let t = Instant::now();
                let out = mcol.search_with_policy(q, 10, pol, None).unwrap();
                secs.push(t.elapsed().as_secs_f64());
                assert_eq!(out.plan.backend, SearchBackend::QuantizedScan { codec });
                assert_eq!(out.hits.len(), 10);
                // Verify every returned hit bit-exact against freshly regenerated source vector!
                for h in &out.hits {
                    let v = splitmix_vector(0x5EED_7680u64.wrapping_add(h.id - 1), d);
                    let ed = exact_dist(m, &v, q);
                    assert_eq!(h.distance.to_bits(), ed.to_bits());
                }
            }
            println!(
                "{mode} {n}x{d} ({m:?}) open={open_ms:.2}ms probe={:.1}ms build={:.1}ms sidecar={:.1} MiB med_qps={:.2}",
                stats.probe_ms,
                stats.quant_ms,
                stats.total_bytes as f64 / (1024.0 * 1024.0),
                med_qps(secs)
            );
        }
        "interleaved" => {
            let stats = mcol.build_ann(QuantBuildMode::Sq4AndSq8).unwrap();
            let pol_sq8 = AnnPolicy::fast_95()
                .force(SearchBackend::QuantizedScan {
                    codec: QuantCodec::Sq8,
                })
                .with_rerank(32);
            let pol_sq4 = AnnPolicy::fast_95()
                .force(SearchBackend::QuantizedScan {
                    codec: QuantCodec::Sq4,
                })
                .with_rerank(64);

            for qw in &queries[nq..] {
                std::hint::black_box(mcol.search(qw, 10, None).unwrap());
                std::hint::black_box(mcol.search_with_policy(qw, 10, pol_sq8, None).unwrap());
                std::hint::black_box(mcol.search_with_policy(qw, 10, pol_sq4, None).unwrap());
            }

            let mut ex_secs = Vec::with_capacity(nq);
            let mut s8_secs = Vec::with_capacity(nq);
            let mut s4_secs = Vec::with_capacity(nq);
            let (mut hits8, mut hits4) = (0usize, 0usize);

            for (qi, q) in queries[..nq].iter().enumerate() {
                let mut ex = Vec::new();
                let mut r8 = Vec::new();
                let mut r4 = Vec::new();
                for s in 0..3 {
                    match (qi + s) % 3 {
                        0 => {
                            let t = Instant::now();
                            ex = mcol.search(q, 10, None).unwrap();
                            ex_secs.push(t.elapsed().as_secs_f64());
                        }
                        1 => {
                            let t = Instant::now();
                            r8 = mcol.search_with_policy(q, 10, pol_sq8, None).unwrap().hits;
                            s8_secs.push(t.elapsed().as_secs_f64());
                        }
                        _ => {
                            let t = Instant::now();
                            r4 = mcol.search_with_policy(q, 10, pol_sq4, None).unwrap().hits;
                            s4_secs.push(t.elapsed().as_secs_f64());
                        }
                    }
                }
                for h in r8.iter().chain(r4.iter()) {
                    let v = splitmix_vector(0x5EED_7680u64.wrapping_add(h.id - 1), d);
                    let ed = exact_dist(m, &v, q);
                    assert_eq!(h.distance.to_bits(), ed.to_bits());
                }
                let want: HashSet<u64> = ex.iter().map(|h| h.id).collect();
                hits8 += r8.iter().filter(|h| want.contains(&h.id)).count();
                hits4 += r4.iter().filter(|h| want.contains(&h.id)).count();
            }

            let qe = med_qps(ex_secs);
            let q8 = med_qps(s8_secs);
            let q4 = med_qps(s4_secs);
            println!(
                "interleaved {n}x{d} ({m:?}) raw_disk={:.1} MiB | open={open_ms:.2}ms probe={:.1}ms quant_build={:.1}ms (SQ8={:.1} MiB, SQ4={:.1} MiB)",
                (n * d * 4) as f64 / (1024.0 * 1024.0),
                stats.probe_ms,
                stats.quant_ms,
                stats.sq8_bytes as f64 / (1024.0 * 1024.0),
                stats.sq4_bytes as f64 / (1024.0 * 1024.0),
            );
            println!("  Exact mmap: {qe:.2} q/s");
            println!(
                "  SQ8 R=32 mmap: recall@10={:.3} | {q8:.2} q/s ({:.2}x exact)",
                hits8 as f64 / (nq * 10) as f64,
                q8 / qe
            );
            println!(
                "  SQ4 R=64 mmap: recall@10={:.3} | {q4:.2} q/s ({:.2}x exact)",
                hits4 as f64 / (nq * 10) as f64,
                q4 / qe
            );
        }
        other => panic!("unknown --mode {other}"),
    }
}
