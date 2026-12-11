//! plan_cache_bench — F8 before/after, measured in ONE session.
//!
//! BEFORE: the naive repeated-query path — every call rebuilds its
//! rul program(s) and explicitly verifies them before executing
//! (what a caller that re-prepares per query pays).
//! AFTER: the same queries through `Engine::prepare_cached` — build +
//! verify once, cache hits afterwards.
//!
//! Two shapes: the Q3-v2 slice query (PK range bounds + rul ReduceSum
//! over the 1,000-row slice; the F8 acceptance shape) and a repeated
//! Q5-style group-by prepare (32 programs per round). Execution itself
//! is identical in both paths; rul re-verifies INSIDE every execute
//! (~0.65 µs of the slice cost at this rev, per its own telemetry)
//! and offers no public skip-verify or pre-planned-handle entry
//! point, so the cache removes the build + our-verify share only.
//! Numbers are medians on this shared VM — read them as within-run
//! comparisons, not absolutes.

use std::time::Instant;

use rulite_bench::fmt_ms;
use rulite_engine::{gen_dataset, run_scalar, verify_program, Engine, Query};

fn median_us(mut v: Vec<f64>) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[v.len() / 2]
}

fn bench_us<F: FnMut()>(iters: usize, mut f: F) -> f64 {
    for _ in 0..10 {
        f();
    }
    let mut ts = Vec::with_capacity(iters);
    for _ in 0..iters {
        let t = Instant::now();
        f();
        ts.push(t.elapsed().as_nanos() as f64 / 1000.0);
    }
    median_us(ts)
}

fn main() {
    let engine = Engine::new(gen_dataset(1_000_000));
    let (s, e) = engine.range_bounds(500_000.0, 501_000.0);
    let slice: Vec<f64> = engine.pk_index().amounts[s..e].to_vec();
    let slice_sum: f64 = slice.iter().sum();
    let q_slice = Query::SumAll { value_col: 2 };

    // BEFORE — rebuild + verify + execute per call.
    let before_slice = bench_us(200, || {
        let (p, _) = Engine::prepare_sized(slice.len(), &q_slice, false);
        let p = p.unwrap();
        verify_program(&p).expect("verify");
        std::hint::black_box(run_scalar(&p, &[slice.as_slice()]));
    });
    // AFTER — plan cache (primed outside the timed loop, as a repeated
    // query would be) + execute per call.
    let (primed, _) = engine.prepare_sized_cached(slice.len(), &q_slice, false);
    assert_eq!(run_scalar(&primed.unwrap(), &[slice.as_slice()]), slice_sum);
    let after_slice = bench_us(200, || {
        let (p, _) = engine.prepare_sized_cached(slice.len(), &q_slice, false);
        std::hint::black_box(run_scalar(&p.unwrap(), &[slice.as_slice()]));
    });
    // Reference floor: execute-only on a prebuilt program.
    let (p_ref, _) = Engine::prepare_sized(slice.len(), &q_slice, false);
    let p_ref = p_ref.unwrap();
    let exec_only = bench_us(200, || {
        std::hint::black_box(run_scalar(&p_ref, &[slice.as_slice()]));
    });

    // Q5-style group-by prepare: 32 programs (16 groups × sum+count).
    let group_queries: Vec<Query> = (0..16)
        .flat_map(|g| {
            [
                Query::GroupAgg {
                    group: g as f64,
                    count: false,
                },
                Query::GroupAgg {
                    group: g as f64,
                    count: true,
                },
            ]
        })
        .collect();
    let before_gb = bench_us(50, || {
        for q in &group_queries {
            let (a, b) = engine.prepare(q, false);
            for p in a.iter().chain(b.iter()) {
                verify_program(p).expect("verify");
            }
            std::hint::black_box((a, b));
        }
    });
    let after_gb = bench_us(50, || {
        for q in &group_queries {
            std::hint::black_box(engine.prepare_cached(q, false));
        }
    });

    let (hits, misses, verifs, entries) = engine.plan_cache_stats();
    println!("# F8 plan cache — before/after (same session, medians)");
    println!("Q3-v2 slice query (1,000 rows): BEFORE build+verify+exec {:.3} µs | AFTER cached+exec {:.3} µs | exec-only floor {:.3} µs", before_slice, after_slice, exec_only);
    println!(
        "Q5 group-by prepare (32 programs): BEFORE {:.1} µs/round | AFTER (cached) {:.1} µs/round",
        before_gb, after_gb
    );
    println!("plan cache: {entries} entries, {hits} hits, {misses} misses, {verifs} verifications at our layer");
    println!(
        "(durations: slice BEFORE {} / AFTER {} / floor {})",
        fmt_ms(std::time::Duration::from_nanos(
            (before_slice * 1000.0) as u64
        )),
        fmt_ms(std::time::Duration::from_nanos(
            (after_slice * 1000.0) as u64
        )),
        fmt_ms(std::time::Duration::from_nanos((exec_only * 1000.0) as u64))
    );
}
