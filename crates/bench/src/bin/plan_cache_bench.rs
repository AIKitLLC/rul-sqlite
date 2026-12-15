//! plan_cache_bench — F8 before/after, measured in ONE session.
//!
//! BEFORE: the naive repeated-query path — every call rebuilds its
//! rul program(s) and explicitly verifies them before executing
//! (what a caller that re-prepares per query pays).
//! AFTER: the same queries through `Engine::prepare_verified` — build +
//! verify once into `Arc<VerifiedHandle>` (Rul v1.3.1 `VerifiedProgram`),
//! then execute cache hits with `telemetry.verify_ns == 0`.
//!
//! Two shapes: the Q3-v2 slice query (PK range bounds + rul ReduceSum
//! over the 1,000-row slice; the F8 acceptance shape) and a repeated
//! Q5-style group-by prepare (32 programs per round), followed by direct
//! `execute_tier2_fused` vs `VerifiedHandle` comparisons on SumAll and
//! FilterAgg. Numbers are medians on this machine — read them as
//! within-run comparisons, not absolutes.

use std::time::Instant;

use rulite_bench::fmt_ms;
use rulite_engine::{
    gen_dataset, run_scalar, run_scalar_report, run_verified_scalar, verify_program, Engine, Pred,
    Query, VerifiedHandle,
};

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
    // AFTER — verified plan cache (primed outside the timed loop, as a repeated
    // query would be) + verify-once execution (`verify_ns == 0`) per call.
    let (primed, _) = engine.prepare_sized_verified(slice.len(), &q_slice, false);
    assert_eq!(
        run_verified_scalar(&primed.unwrap(), &[slice.as_slice()]),
        slice_sum
    );
    let after_slice = bench_us(200, || {
        let (p, _) = engine.prepare_sized_verified(slice.len(), &q_slice, false);
        std::hint::black_box(run_verified_scalar(&p.unwrap(), &[slice.as_slice()]));
    });
    // Reference floor: execute-only on a pre-verified handle (`verify_ns == 0`).
    let (p_ref, _) = engine.prepare_sized_verified(slice.len(), &q_slice, false);
    let p_ref = p_ref.unwrap();
    let exec_only = bench_us(200, || {
        std::hint::black_box(run_verified_scalar(&p_ref, &[slice.as_slice()]));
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
            std::hint::black_box(engine.prepare_verified(q, false));
        }
    });

    let (hits, misses, verifs, entries) = engine.plan_cache_stats();
    println!("# F8 plan cache — before/after (same session, medians)");
    println!("Q3-v2 slice query (1,000 rows): BEFORE build+verify+exec {:.3} µs | AFTER verified-cache+exec {:.3} µs | verified-exec floor {:.3} µs", before_slice, after_slice, exec_only);
    println!(
        "Q5 group-by prepare (32 programs): BEFORE {:.1} µs/round | AFTER (cached) {:.1} µs/round",
        before_gb, after_gb
    );
    println!("plan cache: {entries} entries, {hits} hits, {misses} misses, {verifs} static verifications (cache hits run with verify_ns == 0)");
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

    {
        // 1) SumAll 1,000 rows: BEFORE execute_tier2_fused vs AFTER VerifiedHandle
        let (p_sum, _) = Engine::prepare_sized(slice.len(), &q_slice, false);
        let p_sum = p_sum.unwrap();
        let (base_sum_v, base_sum_rep) = run_scalar_report(&p_sum, &[slice.as_slice()]);
        let h_sum = VerifiedHandle::prepare(p_sum.clone()).expect("prepare SumAll");
        let (after_sum_v, after_sum_rep) = h_sum
            .execute_report(&[slice.as_slice()])
            .expect("execute SumAll");
        assert_eq!(
            base_sum_v.to_bits(),
            after_sum_v.to_bits(),
            "verify-once gate FAILED on SumAll 1,000 rows"
        );
        assert_eq!(after_sum_rep.telemetry.verify_ns, 0);

        let sum_before_us = bench_us(500, || {
            std::hint::black_box(run_scalar_report(&p_sum, &[slice.as_slice()]).0);
        });
        let sum_after_us = bench_us(500, || {
            std::hint::black_box(h_sum.execute_scalar(&[slice.as_slice()]).unwrap());
        });

        // 2) Arbitrary FilterAgg 1,000 rows: BEFORE execute_tier2_fused vs AFTER VerifiedHandle
        let q_filter = Query::FilterAgg {
            filter_col: 2,
            pred: Pred::Gt,
            thr: 5_000.0,
            count: false,
        };
        let (p_filt, _) = Engine::prepare_sized(slice.len(), &q_filter, false);
        let p_filt = p_filt.unwrap();
        let (base_filt_v, base_filt_rep) = run_scalar_report(&p_filt, &[slice.as_slice()]);
        let h_filt = VerifiedHandle::prepare(p_filt.clone()).expect("prepare FilterAgg");
        let (after_filt_v, after_filt_rep) = h_filt
            .execute_report(&[slice.as_slice()])
            .expect("execute FilterAgg");
        assert_eq!(
            base_filt_v.to_bits(),
            after_filt_v.to_bits(),
            "verify-once gate FAILED on FilterAgg 1,000 rows"
        );
        assert_eq!(after_filt_rep.telemetry.verify_ns, 0);

        let filt_before_us = bench_us(500, || {
            std::hint::black_box(run_scalar_report(&p_filt, &[slice.as_slice()]).0);
        });
        let filt_after_us = bench_us(500, || {
            std::hint::black_box(h_filt.execute_scalar(&[slice.as_slice()]).unwrap());
        });

        println!("\n# Rul v1.3.1 VerifiedHandle verify-once (medians of 500)");
        println!(
            "EXACT-EQUALITY GATE: PASS (SumAll bits={:#x}, FilterAgg bits={:#x}, verify_ns=0)",
            after_sum_v.to_bits(),
            after_filt_v.to_bits()
        );
        println!(
            "SumAll 1,000 rows    : BEFORE execute_tier2_fused {:.3} µs (verify_ns={}) | AFTER VerifiedHandle {:.3} µs (verify_ns=0) | speedup {:.2}x",
            sum_before_us,
            base_sum_rep.telemetry.verify_ns,
            sum_after_us,
            sum_before_us / sum_after_us
        );
        println!(
            "FilterAgg 1,000 rows : BEFORE execute_tier2_fused {:.3} µs (verify_ns={}) | AFTER VerifiedHandle {:.3} µs (verify_ns=0) | speedup {:.2}x",
            filt_before_us,
            base_filt_rep.telemetry.verify_ns,
            filt_after_us,
            filt_before_us / filt_after_us
        );
    }
}
