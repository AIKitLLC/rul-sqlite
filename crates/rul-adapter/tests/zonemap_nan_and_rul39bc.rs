//! Heavy IEEE-754 NaN-soundness, multi-block tree reduction, and `rul@39bc11d8`
//! Phase 4 `ArenaZoneMap` verification tests for `rulite-rul`.

use rul::engine::{execute_tier2_fused, ArenaZoneMap, RuntimeValue, L1_TILE_LEN};
use rulite_frames::{Pred, Query};
use rulite_rul::{
    build_program, build_zone_map, run_scalar_workers, run_scalar_zm, run_verified_scalar_zm,
    AmountGt, VerifiedHandle,
};

const BLOCK: usize = 256 * L1_TILE_LEN;

fn oracle_tier2(prog: &rul::bytecode::RulProgram, inputs: &[&[f64]]) -> f64 {
    match execute_tier2_fused(prog, inputs).unwrap().output {
        RuntimeValue::Scalar(v) => v,
        other => panic!("expected scalar, got {other:?}"),
    }
}

#[test]
fn zonemap_nan_tiles_and_multiblock_reductions_are_bit_exact() {
    // Span > 1 BLOCK (262,144 + 1,037 rows) so both full block + tail block + tree merge fire!
    let n = BLOCK + L1_TILE_LEN + 13;
    let mut keys = vec![0.0f64; n];
    let mut vals = vec![0.0f64; n];
    for i in 0..n {
        keys[i] = ((i % 97) as f64) - 20.0;
        vals[i] = [1.5, -0.25, 3.0, 0.125, -2.0][i % 5];
    }
    // Inject NaNs in tile 0, a mid-block tile, an all-NaN tile, and the tail tile!
    keys[7] = f64::NAN;
    keys[10 * L1_TILE_LEN + 512] = f64::NAN;
    for item in &mut keys[20 * L1_TILE_LEN..21 * L1_TILE_LEN] {
        *item = f64::NAN;
    }
    keys[n - 3] = f64::NAN;

    let zm = build_zone_map(&keys);
    assert!(zm.tile_has_nan(0));
    assert!(zm.tile_has_nan(10));
    assert!(zm.tile_has_nan(20));
    assert!(zm.tile_has_nan(n / L1_TILE_LEN));
    assert!(!zm.tile_has_nan(1));

    // Test predicates that trigger BOTH all-pass (thr = -1000.0) and all-skip (thr = 1000.0)
    // and partial tiles (thr = 10.0, 0.0) — NaN tiles MUST NOT falsely all-pass!
    let specs = [
        (0usize, Pred::Gt, -1000.0, true),
        (0, Pred::Gt, 1000.0, true),
        (0, Pred::Gt, 10.0, true),
        (0, Pred::Lt, 1000.0, true),
        (0, Pred::Eq, 0.0, true),
        (2, Pred::Gt, -1000.0, false),
        (2, Pred::Gt, 10.0, false),
    ];

    for (filter_col, pred, thr, want_count) in specs {
        let q = Query::FilterAgg {
            filter_col,
            pred,
            thr,
            count: want_count,
        };
        let (sum_prog, count_prog) = build_program(n, &q, true);
        let single_arena = filter_col == 2;

        if let Some(prog) = sum_prog {
            let handle = VerifiedHandle::prepare(prog.clone()).unwrap();
            let inputs: Vec<&[f64]> = if single_arena {
                vec![keys.as_slice()]
            } else {
                vec![keys.as_slice(), vals.as_slice()]
            };
            let unpruned = run_scalar_workers(&prog, &inputs, 1);
            let pruned_raw = run_scalar_zm(&prog, &inputs, &zm);
            let pruned_verified = run_verified_scalar_zm(&handle, &inputs, &zm);
            assert_eq!(
                pruned_raw.to_bits(),
                unpruned.to_bits(),
                "sum run_scalar_zm diverged on {q:?} with NaN tiles"
            );
            assert_eq!(
                pruned_verified.to_bits(),
                unpruned.to_bits(),
                "sum run_verified_scalar_zm diverged on {q:?} with NaN tiles"
            );
        }
        if let Some(prog) = count_prog {
            let handle = VerifiedHandle::prepare(prog.clone()).unwrap();
            let inputs: Vec<&[f64]> = if single_arena {
                vec![keys.as_slice()]
            } else {
                vec![keys.as_slice(), vals.as_slice()]
            };
            let unpruned = run_scalar_workers(&prog, &inputs, 1);
            let pruned_raw = run_scalar_zm(&prog, &inputs, &zm);
            let pruned_verified = run_verified_scalar_zm(&handle, &inputs, &zm);
            assert_eq!(
                pruned_raw.to_bits(),
                unpruned.to_bits(),
                "count run_scalar_zm diverged on {q:?} with NaN tiles"
            );
            assert_eq!(
                pruned_verified.to_bits(),
                unpruned.to_bits(),
                "count run_verified_scalar_zm diverged on {q:?} with NaN tiles"
            );
        }
    }
}

#[test]
fn amount_gt_with_nans_infinities_and_negatives_matches_naive_exactly() {
    let n = 4 * L1_TILE_LEN + 73;
    let mut vals = Vec::with_capacity(n);
    for i in 0..n {
        let v = match i % 11 {
            0 => f64::NAN,
            1 => f64::INFINITY,
            2 => f64::NEG_INFINITY,
            3 => -0.0,
            4 => 0.0,
            _ => (i % 50) as f64 - 15.0,
        };
        vals.push(v);
    }

    for thr in [-100.0, -0.5, 0.0, 10.0, 100.0] {
        let agt = AmountGt::prepare(&vals, thr).unwrap();
        assert!(
            !agt.is_packed(),
            "NaN/Inf/negative column must not use packed integer path"
        );
        let (got_count, got_sum) = agt.execute();
        let want_count = vals.iter().filter(|&&x| x > thr).count() as u64;
        assert_eq!(
            got_count, want_count,
            "AmountGt count mismatch at thr={thr}"
        );

        let (sum_prog, _) = build_program(
            n,
            &Query::FilterAgg {
                filter_col: 2,
                pred: Pred::Gt,
                thr,
                count: false,
            },
            false,
        );
        let want_sum = oracle_tier2(&sum_prog.unwrap(), &[&vals]);
        assert_eq!(
            got_sum.to_bits(),
            want_sum.to_bits(),
            "AmountGt sum mismatch at thr={thr}"
        );
    }
}

#[test]
fn zonemap_from_tile_bounds_preserves_nan_conservatism_vs_no_nan_fast_path() {
    let n = 3 * L1_TILE_LEN;
    let mut col = vec![5.0f64; n];
    col[L1_TILE_LEN + 42] = f64::NAN;

    let built = ArenaZoneMap::build(&col);
    assert!(!built.tile_has_nan(0));
    assert!(built.tile_has_nan(1));
    assert!(!built.tile_has_nan(2));

    let conservative = ArenaZoneMap::from_tile_bounds(built.tile_bounds.clone());
    assert!(conservative.tile_has_nan(0));
    assert!(conservative.tile_has_nan(1));

    let (_, count_prog) = build_program(
        n,
        &Query::FilterAgg {
            filter_col: 2,
            pred: Pred::Gt,
            thr: 0.0,
            count: true,
        },
        false,
    );
    let prog = count_prog.unwrap();
    let handle = VerifiedHandle::prepare(prog.clone()).unwrap();

    // Exact count must be `n - 1` (excluding the single NaN!).
    let expected = (n - 1) as f64;
    assert_eq!(run_scalar_zm(&prog, &[&col], &built), expected);
    assert_eq!(run_scalar_zm(&prog, &[&col], &conservative), expected);
    assert_eq!(run_verified_scalar_zm(&handle, &[&col], &built), expected);
    assert_eq!(
        run_verified_scalar_zm(&handle, &[&col], &conservative),
        expected
    );

    // Clean non-NaN column works identically with `from_tile_bounds_no_nan`.
    let clean = vec![5.0f64; n];
    let clean_zm = ArenaZoneMap::from_tile_bounds_no_nan(vec![(5.0, 5.0); 3]);
    assert!(!clean_zm.tile_has_nan(0));
    assert_eq!(
        run_verified_scalar_zm(&handle, &[&clean], &clean_zm),
        n as f64
    );
}
