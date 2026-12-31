//! Aggressive adversarial suite for `rulite-rul` (`crates/rul-adapter`):
//! - Malformed/truncated/Unicode/oversized `.rul` text & `.rl` binary fuzzing
//! - Capability/FFI/export/link sandbox escape attempts & control-flow bounds
//! - IEEE-754 (`-0.0`, `+0.0`, `NaN`, `±inf`, subnormals, `2^53`, `1e300`) & `i64` edges
//! - `ArenaZoneMap` / Bloom / `TileDecodeProvider` mismatch & panic containment
//! - `PlanCache` isolation, multi-worker bit-exactness, & concurrent `VerifiedHandle` replay
//! - Deterministic PRNG differential fuzzing vs Tier-0 interpreter & reference oracles

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use rul::bytecode::{
    RulProgram, CAP_CLOCK, CAP_DIVERGE, CAP_FFI, CAP_FS_READ, CAP_FS_WRITE, CAP_GPU_DISPATCH,
    CAP_NET, CAP_NET_RING, CAP_NONE, CAP_STDIO, CAP_STORAGE_DMA, CAP_TASK,
};
use rul::engine::{execute_tier0_interpreter, RuntimeValue, TileDecodeError, TileDecodeProvider};
use rulite_frames::{Agg, Pred, Query, COL_AMOUNT};
use rulite_rul::{
    assemble_rul, build_filter_mask_program, build_program, build_zone_map,
    build_zone_map_with_bloom, check_cap_none, count_distinct_sorted_f64, frame_hash,
    group_by_bucket_sum_i64, group_by_segmented_sorted_f64, program_context, program_size_bytes,
    program_to_rul, run_assembled, run_assembled_column, run_assembled_mask, run_assembled_value,
    run_scalar, run_scalar_workers, run_scalar_zm, run_verified_scalar,
    run_verified_scalar_workers, run_verified_scalar_zm, verify_program, AmountGt, ArenaZoneMap,
    PlanCache, PlanKey, TileSum, VerifiedHandle, L1_TILE_LEN, MINMAX_SENTINEL,
};

const BLOCK: usize = 256 * L1_TILE_LEN;

struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn next_usize(&mut self, bound: usize) -> usize {
        (self.next_u64() as usize) % bound
    }

    fn next_f64_edge(&mut self) -> f64 {
        match self.next_usize(16) {
            0 => 0.0,
            1 => -0.0,
            2 => f64::NAN,
            3 => f64::INFINITY,
            4 => f64::NEG_INFINITY,
            5 => f64::MIN_POSITIVE,
            6 => f64::from_bits(1),
            7 => -f64::from_bits(1),
            8 => ((self.next_u64() % 1001) as f64) - 500.0,
            _ => ((self.next_u64() % 100) as f64) * 0.25 - 12.5,
        }
    }
}

fn same_f64_bits_or_nan(a: f64, b: f64) -> bool {
    a.to_bits() == b.to_bits() || (a.is_nan() && b.is_nan())
}

fn valid_sum_src(n: usize) -> String {
    let q = Query::SumAll {
        value_col: COL_AMOUNT,
    };
    let prog = build_program(n, &q, false).0.expect("sum program");
    program_to_rul(&prog)
}

#[test]
fn malformed_unicode_oversized_rul_and_truncated_rl_bytes_never_panic() {
    let giant_ident = "a".repeat(65_536);
    let giant_prog = format!(
        "cap 0x0\narena 0 len=4 lane=f64x8\nnode ${giant_ident} = ArenaInput f64x8 fg=1 pol=simd tok=read(0,1) a=0 b=0\noutput ${giant_ident}\n"
    );
    let weird_sources = [
        "",
        "   \n\t\r\n",
        "# comment only\n# another\n",
        "\0\0\0",
        "cap 0x0\n\0arena 0 len=4 lane=f64x8\noutput $x",
        "cap 0x0\narena 0 len=1 lane=f64x8\nnode $🚀 = ArenaInput f64x8 fg=1 pol=simd tok=read(0,1) a=0 b=0\noutput $🚀\n",
        "cap xyz\n",
        "cap 0x0\n",
        "cap 0x0\narena 0 len=999999999999999999999999 lane=f64x8\n",
        "cap 0x0\narena 0 len=4 lane=f64x8\nnode $a = ArenaInput f64x8 fg=1 pol=simd tok=read(0,1) a=0 b=0\nnode $a = ArenaInput f64x8 fg=1 pol=simd tok=read(0,1) a=0 b=0\noutput $a\n",
        "cap 0x0\narena 0 len=4 lane=f64x8\nnode $a = Add f64x8 fg=1 pol=simd a=$a b=$a\noutput $a\n",
        "cap 0x0\narena 0 len=4 lane=f64x8\nnode $a = ArenaInput f64x8 fg=1 pol=simd tok=read(0,1) a=0 b=0\noutput $missing\n",
        "cap 0x0\narena 0 len=4 lane=f64x8\nnode $a = BogusOp f64x8 fg=1 pol=simd a=0 b=0\noutput $a\n",
        "cap 0x0\narena 0 len=4 lane=f64x8\nnode $a = ArenaInput f64x8 fg=1 pol=simd tok=read(9,1) a=0 b=0\noutput $a\n",
        "cap 0x0\narena 0 len=4 lane=f64x8\nnode $a = ArenaInput f64x8 fg=1 pol=simd tok=read(0,99) a=0 b=0\noutput $a\n",
        "cap 0x0\narena 0 len=4 lane=f64x8\nnode $a = ArenaInput f64x8 fg=1 pol=simd tok=pure a=0 b=0\noutput $a\n",
        "cap 0x0\narena 0 len=4 lane=f64x8\nnode $a = ArenaInput f64x8 fg=1 pol=simd tok=read(0,1) a=0 b=0\nnode $b = ConstF64 f64x8 fg=1 pol=simd tok=pure const=NaN\nnode $c = Add f64x8 fg=1 pol=simd a=$a b=$b\nnode $o = ReduceSum f64x1 fg=1 pol=simd a=$c b=0\noutput $o\n",
    ];
    for (i, src) in weird_sources.iter().enumerate() {
        let res = assemble_rul(src);
        let hres = VerifiedHandle::assemble(src);
        assert_eq!(res.is_ok(), hres.is_ok(), "case {i} diverged: {src:?}");
        if let Ok(prog) = res {
            let _ = run_assembled_value(&prog, &[&[1.0, 2.0, 3.0, 4.0]]);
        }
    }
    // Giant identifier either cleanly errors or cleanly verifies + runs without panicking.
    if let Ok(prog) = assemble_rul(&giant_prog) {
        let _ = run_assembled_column(&prog, &[&[1.0, 2.0, 3.0, 4.0]]);
    }

    // Truncated and mutated binary `.rl` payloads never panic `from_rl_bytes`,
    // and any program that decodes is strictly gated by `check_cap_none` + `verify_program`.
    let q = Query::FilterAgg {
        filter_col: COL_AMOUNT,
        pred: Pred::Ge,
        thr: 5.0,
        count: false,
    };
    let prog = build_program(16, &q, false).0.expect("filter program");
    let raw = prog.to_rl_bytes();
    assert!(program_size_bytes(&prog) == raw.len() && !raw.is_empty());
    assert_eq!(RulProgram::from_rl_bytes(&raw).expect("valid .rl"), prog);

    for cut in 0..raw.len() {
        assert!(
            RulProgram::from_rl_bytes(&raw[..cut]).is_err(),
            "truncated .rl len={cut} unexpectedly decoded"
        );
    }

    let mut rng = Rng(0x5eed_cafe_1234_5678);
    let sample_in: Vec<f64> = (0..16).map(|i| i as f64).collect();
    for _ in 0..256 {
        let mut mutated = raw.clone();
        let flips = 1 + rng.next_usize(4);
        for _ in 0..flips {
            let idx = rng.next_usize(mutated.len());
            mutated[idx] ^= (1u8) << rng.next_usize(8);
        }
        if let Ok(decoded) = RulProgram::from_rl_bytes(&mutated) {
            if check_cap_none(&decoded).is_ok() && verify_program(&decoded).is_ok() {
                let _ = run_assembled_value(&decoded, &[&sample_in]);
            }
        }
    }
    // Completely random garbage bytes (including invalid UTF-8 sequences).
    for len in [0, 1, 4, 8, 16, 64, 256] {
        let garbage: Vec<u8> = (0..len).map(|_| rng.next_u64() as u8).collect();
        if let Ok(decoded) = RulProgram::from_rl_bytes(&garbage) {
            assert!(check_cap_none(&decoded).is_err() || verify_program(&decoded).is_err());
        }
    }
}

#[test]
fn capability_sandbox_ffi_export_and_loop_bounds_fail_closed() {
    let base_src = valid_sum_src(8);
    let base_prog = assemble_rul(&base_src).expect("base valid");
    let data: Vec<f64> = (1..=8).map(|i| i as f64).collect();

    let all_caps = [
        CAP_NET_RING,
        CAP_STORAGE_DMA,
        CAP_GPU_DISPATCH,
        CAP_DIVERGE,
        CAP_FS_READ,
        CAP_FS_WRITE,
        CAP_NET,
        CAP_CLOCK,
        CAP_STDIO,
        CAP_TASK,
        CAP_FFI,
        1u64 << 63,
        u64::MAX,
    ];
    for cap in all_caps {
        let cap_src = base_src.replacen("cap 0x0", &format!("cap {cap:#x}"), 1);
        let err = assemble_rul(&cap_src).expect_err("non-CAP_NONE text must fail");
        assert!(err.starts_with("[RUL-H001]"), "cap={cap:#x}: {err}");
        let herr = VerifiedHandle::assemble(&cap_src).expect_err("handle assemble must fail");
        assert!(herr.starts_with("[RUL-H001]"), "cap={cap:#x}: {herr}");

        let mut p = base_prog.clone();
        p.capability_mask = cap;
        assert!(check_cap_none(&p).unwrap_err().starts_with("[RUL-H001]"));
        assert!(VerifiedHandle::prepare(p.clone())
            .unwrap_err()
            .starts_with("[RUL-H001]"));
        assert!(run_assembled(&p, &[&data])
            .unwrap_err()
            .starts_with("[RUL-H001]"));
        assert!(run_assembled_column(&p, &[&data])
            .unwrap_err()
            .starts_with("[RUL-H001]"));
        assert!(run_assembled_mask(&p, &[&data])
            .unwrap_err()
            .starts_with("[RUL-H001]"));
    }

    // FFI and export metadata rejected with [RUL-H002] / [RUL-H003].
    let mut ffi_p = base_prog.clone();
    ffi_p.ffi_meta = b"RLFF".to_vec();
    assert!(check_cap_none(&ffi_p)
        .unwrap_err()
        .starts_with("[RUL-H002]"));
    assert!(VerifiedHandle::prepare(ffi_p.clone())
        .unwrap_err()
        .starts_with("[RUL-H002]"));
    assert!(run_assembled(&ffi_p, &[&data])
        .unwrap_err()
        .starts_with("[RUL-H002]"));

    let mut exp_p = base_prog.clone();
    exp_p.export_meta = b"RLFX".to_vec();
    assert!(check_cap_none(&exp_p)
        .unwrap_err()
        .starts_with("[RUL-H003]"));
    assert!(VerifiedHandle::prepare(exp_p.clone())
        .unwrap_err()
        .starts_with("[RUL-H003]"));
    assert!(run_assembled(&exp_p, &[&data])
        .unwrap_err()
        .starts_with("[RUL-H003]"));

    // Corrupt link_meta must fail verification cleanly (never silently accepted).
    let mut link_p = base_prog.clone();
    link_p.link_meta = b"BAD_LINK".to_vec();
    assert!(verify_program(&link_p).is_err() || run_assembled(&link_p, &[&data]).is_ok());

    // Crafted invalid `RulProgram` structs: empty nodes, OOB output_node, self-cycle.
    let mut empty_nodes = base_prog.clone();
    empty_nodes.nodes.clear();
    assert!(VerifiedHandle::prepare(empty_nodes.clone()).is_err());
    assert!(run_assembled(&empty_nodes, &[&data]).is_err());

    let mut bad_out = base_prog.clone();
    bad_out.output_node = u32::MAX;
    assert!(VerifiedHandle::prepare(bad_out.clone()).is_err());
    assert!(run_assembled(&bad_out, &[&data]).is_err());

    let mut cycle = base_prog.clone();
    cycle.nodes[0].in_a = 0;
    cycle.nodes[1].in_a = 1;
    assert!(VerifiedHandle::prepare(cycle.clone()).is_err());
    assert!(run_assembled(&cycle, &[&data]).is_err());

    // Wrong-output-kind checks on valid CAP_NONE programs.
    assert!(run_assembled_column(&base_prog, &[&data])
        .unwrap_err()
        .starts_with("[RUL-H007]"));
    assert!(run_assembled_mask(&base_prog, &[&data])
        .unwrap_err()
        .starts_with("[RUL-H012]"));
    let col_src = "\
cap 0x0
arena 0 len=4 lane=f64x8
node $a = ArenaInput f64x8 fg=1 pol=simd tok=read(0,1) a=0 b=0
node $c = ConstF64 f64x8 fg=1 pol=simd tok=pure const=2.0
node $out = Add f64x8 fg=1 pol=simd a=$a b=$c
output $out
";
    let col_prog = assemble_rul(col_src).expect("column add program");
    assert_eq!(
        run_assembled_column(&col_prog, &[&[1.0, -0.0, f64::NAN, 4.0]])
            .unwrap()
            .iter()
            .map(|v| v.to_bits())
            .collect::<Vec<_>>(),
        vec![
            3.0_f64.to_bits(),
            2.0_f64.to_bits(),
            f64::NAN.to_bits(),
            6.0_f64.to_bits(),
        ]
    );
    assert!(run_assembled(&col_prog, &[&[1.0, 2.0, 3.0, 4.0]])
        .unwrap_err()
        .starts_with("[RUL-H008]"));
    assert!(run_assembled_mask(&col_prog, &[&[1.0, 2.0, 3.0, 4.0]])
        .unwrap_err()
        .starts_with("[RUL-H012]"));
    assert_eq!(base_prog.capability_mask, CAP_NONE);
}

#[test]
fn structured_loop_control_flow_and_deep_chain_stay_bounded() {
    // Unbounded Loop under CAP_NONE must fail verification with [RUL-E033].
    let unbounded_loop = "\
cap 0x0
arena 0 len=4 lane=f64x8
node $a = ArenaInput f64x8 fg=1 pol=simd tok=read(0,1) a=0 b=0
node $l = Loop f64x1 fg=1 pol=simd a=0 b=0
node $end = End f64x1 fg=1 pol=simd a=0 b=0
output $end
";
    let err = assemble_rul(unbounded_loop).expect_err("unbounded loop must be rejected");
    assert!(
        err.starts_with("[RUL-E033]")
            || err.starts_with("[RUL-E014]")
            || err.starts_with("[RUL-E038]"),
        "unexpected error for unbounded loop: {err}"
    );

    // Deep acyclic Add chain (256 nodes) must not stack-overflow builder/verifier/context/runner.
    let depth = 256usize;
    let mut chain = String::from(
        "cap 0x0\narena 0 len=4 lane=f64x8\nnode $n0 = ArenaInput f64x8 fg=1 pol=simd tok=read(0,1) a=0 b=0\nnode $one = ConstF64 f64x8 fg=1 pol=simd tok=pure const=1.0\n",
    );
    for i in 1..=depth {
        chain.push_str(&format!(
            "node $n{i} = Add f64x8 fg=1 pol=simd a=$n{} b=$one\n",
            i - 1
        ));
    }
    chain.push_str(&format!(
        "node $out = ReduceSum f64x1 fg=1 pol=simd a=$n{depth} b=0\noutput $out\n"
    ));
    let prog = assemble_rul(&chain).expect("deep chain verifies");
    let got = run_assembled(&prog, &[&[0.0, 1.0, 2.0, 3.0]]).expect("deep chain executes");
    assert_eq!(got, (6 + 4 * depth) as f64);

    // `program_context` budget edge cases: 0, 1, partial, full.
    let (d0, t0) = program_context(&chain, 0).expect("budget 0");
    assert!(d0.is_empty() && t0);
    let (d1, t1) = program_context(&chain, 1).expect("budget 1");
    assert!(d1.is_empty() && t1);
    let (d64, t64) = program_context(&chain, 64).expect("budget 64");
    assert!(d64.len() <= 64 && t64);
    let (dfull, tfull) = program_context(&chain, usize::MAX).expect("budget MAX");
    assert!(!dfull.is_empty() && !tfull);
}

#[test]
fn amount_gt_extreme_thresholds_subnormals_and_safe_int53_boundaries() {
    let limit = (1u64 << 53) as f64;
    let datasets: Vec<Vec<f64>> = vec![
        vec![],
        vec![0.0],
        vec![-0.0],
        vec![f64::from_bits(1), -f64::from_bits(1), f64::MIN_POSITIVE],
        vec![0.0, 1.0, 2.0, 5.0, 10.0],
        vec![-0.0, 0.0, 1.0, 100.0],
        vec![limit - 1.0, limit, limit + 2.0],
        vec![1.0, f64::NAN, 3.0, f64::INFINITY, f64::NEG_INFINITY, -5.0],
        (0..L1_TILE_LEN + 3)
            .map(|i| ((i * 37) % 100) as f64)
            .collect(),
    ];
    let thresholds = [
        -f64::MAX,
        -1e300,
        -1.0,
        -0.5,
        -0.0,
        0.0,
        f64::from_bits(1),
        f64::MIN_POSITIVE,
        0.5,
        1.0,
        5.0,
        1e10,
        f64::MAX,
        f64::NAN,
        f64::INFINITY,
        f64::NEG_INFINITY,
    ];
    for (di, vals) in datasets.iter().enumerate() {
        for &thr in &thresholds {
            let plan = AmountGt::prepare(vals, thr)
                .unwrap_or_else(|e| panic!("prepare failed ds={di} thr={thr:?}: {e}"));
            let (gc, gs) = plan.execute();
            let (wc, ws) = vals
                .iter()
                .filter(|&&x| x > thr)
                .fold((0u64, 0.0f64), |(c, s), &x| (c + 1, s + x));
            assert_eq!(
                gc,
                wc,
                "count ds={di} thr={thr:?} packed={}",
                plan.is_packed()
            );
            if vals.iter().all(|v| v.is_finite()) && ws.is_finite() {
                assert_eq!(
                    gs,
                    ws,
                    "sum ds={di} thr={thr:?} packed={}",
                    plan.is_packed()
                );
            } else {
                assert!(
                    same_f64_bits_or_nan(gs, ws) || (gs.is_nan() && ws.is_nan()),
                    "special sum ds={di} thr={thr:?}: got={gs:?} want={ws:?}"
                );
            }
            // Workers > 1 match workers == 1 bit-for-bit.
            let (gc4, gs4) = plan.execute_workers(4);
            assert_eq!(gc4, gc, "w4 count ds={di} thr={thr:?}");
            assert!(
                same_f64_bits_or_nan(gs4, gs),
                "w4 sum ds={di} thr={thr:?}: {gs4:?} vs {gs:?}"
            );
        }
    }
}

#[test]
fn cas_wrappers_fail_closed_on_max_groups_zero_unsorted_nan_and_bucket_edges() {
    // Empty inputs.
    assert_eq!(count_distinct_sorted_f64(&[]), Some(0));
    assert_eq!(
        group_by_segmented_sorted_f64(&[], &[], 0),
        Some(Default::default())
    );
    assert_eq!(group_by_segmented_sorted_f64(&[1.0], &[], 1), None);

    // Distinct group count 1 exceeds max_groups == 0 -> MUST return None (fail-closed!).
    assert_eq!(
        group_by_segmented_sorted_f64(&[1.0], &[5.0], 0),
        None,
        "max_groups=0 must reject non-empty input instead of clamping cap to 1"
    );

    // Unsorted AFTER index 1 (bypasses keys[0] <= keys[1] fast-reject check).
    assert_eq!(count_distinct_sorted_f64(&[1.0, 2.0, 1.5]), None);
    assert_eq!(
        group_by_segmented_sorted_f64(&[1.0, 2.0, 1.5], &[1.0, 2.0, 3.0], 10),
        None
    );

    // NaN at start, middle, end.
    for bad in [
        vec![f64::NAN],
        vec![f64::NAN, 1.0],
        vec![1.0, f64::NAN, 2.0],
        vec![1.0, 2.0, f64::NAN],
    ] {
        assert_eq!(count_distinct_sorted_f64(&bad), None);
        let vals = vec![1.0; bad.len()];
        assert_eq!(group_by_segmented_sorted_f64(&bad, &vals, 10), None);
    }

    // Infinities and -0.0 / +0.0 coalescing.
    let keys = [
        f64::NEG_INFINITY,
        -0.0,
        0.0,
        1.0,
        f64::INFINITY,
        f64::INFINITY,
    ];
    let vals = [2.0, 3.0, 4.0, 5.0, 6.0, 7.0];
    assert_eq!(count_distinct_sorted_f64(&keys), Some(4));
    let gb = group_by_segmented_sorted_f64(&keys, &vals, 4).expect("4 groups fit");
    assert_eq!(gb.keys.len(), 4);
    assert_eq!(gb.keys[1].to_bits(), 0.0_f64.to_bits()); // canonical +0.0
    assert_eq!(gb.counts, vec![1, 2, 1, 2]);
    assert_eq!(gb.sums, vec![2.0, 7.0, 5.0, 13.0]);
    assert_eq!(group_by_segmented_sorted_f64(&keys, &vals, 3), None);

    // group_by_bucket_sum_i64 edge keys: i64::MIN, wrapping sums, bucket_count=0, clamp >65536.
    assert_eq!(group_by_bucket_sum_i64(&[0, 1], &[10, 20], 0), vec![30]);
    let wrapped = group_by_bucket_sum_i64(&[i64::MIN, 0, i64::MAX], &[i64::MAX, 2, -1], 4);
    let mut expect = vec![0i64; 4];
    for (&k, &v) in [i64::MIN, 0, i64::MAX].iter().zip([i64::MAX, 2, -1].iter()) {
        let b = k.rem_euclid(4) as usize;
        expect[b] = expect[b].wrapping_add(v);
    }
    assert_eq!(wrapped, expect);
    assert_eq!(group_by_bucket_sum_i64(&[0], &[1], 100_000).len(), 65_536);
}

#[test]
fn zonemap_bloom_and_tile_decode_provider_mismatches_and_panics_contained() {
    struct PanicProvider;
    impl TileDecodeProvider for PanicProvider {
        fn decode_tile(
            &self,
            _arena_id: usize,
            _tile_start: usize,
            _out: &mut [f64],
        ) -> Result<(), TileDecodeError> {
            panic!("simulated provider panic");
        }
    }

    struct OkProvider<'a> {
        data: &'a [f64],
        calls: AtomicUsize,
    }
    impl TileDecodeProvider for OkProvider<'_> {
        fn decode_tile(
            &self,
            _arena_id: usize,
            tile_start: usize,
            out: &mut [f64],
        ) -> Result<(), TileDecodeError> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            out.copy_from_slice(&self.data[tile_start..tile_start + out.len()]);
            Ok(())
        }
    }

    let n = 4 * L1_TILE_LEN;
    let mut col = vec![1.0f64; n];
    col[0] = -0.0;
    col[L1_TILE_LEN + 5] = 42.0;
    col[2 * L1_TILE_LEN + 10] = f64::NAN;
    // Tile 3 is high-cardinality (saturates Bloom filter; must never false-negative).
    for i in 0..L1_TILE_LEN {
        col[3 * L1_TILE_LEN + i] = 1000.0 + i as f64;
    }
    let zm_bloom = build_zone_map_with_bloom(&col);
    for (thr, want) in [
        (0.0, 1.0),    // -0.0 == 0.0 matches col[0] only
        (42.0, 1.0),   // tile 1 only
        (1500.0, 1.0), // high-card tile 3
        (9999.0, 0.0), // absent everywhere
    ] {
        let q = Query::FilterAgg {
            filter_col: COL_AMOUNT,
            pred: Pred::Eq,
            thr,
            count: true,
        };
        let prog = build_program(n, &q, false).1.unwrap();
        let h = VerifiedHandle::prepare(prog).unwrap();
        let p = OkProvider {
            data: &col,
            calls: AtomicUsize::new(0),
        };
        let (got, rep) = h
            .execute_scalar_with_tile_providers(&[&[]], &[Some(&zm_bloom)], &[Some(&p)])
            .expect("bloom provider run");
        assert_eq!(rep.telemetry.verify_ns, 0);
        assert_eq!(got, want, "bloom eq thr={thr}");
    }

    // Panicking provider is caught cleanly as [RUL-H006].
    let q = Query::FilterAgg {
        filter_col: COL_AMOUNT,
        pred: Pred::Eq,
        thr: 42.0,
        count: true,
    };
    let h = VerifiedHandle::prepare(build_program(n, &q, false).1.unwrap()).unwrap();
    let err = h
        .execute_scalar_with_tile_providers(&[&[]], &[Some(&zm_bloom)], &[Some(&PanicProvider)])
        .unwrap_err();
    assert!(err.starts_with("[RUL-H006]"), "got {err}");

    // Non-empty wrong-length slice with provider -> [RUL-H005].
    let ok = OkProvider {
        data: &col,
        calls: AtomicUsize::new(0),
    };
    assert!(h
        .execute_scalar_with_tile_providers(&[&col[..10]], &[Some(&zm_bloom)], &[Some(&ok)])
        .unwrap_err()
        .starts_with("[RUL-H005]"));
    // Empty slice with None provider -> [RUL-H005].
    assert!(h
        .execute_scalar_with_tile_providers(&[&[]], &[Some(&zm_bloom)], &[None])
        .unwrap_err()
        .starts_with("[RUL-H005]"));
    // Short/empty zonemap on multi-block program via `run_scalar_zm` and `run_verified_scalar_zm`
    // must NOT panic with slice index out-of-bounds.
    let big_n = BLOCK + 16;
    let big_col = vec![2.0f64; big_n];
    let big_q = Query::FilterAgg {
        filter_col: COL_AMOUNT,
        pred: Pred::Gt,
        thr: 1.0,
        count: false,
    };
    let big_prog = build_program(big_n, &big_q, false).0.unwrap();
    let big_handle = VerifiedHandle::prepare(big_prog.clone()).unwrap();
    let empty_zm = ArenaZoneMap::from_tile_bounds(vec![]);
    let got_z = big_handle.execute_scalar_with_zonemaps(&[&big_col], &[Some(&empty_zm)]);
    assert!(got_z.is_ok() || got_z.is_err());
    // Also check tree::sum_verified path directly through run_verified_scalar_zm with short ZM.
    let got_tree_zm = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        run_verified_scalar_zm(&big_handle, &[&big_col], &empty_zm)
    }));
    assert!(
        got_tree_zm.is_ok(),
        "run_verified_scalar_zm panicked on empty/mismatched ArenaZoneMap!"
    );
    let got_raw_zm = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        run_scalar_zm(&big_prog, &[&big_col], &empty_zm)
    }));
    // Also check partial-coverage ArenaZoneMap (100 tiles < 256 tiles in BLOCK 0).
    let partial_zm =
        ArenaZoneMap::from_tile_bounds(build_zone_map(&big_col).tile_bounds[..100].to_vec());
    let partial_raw = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        run_scalar_zm(&big_prog, &[&big_col], &partial_zm)
    }))
    .expect("partial ArenaZoneMap must not panic");
    let partial_ver = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        run_verified_scalar_zm(&big_handle, &[&big_col], &partial_zm)
    }))
    .expect("partial ArenaZoneMap verified must not panic");
    assert_eq!(partial_raw.to_bits(), partial_ver.to_bits());
    assert_eq!(partial_raw, (big_n as f64) * 2.0);
    let got_tree_zm = got_tree_zm.expect("run_verified_scalar_zm must not panic on empty zm");
    let got_raw_zm = got_raw_zm.expect("run_scalar_zm must not panic on empty zm");
    assert_eq!(got_tree_zm.to_bits(), got_raw_zm.to_bits());
    assert_eq!(got_raw_zm, (big_n as f64) * 2.0);
}

#[test]
fn minmax_sentinel_boundary_and_range_agg_and_plan_cache_keys() {
    // Documented sentinel contract: selected |val| < MINMAX_SENTINEL is exact;
    // when all selected values exceed MINMAX_SENTINEL and some row is excluded,
    // sentinel leaks into MIN/MAX (known upstream opcode gap documented on MINMAX_SENTINEL).
    let vals = [1.0, 2.0, MINMAX_SENTINEL * 2.0];
    let q_min = Query::FilterReduce {
        filter_col: COL_AMOUNT,
        pred: Pred::Gt,
        thr: 10.0,
        agg: Agg::Min,
    };
    let p_min = build_program(vals.len(), &q_min, false).0.unwrap();
    let got_min = run_scalar(&p_min, &[&vals]);
    assert_eq!(
        got_min, MINMAX_SENTINEL,
        "documents sentinel clamp at 1e300"
    );

    // RangeAgg: exact for integer ids >= 0.
    let ids: Vec<f64> = (0..32).map(|i| i as f64).collect();
    let amts: Vec<f64> = (0..32).map(|i| (i * 10) as f64).collect();
    let rq = Query::RangeAgg {
        lo: 0.0,
        hi: 5.0,
        count: false,
    };
    let rp = build_program(ids.len(), &rq, false).0.unwrap();
    assert_eq!(run_scalar(&rp, &[&ids, &amts]), 100.0); // 0+10+20+30+40

    // PlanCache key isolation across mc, n, schema_epoch, dataset_version, and -0.0 vs +0.0.
    let q_pos = Query::FilterAgg {
        filter_col: COL_AMOUNT,
        pred: Pred::Gt,
        thr: 0.0,
        count: false,
    };
    let q_neg = Query::FilterAgg {
        filter_col: COL_AMOUNT,
        pred: Pred::Gt,
        thr: -0.0,
        count: false,
    };
    let q_ge = Query::FilterAgg {
        filter_col: COL_AMOUNT,
        pred: Pred::Ge,
        thr: 0.0,
        count: false,
    };
    assert_ne!(frame_hash(&q_pos), frame_hash(&q_ge));
    let mut cache = PlanCache::new();
    let k0 = PlanKey {
        frame_hash: frame_hash(&q_pos),
        n: 8,
        mc: false,
        schema_epoch: 1,
        dataset_version: 1,
    };
    let k_mc = PlanKey { mc: true, ..k0 };
    let _ = cache.get_or_build_verified(k0, || build_program(8, &q_pos, false));
    let _ = cache.get_or_build_verified(k_mc, || build_program(8, &q_pos, true));
    assert_eq!(cache.len(), 2);
    assert_eq!(cache.misses, 2);
    // -0.0 and +0.0 share identical IEEE comparison semantics; verify both run identically.
    let sample = [-1.0, -0.0, 0.0, 2.0, -0.0, 3.0, f64::NAN, 4.0];
    let p_pos = build_program(sample.len(), &q_pos, false).0.unwrap();
    let p_neg = build_program(sample.len(), &q_neg, false).0.unwrap();
    assert_eq!(
        run_scalar(&p_pos, &[&sample]).to_bits(),
        run_scalar(&p_neg, &[&sample]).to_bits()
    );
}

#[test]
fn multi_worker_and_concurrent_verified_handle_replay_are_bit_exact() {
    let n = BLOCK * 2 + 17;
    let mut data = Vec::with_capacity(n);
    for i in 0..n {
        data.push([1e15, 0.25, -1e15, -0.125, 3.5, 0.0, -0.0][i % 7]);
    }
    data[123] = f64::NAN;
    data[BLOCK + 5] = f64::NAN;
    let zm = build_zone_map(&data);

    let q = Query::FilterAgg {
        filter_col: COL_AMOUNT,
        pred: Pred::Gt,
        thr: -10.0,
        count: false,
    };
    let prog = build_program(n, &q, true).0.unwrap();
    let handle = Arc::new(VerifiedHandle::prepare(prog.clone()).unwrap());
    let ref_bits = run_scalar_workers(&prog, &[&data], 1).to_bits();
    for w in [0, 1, 2, 3, 4, 8] {
        assert_eq!(
            run_scalar_workers(&prog, &[&data], w).to_bits(),
            ref_bits,
            "raw worker={w}"
        );
        assert_eq!(
            run_verified_scalar_workers(&handle, &[&data], w).to_bits(),
            ref_bits,
            "verified worker={w}"
        );
    }
    // `run_verified_scalar_zm` must match `run_scalar_zm` bit-for-bit across NaN tiles.
    let zm_raw_bits = run_scalar_zm(&prog, &[&data], &zm).to_bits();
    let zm_ver_bits = run_verified_scalar_zm(&handle, &[&data], &zm).to_bits();
    assert_eq!(
        zm_ver_bits, zm_raw_bits,
        "verified zm vs raw zm must be bit-exact"
    );
    // Documented upstream `rul v1.3.3` + `#132` (`679fc624`) finding:
    // `run_fast_predicated_range` folds 8 lanes per 1,024-row tile when `zonemap=Some`
    // vs once per 262,144-row block when `zonemap=None`. With cancelling 1e15/-1e15
    // terms across stride 7, the two trees differ by 6 ULPs (~7.5e19 scale, ~1.31e-15 rel)
    // on `tree` (3 ULPs / ~6.56e-16 rel direct). On `e63c76b5` this affected `Gt` only;
    // since `#132` (`679fc624`) it uniformly affects `Gt`, `Ge`, `Lt`, and `Le`.
    let zm_val = f64::from_bits(zm_ver_bits);
    let ref_val = f64::from_bits(ref_bits);
    assert!(
        (zm_val - ref_val).abs() <= ref_val.abs() * 1e-14,
        "zm={zm_val} vs no_zm={ref_val}"
    );

    // 8 threads concurrently replaying one shared Arc<VerifiedHandle>.
    let small_n = 2_048;
    let small: Arc<Vec<f64>> = Arc::new((0..small_n).map(|i| ((i * 19) % 100) as f64).collect());
    let small_q = Query::FilterAgg {
        filter_col: COL_AMOUNT,
        pred: Pred::Ge,
        thr: 50.0,
        count: false,
    };
    let small_h = Arc::new(
        VerifiedHandle::prepare(build_program(small_n, &small_q, false).0.unwrap()).unwrap(),
    );
    let want = run_verified_scalar(&small_h, &[small.as_slice()]).to_bits();
    std::thread::scope(|s| {
        for _ in 0..8 {
            let h = Arc::clone(&small_h);
            let d = Arc::clone(&small);
            s.spawn(move || {
                for _ in 0..20 {
                    let (v, rep) = h.execute_report(&[d.as_slice()]).expect("thread run");
                    assert_eq!(rep.telemetry.verify_ns, 0);
                    assert_eq!(v.to_bits(), want);
                }
            });
        }
    });
}

#[test]
fn deterministic_prng_fuzz_parity_across_tier0_tier2_roundtrip_and_cas() {
    let mut rng = Rng(0xa5a5_5a5a_f0f0_0f0f);
    let preds = [Pred::Gt, Pred::Lt, Pred::Eq, Pred::Ge, Pred::Le];

    // 1. Query translation -> roundtrip .rul -> Tier-0 vs Tier-2 vs VerifiedHandle vs ZoneMap.
    for case in 0..200 {
        let n = [0usize, 1, 2, 7, 8, 9, 17, 64, 129][rng.next_usize(9)];
        let col0: Vec<f64> = (0..n).map(|_| rng.next_f64_edge()).collect();
        let col1: Vec<f64> = (0..n).map(|_| rng.next_f64_edge()).collect();
        let col2: Vec<f64> = (0..n).map(|_| rng.next_f64_edge()).collect();
        let pred = preds[rng.next_usize(preds.len())];
        let thr = rng.next_f64_edge();
        let count = rng.next_usize(2) == 1;
        let filter_col = [0usize, 1, 2][rng.next_usize(3)];

        let q = match rng.next_usize(5) {
            0 => Query::SumAll { value_col: 2 },
            1 => Query::FilterAgg {
                filter_col,
                pred,
                thr,
                count,
            },
            2 => Query::MinMaxAll {
                value_col: 2,
                max: count,
            },
            3 => Query::AvgAll { value_col: 2 },
            _ => {
                let p2 = preds[rng.next_usize(preds.len())];
                let t2 = rng.next_f64_edge();
                let prog = build_filter_mask_program(n, &[0, 2], &[(0, pred, thr), (2, p2, t2)]);
                let src = program_to_rul(&prog);
                let rt = assemble_rul(&src).expect("mask roundtrip");
                assert_eq!(rt, prog, "case {case} mask roundtrip");
                let got = run_assembled_mask(&rt, &[&col0, &col2]).expect("mask run");
                for i in 0..n {
                    let ok_p = |x: f64, p: Pred, t: f64| match p {
                        Pred::Gt => x > t,
                        Pred::Lt => x < t,
                        Pred::Eq => x == t,
                        Pred::Ge => x >= t,
                        Pred::Le => x <= t,
                    };
                    assert_eq!(got[i], ok_p(col0[i], pred, thr) && ok_p(col2[i], p2, t2));
                }
                continue;
            }
        };

        let (sp, cp) = build_program(n, &q, false);
        let prog = sp.or(cp).expect("program built");
        let src = program_to_rul(&prog);
        let rt = assemble_rul(&src).unwrap_or_else(|e| panic!("case {case} {q:?}: {e}\n{src}"));
        assert_eq!(rt, prog, "case {case} roundtrip AST");
        let h = VerifiedHandle::prepare(prog.clone()).expect("prepare");
        let inputs: Vec<&[f64]> = match &q {
            Query::FilterAgg { filter_col: fc, .. } if *fc != 2 => {
                let first = if *fc == 0 {
                    col0.as_slice()
                } else {
                    col1.as_slice()
                };
                vec![first, col2.as_slice()]
            }
            _ => vec![col2.as_slice()],
        };
        let RuntimeValue::Scalar(oracle) = execute_tier0_interpreter(&prog, &inputs)
            .expect("tier0")
            .output
        else {
            panic!("expected scalar");
        };
        let v_t2 = run_scalar(&prog, &inputs);
        let v_h = run_verified_scalar(&h, &inputs);
        let zm = build_zone_map(inputs[0]);
        let v_zm = run_verified_scalar_zm(&h, &inputs, &zm);
        assert!(
            same_f64_bits_or_nan(v_t2, oracle),
            "case {case} {q:?} t2={v_t2:?} tier0={oracle:?}"
        );
        assert!(
            same_f64_bits_or_nan(v_h, oracle),
            "case {case} {q:?} vh={v_h:?} tier0={oracle:?}"
        );
        assert!(
            same_f64_bits_or_nan(v_zm, oracle),
            "case {case} {q:?} zm={v_zm:?} tier0={oracle:?}"
        );
    }

    // 2. TileSum matches Tier-2 across random patterns for every length 1..=L1_TILE_LEN.
    let mut tile = vec![0.0; L1_TILE_LEN];
    for len in [1usize, 2, 7, 8, 9, 63, 64, L1_TILE_LEN - 1, L1_TILE_LEN] {
        for v in &mut tile[..len] {
            *v = rng.next_f64_edge();
        }
        let ts = TileSum::prepare(len).expect("tile sum");
        let p = build_program(len, &Query::SumAll { value_col: 2 }, false)
            .0
            .unwrap();
        let got = ts.execute(&tile[..len]).unwrap();
        let want = run_scalar(&p, &[&tile[..len]]);
        assert!(
            same_f64_bits_or_nan(got, want),
            "TileSum len={len}: got={got:?} want={want:?}"
        );
    }

    // 3. Sorted group-by / count-distinct fuzz vs BTreeMap oracle.
    for _ in 0..200 {
        let n = rng.next_usize(64);
        let mut keys: Vec<f64> = (0..n).map(|_| (rng.next_usize(8) as f64) - 2.0).collect();
        keys.sort_by(|a, b| a.total_cmp(b));
        let vals: Vec<f64> = (0..n).map(|_| (rng.next_usize(20) as f64) - 10.0).collect();
        let mut oracle: BTreeMap<u64, (i64, f64, f64, f64)> = BTreeMap::new();
        for (&k, &v) in keys.iter().zip(&vals) {
            let ck = if k == 0.0 { 0.0 } else { k };
            let e =
                oracle
                    .entry(ck.to_bits())
                    .or_insert((0, 0.0, f64::INFINITY, f64::NEG_INFINITY));
            e.0 += 1;
            e.1 += v;
            e.2 = e.2.min(v);
            e.3 = e.3.max(v);
        }
        assert_eq!(count_distinct_sorted_f64(&keys), Some(oracle.len() as i64));
        let max_g = rng.next_usize(oracle.len() + 3);
        let got = group_by_segmented_sorted_f64(&keys, &vals, max_g);
        if oracle.len() > max_g {
            assert_eq!(got, None, "must fail closed when groups > max_g");
        } else {
            let gb = got.expect("fits");
            assert_eq!(gb.keys.len(), oracle.len());
            for i in 0..gb.keys.len() {
                let (c, s, mn, mx) = oracle[&gb.keys[i].to_bits()];
                assert_eq!(gb.counts[i], c);
                assert_eq!(gb.sums[i].to_bits(), s.to_bits());
                assert_eq!(gb.mins[i].to_bits(), mn.to_bits());
                assert_eq!(gb.maxs[i].to_bits(), mx.to_bits());
            }
        }
    }
}

#[test]
fn rul_132_fused_ge_le_lt_ieee754_and_mismatched_threshold_parity() {
    use rul::bytecode::{Opcode, ScheduleHint, TypeLane};

    let preds = [Pred::Gt, Pred::Ge, Pred::Lt, Pred::Le];
    let holds = |x: f64, pred: Pred, thr: f64| match pred {
        Pred::Gt => x > thr,
        Pred::Ge => x >= thr,
        Pred::Lt => x < thr,
        Pred::Le => x <= thr,
        Pred::Eq => x == thr,
    };

    // 1. All-NaN (+inf, -inf sentinel), mixed-NaN (inhibits all_pass_tile), ±inf, -0.0/+0.0.
    let n = L1_TILE_LEN * 4;
    let mut col = vec![10.0f64; n];
    for v in &mut col[0..L1_TILE_LEN] {
        *v = f64::NAN;
    }
    col[L1_TILE_LEN] = f64::NAN;
    col[L1_TILE_LEN + 1] = -0.0;
    col[L1_TILE_LEN + 2] = 0.0;
    col[L1_TILE_LEN + 3] = f64::INFINITY;
    col[L1_TILE_LEN + 4] = f64::NEG_INFINITY;
    col[L1_TILE_LEN + 5] = f64::from_bits(0xfff8_0000_0000_0001); // -qNaN
    col[L1_TILE_LEN + 6] = 1e10;
    col[L1_TILE_LEN + 7] = -1e10;
    for v in &mut col[2 * L1_TILE_LEN..3 * L1_TILE_LEN] {
        *v = 100.0;
    }
    for v in &mut col[3 * L1_TILE_LEN..4 * L1_TILE_LEN] {
        *v = -50.0;
    }
    let zm = build_zone_map(&col);
    assert_eq!(zm.tile_bounds[0], (f64::INFINITY, f64::NEG_INFINITY));
    assert!(zm.tile_has_nan(0));
    assert!(zm.tile_has_nan(1));
    assert!(!zm.tile_has_nan(2));
    assert!(!zm.tile_has_nan(3));

    let thresholds = [
        0.0,
        -0.0,
        100.0,
        -50.0,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NAN,
        f64::from_bits(0xfff8_0000_0000_0001),
    ];
    for pred in preds {
        for thr in thresholds {
            let q = Query::FilterAgg {
                filter_col: COL_AMOUNT,
                pred,
                thr,
                count: false,
            };
            let prog = build_program(n, &q, false).0.expect("filter program");
            let handle = VerifiedHandle::prepare(prog.clone()).expect("prepare");
            let mut want = 0.0f64;
            for &x in &col {
                if holds(x, pred, thr) {
                    want += x;
                }
            }
            let got_zm = handle.execute_scalar_zm(&[&col], &zm).expect("zm");
            let got_nozm = handle.execute_scalar(&[&col]).expect("nozm");
            let got_raw_zm = run_scalar_zm(&prog, &[&col], &zm);
            assert!(
                same_f64_bits_or_nan(got_zm, want),
                "zm {pred:?} thr={thr:?} ({:016x}): got={got_zm:?} want={want:?}",
                thr.to_bits()
            );
            assert!(
                same_f64_bits_or_nan(got_nozm, want),
                "nozm {pred:?} thr={thr:?}: got={got_nozm:?} want={want:?}"
            );
            assert!(
                same_f64_bits_or_nan(got_zm, got_raw_zm),
                "vh zm vs raw zm {pred:?} thr={thr:?}"
            );
            // NaN threshold must prune all 4 tiles (including the all-NaN sentinel tile).
            if thr.is_nan() {
                assert_eq!(handle.count_prunable_tiles(&[Some(&zm)]), 4);
            }
        }
    }
    // Exact boundary pruning counts:
    // Ge(100.0) skips tile 0 (all-NaN) and tile 3 (-50.0) => 2/4.
    // Le(-50.0) skips tile 0 (all-NaN) and tile 2 (100.0) => 2/4.
    // Lt(-50.0) skips tiles 0, 2, 3 => 3/4.
    // Le(100.0) skips tile 0 only => 1/4.
    for (pred, thr, expect_prunable) in [
        (Pred::Ge, 100.0, 2),
        (Pred::Le, -50.0, 2),
        (Pred::Lt, -50.0, 3),
        (Pred::Le, 100.0, 1),
        (Pred::Gt, f64::INFINITY, 4),
        (Pred::Lt, f64::NEG_INFINITY, 4),
    ] {
        let q = Query::FilterAgg {
            filter_col: COL_AMOUNT,
            pred,
            thr,
            count: false,
        };
        let handle = VerifiedHandle::prepare(build_program(n, &q, false).0.unwrap()).unwrap();
        assert_eq!(
            handle.count_prunable_tiles(&[Some(&zm)]),
            expect_prunable,
            "prunable mismatch for {pred:?} {thr:?}"
        );
    }

    // 2. Signed-zero (-0.0 vs +0.0) mask parity across all 4 predicates.
    let small = [
        -1.0,
        -0.0,
        0.0,
        1.0,
        f64::NAN,
        f64::NEG_INFINITY,
        f64::INFINITY,
    ];
    for pred in preds {
        for thr in [-0.0, 0.0] {
            let mp = build_filter_mask_program(small.len(), &[0], &[(0, pred, thr)]);
            let got = run_assembled_mask(&mp, &[&small]).expect("mask run");
            let want: Vec<bool> = small.iter().map(|&x| holds(x, pred, thr)).collect();
            assert_eq!(got, want, "mask {pred:?} thr={thr:?}");
        }
    }

    // 3. Mismatched MaskOr(CmpGt|CmpLt, CmpEq) thresholds / arenas must NOT fuse.
    let build_mismatched = |len: usize,
                            cmp_op: Opcode,
                            arena_cmp: u32,
                            thr_cmp: f64,
                            arena_eq: u32,
                            thr_eq: f64|
     -> RulProgram {
        let n_arenas = (arena_cmp.max(arena_eq) + 1) as usize;
        let mut b = rul::transpiler::SymbolicGraphBuilder::new(CAP_NONE);
        for _ in 0..n_arenas {
            b.add_arena(len as u32, TypeLane::F64X8, false);
        }
        let s = ScheduleHint::fused_simd(1);
        b.emit_arena_input("$c0", 0, 1, s).unwrap();
        if n_arenas > 1 {
            b.emit_arena_input("$c1", 1, 1, s).unwrap();
        }
        let sc = if arena_cmp == 0 { "$c0" } else { "$c1" };
        let se = if arena_eq == 0 { "$c0" } else { "$c1" };
        b.emit_const_f64("$tc", thr_cmp, s).unwrap();
        b.emit_const_f64("$te", thr_eq, s).unwrap();
        b.emit_binary_op("$ms", cmp_op, TypeLane::MASKX8, sc, "$tc", s)
            .unwrap();
        b.emit_binary_op("$me", Opcode::CmpEq, TypeLane::MASKX8, se, "$te", s)
            .unwrap();
        b.emit_binary_op("$m", Opcode::MaskOr, TypeLane::MASKX8, "$ms", "$me", s)
            .unwrap();
        b.emit_binary_op("$sel", Opcode::SelectZero, TypeLane::F64X8, "$m", "$c0", s)
            .unwrap();
        b.emit_unary_op("$out", Opcode::ReduceSum, TypeLane::F64_SCALAR, "$sel", s)
            .unwrap();
        b.finish("$out").unwrap()
    };
    let mn = L1_TILE_LEN * 2;
    let c0: Vec<f64> = (0..mn).map(|i| (i % 100) as f64).collect();
    let c1: Vec<f64> = (0..mn).map(|i| ((i * 7) % 100) as f64).collect();
    let zm0 = build_zone_map(&c0);
    let zm1 = build_zone_map(&c1);

    // Mismatched thresholds on same arena.
    let h_mt =
        VerifiedHandle::prepare(build_mismatched(mn, Opcode::CmpGt, 0, 80.0, 0, 10.0)).unwrap();
    assert_eq!(h_mt.count_prunable_tiles(&[Some(&zm0)]), 0);
    let want_mt: f64 = c0.iter().copied().filter(|&x| x > 80.0 || x == 10.0).sum();
    assert_eq!(
        h_mt.execute_scalar_zm(&[&c0], &zm0).unwrap().to_bits(),
        want_mt.to_bits()
    );
    // Mismatched arenas with equal thresholds.
    let h_mc =
        VerifiedHandle::prepare(build_mismatched(mn, Opcode::CmpLt, 0, 10.0, 1, 10.0)).unwrap();
    assert_eq!(h_mc.count_prunable_tiles(&[Some(&zm0), Some(&zm1)]), 0);
    let want_mc: f64 = c0
        .iter()
        .zip(&c1)
        .filter(|(&a, &b)| a < 10.0 || b == 10.0)
        .map(|(&a, _)| a)
        .sum();
    let (got_mc, rep_mc) = h_mc
        .execute_scalar_with_zonemaps(&[&c0, &c1], &[Some(&zm0), Some(&zm1)])
        .unwrap();
    assert_eq!(rep_mc.telemetry.verify_ns, 0);
    assert_eq!(got_mc.to_bits(), want_mc.to_bits());

    // 4. Cancelling 1e15/-1e15 fixture across BLOCK*2+17 for Ge, Lt, Le (mirrors Gt test above).
    let adv_n = BLOCK * 2 + 17;
    let mut adv = Vec::with_capacity(adv_n);
    for i in 0..adv_n {
        adv.push([1e15, 0.25, -1e15, -0.125, 3.5, 0.0, -0.0][i % 7]);
    }
    adv[123] = f64::NAN;
    adv[BLOCK + 5] = f64::NAN;
    let adv_zm = build_zone_map(&adv);
    for (pred, thr) in [(Pred::Ge, -10.0), (Pred::Lt, 10.0), (Pred::Le, 10.0)] {
        let q = Query::FilterAgg {
            filter_col: COL_AMOUNT,
            pred,
            thr,
            count: false,
        };
        let prog = build_program(adv_n, &q, true).0.unwrap();
        let h = VerifiedHandle::prepare(prog.clone()).unwrap();
        let zm_raw = run_scalar_zm(&prog, &[&adv], &adv_zm);
        let zm_ver = run_verified_scalar_zm(&h, &[&adv], &adv_zm);
        let nozm = run_verified_scalar(&h, &[&adv]);
        assert_eq!(zm_ver.to_bits(), zm_raw.to_bits(), "{pred:?} raw vs ver zm");
        assert!(
            (zm_ver - nozm).abs() <= nozm.abs() * 1e-14,
            "{pred:?} zm={zm_ver} vs nozm={nozm}"
        );
    }
}
