//! Reproducible NearestK parallel chunk-size sweep (#51).
//!
//! Measures throughput (median and p95 latency, queries/s) across chunk sizes
//! at `1M×128` (control), `200k×768` (prior PR #294 scale), and `1M×768`
//! (headline #51 scale). Asserts bit-for-bit equality of `(row, dist.to_bits())`
//! against both single-threaded `nearest_k_with_schedule(col, q, 1, 1)` and an
//! independent naive reference brute force for every tested configuration.
//!
//! Usage:
//!   RUSTFLAGS="-C target-cpu=native" cargo run --release -p rulite-index \
//!     --example nearestk_sweep -- <1m128|200k768|1m768|1m768-threads> [iters]

use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::io::Write;
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
use std::time::Instant;

use rulite_columns::{gen_embeddings, VectorColumn, EMBED_SEED};
use rulite_index::vector::nearest_k_with_schedule;
use rulite_index::{NearestK, Neighbor, VectorMetric};

#[derive(Clone, Copy, Debug, PartialEq)]
struct Cand {
    dist: f64,
    row: u32,
}

impl Eq for Cand {}
impl PartialOrd for Cand {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Cand {
    fn cmp(&self, other: &Self) -> Ordering {
        self.dist
            .total_cmp(&other.dist)
            .then(self.row.cmp(&other.row))
    }
}

#[inline]
fn distance_exact(metric: VectorMetric, row: &[f32], query: &[f32]) -> f64 {
    match metric {
        VectorMetric::L2Squared => {
            let mut acc = 0.0f64;
            for d in 0..row.len() {
                let diff = row[d] as f64 - query[d] as f64;
                acc += diff * diff;
            }
            acc
        }
        VectorMetric::Cosine => {
            let mut dot = 0.0f64;
            let mut na = 0.0f64;
            let mut nb = 0.0f64;
            for d in 0..row.len() {
                let (a, b) = (row[d] as f64, query[d] as f64);
                dot += a * b;
                na += a * a;
                nb += b * b;
            }
            if na == 0.0 || nb == 0.0 {
                return 1.0;
            }
            1.0 - dot / (na.sqrt() * nb.sqrt())
        }
    }
}

#[inline]
fn distance_l2_cutoff(row: &[f32], query: &[f32], cutoff: f64) -> Option<f64> {
    let mut acc = 0.0f64;
    let mut i = 0usize;
    let n = row.len();
    while i + 64 <= n {
        for d in i..i + 64 {
            let diff = row[d] as f64 - query[d] as f64;
            acc += diff * diff;
        }
        if acc > cutoff {
            return None;
        }
        i += 64;
    }
    for d in i..n {
        let diff = row[d] as f64 - query[d] as f64;
        acc += diff * diff;
    }
    Some(acc)
}

fn topk_local(
    col: &VectorColumn,
    query: &[f32],
    metric: VectorMetric,
    k: usize,
    rows: impl Iterator<Item = u32>,
) -> Vec<Neighbor> {
    let mut heap: BinaryHeap<Cand> = BinaryHeap::with_capacity(k);
    for r in rows {
        let d = if metric == VectorMetric::L2Squared && heap.len() == k {
            let cutoff = heap.peek().expect("heap non-empty").dist;
            match distance_l2_cutoff(col.row(r as usize), query, cutoff) {
                Some(d) => d,
                None => continue,
            }
        } else {
            distance_exact(metric, col.row(r as usize), query)
        };
        let cand = Cand { dist: d, row: r };
        if heap.len() < k {
            heap.push(cand);
        } else if cand < *heap.peek().expect("heap non-empty") {
            heap.pop();
            heap.push(cand);
        }
    }
    let mut out: Vec<Neighbor> = heap
        .into_iter()
        .map(|c| Neighbor {
            row: c.row,
            distance: c.dist,
        })
        .collect();
    out.sort_by(|a, b| a.distance.total_cmp(&b.distance).then(a.row.cmp(&b.row)));
    out
}

fn merge_topk(parts: Vec<Vec<Neighbor>>, k: usize) -> Vec<Neighbor> {
    let mut all: Vec<Neighbor> = parts.into_iter().flatten().collect();
    all.sort_by(|a, b| a.distance.total_cmp(&b.distance).then(a.row.cmp(&b.row)));
    all.truncate(k);
    all
}

/// Unclamped probe matching `nearest_k_with_schedule`'s work-stealing loop,
/// without the production `.max(4_096)` floor, so chunk sizes 1024 and 2048
/// can be measured honestly alongside the production path.
fn nearest_k_unclamped(
    col: &VectorColumn,
    q: &NearestK,
    max_threads: usize,
    chunk: usize,
) -> Vec<Neighbor> {
    let avail = std::thread::available_parallelism()
        .map(|v| v.get())
        .unwrap_or(1);
    let threads = avail.min(max_threads.max(1));
    let chunk = chunk.max(1);
    if let Some(f) = &q.filter {
        let mut rows: Vec<u32> = f.clone();
        rows.sort_unstable();
        rows.dedup();
        let n_chunks = rows.len().div_ceil(chunk);
        let workers = threads.min(n_chunks);
        let next = AtomicUsize::new(0);
        let parts: Vec<Vec<Neighbor>> = std::thread::scope(|s| {
            let mut handles = Vec::with_capacity(workers);
            for _ in 0..workers {
                let (c, query, metric, k, r, nx) = (col, &q.query, q.metric, q.k, &rows, &next);
                handles.push(s.spawn(move || {
                    let mut local = Vec::new();
                    loop {
                        let ci = nx.fetch_add(1, AtomicOrdering::Relaxed);
                        if ci >= n_chunks {
                            break;
                        }
                        let lo = ci * chunk;
                        let hi = (lo + chunk).min(r.len());
                        local.push(topk_local(c, query, metric, k, r[lo..hi].iter().copied()));
                    }
                    merge_topk(local, k)
                }));
            }
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        return merge_topk(parts, q.k);
    }
    let n = col.len();
    let n_chunks = n.div_ceil(chunk);
    let workers = threads.min(n_chunks);
    let next = AtomicUsize::new(0);
    let parts: Vec<Vec<Neighbor>> = std::thread::scope(|s| {
        let mut handles = Vec::with_capacity(workers);
        for _ in 0..workers {
            let (c, query, metric, k, nx) = (col, &q.query, q.metric, q.k, &next);
            handles.push(s.spawn(move || {
                let mut local = Vec::new();
                loop {
                    let ci = nx.fetch_add(1, AtomicOrdering::Relaxed);
                    if ci >= n_chunks {
                        break;
                    }
                    let lo = ci * chunk;
                    let hi = (lo + chunk).min(n);
                    local.push(topk_local(c, query, metric, k, lo as u32..hi as u32));
                }
                merge_topk(local, k)
            }));
        }
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    merge_topk(parts, q.k)
}

fn reference_naive(
    col: &VectorColumn,
    query: &[f32],
    metric: VectorMetric,
    k: usize,
    filter: Option<&[u32]>,
) -> Vec<Neighbor> {
    let rows: Vec<u32> = match filter {
        Some(f) => {
            let mut v = f.to_vec();
            v.sort_unstable();
            v.dedup();
            v
        }
        None => (0..col.len() as u32).collect(),
    };
    let mut scored: Vec<Neighbor> = rows
        .into_iter()
        .map(|r| Neighbor {
            row: r,
            distance: distance_exact(metric, col.row(r as usize), query),
        })
        .collect();
    scored.sort_by(|a, b| a.distance.total_cmp(&b.distance).then(a.row.cmp(&b.row)));
    scored.truncate(k);
    scored
}

fn assert_bit_eq(got: &[Neighbor], want: &[Neighbor], label: &str) {
    assert_eq!(got.len(), want.len(), "{label}: length mismatch");
    for (i, (a, b)) in got.iter().zip(want).enumerate() {
        assert_eq!(a.row, b.row, "{label}: row[{i}] mismatch");
        assert_eq!(
            a.distance.to_bits(),
            b.distance.to_bits(),
            "{label}: dist[{i}] bit mismatch ({} vs {})",
            a.distance,
            b.distance
        );
    }
}

fn bench_ms<F: FnMut() -> Vec<Neighbor>>(
    mut f: F,
    want: &[Neighbor],
    label: &str,
    iters: usize,
) -> (f64, f64, f64) {
    // 1 warmup iteration + bit-exactness check
    let warm = f();
    assert_bit_eq(&warm, want, label);
    let mut times = Vec::with_capacity(iters);
    for _ in 0..iters {
        let t = Instant::now();
        let got = f();
        let dt = t.elapsed().as_secs_f64() * 1e3;
        std::hint::black_box(&got);
        assert_bit_eq(&got, want, label);
        times.push(dt);
    }
    times.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let med = times[times.len() / 2];
    let p95 = times[((times.len() - 1) * 95) / 100];
    let min = times[0];
    (med, p95, min)
}

fn run_chunk_sweep(n: usize, dim: usize, iters: usize) {
    let t_gen = Instant::now();
    let col = gen_embeddings(n, dim, EMBED_SEED);
    let bytes = std::mem::size_of_val(col.as_slice());
    println!(
        "=== DATASET {n}x{dim} ({bytes} bytes = {:.2} GiB), generated in {:.2} s, iters={iters} ===",
        bytes as f64 / (1024.0 * 1024.0 * 1024.0),
        t_gen.elapsed().as_secs_f64()
    );
    let avail = std::thread::available_parallelism()
        .map(|v| v.get())
        .unwrap_or(1);
    println!("available_parallelism={avail}");
    std::io::stdout().flush().unwrap();

    let query = gen_embeddings(1, dim, EMBED_SEED ^ 0x51EED).row(0).to_vec();
    let sel: Vec<u32> = (0..n as u32).filter(|r| r % 16 == 7).collect();
    let k = 10usize;
    let static_chunk = n.div_ceil(6);

    let workloads: Vec<(&str, VectorMetric, Option<&Vec<u32>>)> = vec![
        ("L2_unfilt", VectorMetric::L2Squared, None),
        ("Cos_unfilt", VectorMetric::Cosine, None),
        ("L2_filt_1of16", VectorMetric::L2Squared, Some(&sel)),
        ("Cos_filt_1of16", VectorMetric::Cosine, Some(&sel)),
    ];

    let prod_chunks = [
        4_096usize,
        8_192,
        16_384,
        32_768,
        65_536,
        131_072,
        static_chunk,
    ];

    println!("| workload | path | max_threads | target_chunk | eff_chunk | n_chunks | med_ms | p95_ms | min_ms | med_qps |");
    println!("|---|---|---:|---:|---:|---:|---:|---:|---:|---:|");

    for (wname, metric, filter) in &workloads {
        let frame = NearestK {
            vector_col: 0,
            query: query.clone(),
            k,
            metric: *metric,
            filter: filter.cloned(),
        };
        let cand_len = filter.map_or(n, |v| v.len());

        // Single-thread baseline via production API + independent naive check.
        let want_naive = reference_naive(&col, &query, *metric, k, filter.map(|v| v.as_slice()));
        let t1 = Instant::now();
        let want_st = nearest_k_with_schedule(&col, &frame, 1, 1).unwrap();
        let st_ms = t1.elapsed().as_secs_f64() * 1e3;
        assert_bit_eq(&want_st, &want_naive, &format!("{wname}-st-vs-naive"));
        println!(
            "| {wname} | prod_st | 1 | 1 | {cand_len} | 1 | {st_ms:.2} | {st_ms:.2} | {st_ms:.2} | {:.2} |",
            1000.0 / st_ms
        );
        std::io::stdout().flush().unwrap();

        // Unclamped probe for 1024, 2048, and 4096 (control verifying probe parity).
        for &c in &[1_024usize, 2_048, 4_096] {
            let eff = c.min(cand_len);
            let nc = cand_len.div_ceil(eff);
            let label = format!("{wname}-unclamped-t6-c{c}");
            let (med, p95, min) = bench_ms(
                || nearest_k_unclamped(&col, &frame, 6, c),
                &want_naive,
                &label,
                iters,
            );
            println!(
                "| {wname} | unclamped | 6 | {c} | {eff} | {nc} | {med:.2} | {p95:.2} | {min:.2} | {:.2} |",
                1000.0 / med
            );
            std::io::stdout().flush().unwrap();
        }

        // Production API sweep (note: nearest_k_with_schedule clamps chunk to >= 4096,
        // so target_chunk 1024 and 2048 execute identically to 4096).
        let mut seen_eff = std::collections::HashSet::new();
        for &c in &prod_chunks {
            let eff = cand_len.div_ceil(6).min(c).max(4_096);
            if !seen_eff.insert(eff) {
                continue;
            }
            let nc = cand_len.div_ceil(eff);
            let label = format!("{wname}-prod-t6-c{c}");
            let (med, p95, min) = bench_ms(
                || nearest_k_with_schedule(&col, &frame, 6, c).unwrap(),
                &want_naive,
                &label,
                iters,
            );
            println!(
                "| {wname} | prod | 6 | {c} | {eff} | {nc} | {med:.2} | {p95:.2} | {min:.2} | {:.2} |",
                1000.0 / med
            );
            std::io::stdout().flush().unwrap();
        }
    }
}

fn run_thread_sweep(n: usize, dim: usize, iters: usize) {
    let t_gen = Instant::now();
    let col = gen_embeddings(n, dim, EMBED_SEED);
    println!(
        "=== THREAD SWEEP {n}x{dim} (chunk=16384), generated in {:.2} s, iters={iters} ===",
        t_gen.elapsed().as_secs_f64()
    );
    let query = gen_embeddings(1, dim, EMBED_SEED ^ 0x51EED).row(0).to_vec();
    let k = 10usize;
    println!(
        "| workload | max_threads | eff_chunk | n_chunks | med_ms | p95_ms | min_ms | med_qps |"
    );
    println!("|---|---:|---:|---:|---:|---:|---:|---:|");
    for (wname, metric) in [
        ("L2_unfilt", VectorMetric::L2Squared),
        ("Cos_unfilt", VectorMetric::Cosine),
    ] {
        let frame = NearestK {
            vector_col: 0,
            query: query.clone(),
            k,
            metric,
            filter: None,
        };
        let want = nearest_k_with_schedule(&col, &frame, 1, 1).unwrap();
        for &threads in &[4usize, 6, 8, 10] {
            let eff = n.div_ceil(threads).clamp(4_096, 16_384);
            let nc = n.div_ceil(eff);
            let label = format!("{wname}-t{threads}-c16384");
            let (med, p95, min) = bench_ms(
                || nearest_k_with_schedule(&col, &frame, threads, 16_384).unwrap(),
                &want,
                &label,
                iters,
            );
            println!(
                "| {wname} | {threads} | {eff} | {nc} | {med:.2} | {p95:.2} | {min:.2} | {:.2} |",
                1000.0 / med
            );
            std::io::stdout().flush().unwrap();
        }
    }
}

fn run_interleaved_sweep(n: usize, dim: usize, iters: usize) {
    let t_gen = Instant::now();
    let col = gen_embeddings(n, dim, EMBED_SEED);
    let bytes = std::mem::size_of_val(col.as_slice());
    println!(
        "=== INTERLEAVED SWEEP {n}x{dim} ({bytes} bytes = {:.2} GiB), generated in {:.2} s, iters={iters} ===",
        bytes as f64 / (1024.0 * 1024.0 * 1024.0),
        t_gen.elapsed().as_secs_f64()
    );
    let query = gen_embeddings(1, dim, EMBED_SEED ^ 0x51EED).row(0).to_vec();
    let sel: Vec<u32> = (0..n as u32).filter(|r| r % 16 == 7).collect();
    let k = 10usize;
    let static_chunk = n.div_ceil(6);

    let workloads: Vec<(&str, VectorMetric, Option<&Vec<u32>>)> = vec![
        ("L2_unfilt", VectorMetric::L2Squared, None),
        ("Cos_unfilt", VectorMetric::Cosine, None),
        ("L2_filt_1of16", VectorMetric::L2Squared, Some(&sel)),
        ("Cos_filt_1of16", VectorMetric::Cosine, Some(&sel)),
    ];

    println!("| workload | path | max_threads | target_chunk | eff_chunk | n_chunks | med_ms | p95_ms | min_ms | max_ms | med_qps |");
    println!("|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|");

    for (wname, metric, filter) in &workloads {
        let frame = NearestK {
            vector_col: 0,
            query: query.clone(),
            k,
            metric: *metric,
            filter: filter.cloned(),
        };
        let cand_len = filter.map_or(n, |v| v.len());
        let want = nearest_k_with_schedule(&col, &frame, 1, 1).unwrap();

        // Build deduplicated config list: (path, target_chunk, eff_chunk)
        let mut configs: Vec<(&str, usize, usize)> = vec![
            ("unclamped", 1_024, 1_024usize.min(cand_len)),
            ("unclamped", 2_048, 2_048usize.min(cand_len)),
        ];
        let mut seen_eff = std::collections::HashSet::new();
        for &c in &[
            4_096usize,
            8_192,
            16_384,
            32_768,
            65_536,
            131_072,
            static_chunk,
        ] {
            let eff = cand_len.div_ceil(6).min(c).max(4_096);
            if seen_eff.insert(eff) {
                configs.push(("prod", c, eff));
            }
        }

        // One warmup call per config.
        for &(path, tc, _) in &configs {
            let got = if path == "unclamped" {
                nearest_k_unclamped(&col, &frame, 6, tc)
            } else {
                nearest_k_with_schedule(&col, &frame, 6, tc).unwrap()
            };
            assert_bit_eq(&got, &want, &format!("{wname}-{path}-c{tc}-warm"));
        }

        let mut samples: Vec<Vec<f64>> = vec![Vec::with_capacity(iters); configs.len()];
        for iter in 0..iters {
            let order: Vec<usize> = if iter % 2 == 0 {
                (0..configs.len()).collect()
            } else {
                (0..configs.len()).rev().collect()
            };
            for idx in order {
                let (path, tc, _) = configs[idx];
                let t = Instant::now();
                let got = if path == "unclamped" {
                    nearest_k_unclamped(&col, &frame, 6, tc)
                } else {
                    nearest_k_with_schedule(&col, &frame, 6, tc).unwrap()
                };
                let dt = t.elapsed().as_secs_f64() * 1e3;
                std::hint::black_box(&got);
                assert_bit_eq(&got, &want, &format!("{wname}-{path}-c{tc}-i{iter}"));
                samples[idx].push(dt);
            }
        }

        for (idx, &(path, tc, eff)) in configs.iter().enumerate() {
            let times = &mut samples[idx];
            times.sort_by(|a, b| a.partial_cmp(b).unwrap());
            let med = times[times.len() / 2];
            let p95 = times[((times.len() - 1) * 95) / 100];
            let min = times[0];
            let max = times[times.len() - 1];
            let nc = cand_len.div_ceil(eff);
            println!(
                "| {wname} | {path} | 6 | {tc} | {eff} | {nc} | {med:.2} | {p95:.2} | {min:.2} | {max:.2} | {:.2} |",
                1000.0 / med
            );
            std::io::stdout().flush().unwrap();
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mode = args.get(1).map(String::as_str).unwrap_or("1m128");
    let iters: usize = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(7);
    match mode {
        "1m128" => run_chunk_sweep(1_000_000, 128, iters),
        "200k768" => run_chunk_sweep(200_000, 768, iters),
        "1m768" => run_chunk_sweep(1_000_000, 768, iters),
        "1m768-threads" => run_thread_sweep(1_000_000, 768, iters),
        "1m768-interleaved" => run_interleaved_sweep(1_000_000, 768, iters),
        "1m128-interleaved" => run_interleaved_sweep(1_000_000, 128, iters),
        other => panic!("unknown mode: {other}"),
    }
}
