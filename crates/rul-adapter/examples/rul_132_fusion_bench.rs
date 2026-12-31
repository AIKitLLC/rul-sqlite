//! Reproducible interleaved AB/BA benchmark, heap-alloc tracker, and IEEE-754
//! parity harness for `rul-lang/rul#132` (`perf(engine): fuse >=/<= comparisons
//! and CmpLt in L1TilePlan`).
//!
//! Run BEFORE (`e63c76b5`) and AFTER (`679fc624`) on the exact same harness:
//!   CARGO_TARGET_DIR=... cargo build --locked --release -p rulite-rul --example rul_132_fusion_bench
//!   /usr/bin/time -l <bin> --iters 21 --n 1000000 --label before-e63c76b5
//!   /usr/bin/time -l <bin> --mode single --dist mixed --pred ge --iters 21 --n 1000000

use std::alloc::{GlobalAlloc, Layout, System};
use std::env;
use std::hint::black_box;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Instant;

use rul::bytecode::{Opcode, RulProgram, ScheduleHint, TypeLane, CAP_NONE};
use rul::engine::{execute_tier2_with_zonemap, RuntimeValue};
use rulite_frames::{Pred, Query, COL_AMOUNT};
use rulite_rul::{
    build_filter_mask_program, build_program, build_zone_map, run_assembled_mask,
    run_verified_scalar, run_verified_scalar_zm, ArenaZoneMap, VerifiedHandle, L1_TILE_LEN,
};

const BLOCK: usize = 256 * L1_TILE_LEN;

// ---------------------------------------------------------------------------
// Opt-in counting allocator (disabled during wall-clock timing passes).
// ---------------------------------------------------------------------------

struct CountingAlloc;

static ALLOC_ENABLED: AtomicBool = AtomicBool::new(false);
static ALLOC_CALLS: AtomicUsize = AtomicUsize::new(0);
static ALLOC_BYTES: AtomicUsize = AtomicUsize::new(0);
static LIVE_BYTES: AtomicUsize = AtomicUsize::new(0);
static PEAK_LIVE_BYTES: AtomicUsize = AtomicUsize::new(0);

#[inline]
fn record_alloc(size: usize) {
    if !ALLOC_ENABLED.load(Ordering::Relaxed) {
        return;
    }
    ALLOC_CALLS.fetch_add(1, Ordering::Relaxed);
    ALLOC_BYTES.fetch_add(size, Ordering::Relaxed);
    let live = LIVE_BYTES.fetch_add(size, Ordering::Relaxed) + size;
    let mut peak = PEAK_LIVE_BYTES.load(Ordering::Relaxed);
    while live > peak {
        match PEAK_LIVE_BYTES.compare_exchange_weak(
            peak,
            live,
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => break,
            Err(cur) => peak = cur,
        }
    }
}

fn sub_live_bytes(n: usize) {
    let mut cur = LIVE_BYTES.load(Ordering::Relaxed);
    loop {
        let next = cur.saturating_sub(n);
        match LIVE_BYTES.compare_exchange_weak(cur, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => break,
            Err(actual) => cur = actual,
        }
    }
}

#[allow(unsafe_code)]
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            record_alloc(layout.size());
        }
        ptr
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc_zeroed(layout) };
        if !ptr.is_null() {
            record_alloc(layout.size());
        }
        ptr
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let new_ptr = unsafe { System.realloc(ptr, layout, new_size) };
        if !new_ptr.is_null() && ALLOC_ENABLED.load(Ordering::Relaxed) {
            ALLOC_CALLS.fetch_add(1, Ordering::Relaxed);
            if new_size >= layout.size() {
                let grow = new_size - layout.size();
                ALLOC_BYTES.fetch_add(grow, Ordering::Relaxed);
                let live = LIVE_BYTES.fetch_add(grow, Ordering::Relaxed) + grow;
                let mut peak = PEAK_LIVE_BYTES.load(Ordering::Relaxed);
                while live > peak {
                    match PEAK_LIVE_BYTES.compare_exchange_weak(
                        peak,
                        live,
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                    ) {
                        Ok(_) => break,
                        Err(cur) => peak = cur,
                    }
                }
            } else {
                sub_live_bytes(layout.size() - new_size);
            }
        }
        new_ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if ALLOC_ENABLED.load(Ordering::Relaxed) {
            sub_live_bytes(layout.size());
        }
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

#[derive(Clone, Copy)]
struct AllocStats {
    calls: usize,
    bytes: usize,
    peak_live: usize,
}

fn measure_alloc<T>(f: impl FnOnce() -> T) -> (T, AllocStats) {
    ALLOC_CALLS.store(0, Ordering::SeqCst);
    ALLOC_BYTES.store(0, Ordering::SeqCst);
    LIVE_BYTES.store(0, Ordering::SeqCst);
    PEAK_LIVE_BYTES.store(0, Ordering::SeqCst);
    ALLOC_ENABLED.store(true, Ordering::SeqCst);
    let out = black_box(f());
    ALLOC_ENABLED.store(false, Ordering::SeqCst);
    let stats = AllocStats {
        calls: ALLOC_CALLS.load(Ordering::SeqCst),
        bytes: ALLOC_BYTES.load(Ordering::SeqCst),
        peak_live: PEAK_LIVE_BYTES.load(Ordering::SeqCst),
    };
    (out, stats)
}

// ---------------------------------------------------------------------------
// Stats and interleaved AB/BA timer.
// ---------------------------------------------------------------------------

struct Stats {
    med_us: f64,
    min_us: f64,
    max_us: f64,
    p95_us: f64,
}

fn summarize(samples_us: &[f64]) -> Stats {
    let mut s = samples_us.to_vec();
    s.sort_by(f64::total_cmp);
    let n = s.len();
    let med_us = if n % 2 == 1 {
        s[n / 2]
    } else {
        (s[n / 2 - 1] + s[n / 2]) * 0.5
    };
    let p95_idx = ((n as f64 - 1.0) * 0.95).ceil() as usize;
    Stats {
        med_us,
        min_us: s[0],
        max_us: s[n - 1],
        p95_us: s[p95_idx.min(n - 1)],
    }
}

fn bench_ab_ba(iters: usize, mut a: impl FnMut(), mut b: impl FnMut()) -> (Stats, Stats) {
    // Warm up both paths once each before timing.
    a();
    b();
    let mut ta = Vec::with_capacity(iters);
    let mut tb = Vec::with_capacity(iters);
    for i in 0..iters {
        if i % 2 == 0 {
            let t0 = Instant::now();
            a();
            ta.push(t0.elapsed().as_secs_f64() * 1e6);
            let t1 = Instant::now();
            b();
            tb.push(t1.elapsed().as_secs_f64() * 1e6);
        } else {
            let t1 = Instant::now();
            b();
            tb.push(t1.elapsed().as_secs_f64() * 1e6);
            let t0 = Instant::now();
            a();
            ta.push(t0.elapsed().as_secs_f64() * 1e6);
        }
    }
    (summarize(&ta), summarize(&tb))
}

fn next_u64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn pred_name(pred: Pred) -> &'static str {
    match pred {
        Pred::Gt => "Gt",
        Pred::Ge => "Ge",
        Pred::Lt => "Lt",
        Pred::Le => "Le",
        Pred::Eq => "Eq",
    }
}

fn parse_pred(s: &str) -> Pred {
    match s {
        "gt" | "Gt" => Pred::Gt,
        "ge" | "Ge" => Pred::Ge,
        "lt" | "Lt" => Pred::Lt,
        "le" | "Le" => Pred::Le,
        other => panic!("unknown pred {other}"),
    }
}

fn pred_holds(x: f64, pred: Pred, thr: f64) -> bool {
    match pred {
        Pred::Gt => x > thr,
        Pred::Ge => x >= thr,
        Pred::Lt => x < thr,
        Pred::Le => x <= thr,
        Pred::Eq => x == thr,
    }
}

fn ordered_f64_key(v: f64) -> i128 {
    let bits = v.to_bits() as i64;
    if bits < 0 {
        i128::from(-(bits & i64::MAX)) - 1
    } else {
        i128::from(bits)
    }
}

fn ulp_report(a: f64, b: f64) -> (String, Option<u128>, f64) {
    if a.to_bits() == b.to_bits() {
        return ("0 (bit-exact)".to_string(), Some(0), 0.0);
    }
    if a == b {
        return ("0 (signed-zero)".to_string(), Some(0), 0.0);
    }
    if a.is_nan() && b.is_nan() {
        return ("NaN==NaN".to_string(), Some(0), 0.0);
    }
    if a.is_nan() || b.is_nan() {
        return (format!("MISMATCH(NaN: {a} vs {b})"), None, f64::INFINITY);
    }
    if a.is_infinite() || b.is_infinite() {
        return (format!("MISMATCH(inf: {a} vs {b})"), None, f64::INFINITY);
    }
    let ulps = ordered_f64_key(a).abs_diff(ordered_f64_key(b));
    let scale = a.abs().max(b.abs()).max(f64::MIN_POSITIVE);
    let rel = (a - b).abs() / scale;
    (format!("{ulps} ULP (rel={rel:.2e})"), Some(ulps), rel)
}

fn naive_filter_sum(data: &[f64], pred: Pred, thr: f64) -> f64 {
    let mut sum = 0.0f64;
    for &x in data {
        if pred_holds(x, pred, thr) {
            sum += x;
        }
    }
    sum
}

fn raw_exec_zm(prog: &RulProgram, inputs: &[&[f64]], zm: Option<&ArenaZoneMap>) -> f64 {
    let rep = execute_tier2_with_zonemap(prog, inputs, zm).expect("execute_tier2_with_zonemap");
    match rep.output {
        RuntimeValue::Scalar(v) => v,
        other => panic!("expected scalar, got {other:?}"),
    }
}

struct DistData {
    name: &'static str,
    data: Vec<f64>,
    zm: ArenaZoneMap,
}

fn make_dist(name: &str, n: usize) -> DistData {
    let (static_name, data): (&'static str, Vec<f64>) = match name {
        "mixed" => {
            let mut rng = 0x1320_cafe_babe_d00du64;
            let data = (0..n)
                .map(|_| ((next_u64(&mut rng) % 10_000) as f64) + 0.5)
                .collect();
            ("mixed", data)
        }
        "sorted_skip90" => {
            let data = (0..n).map(|i| i as f64).collect();
            ("sorted_skip90", data)
        }
        "sorted_pass90" => {
            let data = (0..n).map(|i| i as f64).collect();
            ("sorted_pass90", data)
        }
        "nan_allnan" => {
            let mut data: Vec<f64> = (0..n).map(|i| i as f64).collect();
            // Force one full all-NaN tile (tile 512) -> (+inf, -inf) sentinel.
            let t_start = 512 * L1_TILE_LEN;
            if t_start + L1_TILE_LEN <= n {
                for v in &mut data[t_start..t_start + L1_TILE_LEN] {
                    *v = f64::NAN;
                }
            }
            // Mixed NaN inside a low tile (tile 10) and high tile (tile 950).
            if 10 * L1_TILE_LEN + 7 < n {
                data[10 * L1_TILE_LEN + 3] = f64::NAN;
                data[10 * L1_TILE_LEN + 7] = -0.0;
            }
            if 950 * L1_TILE_LEN + 5 < n {
                data[950 * L1_TILE_LEN + 5] = f64::NAN;
            }
            ("nan_allnan", data)
        }
        other => panic!("unknown dist {other}"),
    };
    let zm = build_zone_map(&data);
    DistData {
        name: static_name,
        data,
        zm,
    }
}

fn threshold_for(dist: &str, pred: Pred, n: usize) -> f64 {
    let nf = n as f64;
    match (dist, pred) {
        ("mixed", _) => 5_000.5,
        ("sorted_skip90", Pred::Gt | Pred::Ge) => nf * 0.90,
        ("sorted_skip90", Pred::Lt | Pred::Le) => nf * 0.10,
        ("sorted_pass90", Pred::Gt | Pred::Ge) => nf * 0.10,
        ("sorted_pass90", Pred::Lt | Pred::Le) => nf * 0.90,
        ("nan_allnan", Pred::Gt | Pred::Ge) => nf * 0.90,
        ("nan_allnan", Pred::Lt | Pred::Le) => nf * 0.10,
        _ => unreachable!(),
    }
}

fn build_filter_handle(n: usize, pred: Pred, thr: f64) -> (RulProgram, VerifiedHandle) {
    let q = Query::FilterAgg {
        filter_col: COL_AMOUNT,
        pred,
        thr,
        count: false,
    };
    let prog = build_program(n, &q, false).0.expect("filter sum program");
    let handle = VerifiedHandle::prepare(prog.clone()).expect("VerifiedHandle::prepare");
    (prog, handle)
}

fn run_single_mode(dist_name: &str, pred: Pred, n: usize, iters: usize) {
    let dist = make_dist(dist_name, n);
    let thr = threshold_for(dist.name, pred, n);
    let (prog, handle) = build_filter_handle(n, pred, thr);
    let prunable = handle.count_prunable_tiles(&[Some(&dist.zm)]);
    let (s_zm, s_nozm) = bench_ab_ba(
        iters,
        || {
            black_box(handle.execute_scalar_zm(&[&dist.data], &dist.zm).unwrap());
        },
        || {
            black_box(handle.execute_scalar(&[&dist.data]).unwrap());
        },
    );
    let (_, a_zm) = measure_alloc(|| handle.execute_scalar_zm(&[&dist.data], &dist.zm).unwrap());
    let v_zm = handle.execute_scalar_zm(&[&dist.data], &dist.zm).unwrap();
    let v_nozm = handle.execute_scalar(&[&dist.data]).unwrap();
    let v_ref = naive_filter_sum(&dist.data, pred, thr);
    let (u_zm_nozm, _, rel_zn) = ulp_report(v_zm, v_nozm);
    let (u_zm_ref, _, rel_zr) = ulp_report(v_zm, v_ref);
    assert!(rel_zn <= 1e-12, "zm vs nozm mismatch: {u_zm_nozm}");
    assert!(rel_zr <= 1e-12, "zm vs ref mismatch: {u_zm_ref}");
    let _ = prog;
    println!(
        "single dist={} pred={} n={} iters={} prunable={}/{} \
         vh_zm_us(med={:.1},min={:.1},max={:.1},p95={:.1}) \
         vh_nozm_us(med={:.1},min={:.1},max={:.1},p95={:.1}) \
         alloc_zm(calls={},bytes={},peak={}) parity_zm_nozm=\"{}\" parity_zm_ref=\"{}\"",
        dist.name,
        pred_name(pred),
        n,
        iters,
        prunable,
        n.div_ceil(L1_TILE_LEN),
        s_zm.med_us,
        s_zm.min_us,
        s_zm.max_us,
        s_zm.p95_us,
        s_nozm.med_us,
        s_nozm.min_us,
        s_nozm.max_us,
        s_nozm.p95_us,
        a_zm.calls,
        a_zm.bytes,
        a_zm.peak_live,
        u_zm_nozm,
        u_zm_ref,
    );
}

fn build_mismatched_mask_or_prog(
    n: usize,
    cmp_op: Opcode,
    arena_cmp: u32,
    thr_cmp: f64,
    arena_eq: u32,
    thr_eq: f64,
) -> RulProgram {
    let n_arenas = (arena_cmp.max(arena_eq) + 1) as usize;
    let mut b = rul::transpiler::SymbolicGraphBuilder::new(CAP_NONE);
    for _ in 0..n_arenas {
        b.add_arena(n as u32, TypeLane::F64X8, false);
    }
    let s = ScheduleHint::fused_simd(1);
    b.emit_arena_input("$c0", 0, 1, s).unwrap();
    if n_arenas > 1 {
        b.emit_arena_input("$c1", 1, 1, s).unwrap();
    }
    let sym_cmp = if arena_cmp == 0 { "$c0" } else { "$c1" };
    let sym_eq = if arena_eq == 0 { "$c0" } else { "$c1" };
    b.emit_const_f64("$tc", thr_cmp, s).unwrap();
    b.emit_const_f64("$te", thr_eq, s).unwrap();
    b.emit_binary_op("$ms", cmp_op, TypeLane::MASKX8, sym_cmp, "$tc", s)
        .unwrap();
    b.emit_binary_op("$me", Opcode::CmpEq, TypeLane::MASKX8, sym_eq, "$te", s)
        .unwrap();
    b.emit_binary_op("$m", Opcode::MaskOr, TypeLane::MASKX8, "$ms", "$me", s)
        .unwrap();
    b.emit_binary_op("$sel", Opcode::SelectZero, TypeLane::F64X8, "$m", "$c0", s)
        .unwrap();
    b.emit_unary_op("$out", Opcode::ReduceSum, TypeLane::F64_SCALAR, "$sel", s)
        .unwrap();
    b.finish("$out").unwrap()
}

fn run_edge_parity() {
    println!();
    println!("## IEEE-754 Edge Parity & ULP Audit");
    let preds = [Pred::Gt, Pred::Ge, Pred::Lt, Pred::Le];

    // 1. All-NaN tile (+inf, -inf sentinel) + mixed NaN + +-inf + -0.0/+0.0.
    let n = L1_TILE_LEN * 4;
    let mut col = vec![10.0f64; n];
    // Tile 0: all NaN -> (+inf, -inf) sentinel.
    for v in &mut col[0..L1_TILE_LEN] {
        *v = f64::NAN;
    }
    // Tile 1: mixed valid values + NaN + signed zeros + infinities.
    col[L1_TILE_LEN] = f64::NAN;
    col[L1_TILE_LEN + 1] = -0.0;
    col[L1_TILE_LEN + 2] = 0.0;
    col[L1_TILE_LEN + 3] = f64::INFINITY;
    col[L1_TILE_LEN + 4] = f64::NEG_INFINITY;
    col[L1_TILE_LEN + 5] = f64::from_bits(0xfff8_0000_0000_0001); // -qNaN
    col[L1_TILE_LEN + 6] = 1e10;
    col[L1_TILE_LEN + 7] = -1e10;
    // Tile 2: clean values in [100, 100] (no NaN)
    for v in &mut col[2 * L1_TILE_LEN..3 * L1_TILE_LEN] {
        *v = 100.0;
    }
    // Tile 3: clean values in [-50, -50] (no NaN)
    for v in &mut col[3 * L1_TILE_LEN..4 * L1_TILE_LEN] {
        *v = -50.0;
    }
    let zm = build_zone_map(&col);
    assert_eq!(
        zm.tile_bounds[0],
        (f64::INFINITY, f64::NEG_INFINITY),
        "all-NaN tile sentinel must be (+inf, -inf)"
    );
    assert!(zm.tile_has_nan(0));
    assert!(zm.tile_has_nan(1));
    assert!(!zm.tile_has_nan(2));
    assert!(!zm.tile_has_nan(3));

    println!(
        "- all-NaN tile 0 bounds: {:?}, has_nan={}",
        zm.tile_bounds[0],
        zm.tile_has_nan(0)
    );
    println!("| Pred | Threshold | Prunable | VH zm | VH nozm | Ref | zm vs nozm | zm vs ref |");
    println!("|---|---:|---:|---:|---:|---:|---|---|");
    let thresholds = [
        0.0f64,
        -0.0f64,
        100.0,
        -50.0,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NAN,
        f64::from_bits(0xfff8_0000_0000_0001),
    ];
    for &pred in &preds {
        for &thr in &thresholds {
            let (prog, handle) = build_filter_handle(n, pred, thr);
            let prunable = handle.count_prunable_tiles(&[Some(&zm)]);
            let v_zm = handle.execute_scalar_zm(&[&col], &zm).unwrap();
            let v_nozm = handle.execute_scalar(&[&col]).unwrap();
            let v_raw_zm = raw_exec_zm(&prog, &[&col], Some(&zm));
            let v_ref = naive_filter_sum(&col, pred, thr);
            assert_eq!(
                v_zm.to_bits(),
                v_raw_zm.to_bits(),
                "VH zm vs raw zm mismatch for {pred:?} thr={thr:?}"
            );
            let (u_zn, _, rel_zn) = ulp_report(v_zm, v_nozm);
            let (u_zr, _, rel_zr) = ulp_report(v_zm, v_ref);
            // NaN+inf sums match exactly (both NaN or both +-inf); finite values match bit-exactly here.
            assert!(
                rel_zn <= 1e-12 || (v_zm.is_nan() && v_nozm.is_nan()),
                "edge zm vs nozm mismatch {pred:?} thr={thr:?}: {u_zn}"
            );
            assert!(
                rel_zr <= 1e-12 || (v_zm.is_nan() && v_ref.is_nan()),
                "edge zm vs ref mismatch {pred:?} thr={thr:?}: {u_zr}"
            );
            println!(
                "| {} | {} | {}/4 | {:?} | {:?} | {:?} | {} | {} |",
                pred_name(pred),
                if thr.is_nan() {
                    format!("NaN(0x{:016x})", thr.to_bits())
                } else {
                    format!("{thr:?}")
                },
                prunable,
                v_zm,
                v_nozm,
                v_ref,
                u_zn,
                u_zr
            );
        }
    }

    // 2. Signed-zero (-0.0 vs +0.0) mask parity on small sample.
    let small = [
        -1.0,
        -0.0,
        0.0,
        1.0,
        f64::NAN,
        f64::NEG_INFINITY,
        f64::INFINITY,
    ];
    for &pred in &preds {
        for &thr in &[-0.0f64, 0.0f64] {
            let mp = build_filter_mask_program(small.len(), &[0], &[(0, pred, thr)]);
            let got = run_assembled_mask(&mp, &[&small]).expect("mask run");
            let want: Vec<bool> = small.iter().map(|&x| pred_holds(x, pred, thr)).collect();
            assert_eq!(got, want, "mask mismatch {pred:?} thr={thr:?}");
        }
    }
    println!("- signed-zero / NaN / ±inf mask parity (`Gt`/`Ge`/`Lt`/`Le` × `-0.0`/`+0.0`): EXACT");

    // 3. Mismatched MaskOr(CmpGt|CmpLt, CmpEq) patterns must NOT wrongly fuse.
    let mn = L1_TILE_LEN * 2;
    let c0: Vec<f64> = (0..mn).map(|i| (i % 100) as f64).collect();
    let c1: Vec<f64> = (0..mn).map(|i| ((i * 7) % 100) as f64).collect();
    let zm0 = build_zone_map(&c0);
    let zm1 = build_zone_map(&c1);
    let p_mismatch_thr = build_mismatched_mask_or_prog(mn, Opcode::CmpGt, 0, 80.0, 0, 10.0);
    let h_mt = VerifiedHandle::prepare(p_mismatch_thr).unwrap();
    let prunable_mt = h_mt.count_prunable_tiles(&[Some(&zm0)]);
    let got_mt = h_mt.execute_scalar_zm(&[&c0], &zm0).unwrap();
    let want_mt: f64 = c0.iter().copied().filter(|&x| x > 80.0 || x == 10.0).sum();
    assert_eq!(got_mt.to_bits(), want_mt.to_bits());
    assert_eq!(prunable_mt, 0, "mismatched thresholds must not fuse");

    let p_mismatch_col = build_mismatched_mask_or_prog(mn, Opcode::CmpLt, 0, 10.0, 1, 10.0);
    let h_mc = VerifiedHandle::prepare(p_mismatch_col).unwrap();
    let prunable_mc = h_mc.count_prunable_tiles(&[Some(&zm0), Some(&zm1)]);
    let got_mc = h_mc
        .execute_scalar_with_zonemaps(&[&c0, &c1], &[Some(&zm0), Some(&zm1)])
        .unwrap()
        .0;
    let want_mc: f64 = c0
        .iter()
        .zip(&c1)
        .filter(|(&a, &b)| a < 10.0 || b == 10.0)
        .map(|(&a, _)| a)
        .sum();
    assert_eq!(got_mc.to_bits(), want_mc.to_bits());
    assert_eq!(prunable_mc, 0, "mismatched arenas must not fuse");
    println!(
        "- mismatched MaskOr checks: thr(80 vs 10) prunable={prunable_mt} exact={got_mt}; \
         arena(0 vs 1) prunable={prunable_mc} exact={got_mc}"
    );

    // 4. Re-check the documented 6 ULP note from rul_adapter_adversarial.rs:724.
    let adv_n = BLOCK * 2 + 17;
    let mut adv = Vec::with_capacity(adv_n);
    for i in 0..adv_n {
        adv.push([1e15, 0.25, -1e15, -0.125, 3.5, 0.0, -0.0][i % 7]);
    }
    adv[123] = f64::NAN;
    adv[BLOCK + 5] = f64::NAN;
    let adv_zm = build_zone_map(&adv);
    println!();
    println!("### Cancelling 1e15/-1e15 Fixture (`rul_adapter_adversarial.rs:724`, n={adv_n})");
    println!("| Pred | thr | tree_zm | tree_nozm | tree zm vs nozm | direct vh_zm | direct vh_nozm | direct zm vs nozm |");
    println!("|---|---:|---:|---:|---|---:|---:|---|");
    for &pred in &preds {
        let thr = match pred {
            Pred::Gt | Pred::Ge => -10.0,
            Pred::Lt | Pred::Le => 10.0,
            Pred::Eq => unreachable!(),
        };
        let (prog, handle) = build_filter_handle(adv_n, pred, thr);
        let tree_zm = run_verified_scalar_zm(&handle, &[&adv], &adv_zm);
        let tree_nozm = run_verified_scalar(&handle, &[&adv]);
        let direct_zm = handle.execute_scalar_zm(&[&adv], &adv_zm).unwrap();
        let direct_nozm = handle.execute_scalar(&[&adv]).unwrap();
        let (u_tree, _, _) = ulp_report(tree_zm, tree_nozm);
        let (u_dir, _, _) = ulp_report(direct_zm, direct_nozm);
        let _ = prog;
        println!(
            "| {} | {thr:.1} | {tree_zm:?} | {tree_nozm:?} | {u_tree} | {direct_zm:?} | {direct_nozm:?} | {u_dir} |",
            pred_name(pred)
        );
    }
}

fn main() {
    let args: Vec<String> = env::args().collect();
    let get_arg = |flag: &str| -> Option<String> {
        args.iter()
            .position(|a| a == flag)
            .and_then(|i| args.get(i + 1).cloned())
    };
    let n: usize = get_arg("--n")
        .and_then(|s| s.parse().ok())
        .unwrap_or(1_000_000);
    let iters: usize = get_arg("--iters")
        .and_then(|s| s.parse().ok())
        .unwrap_or(21)
        .max(3);
    let label = get_arg("--label").unwrap_or_else(|| "run".to_string());
    let mode = get_arg("--mode").unwrap_or_else(|| "full".to_string());

    if mode == "single" {
        let dist = get_arg("--dist").unwrap_or_else(|| "mixed".to_string());
        let pred = parse_pred(&get_arg("--pred").unwrap_or_else(|| "ge".to_string()));
        run_single_mode(&dist, pred, n, iters);
        return;
    }

    println!("# rul#132 Predicate Fusion Benchmark ({label}, n={n}, iters={iters}, AB/BA, µs)");
    let preds = [Pred::Gt, Pred::Ge, Pred::Lt, Pred::Le];
    let total_tiles = n.div_ceil(L1_TILE_LEN);

    for dist_name in ["mixed", "sorted_skip90", "sorted_pass90", "nan_allnan"] {
        let dist = make_dist(dist_name, n);
        println!();
        println!("## Distribution: `{}` (tiles={total_tiles})", dist.name);
        println!(
            "| Pred | thr | Prunable | VH zm med (min–max, p95) | VH nozm med (min–max, p95) | Raw zm med | Raw nozm med | Tree zm med | Tree nozm med | VH zm alloc (calls/B) | Raw zm alloc (calls/B) | verify_ns (VH) | Parity (zm vs nozm / ref) |"
        );
        println!("|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|");

        for &pred in &preds {
            let thr = threshold_for(dist.name, pred, n);
            let (prog, handle) = build_filter_handle(n, pred, thr);
            let prunable = handle.count_prunable_tiles(&[Some(&dist.zm)]);

            let (vh_zm, vh_nozm) = bench_ab_ba(
                iters,
                || {
                    black_box(handle.execute_scalar_zm(&[&dist.data], &dist.zm).unwrap());
                },
                || {
                    black_box(handle.execute_scalar(&[&dist.data]).unwrap());
                },
            );
            let (raw_zm, raw_nozm) = bench_ab_ba(
                iters,
                || {
                    black_box(raw_exec_zm(&prog, &[&dist.data], Some(&dist.zm)));
                },
                || {
                    black_box(raw_exec_zm(&prog, &[&dist.data], None));
                },
            );
            let (tree_zm, tree_nozm) = bench_ab_ba(
                iters,
                || {
                    black_box(run_verified_scalar_zm(&handle, &[&dist.data], &dist.zm));
                },
                || {
                    black_box(run_verified_scalar(&handle, &[&dist.data]));
                },
            );

            // Warmed steady-state allocation probes.
            let _ = handle.execute_scalar_zm(&[&dist.data], &dist.zm).unwrap();
            let (_, a_vh_zm) =
                measure_alloc(|| handle.execute_scalar_zm(&[&dist.data], &dist.zm).unwrap());
            let _ = raw_exec_zm(&prog, &[&dist.data], Some(&dist.zm));
            let (_, a_raw_zm) = measure_alloc(|| raw_exec_zm(&prog, &[&dist.data], Some(&dist.zm)));

            let (_, rep) = handle.execute_report(&[&dist.data]).unwrap();
            assert_eq!(rep.telemetry.verify_ns, 0);

            let v_zm = handle.execute_scalar_zm(&[&dist.data], &dist.zm).unwrap();
            let v_nozm = handle.execute_scalar(&[&dist.data]).unwrap();
            let v_raw_zm = raw_exec_zm(&prog, &[&dist.data], Some(&dist.zm));
            let v_ref = naive_filter_sum(&dist.data, pred, thr);
            assert_eq!(v_zm.to_bits(), v_raw_zm.to_bits());
            let (u_zn, _, rel_zn) = ulp_report(v_zm, v_nozm);
            let (u_zr, _, rel_zr) = ulp_report(v_zm, v_ref);
            assert!(
                rel_zn <= 1e-12,
                "dist={} pred={:?}: zm vs nozm mismatch {u_zn}",
                dist.name,
                pred
            );
            assert!(
                rel_zr <= 1e-12,
                "dist={} pred={:?}: zm vs ref mismatch {u_zr}",
                dist.name,
                pred
            );

            println!(
                "| {} | {thr:.1} | {prunable}/{total_tiles} | {:.1} ({:.1}–{:.1}, p95={:.1}) | {:.1} ({:.1}–{:.1}, p95={:.1}) | {:.1} | {:.1} | {:.1} | {:.1} | {}/{} | {}/{} | {} | {} / {} |",
                pred_name(pred),
                vh_zm.med_us,
                vh_zm.min_us,
                vh_zm.max_us,
                vh_zm.p95_us,
                vh_nozm.med_us,
                vh_nozm.min_us,
                vh_nozm.max_us,
                vh_nozm.p95_us,
                raw_zm.med_us,
                raw_nozm.med_us,
                tree_zm.med_us,
                tree_nozm.med_us,
                a_vh_zm.calls,
                a_vh_zm.bytes,
                a_raw_zm.calls,
                a_raw_zm.bytes,
                rep.telemetry.verify_ns,
                u_zn,
                u_zr,
            );
        }

        // Control AB/BA comparisons against Gt (already fused on e63c76b5).
        if dist.name == "mixed" {
            println!();
            println!("### Within-binary AB/BA vs `Pred::Gt` control (`mixed`, `VerifiedHandle`)");
            println!(
                "| Pair | Gt med (min–max, p95) | Target med (min–max, p95) | Ratio (target/Gt) |"
            );
            println!("|---|---:|---:|---:|");
            let (_, h_gt) = build_filter_handle(n, Pred::Gt, threshold_for(dist.name, Pred::Gt, n));
            for target in [Pred::Ge, Pred::Lt, Pred::Le] {
                let (_, h_t) = build_filter_handle(n, target, threshold_for(dist.name, target, n));
                let (s_gt_zm, s_t_zm) = bench_ab_ba(
                    iters,
                    || {
                        black_box(h_gt.execute_scalar_zm(&[&dist.data], &dist.zm).unwrap());
                    },
                    || {
                        black_box(h_t.execute_scalar_zm(&[&dist.data], &dist.zm).unwrap());
                    },
                );
                let (s_gt_nz, s_t_nz) = bench_ab_ba(
                    iters,
                    || {
                        black_box(h_gt.execute_scalar(&[&dist.data]).unwrap());
                    },
                    || {
                        black_box(h_t.execute_scalar(&[&dist.data]).unwrap());
                    },
                );
                println!(
                    "| Gt vs {} (zm) | {:.1} ({:.1}–{:.1}, p95={:.1}) | {:.1} ({:.1}–{:.1}, p95={:.1}) | {:.2}× |",
                    pred_name(target),
                    s_gt_zm.med_us, s_gt_zm.min_us, s_gt_zm.max_us, s_gt_zm.p95_us,
                    s_t_zm.med_us, s_t_zm.min_us, s_t_zm.max_us, s_t_zm.p95_us,
                    s_t_zm.med_us / s_gt_zm.med_us,
                );
                println!(
                    "| Gt vs {} (nozm) | {:.1} ({:.1}–{:.1}, p95={:.1}) | {:.1} ({:.1}–{:.1}, p95={:.1}) | {:.2}× |",
                    pred_name(target),
                    s_gt_nz.med_us, s_gt_nz.min_us, s_gt_nz.max_us, s_gt_nz.p95_us,
                    s_t_nz.med_us, s_t_nz.min_us, s_t_nz.max_us, s_t_nz.p95_us,
                    s_t_nz.med_us / s_gt_nz.med_us,
                );
            }
        }
    }

    run_edge_parity();
}
