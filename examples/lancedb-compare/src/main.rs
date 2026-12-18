//! Ecosystem example (issue #53): LanceDB vs rulite — embedded vector
//! search + metadata filter, one runnable comparison.
//!
//!   1. this binary generates the deterministic dataset
//!      (`rulite_columns::gen_embeddings`, fixed seed), writes it as
//!      raw little-endian f32 (`data.bin` + `queries.bin`), runs
//!      rulite's exact NearestK (L2 + cosine, unfiltered + filtered)
//!      AND an independent naive brute-force reference, asserts the
//!      two agree exactly, times rulite (median of 15 after warmup),
//!      and writes `results_rulite.json` — rulite is the oracle;
//!   2. `run_lancedb.py` loads the SAME `data.bin` into LanceDB with
//!      a metadata column, runs the same k=10 queries under two
//!      configurations (no index — LanceDB's flat, exact scan — and
//!      an IVF_PQ ANN index), applies the same metadata filter, times
//!      them the same way, and writes `results_lancedb.json`;
//!   3. `compare.py` cross-checks the filtered (and unfiltered)
//!      flat-search results of the LanceDB side against the exact
//!      side for equality, computes **recall@10 of the ANN side
//!      against the exact side**, and prints median timings for both.
//!      The honest headline is whatever the table shows; neither side
//!      is reworded into a win beyond it.
//!
//! Tie rule (exact side and reference): neighbours are ordered by
//! (distance ascending, row id ascending); distances are compared as
//! exact f64 values, never with an epsilon. Recall is set-based
//! (|ANN top-10 ∩ exact top-10| / 10 per query, averaged), so ANN
//! ordering differences inside the set do not distort it.
//!
//! Metadata / filter definition (identical on both sides): the
//! dataset generator provides no metadata column, so the metadata
//! field is derived deterministically from the row id —
//! `segment = row_id % 8` — and the filtered variant keeps exactly
//! the rows with `segment == 3` (12.5% of rows). rulite expresses it
//! as NearestK's filter-then-search row selection; LanceDB expresses
//! it as `where segment = 3` with prefiltering enabled.
//!
//! Run the full comparison: `./run.sh` in this directory.

use rulite_columns::{gen_embeddings, VectorColumn, EMBED_SEED};
use rulite_index::{nearest_k, NearestK, VectorMetric};
use std::time::Instant;

const DIM: usize = 128;
const K: usize = 10;
const N_QUERIES: usize = 8;
const TIMED_RUNS: usize = 15;

/// The one filter definition, shared by both sides:
/// segment = row_id % 8, filtered variant keeps segment == 3.
fn in_filter(row: usize) -> bool {
    row % 8 == 3
}

/// Independent naive brute-force reference: separate implementation,
/// f64 accumulation in dimension order, (distance, row id) ordering.
fn reference(
    col: &VectorColumn,
    query: &[f32],
    metric: VectorMetric,
    filter: Option<&[u32]>,
) -> Vec<(f64, u32)> {
    let rows: Vec<u32> = match filter {
        Some(f) => f.to_vec(),
        None => (0..col.len() as u32).collect(),
    };
    let mut scored: Vec<(f64, u32)> = rows
        .iter()
        .map(|&r| {
            let v = col.row(r as usize);
            let d = match metric {
                VectorMetric::L2Squared => v
                    .iter()
                    .zip(query)
                    .map(|(a, b)| {
                        let diff = *a as f64 - *b as f64;
                        diff * diff
                    })
                    .sum(),
                VectorMetric::Cosine => {
                    let mut dot = 0.0f64;
                    let mut na = 0.0f64;
                    let mut nb = 0.0f64;
                    for i in 0..v.len() {
                        dot += v[i] as f64 * query[i] as f64;
                        na += (v[i] as f64) * (v[i] as f64);
                        nb += (query[i] as f64) * (query[i] as f64);
                    }
                    if na == 0.0 || nb == 0.0 {
                        1.0
                    } else {
                        1.0 - dot / (na.sqrt() * nb.sqrt())
                    }
                }
            };
            (d, r)
        })
        .collect();
    scored.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
    scored.truncate(K);
    scored
}

fn median(mut xs: Vec<f64>) -> f64 {
    xs.sort_by(|a, b| a.total_cmp(b));
    xs[xs.len() / 2]
}

fn main() {
    let million = std::env::args().any(|a| a == "--million");
    let n = if million { 1_000_000 } else { 100_000 };
    let out_dir = std::env::args()
        .nth(1)
        .unwrap_or_else(|| ".".to_string());
    std::fs::create_dir_all(&out_dir).unwrap();

    let t0 = Instant::now();
    let col = gen_embeddings(n, DIM, EMBED_SEED);
    let build_s = t0.elapsed().as_secs_f64();
    let queries = gen_embeddings(N_QUERIES, DIM, EMBED_SEED ^ 0x51EED);

    // Raw f32 files for the Python side (little-endian, row-major).
    let mut data = Vec::with_capacity(n * DIM * 4);
    for v in col.as_slice() {
        data.extend_from_slice(&v.to_le_bytes());
    }
    std::fs::write(format!("{out_dir}/data.bin"), &data).unwrap();
    let mut qdata = Vec::with_capacity(N_QUERIES * DIM * 4);
    for r in 0..N_QUERIES {
        for v in queries.row(r) {
            qdata.extend_from_slice(&v.to_le_bytes());
        }
    }
    std::fs::write(format!("{out_dir}/queries.bin"), &qdata).unwrap();

    let filter_ids: Vec<u32> = (0..n as u32).filter(|&r| in_filter(r as usize)).collect();

    let mut json = String::new();
    json.push_str("{\n");
    json.push_str(&format!(
        "  \"n\": {n}, \"dim\": {DIM}, \"k\": {K}, \"n_queries\": {N_QUERIES},\n"
    ));
    json.push_str(&format!(
        "  \"filter\": \"segment = row_id % 8; filtered variant keeps segment == 3 ({} of {n} rows)\",\n",
        filter_ids.len()
    ));
    json.push_str(&format!(
        "  \"rulite_build_s\": {build_s:.4}, \"rulite_column_bytes\": {},\n",
        data.len()
    ));
    json.push_str("  \"cases\": [\n");

    let mut first = true;
    for (metric_name, metric) in [
        ("l2", VectorMetric::L2Squared),
        ("cosine", VectorMetric::Cosine),
    ] {
        for (variant, filter) in [
            ("unfiltered", None),
            ("filtered", Some(filter_ids.as_slice())),
        ] {
            // Correctness: rulite vs independent reference, every query.
            let mut ref_sets: Vec<Vec<(f64, u32)>> = Vec::new();
            for qi in 0..N_QUERIES {
                let q = queries.row(qi);
                let frame = NearestK {
                    vector_col: 0,
                    query: q.to_vec(),
                    k: K,
                    metric,
                    filter: filter.map(|f| f.to_vec()),
                };
                let got = nearest_k(&col, &frame).unwrap();
                let want = reference(&col, q, metric, filter);
                let got_pairs: Vec<(f64, u32)> =
                    got.iter().map(|nb| (nb.distance, nb.row)).collect();
                assert_eq!(
                    got_pairs, want,
                    "rulite != brute-force reference ({metric_name}/{variant}/q{qi})"
                );
                ref_sets.push(want);
            }
            // Timing: warmup 3, median of 15, per-query averaged.
            let run_all = |col: &VectorColumn| {
                let start = Instant::now();
                for qi in 0..N_QUERIES {
                    let frame = NearestK {
                        vector_col: 0,
                        query: queries.row(qi).to_vec(),
                        k: K,
                        metric,
                        filter: filter.map(|f| f.to_vec()),
                    };
                    let _ = nearest_k(col, &frame).unwrap();
                }
                start.elapsed().as_secs_f64() * 1000.0 / N_QUERIES as f64
            };
            for _ in 0..3 {
                let _ = run_all(&col);
            }
            let times: Vec<f64> = (0..TIMED_RUNS).map(|_| run_all(&col)).collect();
            let med_ms = median(times);

            if !first {
                json.push_str(",\n");
            }
            first = false;
            let sets: Vec<String> = ref_sets
                .iter()
                .map(|s| {
                    let ids: Vec<String> = s.iter().map(|(_, r)| r.to_string()).collect();
                    format!("[{}]", ids.join(","))
                })
                .collect();
            json.push_str(&format!(
                "    {{\"metric\": \"{metric_name}\", \"variant\": \"{variant}\", \"rulite_median_ms_per_query\": {med_ms:.4}, \"reference_top10\": [{}]}}",
                sets.join(",")
            ));
        }
    }
    json.push_str("\n  ]\n}\n");
    std::fs::write(format!("{out_dir}/results_rulite.json"), &json).unwrap();
    println!(
        "rulite (exact) side done: n={n} dim={DIM} build={build_s:.3}s — results_rulite.json + data.bin + queries.bin written to {out_dir}"
    );
}
