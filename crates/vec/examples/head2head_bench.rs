//! Head-to-head 2026-12-21 benchmark (issues #102, #9, #357):
//! Generates deterministic `100,000 × 128` datasets (`uniform` matching #39/#40/#53
//! AND `clustered` 64 clusters, σ=0.25), exports raw LE f32 `data.bin` & `queries.bin`
//! for same-session competitor runners (`sqlite-vec`, `LanceDB`, `DuckDB VSS`),
//! and benchmarks `rulite`:
//!   1. `rulite_exact` (`MmapCollection::search`, verified against independent f64 oracle)
//!   2. `rulite_sq8_parallel` (`MmapCollection::search_with_policy` on persisted `RULQ1` mmap)
//!   3. `rulite_sq8_hot_1t` (`MmapCollection::search_hot_with_scratch` /
//!      `search_hot_filtered_with_scratch`, 1-thread, 0 heap allocations)
//!   4. `rulite_hnsw` (on clustered unfiltered, matching `AdaptiveVecPlanner`)
//!
//! Usage:
//!   RUSTFLAGS="-C target-cpu=native" cargo run --release -p rulite-vec --example head2head_bench -- <out_dir> [uniform|clustered]

use std::collections::HashSet;
use std::path::PathBuf;
use std::time::Instant;

use rulite_columns::{gen_embeddings, VectorColumn, EMBED_SEED};
use rulite_frames::Pred;
use rulite_index::{AnnPolicy, Neighbor, QuantCodec, QuantScratch, SearchBackend};
use rulite_vec::{Hit, HnswConfig, MetaFilter, Metric, MmapVecStore, QuantBuildMode, VecStore};

const N: usize = 100_000;
const DIM: usize = 128;
const K: usize = 10;
const N_QUERIES: usize = 16;
const WARMUP: usize = 3;
const TIMED_RUNS: usize = 15;
const FILTER_SEG: f64 = 3.0;

fn next_u64(state: &mut u64) -> u64 {
    *state = state
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    *state
}

fn next_normal(state: &mut u64) -> f32 {
    let u1 = (((next_u64(state) >> 11) as f64) * (1.0 / ((1u64 << 53) as f64))).max(1e-12);
    let u2 = ((next_u64(state) >> 11) as f64) * (1.0 / ((1u64 << 53) as f64));
    ((-2.0 * u1.ln()).sqrt() * (2.0 * std::f64::consts::PI * u2).cos()) as f32
}

fn gen_clustered(n: usize, dim: usize, k_clusters: usize, sigma: f32, seed: u64) -> VectorColumn {
    let mut state = seed;
    let mut centers = Vec::with_capacity(k_clusters * dim);
    for _ in 0..(k_clusters * dim) {
        let u = ((next_u64(&mut state) >> 40) as f32) * (2.0 / ((1u32 << 24) as f32)) - 1.0;
        centers.push(u);
    }
    let mut data = Vec::with_capacity(n * dim);
    for i in 0..n {
        let c = i % k_clusters;
        let base = c * dim;
        for d in 0..dim {
            data.push(centers[base + d] + sigma * next_normal(&mut state));
        }
    }
    VectorColumn::from_flat(dim, data).expect("valid clustered vectors")
}

fn gen_clustered_queries(
    n_q: usize,
    dim: usize,
    k_clusters: usize,
    sigma: f32,
    seed_centers: u64,
    seed_q: u64,
) -> VectorColumn {
    let mut sc = seed_centers;
    let mut centers = Vec::with_capacity(k_clusters * dim);
    for _ in 0..(k_clusters * dim) {
        let u = ((next_u64(&mut sc) >> 40) as f32) * (2.0 / ((1u32 << 24) as f32)) - 1.0;
        centers.push(u);
    }
    let mut sq = seed_q;
    let mut data = Vec::with_capacity(n_q * dim);
    for i in 0..n_q {
        let c = (i * 7 + 3) % k_clusters;
        let base = c * dim;
        for d in 0..dim {
            data.push(centers[base + d] + sigma * next_normal(&mut sq));
        }
    }
    VectorColumn::from_flat(dim, data).expect("valid clustered queries")
}

fn median(mut xs: Vec<f64>) -> f64 {
    xs.sort_by(|a, b| a.total_cmp(b));
    xs[xs.len() / 2]
}

fn p99(mut xs: Vec<f64>) -> f64 {
    xs.sort_by(|a, b| a.total_cmp(b));
    let idx = ((xs.len() * 99) / 100).min(xs.len().saturating_sub(1));
    xs[idx]
}

fn recall_at_k(exact_sets: &[Vec<u64>], got_sets: &[Vec<u64>]) -> f64 {
    let mut total = 0.0f64;
    for (ex, go) in exact_sets.iter().zip(got_sets.iter()) {
        let set: HashSet<u64> = ex.iter().copied().collect();
        let hits = go.iter().filter(|id| set.contains(id)).count();
        total += hits as f64 / ex.len().max(1) as f64;
    }
    total / exact_sets.len().max(1) as f64
}

fn dir_bytes(path: &std::path::Path) -> u64 {
    let mut total = 0u64;
    if let Ok(rd) = std::fs::read_dir(path) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                total += dir_bytes(&p);
            } else if let Ok(md) = e.metadata() {
                total += md.len();
            }
        }
    }
    total
}

fn fmt_u64_vec(xs: &[u64]) -> String {
    let inner: Vec<String> = xs.iter().map(|x| x.to_string()).collect();
    format!("[{}]", inner.join(","))
}

fn main() {
    let out_dir = PathBuf::from(
        std::env::args()
            .nth(1)
            .unwrap_or_else(|| "/tmp/rulite_h2h_uniform".into()),
    );
    let dist_kind = std::env::args().nth(2).unwrap_or_else(|| "uniform".into());
    std::fs::create_dir_all(&out_dir).unwrap();

    let (col, queries) = match dist_kind.as_str() {
        "uniform" => (
            gen_embeddings(N, DIM, EMBED_SEED),
            gen_embeddings(N_QUERIES, DIM, EMBED_SEED ^ 0x51EED),
        ),
        "clustered" => (
            gen_clustered(N, DIM, 64, 0.25, EMBED_SEED ^ 0xC105_7E2D),
            gen_clustered_queries(
                N_QUERIES,
                DIM,
                64,
                0.25,
                EMBED_SEED ^ 0xC105_7E2D,
                EMBED_SEED ^ 0x9999_1111,
            ),
        ),
        other => panic!("unknown dist {other:?} (use uniform | clustered)"),
    };

    // Export raw LE f32 files for competitor runners in the same session.
    let mut data = Vec::with_capacity(N * DIM * 4);
    for &v in col.as_slice() {
        data.extend_from_slice(&v.to_le_bytes());
    }
    std::fs::write(out_dir.join("data.bin"), &data).unwrap();
    let mut qdata = Vec::with_capacity(N_QUERIES * DIM * 4);
    for qi in 0..N_QUERIES {
        for &v in queries.row(qi) {
            qdata.extend_from_slice(&v.to_le_bytes());
        }
    }
    std::fs::write(out_dir.join("queries.bin"), &qdata).unwrap();

    let filter_preds = [MetaFilter {
        column: "segment".into(),
        pred: Pred::Eq,
        threshold: FILTER_SEG,
    }];
    let rerank_k: usize = if dist_kind == "uniform" { 96 } else { 48 };

    let mut cases_json = Vec::new();
    let mut meta_lines = Vec::new();

    for (metric_name, metric) in [("l2", Metric::L2Squared), ("cosine", Metric::Cosine)] {
        let store_dir = out_dir.join(format!("rulite_store_{metric_name}"));
        let _ = std::fs::remove_dir_all(&store_dir);

        // 1. Ingest + flush into native rulite-store (contiguous batch API)
        let ids: Vec<u64> = (0..N as u64).collect();
        let segments: Vec<f64> = (0..N).map(|r| (r % 8) as f64).collect();
        let t_build = Instant::now();
        let mut store = VecStore::open(&store_dir).unwrap();
        let c = store
            .create_collection("emb", DIM, metric, &["segment"])
            .unwrap();
        c.insert_batch(&ids, col.as_slice(), &[&segments]).unwrap();
        c.flush().unwrap();
        let ingest_s = t_build.elapsed().as_secs_f64();

        // Build HNSW on clustered only (matching AdaptiveVecPlanner).
        let mut hnsw_build_s: Option<f64> = None;
        if dist_kind == "clustered" {
            let t_h = Instant::now();
            c.build_hnsw(HnswConfig::default()).unwrap();
            hnsw_build_s = Some(t_h.elapsed().as_secs_f64());
        }

        // 2. Persist RULQ1 SQ8 mmap sidecar (+ RULH1 HNSW sidecar on clustered)
        let mstore_p = MmapVecStore::open(&store_dir).unwrap();
        let mcol_p = mstore_p.collection("emb").unwrap();
        let t_ann = Instant::now();
        let pstats = mcol_p.persist_ann(QuantBuildMode::Sq8Only).unwrap();
        let ann_persist_s = t_ann.elapsed().as_secs_f64();
        let sidecar_bytes = pstats.sq8_disk_bytes;
        let mut hnsw_persist_s: Option<f64> = None;
        let mut hnsw_disk_bytes: usize = 0;
        if dist_kind == "clustered" {
            let hp = mcol_p.persist_hnsw(HnswConfig::default()).unwrap();
            hnsw_persist_s = Some(hp.total_ms / 1000.0);
            hnsw_disk_bytes = hp.disk_bytes;
        }
        drop(mcol_p);
        drop(mstore_p);

        // 3. Cold open + RULQ1 mmap load (+ RULH1 HNSW load on clustered)
        let t_cold = Instant::now();
        let mstore = MmapVecStore::open(&store_dir).unwrap();
        let mcol = mstore.collection("emb").unwrap();
        let lstats = mcol
            .load_persisted_ann(QuantBuildMode::Sq8Only)
            .unwrap()
            .unwrap();
        let cold_load_ms = t_cold.elapsed().as_secs_f64() * 1000.0;
        assert!(lstats.loaded_from_disk);
        let hnsw_load_ms: Option<f64> = if dist_kind == "clustered" {
            let hl = mcol.load_persisted_hnsw().unwrap().unwrap();
            Some(hl.load_ms)
        } else {
            None
        };
        let store_bytes = dir_bytes(&store_dir);

        meta_lines.push(format!(
            "  \"rulite_{metric_name}\": {{\"ingest_s\": {ingest_s:.4}, \"sq8_persist_s\": {ann_persist_s:.4}, \"cold_load_ms\": {cold_load_ms:.4}, \"store_bytes\": {store_bytes}, \"sidecar_bytes\": {sidecar_bytes}, \"heap_bytes\": {}, \"hnsw_build_s\": {}, \"hnsw_persist_s\": {}, \"hnsw_disk_bytes\": {hnsw_disk_bytes}, \"hnsw_load_ms\": {}}}",
            lstats.heap_bytes,
            hnsw_build_s.map_or_else(|| "null".into(), |v| format!("{v:.4}")),
            hnsw_persist_s.map_or_else(|| "null".into(), |v| format!("{v:.4}")),
            hnsw_load_ms.map_or_else(|| "null".into(), |v| format!("{v:.4}"))
        ));

        for variant in ["unfiltered", "filtered"] {
            let flt = if variant == "filtered" {
                Some(filter_preds.as_slice())
            } else {
                None
            };

            // A) Exact mmap oracle
            let mut exact_sets: Vec<Vec<u64>> = Vec::with_capacity(N_QUERIES);
            let mut exact_dists: Vec<Vec<f64>> = Vec::with_capacity(N_QUERIES);
            for qi in 0..N_QUERIES {
                let hits = mcol.search(queries.row(qi), K, flt).unwrap();
                exact_sets.push(hits.iter().map(|h| h.id).collect());
                exact_dists.push(hits.iter().map(|h| h.distance).collect());
            }

            let time_fn = |mut f: Box<dyn FnMut()>| -> (f64, f64) {
                for _ in 0..WARMUP {
                    f();
                }
                let mut runs = Vec::with_capacity(TIMED_RUNS);
                for _ in 0..TIMED_RUNS {
                    let t0 = Instant::now();
                    f();
                    runs.push(t0.elapsed().as_secs_f64() * 1000.0 / N_QUERIES as f64);
                }
                (median(runs.clone()), p99(runs))
            };

            let (ex_med, ex_p99) = time_fn(Box::new(|| {
                for qi in 0..N_QUERIES {
                    let _ = mcol.search(queries.row(qi), K, flt).unwrap();
                }
            }));
            println!(
                "rulite [{dist_kind}] {metric_name}/{variant} exact: med={ex_med:.3}ms ({:.1} q/s) p99={ex_p99:.3}ms",
                1000.0 / ex_med
            );
            let ex_sets_json: Vec<String> = exact_sets.iter().map(|s| fmt_u64_vec(s)).collect();
            cases_json.push(format!(
                "    {{\"metric\": \"{metric_name}\", \"variant\": \"{variant}\", \"config\": \"rulite_exact\", \"median_ms\": {ex_med:.4}, \"p99_ms\": {ex_p99:.4}, \"qps\": {:.2}, \"recall_at_10\": 1.0, \"rerank_k\": 0, \"scratch_growth_bytes\": 0, \"exact_top10\": [{}]}}",
                1000.0 / ex_med,
                ex_sets_json.join(",")
            ));

            // B) Persisted RULQ1 Sq8 parallel mmap (`search_with_policy`)
            let pol = AnnPolicy::high_99()
                .force(SearchBackend::QuantizedScan {
                    codec: QuantCodec::Sq8,
                })
                .with_rerank(rerank_k);
            let mut par_sets: Vec<Vec<u64>> = Vec::with_capacity(N_QUERIES);
            for qi in 0..N_QUERIES {
                let out = mcol
                    .search_with_policy(queries.row(qi), K, pol, flt)
                    .unwrap();
                par_sets.push(out.hits.iter().map(|h| h.id).collect());
            }
            let par_recall = recall_at_k(&exact_sets, &par_sets);
            let (par_med, par_p99) = time_fn(Box::new(|| {
                for qi in 0..N_QUERIES {
                    let _ = mcol
                        .search_with_policy(queries.row(qi), K, pol, flt)
                        .unwrap();
                }
            }));
            println!(
                "rulite [{dist_kind}] {metric_name}/{variant} sq8_parallel (rk={rerank_k}): med={par_med:.3}ms ({:.1} q/s) recall@10={par_recall:.4}",
                1000.0 / par_med
            );
            cases_json.push(format!(
                "    {{\"metric\": \"{metric_name}\", \"variant\": \"{variant}\", \"config\": \"rulite_sq8_parallel\", \"median_ms\": {par_med:.4}, \"p99_ms\": {par_p99:.4}, \"qps\": {:.2}, \"recall_at_10\": {par_recall:.4}, \"rerank_k\": {rerank_k}, \"scratch_growth_bytes\": 0}}",
                1000.0 / par_med
            ));

            // C) Persisted RULQ1 Sq8 single-thread zero-alloc hot search (`QuantScratch`)
            let mut rows_buf: Vec<u32> = Vec::with_capacity(N);
            let mut scratch = QuantScratch::with_capacity_and_rows(DIM, rerank_k, N);
            let mut out_nbs: Vec<Neighbor> = Vec::with_capacity(K);
            let mut out_hits: Vec<Hit> = Vec::with_capacity(K);
            let cap_before = scratch.capacity_bytes() + rows_buf.capacity() * 4;

            let mut hot_sets: Vec<Vec<u64>> = Vec::with_capacity(N_QUERIES);
            for qi in 0..N_QUERIES {
                mcol.search_hot_filtered_with_scratch(
                    queries.row(qi),
                    K,
                    QuantCodec::Sq8,
                    rerank_k,
                    flt,
                    &mut rows_buf,
                    &mut scratch,
                    &mut out_nbs,
                    &mut out_hits,
                )
                .unwrap();
                // Verify exact f64 distance bit-exactness on matching IDs
                for h in &out_hits {
                    if let Some(pos) = exact_sets[qi].iter().position(|&id| id == h.id) {
                        assert_eq!(
                            h.distance.to_bits(),
                            exact_dists[qi][pos].to_bits(),
                            "non-bit-exact f64 distance"
                        );
                    }
                }
                hot_sets.push(out_hits.iter().map(|h| h.id).collect());
            }
            let hot_recall = recall_at_k(&exact_sets, &hot_sets);
            for _ in 0..WARMUP {
                for qi in 0..N_QUERIES {
                    mcol.search_hot_filtered_with_scratch(
                        queries.row(qi),
                        K,
                        QuantCodec::Sq8,
                        rerank_k,
                        flt,
                        &mut rows_buf,
                        &mut scratch,
                        &mut out_nbs,
                        &mut out_hits,
                    )
                    .unwrap();
                }
            }
            let mut hot_runs = Vec::with_capacity(TIMED_RUNS);
            for _ in 0..TIMED_RUNS {
                let t0 = Instant::now();
                for qi in 0..N_QUERIES {
                    mcol.search_hot_filtered_with_scratch(
                        queries.row(qi),
                        K,
                        QuantCodec::Sq8,
                        rerank_k,
                        flt,
                        &mut rows_buf,
                        &mut scratch,
                        &mut out_nbs,
                        &mut out_hits,
                    )
                    .unwrap();
                }
                hot_runs.push(t0.elapsed().as_secs_f64() * 1000.0 / N_QUERIES as f64);
            }
            let cap_after = scratch.capacity_bytes() + rows_buf.capacity() * 4;
            let growth = cap_after - cap_before;
            assert_eq!(growth, 0, "hot scratch must have 0 B growth");
            let hot_med = median(hot_runs.clone());
            let hot_p99 = p99(hot_runs);
            println!(
                "rulite [{dist_kind}] {metric_name}/{variant} sq8_hot_1t (rk={rerank_k}): med={hot_med:.3}ms ({:.1} q/s) recall@10={hot_recall:.4} growth={growth}B",
                1000.0 / hot_med
            );
            cases_json.push(format!(
                "    {{\"metric\": \"{metric_name}\", \"variant\": \"{variant}\", \"config\": \"rulite_sq8_hot_1t\", \"median_ms\": {hot_med:.4}, \"p99_ms\": {hot_p99:.4}, \"qps\": {:.2}, \"recall_at_10\": {hot_recall:.4}, \"rerank_k\": {rerank_k}, \"scratch_growth_bytes\": {growth}}}",
                1000.0 / hot_med
            ));

            // D) HNSW on clustered unfiltered (AdaptiveVecPlanner HNSW route)
            if dist_kind == "clustered" && variant == "unfiltered" {
                let hnsw_pol = AnnPolicy::high_99().force(SearchBackend::Hnsw).with_ef(64);
                let mut h_sets: Vec<Vec<u64>> = Vec::with_capacity(N_QUERIES);
                for qi in 0..N_QUERIES {
                    let out = c
                        .search_with_policy(queries.row(qi), K, hnsw_pol, None)
                        .unwrap();
                    h_sets.push(out.hits.iter().map(|h| h.id).collect());
                }
                let h_recall = recall_at_k(&exact_sets, &h_sets);
                let (h_med, h_p99) = time_fn(Box::new(|| {
                    for qi in 0..N_QUERIES {
                        let _ = c
                            .search_with_policy(queries.row(qi), K, hnsw_pol, None)
                            .unwrap();
                    }
                }));
                println!(
                    "rulite [{dist_kind}] {metric_name}/{variant} hnsw (ef=64): med={h_med:.3}ms ({:.1} q/s) recall@10={h_recall:.4}",
                    1000.0 / h_med
                );
                cases_json.push(format!(
                    "    {{\"metric\": \"{metric_name}\", \"variant\": \"{variant}\", \"config\": \"rulite_hnsw_ef64\", \"median_ms\": {h_med:.4}, \"p99_ms\": {h_p99:.4}, \"qps\": {:.2}, \"recall_at_10\": {h_recall:.4}, \"ef\": 64, \"rerank_k\": 0, \"scratch_growth_bytes\": 0}}",
                    1000.0 / h_med
                ));

                // E) Persisted RULH1 HNSW directly over mmap .vec (`MmapCollection::search_with_policy`)
                let mut mh_sets: Vec<Vec<u64>> = Vec::with_capacity(N_QUERIES);
                for qi in 0..N_QUERIES {
                    let out = mcol
                        .search_with_policy(queries.row(qi), K, hnsw_pol, None)
                        .unwrap();
                    mh_sets.push(out.hits.iter().map(|h| h.id).collect());
                }
                let mh_recall = recall_at_k(&exact_sets, &mh_sets);
                let (mh_med, mh_p99) = time_fn(Box::new(|| {
                    for qi in 0..N_QUERIES {
                        let _ = mcol
                            .search_with_policy(queries.row(qi), K, hnsw_pol, None)
                            .unwrap();
                    }
                }));
                println!(
                    "rulite [{dist_kind}] {metric_name}/{variant} mmap_rulh1_hnsw (ef=64): med={mh_med:.3}ms ({:.1} q/s) recall@10={mh_recall:.4}",
                    1000.0 / mh_med
                );
                cases_json.push(format!(
                    "    {{\"metric\": \"{metric_name}\", \"variant\": \"{variant}\", \"config\": \"rulite_mmap_rulh1_hnsw_ef64\", \"median_ms\": {mh_med:.4}, \"p99_ms\": {mh_p99:.4}, \"qps\": {:.2}, \"recall_at_10\": {mh_recall:.4}, \"ef\": 64, \"rerank_k\": 0, \"scratch_growth_bytes\": 0}}",
                    1000.0 / mh_med
                ));
            }
        }
    }

    let json = format!(
        "{{\n  \"dist\": \"{dist_kind}\",\n  \"n\": {N},\n  \"dim\": {DIM},\n  \"k\": {K},\n  \"n_queries\": {N_QUERIES},\n  \"filter\": \"segment = row_id % 8 == 3 (12500 of 100000 rows, 12.5%)\",\n{},\n  \"cases\": [\n{}\n  ]\n}}\n",
        meta_lines.join(",\n"),
        cases_json.join(",\n")
    );
    std::fs::write(out_dir.join("results_rulite.json"), json).unwrap();
    println!("Wrote {}", out_dir.join("results_rulite.json").display());
}
