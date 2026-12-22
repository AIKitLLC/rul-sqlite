//! Quality + Speed benchmark for persisted `RULQ1` mmap ANN (#102 Slice 4, #111)
//! and High-Speed Trading Primitives (#357):
//! 1. `persist-1m` / `isolated-persisted-sq8` / `isolated-persisted-sq4`:
//!    Cold reopen ms, sidecar load ms, `p50/p95/p99` latency, median QPS, and
//!    `rerank_dist_bit_exact` (`f64` rerank parity on `1M × 768`; pair with
//!    `/usr/bin/time -l` for kernel dirty `peak memory footprint` & `ru_maxrss`;
//!    recall@10 on `1M × 768` is measured separately in `mmap_ann_bench interleaved`).
//! 2. `hot-window`:
//!    `16k × 128` and `64k × 128` clustered market-regime windows over 1,000
//!    queries comparing Exact vs Parallel SQ8 vs Zero-Alloc Single-Thread SQ8
//!    (`p50/p95/p99/p99.9` µs, `p50_qps`, `recall@10`, 100% bit-exact `f64`,
//!    `scratch_cap_growth_bytes = 0`).
//! 3. `asof-bench`:
//!    `1M` trades × `5M` quotes across `512` symbols (interleaved & partitioned),
//!    reporting combined rows/s (`n_trades + n_quotes`), `p50/p95/p99` ms,
//!    zero-lookahead check, fixed-point `i128` TCA summary, and FNV-1a digest
//!    for 2-way C99 oracle parity.

use std::collections::HashSet;
use std::path::PathBuf;
use std::time::Instant;

use rulite_columns::{SplitMix64, VectorColumn};
use rulite_index::{nearest_k, NearestK, RowFilter, Sq8Index};
use rulite_kernels::{
    aggregate_ohlcv_bars_into, asof_join_backward_by_key_sorted, asof_join_backward_interleaved,
    rolling_vwap_fixed_window, tca_half_tick_slippage, AsofScratch, OhlcvBar, RingNeighbor,
    TickRingFrame, VectorRingFrame, ASOF_NO_MATCH,
};
use rulite_vec::{
    splitmix_vector, AnnPolicy, Metric, MmapVecStore, Neighbor, QuantBuildMode, QuantCodec,
    QuantScratch, SearchBackend, VecStore,
};

fn parse_metric(s: &str) -> Metric {
    match s {
        "l2" | "L2" => Metric::L2Squared,
        "cos" | "cosine" | "Cosine" => Metric::Cosine,
        other => panic!("unknown metric {other:?} (use l2 | cos)"),
    }
}

fn percentile_us(sorted_us: &[f64], p: f64) -> f64 {
    if sorted_us.is_empty() {
        return 0.0;
    }
    let idx = ((sorted_us.len() - 1) as f64 * p).round() as usize;
    sorted_us[idx.min(sorted_us.len() - 1)]
}

fn fnv1a_u32_slice(vals: &[u32]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for &v in vals {
        for b in v.to_le_bytes() {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    h
}

/// Generate realistic clustered market-regime vectors (64 regimes, σ = 0.25)
/// matching `vector_bench hnsw-clustered`.
fn gen_clustered_regimes(
    n: usize,
    dim: usize,
    n_clusters: usize,
    sigma: f32,
    seed: u64,
) -> (VectorColumn, Vec<Vec<f32>>) {
    let mut rng = SplitMix64(seed);
    let mut next_f32 = || -> f32 {
        let u = (rng.next_u64() >> 40) as f32 / 16_777_216.0;
        u * 2.0 - 1.0
    };
    let mut centers = Vec::with_capacity(n_clusters * dim);
    for _ in 0..n_clusters * dim {
        centers.push(next_f32());
    }
    let mut flat = Vec::with_capacity(n * dim);
    for i in 0..n {
        let c = (i % n_clusters) * dim;
        for d in 0..dim {
            // Sum of 3 uniforms ~ Gaussian with std ~ 1.0, scaled by sigma
            let g = (next_f32() + next_f32() + next_f32()) * (sigma / 1.0);
            flat.push(centers[c + d] + g);
        }
    }
    let mut queries = Vec::with_capacity(1_000);
    for q in 0..1_000 {
        let c = ((q * 7) % n_clusters) * dim;
        let mut v = Vec::with_capacity(dim);
        for d in 0..dim {
            let g = (next_f32() + next_f32() + next_f32()) * sigma;
            v.push(centers[c + d] + g);
        }
        queries.push(v);
    }
    (VectorColumn::from_flat(dim, flat).unwrap(), queries)
}

fn exact_distance_f64(metric: Metric, a: &[f32], b: &[f32]) -> f64 {
    match metric {
        Metric::L2Squared => {
            let mut s = 0.0f64;
            for (&x, &y) in a.iter().zip(b.iter()) {
                let d = x as f64 - y as f64;
                s += d * d;
            }
            s
        }
        Metric::Cosine => {
            let (mut dot, mut na, mut nb) = (0.0f64, 0.0f64, 0.0f64);
            for (&x, &y) in a.iter().zip(b.iter()) {
                let xf = x as f64;
                let yf = y as f64;
                dot += xf * yf;
                na += xf * xf;
                nb += yf * yf;
            }
            if na == 0.0 || nb == 0.0 {
                1.0
            } else {
                1.0 - dot / (na.sqrt() * nb.sqrt())
            }
        }
    }
}

fn build_and_persist_1m(dir: &PathBuf, n: usize, dim: usize, metric: Metric, mode: QuantBuildMode) {
    if !dir.join("MANIFEST").exists() {
        let _ = std::fs::remove_dir_all(dir);
        std::fs::create_dir_all(dir).unwrap();
        let t0 = Instant::now();
        let mut store = VecStore::open(dir).unwrap();
        let col = store
            .create_collection("emb", dim, metric, &["bucket"])
            .unwrap();
        let batch = 50_000usize;
        let mut g = 0usize;
        while g < n {
            let end = (g + batch).min(n);
            for idx in g..end {
                let v = splitmix_vector(0x5EED_0001u64.wrapping_add(idx as u64), dim);
                col.insert((idx + 1) as u64, &v, &[(idx % 7) as f64])
                    .unwrap();
            }
            g = end;
        }
        col.flush().unwrap();
        println!(
            "store_built dir={} n={} dim={} metric={:?} wall_s={:.2}",
            dir.display(),
            n,
            dim,
            metric,
            t0.elapsed().as_secs_f64()
        );
    }

    let mstore = MmapVecStore::open(dir).unwrap();
    let mcol = mstore.collection("emb").unwrap();
    let stats = mcol.persist_ann(mode).unwrap();
    println!(
        "persisted_ann dir={} n={} dim={} metric={:?} mode={:?} build_ms={:.1} write_ms={:.1} map_ms={:.2} total_ms={:.1} sq8_mib={:.1} sq4_mib={:.1}",
        dir.display(),
        stats.nodes,
        dim,
        metric,
        mode,
        stats.build_ms,
        stats.write_ms,
        stats.map_ms,
        stats.total_ms,
        stats.sq8_disk_bytes as f64 / (1024.0 * 1024.0),
        stats.sq4_disk_bytes as f64 / (1024.0 * 1024.0),
    );
}

fn run_isolated_persisted(
    dir: &PathBuf,
    n: usize,
    dim: usize,
    metric: Metric,
    codec: QuantCodec,
    n_queries: usize,
) {
    let t_open = Instant::now();
    let mstore = MmapVecStore::open(dir).unwrap();
    let mcol = mstore.collection("emb").unwrap();
    let open_ms = t_open.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(mcol.len(), n);
    assert!(mcol.is_vec_mapped());

    let mode = match codec {
        QuantCodec::Bq1 => QuantBuildMode::Bq1Only,
        QuantCodec::Sq8 => QuantBuildMode::Sq8Only,
        QuantCodec::Sq4 => QuantBuildMode::Sq4Only,
    };
    let load = mcol
        .load_persisted_ann(mode)
        .unwrap()
        .expect("persisted .rulq sidecar must exist; run persist-1m first");
    assert!(load.loaded_from_disk && load.is_mapped);

    let (policy, rerank_k) = match codec {
        QuantCodec::Bq1 => (
            AnnPolicy::fast_95()
                .force(SearchBackend::QuantizedScan {
                    codec: QuantCodec::Bq1,
                })
                .with_rerank(200),
            200,
        ),
        QuantCodec::Sq8 => (
            AnnPolicy::high_99()
                .force(SearchBackend::QuantizedScan {
                    codec: QuantCodec::Sq8,
                })
                .with_rerank(32),
            32,
        ),
        QuantCodec::Sq4 => (
            AnnPolicy::fast_95()
                .force(SearchBackend::QuantizedScan {
                    codec: QuantCodec::Sq4,
                })
                .with_rerank(64),
            64,
        ),
    };

    let queries: Vec<Vec<f32>> = (0..n_queries + 2)
        .map(|i| splitmix_vector(0x9999_0000u64.wrapping_add(i as u64), dim))
        .collect();

    // 2 warmup queries
    for q in &queries[..2] {
        let _ = mcol.search_with_policy(q, 10, policy, None).unwrap();
    }

    let mut lats_us = Vec::with_capacity(n_queries);
    let mut bit_exact_ok = 0usize;
    let mut total_hits = 0usize;
    for q in &queries[2..] {
        let t0 = Instant::now();
        let out = mcol.search_with_policy(q, 10, policy, None).unwrap();
        lats_us.push(t0.elapsed().as_secs_f64() * 1e6);
        assert_eq!(out.plan.backend, SearchBackend::QuantizedScan { codec });
        for h in &out.hits {
            let src = splitmix_vector(0x5EED_0001u64.wrapping_add(h.id - 1), dim);
            let want = exact_distance_f64(metric, &src, q);
            if h.distance.to_bits() == want.to_bits() {
                bit_exact_ok += 1;
            }
            total_hits += 1;
        }
    }
    lats_us.sort_by(|a, b| a.total_cmp(b));
    let p50_ms = percentile_us(&lats_us, 0.50) / 1000.0;
    let p95_ms = percentile_us(&lats_us, 0.95) / 1000.0;
    let p99_ms = percentile_us(&lats_us, 0.99) / 1000.0;
    let med_qps = 1000.0 / p50_ms;

    println!(
        "isolated_persisted codec={:?} metric={:?} n={} dim={} rerank_k={} open_ms={:.3} load_ms={:.3} sidecar_heap_bytes={} mapped={} p50_ms={:.2} p95_ms={:.2} p99_ms={:.2} p50_qps={:.2} rerank_dist_bit_exact={}/{}",
        codec,
        metric,
        n,
        dim,
        rerank_k,
        open_ms,
        load.load_ms,
        load.heap_bytes,
        load.is_mapped,
        p50_ms,
        p95_ms,
        p99_ms,
        med_qps,
        bit_exact_ok,
        total_hits,
    );
    assert_eq!(
        bit_exact_ok, total_hits,
        "every returned hit must be bit-exact f64"
    );
}

fn run_hot_window_bench() {
    println!(
        "=== HOT-WINDOW TRADING ANALOG SEARCH (1,000 queries, clustered 64 regimes, σ=0.25) ==="
    );
    for &n in &[16_384usize, 65_536usize] {
        let dim = 128usize;
        for metric in [Metric::L2Squared, Metric::Cosine] {
            let (col, queries) = gen_clustered_regimes(n, dim, 64, 0.25, 0x7ADA_0001 ^ (n as u64));
            let sq8 = Sq8Index::build(&col, metric).unwrap();
            let k = 10usize;
            let rerank_k = 32usize;

            // Warmup exact scan so comparison is apples-to-apples with warmed SQ8 paths
            for q in &queries[..5] {
                let _ = nearest_k(
                    &col,
                    &NearestK {
                        vector_col: 0,
                        query: q.clone(),
                        k,
                        metric,
                        filter: None,
                    },
                )
                .unwrap();
            }
            // Ground-truth exact over first 100 queries (recall@10 quality gate) + exact latency over 200 queries
            let mut exact_truth: Vec<HashSet<u32>> = Vec::with_capacity(100);
            let mut exact_lats = Vec::with_capacity(200);
            for (qi, q) in queries.iter().take(200).enumerate() {
                let req = NearestK {
                    vector_col: 0,
                    query: q.clone(),
                    k,
                    metric,
                    filter: None,
                };
                let t0 = Instant::now();
                let res = nearest_k(&col, &req).unwrap();
                exact_lats.push(t0.elapsed().as_secs_f64() * 1e6);
                if qi < 100 {
                    exact_truth.push(res.into_iter().map(|nb| nb.row).collect());
                }
            }
            exact_lats.sort_by(|a, b| a.total_cmp(b));

            // Standard SQ8 (alloc + thread dispatch) over 1,000 queries
            let mut std_lats = Vec::with_capacity(1_000);
            for q in &queries[..20] {
                let _ = sq8
                    .search_filtered(&col, q, k, metric, rerank_k, None, RowFilter::All)
                    .unwrap();
            }
            for q in &queries {
                let t0 = Instant::now();
                let _ = sq8
                    .search_filtered(&col, q, k, metric, rerank_k, None, RowFilter::All)
                    .unwrap();
                std_lats.push(t0.elapsed().as_secs_f64() * 1e6);
            }
            std_lats.sort_by(|a, b| a.total_cmp(b));

            // Zero-Alloc Single-Thread Hot-Path SQ8 over 1,000 queries
            let mut scratch = QuantScratch::with_capacity(dim, rerank_k);
            let mut out: Vec<Neighbor> = Vec::with_capacity(k);
            let cap_before = scratch.capacity_bytes();
            let out_cap_before = out.capacity();
            for q in &queries[..20] {
                sq8.search_hot_with_scratch(
                    &col,
                    q,
                    k,
                    metric,
                    rerank_k,
                    RowFilter::All,
                    &mut scratch,
                    &mut out,
                )
                .unwrap();
            }

            let mut hot_lats = Vec::with_capacity(1_000);
            let mut recall_hits = 0usize;
            let mut exact_dist_ok = 0usize;
            let mut exact_dist_tot = 0usize;
            for (qi, q) in queries.iter().enumerate() {
                let t0 = Instant::now();
                sq8.search_hot_with_scratch(
                    &col,
                    q,
                    k,
                    metric,
                    rerank_k,
                    RowFilter::All,
                    &mut scratch,
                    &mut out,
                )
                .unwrap();
                hot_lats.push(t0.elapsed().as_secs_f64() * 1e6);
                if qi < 100 {
                    for nb in &out {
                        if exact_truth[qi].contains(&nb.row) {
                            recall_hits += 1;
                        }
                        let d = exact_distance_f64(metric, col.row(nb.row as usize), q);
                        if nb.distance.to_bits() == d.to_bits() {
                            exact_dist_ok += 1;
                        }
                        exact_dist_tot += 1;
                    }
                }
            }
            hot_lats.sort_by(|a, b| a.total_cmp(b));
            let alloc_growth = (scratch.capacity_bytes() - cap_before)
                + (out.capacity() - out_cap_before) * std::mem::size_of::<Neighbor>();
            assert_eq!(alloc_growth, 0, "hot search must have 0 capacity growth");
            assert_eq!(exact_dist_ok, exact_dist_tot);

            let recall = recall_hits as f64 / (100.0 * k as f64);
            println!(
                "n={n:5} dim={dim} metric={metric:?}: exact p50={:.1}µs p99={:.1}µs | std_sq8 p50={:.1}µs p99={:.1}µs p99.9={:.1}µs | hot_sq8 p50={:.1}µs p95={:.1}µs p99={:.1}µs p99.9={:.1}µs ({:.0} p50_qps) | recall@10={:.4} rerank_dist_bit_exact={}/{} scratch_cap_growth={}B",
                percentile_us(&exact_lats, 0.50),
                percentile_us(&exact_lats, 0.99),
                percentile_us(&std_lats, 0.50),
                percentile_us(&std_lats, 0.99),
                percentile_us(&std_lats, 0.999),
                percentile_us(&hot_lats, 0.50),
                percentile_us(&hot_lats, 0.95),
                percentile_us(&hot_lats, 0.99),
                percentile_us(&hot_lats, 0.999),
                1e6 / percentile_us(&hot_lats, 0.50),
                recall,
                exact_dist_ok,
                exact_dist_tot,
                alloc_growth,
            );
        }
    }
}

fn run_asof_bench(n_trades: usize, n_quotes: usize, n_sym: usize, tol_ns: i64) {
    println!(
        "=== POINT-IN-TIME ASOF JOIN + FIXED-POINT TCA (trades={n_trades}, quotes={n_quotes}, symbols={n_sym}, tol={tol_ns}ns) ==="
    );
    // Deterministic LCG matching the standalone C99 oracle generator byte-for-byte!
    let mut state = 0x51A7_1234_9876_CAFEu64;
    let mut next_u64 = || -> u64 {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        state
    };

    let mut r_sym = Vec::with_capacity(n_quotes);
    let mut r_ts = Vec::with_capacity(n_quotes);
    let mut q_bid = Vec::with_capacity(n_quotes);
    let mut q_ask = Vec::with_capacity(n_quotes);
    let mut qt = 1_700_000_000_000_000_000i64;
    for _ in 0..n_quotes {
        qt += (next_u64() % 1_000) as i64; // 0..999 ns steps (frequent exact ties)
        r_sym.push((next_u64() % n_sym as u64) as u32);
        r_ts.push(qt);
        let bid = 100_000 + (next_u64() % 500) as i64;
        q_bid.push(bid);
        q_ask.push(bid + 2 + (next_u64() % 3) as i64);
    }

    let mut l_sym = Vec::with_capacity(n_trades);
    let mut l_ts = Vec::with_capacity(n_trades);
    let mut t_px = Vec::with_capacity(n_trades);
    let mut t_qty = Vec::with_capacity(n_trades);
    let mut t_side = Vec::with_capacity(n_trades);
    let mut lt = 1_700_000_000_000_000_000i64 - 500;
    for _ in 0..n_trades {
        lt += (next_u64() % 5_000) as i64;
        l_sym.push((next_u64() % n_sym as u64) as u32);
        l_ts.push(lt);
        t_px.push(100_250 + (next_u64() % 20) as i64 - 10);
        t_qty.push(10 + (next_u64() % 90) as i64);
        t_side.push(if next_u64() & 1 == 0 { 1 } else { -1 });
    }

    let mut scratch = AsofScratch::with_symbols(n_sym);
    let cap_before = scratch.capacity();
    let mut out = vec![0u32; n_trades];

    // Warmup
    asof_join_backward_interleaved(
        &l_sym,
        &l_ts,
        &r_sym,
        &r_ts,
        n_sym,
        Some(tol_ns),
        &mut scratch,
        &mut out,
    )
    .unwrap();

    // 11 timed runs
    let mut lats_ms = Vec::with_capacity(11);
    for _ in 0..11 {
        let t0 = Instant::now();
        asof_join_backward_interleaved(
            &l_sym,
            &l_ts,
            &r_sym,
            &r_ts,
            n_sym,
            Some(tol_ns),
            &mut scratch,
            &mut out,
        )
        .unwrap();
        lats_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    lats_ms.sort_by(|a, b| a.total_cmp(b));
    let p50_ms = percentile_us(&lats_ms, 0.50);
    let p95_ms = percentile_us(&lats_ms, 0.95);
    let p99_ms = percentile_us(&lats_ms, 0.99);
    let total_rows = (n_trades + n_quotes) as f64;
    let mrows_per_s = total_rows / (p50_ms * 1000.0);

    // Exhaustive zero-lookahead + tolerance audit on ALL 1,000,000 matches
    let mut lookahead_violations = 0usize;
    let mut sym_violations = 0usize;
    let mut tol_violations = 0usize;
    for i in 0..n_trades {
        let m = out[i];
        if m != ASOF_NO_MATCH {
            let mi = m as usize;
            if r_ts[mi] > l_ts[i] {
                lookahead_violations += 1;
            }
            if r_sym[mi] != l_sym[i] {
                sym_violations += 1;
            }
            if (i128::from(l_ts[i]) - i128::from(r_ts[mi])) > i128::from(tol_ns) {
                tol_violations += 1;
            }
        }
    }
    assert_eq!(lookahead_violations, 0);
    assert_eq!(sym_violations, 0);
    assert_eq!(tol_violations, 0);
    assert_eq!(scratch.capacity(), cap_before);

    let t_tca = Instant::now();
    let tca = tca_half_tick_slippage(&out, &t_px, &t_qty, &t_side, &q_bid, &q_ask).unwrap();
    let tca_ms = t_tca.elapsed().as_secs_f64() * 1000.0;
    let digest = fnv1a_u32_slice(&out);

    // Also benchmark partitioned `(sym, ts)` sorted kernel on exact same dataset!
    let mut r_ord: Vec<usize> = (0..n_quotes).collect();
    r_ord.sort_by_key(|&j| (r_sym[j], r_ts[j], j));
    let r_sym_p: Vec<u64> = r_ord.iter().map(|&j| u64::from(r_sym[j])).collect();
    let r_ts_p: Vec<i64> = r_ord.iter().map(|&j| r_ts[j]).collect();

    let mut l_ord: Vec<usize> = (0..n_trades).collect();
    l_ord.sort_by_key(|&i| (l_sym[i], l_ts[i], i));
    let l_sym_p: Vec<u64> = l_ord.iter().map(|&i| u64::from(l_sym[i])).collect();
    let l_ts_p: Vec<i64> = l_ord.iter().map(|&i| l_ts[i]).collect();
    let mut out_p = vec![0u32; n_trades];

    // Warmup partitioned kernel to match interleaved warmup
    asof_join_backward_by_key_sorted(
        &l_sym_p,
        &l_ts_p,
        &r_sym_p,
        &r_ts_p,
        Some(tol_ns),
        &mut out_p,
    )
    .unwrap();

    let mut part_lats_ms = Vec::with_capacity(11);
    for _ in 0..11 {
        let t0 = Instant::now();
        asof_join_backward_by_key_sorted(
            &l_sym_p,
            &l_ts_p,
            &r_sym_p,
            &r_ts_p,
            Some(tol_ns),
            &mut out_p,
        )
        .unwrap();
        part_lats_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    part_lats_ms.sort_by(|a, b| a.total_cmp(b));
    let mut part_mismatches = 0usize;
    for (pos, &orig_l) in l_ord.iter().enumerate() {
        let a = out[orig_l];
        let b = out_p[pos];
        if a == ASOF_NO_MATCH {
            if b != ASOF_NO_MATCH {
                part_mismatches += 1;
            }
        } else if b == ASOF_NO_MATCH || r_ord[b as usize] != a as usize {
            part_mismatches += 1;
        }
    }
    assert_eq!(
        part_mismatches, 0,
        "interleaved and partitioned ASOF must agree 100%"
    );

    println!(
        "asof_interleaved p50={:.2}ms p95={:.2}ms p99={:.2}ms combined_throughput={:.1} M rows/s | tca_ms={:.2} | matched={} unmatched={} lookahead_violations=0 slip_sum={} notional={} fnv1a={:#018x}",
        p50_ms,
        p95_ms,
        p99_ms,
        mrows_per_s,
        tca_ms,
        tca.matched,
        tca.unmatched,
        tca.signed_half_tick_slippage_sum,
        tca.total_notional_ticks,
        digest,
    );
    let part_p50 = percentile_us(&part_lats_ms, 0.50);
    println!(
        "asof_by_key_sorted p50={:.2}ms p99={:.2}ms combined_throughput={:.1} M rows/s | parity_vs_interleaved=100.00% (0/{} mismatches)",
        part_p50,
        percentile_us(&part_lats_ms, 0.99),
        total_rows / (part_p50 * 1000.0),
        n_trades,
    );
}

fn fnv1a_i128_update(mut h: u64, v: i128) -> u64 {
    for b in v.to_le_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

fn run_ohlcv_and_ring_bench(n_ticks: usize, bar_width_ns: i64, window_ns: i64) {
    println!(
        "=== OHLCV BARS + ROLLING VWAP + SLIDING RING FRAMES (ticks={n_ticks}, bar={bar_width_ns}ns, window={window_ns}ns) ==="
    );
    // Deterministic LCG matching standalone C99 oracle byte-for-byte
    let mut state = 0x0F1C_5678_1234_BEEFu64;
    let mut next_u64 = || -> u64 {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        state
    };

    let mut ts = Vec::with_capacity(n_ticks);
    let mut px = Vec::with_capacity(n_ticks);
    let mut qty = Vec::with_capacity(n_ticks);
    let mut side = Vec::with_capacity(n_ticks);
    let mut t = 1_700_000_000_000_000_000i64;
    for _ in 0..n_ticks {
        t += (next_u64() % 2_000) as i64; // 0..1999 ns (frequent exact ties)
        ts.push(t);
        px.push(100_000 + (next_u64() % 1_000) as i64 - 500);
        qty.push(1 + (next_u64() % 200) as i64);
        side.push(if (next_u64() >> 32) & 1 == 0 { 1 } else { -1 });
    }

    // 1. Fixed-point OHLCV bars (11 timed runs after warmup)
    let mut bars: Vec<OhlcvBar> = Vec::with_capacity(4_096);
    aggregate_ohlcv_bars_into(&ts, &px, &qty, &side, bar_width_ns, &mut bars).unwrap();
    let cap_bars = bars.capacity();
    let mut bar_lats_ms = Vec::with_capacity(11);
    for _ in 0..11 {
        let t0 = Instant::now();
        aggregate_ohlcv_bars_into(&ts, &px, &qty, &side, bar_width_ns, &mut bars).unwrap();
        bar_lats_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    bar_lats_ms.sort_by(|a, b| a.total_cmp(b));
    assert_eq!(bars.capacity(), cap_bars, "0 alloc bar aggregation");

    let mut bars_fnv = 0xcbf2_9ce4_8422_2325u64;
    let mut total_bar_vol = 0i128;
    let mut total_bar_vn = 0i128;
    for b in &bars {
        bars_fnv = fnv1a_i128_update(bars_fnv, i128::from(b.bucket_start_ns));
        bars_fnv = fnv1a_i128_update(bars_fnv, i128::from(b.open_ticks));
        bars_fnv = fnv1a_i128_update(bars_fnv, i128::from(b.high_ticks));
        bars_fnv = fnv1a_i128_update(bars_fnv, i128::from(b.low_ticks));
        bars_fnv = fnv1a_i128_update(bars_fnv, i128::from(b.close_ticks));
        bars_fnv = fnv1a_i128_update(bars_fnv, b.volume);
        bars_fnv = fnv1a_i128_update(bars_fnv, b.vwap_num);
        bars_fnv = fnv1a_i128_update(bars_fnv, b.order_flow_imbalance());
        total_bar_vol += b.volume;
        total_bar_vn += b.vwap_num;
    }

    // 2. Drift-free rolling time-window VWAP + OFI (11 timed runs after warmup)
    let mut out_vn = vec![0i128; n_ticks];
    let mut out_vol = vec![0i128; n_ticks];
    let mut out_ofi = vec![0i128; n_ticks];
    rolling_vwap_fixed_window(
        &ts,
        &px,
        &qty,
        &side,
        window_ns,
        &mut out_vn,
        &mut out_vol,
        &mut out_ofi,
    )
    .unwrap();
    let mut roll_lats_ms = Vec::with_capacity(11);
    for _ in 0..11 {
        let t0 = Instant::now();
        rolling_vwap_fixed_window(
            &ts,
            &px,
            &qty,
            &side,
            window_ns,
            &mut out_vn,
            &mut out_vol,
            &mut out_ofi,
        )
        .unwrap();
        roll_lats_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    roll_lats_ms.sort_by(|a, b| a.total_cmp(b));
    let mut roll_fnv = 0xcbf2_9ce4_8422_2325u64;
    for i in 0..n_ticks {
        roll_fnv = fnv1a_i128_update(roll_fnv, out_vn[i]);
        roll_fnv = fnv1a_i128_update(roll_fnv, out_vol[i]);
        roll_fnv = fnv1a_i128_update(roll_fnv, out_ofi[i]);
    }

    // 3. TickRingFrame live push throughput (1M ticks into cap=4096 ring, 0 alloc, 0 drift)
    let mut tick_ring = TickRingFrame::new(4_096).unwrap();
    let ring_cap0 = tick_ring.capacity_bytes();
    let t_ring = Instant::now();
    for i in 0..n_ticks {
        tick_ring.push(ts[i], px[i], qty[i], side[i]).unwrap();
    }
    let ring_ms = t_ring.elapsed().as_secs_f64() * 1000.0;
    let (rv, rb, rs, rvn) = tick_ring.recompute_exact();
    assert_eq!(tick_ring.volume(), rv);
    assert_eq!(tick_ring.buy_volume(), rb);
    assert_eq!(tick_ring.sell_volume(), rs);
    assert_eq!(tick_ring.vwap_num(), rvn);
    assert_eq!(tick_ring.capacity_bytes(), ring_cap0);

    // 4. VectorRingFrame zero-alloc exact top-10 lookup (cap=1024, dim=128, 1,000 queries)
    let vdim = 128usize;
    let vcap = 1_024usize;
    let mut vring = VectorRingFrame::new(vcap, vdim).unwrap();
    let vcap0 = vring.capacity_bytes();
    for i in 0..(vcap * 2) {
        let v = splitmix_vector(0x7171_0000u64.wrapping_add(i as u64), vdim);
        vring
            .push((i + 1) as u64, 1_000_000 + (i as i64) * 100, &v)
            .unwrap();
    }
    let vqueries: Vec<Vec<f32>> = (0..1_000)
        .map(|q| splitmix_vector(0x8282_0000u64.wrapping_add(q), vdim))
        .collect();
    let mut vout: Vec<RingNeighbor> = Vec::with_capacity(10);
    let vout_cap0 = vout.capacity();
    for q in &vqueries[..20] {
        vring.nearest_k_exact_into(q, 10, false, &mut vout).unwrap();
    }
    let mut vlats_us = Vec::with_capacity(1_000);
    let mut vring_exact_ok = 0usize;
    let mut vring_exact_tot = 0usize;
    for (qi, q) in vqueries.iter().enumerate() {
        let t0 = Instant::now();
        vring.nearest_k_exact_into(q, 10, false, &mut vout).unwrap();
        vlats_us.push(t0.elapsed().as_secs_f64() * 1e6);
        if qi < 20 {
            for nb in &vout {
                let src = splitmix_vector(0x7171_0000u64.wrapping_add(nb.id - 1), vdim);
                let want = exact_distance_f64(Metric::L2Squared, &src, q);
                if nb.distance.to_bits() == want.to_bits() {
                    vring_exact_ok += 1;
                }
                vring_exact_tot += 1;
            }
        }
    }
    assert_eq!(vring_exact_ok, vring_exact_tot);
    vlats_us.sort_by(|a, b| a.total_cmp(b));
    assert_eq!(vring.capacity_bytes(), vcap0);
    assert_eq!(vout.capacity(), vout_cap0);

    let bar_p50 = percentile_us(&bar_lats_ms, 0.50);
    let roll_p50 = percentile_us(&roll_lats_ms, 0.50);
    println!(
        "ohlcv_bars bars={} p50={:.2}ms p99={:.2}ms throughput={:.1} M ticks/s | total_vol={} total_vn={} fnv1a={:#018x}",
        bars.len(),
        bar_p50,
        percentile_us(&bar_lats_ms, 0.99),
        n_ticks as f64 / (bar_p50 * 1000.0),
        total_bar_vol,
        total_bar_vn,
        bars_fnv,
    );
    println!(
        "rolling_vwap p50={:.2}ms p99={:.2}ms throughput={:.1} M ticks/s | last_vol={} last_vn={} last_ofi={} fnv1a={:#018x}",
        roll_p50,
        percentile_us(&roll_lats_ms, 0.99),
        n_ticks as f64 / (roll_p50 * 1000.0),
        out_vol[n_ticks - 1],
        out_vn[n_ticks - 1],
        out_ofi[n_ticks - 1],
        roll_fnv,
    );
    println!(
        "tick_ring cap=4096 pushes={} wall={:.2}ms throughput={:.1} M pushes/s | vol={} vn={} ofi={} drift=0 cap_growth=0B",
        n_ticks,
        ring_ms,
        n_ticks as f64 / (ring_ms * 1000.0),
        tick_ring.volume(),
        tick_ring.vwap_num(),
        tick_ring.order_flow_imbalance(),
    );
    println!(
        "vector_ring cap={} dim={} exact_l2 p50={:.1}µs p95={:.1}µs p99={:.1}µs p99.9={:.1}µs ({:.0} p50_qps) | cap_growth=0B",
        vcap,
        vdim,
        percentile_us(&vlats_us, 0.50),
        percentile_us(&vlats_us, 0.95),
        percentile_us(&vlats_us, 0.99),
        percentile_us(&vlats_us, 0.999),
        1e6 / percentile_us(&vlats_us, 0.50),
    );
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mode = args.get(1).map(String::as_str).unwrap_or("hot-window");
    match mode {
        "persist-1m" => {
            let dir = PathBuf::from(args.get(2).expect("dir"));
            let n: usize = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(1_000_000);
            let dim: usize = args.get(4).and_then(|s| s.parse().ok()).unwrap_or(768);
            let metric = parse_metric(args.get(5).map(String::as_str).unwrap_or("l2"));
            let qmode = match args.get(6).map(String::as_str).unwrap_or("both") {
                "sq8" => QuantBuildMode::Sq8Only,
                "sq4" => QuantBuildMode::Sq4Only,
                _ => QuantBuildMode::Sq4AndSq8,
            };
            build_and_persist_1m(&dir, n, dim, metric, qmode);
        }
        "isolated-persisted-sq8" => {
            let dir = PathBuf::from(args.get(2).expect("dir"));
            let n: usize = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(1_000_000);
            let dim: usize = args.get(4).and_then(|s| s.parse().ok()).unwrap_or(768);
            let metric = parse_metric(args.get(5).map(String::as_str).unwrap_or("l2"));
            let nq: usize = args.get(6).and_then(|s| s.parse().ok()).unwrap_or(16);
            run_isolated_persisted(&dir, n, dim, metric, QuantCodec::Sq8, nq);
        }
        "isolated-persisted-sq4" => {
            let dir = PathBuf::from(args.get(2).expect("dir"));
            let n: usize = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(1_000_000);
            let dim: usize = args.get(4).and_then(|s| s.parse().ok()).unwrap_or(768);
            let metric = parse_metric(args.get(5).map(String::as_str).unwrap_or("l2"));
            let nq: usize = args.get(6).and_then(|s| s.parse().ok()).unwrap_or(16);
            run_isolated_persisted(&dir, n, dim, metric, QuantCodec::Sq4, nq);
        }
        "hot-window" => run_hot_window_bench(),
        "asof-bench" => {
            let nt: usize = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(1_000_000);
            let nq: usize = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(5_000_000);
            let ns: usize = args.get(4).and_then(|s| s.parse().ok()).unwrap_or(512);
            let tol: i64 = args.get(5).and_then(|s| s.parse().ok()).unwrap_or(1_000_000);
            run_asof_bench(nt, nq, ns, tol);
        }
        "ohlcv-ring-bench" => {
            let nt: usize = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(1_000_000);
            let bw: i64 = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(1_000_000);
            let win: i64 = args.get(4).and_then(|s| s.parse().ok()).unwrap_or(5_000_000);
            run_ohlcv_and_ring_bench(nt, bw, win);
        }
        other => panic!(
            "unknown mode {other:?} (use persist-1m | isolated-persisted-sq8 | isolated-persisted-sq4 | hot-window | asof-bench | ohlcv-ring-bench)"
        ),
    }
}
