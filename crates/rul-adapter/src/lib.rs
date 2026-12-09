//! rulite-rul — the ONLY native crate that depends on `rul`.
//!
//! Everything that touches rul lives here: translating a typed
//! [`Query`] into a real rul `.rl` program using rul's own
//! `SymbolicGraphBuilder`, verifying it with rul's `verify_program`,
//! and running it on rul's Tier-2 fused columnar engine
//! (`execute_tier2_fused` / `execute_tier2_with_zonemap`). If rul's API
//! changes, this is the only crate that has to move.
//!
//! One rul columnar program has exactly ONE scalar output, so COUNT+SUM
//! in one SQL statement becomes TWO rul programs here. That asymmetry
//! is part of the findings — see the project README.

use rul::bytecode::{ExecPolicy, Opcode, ScheduleHint, TypeLane, CAP_NONE};
use rul::engine::execute_tier2_fused;
use rulite_frames::{arena_of, layout, Pred, Query};

pub use rul::bytecode::RulProgram;
pub use rul::engine::ArenaZoneMap;

/// Build a zone map over one column (for `execute_tier2_with_zonemap`).
pub fn build_zone_map(col: &[f64]) -> ArenaZoneMap {
    ArenaZoneMap::build(col)
}

/// Verify a built program with rul's verifier.
pub fn verify_program(prog: &RulProgram) -> Result<(), String> {
    rul::verifier::verify_program(prog).map(|_| ()).map_err(|e| format!("{e:?}"))
}

/// Serialised `.rl` size of a built program, in bytes.
pub fn program_size_bytes(prog: &RulProgram) -> usize {
    prog.to_rl_bytes().len()
}

/// v3 (audit DO NOW #3): MultiCore gate. The audit measured rul's
/// MultiCore schedule at +29-39% SLOWER than single-core at 1M rows on a
/// shared VM: the engine spawns up to 8 scoped threads per execute and
/// only engages at >=16,384 elements, so thread-spawn cost beats the
/// parallel gain unless the work per execute is large AND real cores
/// exist. Policy: multicore is allowed only for very large inputs on
/// machines reporting >=4-way parallelism; everything else runs the
/// fused single-core path. Callers that want the raw comparison can
/// still build mc programs explicitly (the benchmark keeps those rows,
/// labelled as diagnostics). (Later measurements refined this: the loss
/// is shape-dependent — see docs/parallel_and_wasm_2026-12-09.md — the
/// gate stays as the conservative default.)
pub fn mc_allowed(n: usize) -> bool {
    let cores = std::thread::available_parallelism().map(|v| v.get()).unwrap_or(1);
    n >= 4_000_000 && cores >= 4
}

fn sched_mc() -> ScheduleHint {
    ScheduleHint { fusion_group: 1, policy: ExecPolicy::MultiCore }
}

fn builder(n: u32, ncols: usize, mc: bool) -> (rul::transpiler::SymbolicGraphBuilder, ScheduleHint) {
    let mut b = rul::transpiler::SymbolicGraphBuilder::new(CAP_NONE);
    for _ in 0..ncols {
        b.add_arena(n, TypeLane::F64X8, false);
    }
    let s = if mc { sched_mc() } else { ScheduleHint::fused_simd(1) };
    (b, s)
}

fn input(b: &mut rul::transpiler::SymbolicGraphBuilder, label: &str, arena: u32, s: ScheduleHint) {
    b.emit_arena_input(label, arena, 1, s).expect("arena input");
}

/// Translate a query into rul program(s). Returns (sum_program,
/// count_program); exactly one is Some for filter-like queries, only
/// sum for SumAll/PointLookup.
pub fn build_program(n: usize, q: &Query, mc: bool) -> (Option<RulProgram>, Option<RulProgram>) {
    let n32 = n as u32;
    let wrap = |p: RulProgram, count: bool| if count { (None, Some(p)) } else { (Some(p), None) };
    match *q {
        Query::SumAll { value_col } => {
            let (mut b, s) = builder(n32, layout(q).len(), mc);
            input(&mut b, "$v", arena_of(q, value_col), s);
            b.emit_unary_op("$sum", Opcode::ReduceSum, TypeLane::F64_SCALAR, "$v", s).expect("reduce");
            (Some(b.finish("$sum").expect("finish")), None)
        }
        Query::FilterAgg { filter_col, pred, thr, count } => {
            let (mut b, s) = builder(n32, layout(q).len(), mc);
            input(&mut b, "$f", arena_of(q, filter_col), s);
            if filter_col != 2 {
                input(&mut b, "$amt", arena_of(q, 2), s);
            }
            b.emit_const_f64("$thr", thr, s).expect("const");
            let op = match pred { Pred::Gt => Opcode::CmpGt, Pred::Lt => Opcode::CmpLt, Pred::Eq => Opcode::CmpEq };
            b.emit_binary_op("$m", op, TypeLane::MASKX8, "$f", "$thr", s).expect("cmp");
            let val_sym = if filter_col == 2 { "$f" } else { "$amt" };
            if count {
                b.emit_const_f64("$one", 1.0, s).expect("one");
                b.emit_binary_op("$sel", Opcode::SelectZero, TypeLane::F64X8, "$m", "$one", s).expect("sel");
            } else {
                b.emit_binary_op("$sel", Opcode::SelectZero, TypeLane::F64X8, "$m", val_sym, s).expect("sel");
            }
            b.emit_unary_op("$sum", Opcode::ReduceSum, TypeLane::F64_SCALAR, "$sel", s).expect("reduce");
            wrap(b.finish("$sum").expect("finish"), count)
        }
        Query::RangeAgg { lo, hi, count } => {
            let (mut b, s) = builder(n32, layout(q).len(), mc);
            input(&mut b, "$id", arena_of(q, 0), s);
            input(&mut b, "$amt", arena_of(q, 2), s);
            b.emit_const_f64("$lo", lo - 1.0, s).expect("lo"); // id > lo-1 <=> id >= lo for integer ids
            b.emit_const_f64("$hi", hi, s).expect("hi");
            b.emit_binary_op("$mlo", Opcode::CmpGt, TypeLane::MASKX8, "$id", "$lo", s).expect("cmplo");
            b.emit_binary_op("$mhi", Opcode::CmpLt, TypeLane::MASKX8, "$id", "$hi", s).expect("cmphi");
            b.emit_binary_op("$m", Opcode::MaskAnd, TypeLane::MASKX8, "$mlo", "$mhi", s).expect("and");
            if count {
                b.emit_const_f64("$one", 1.0, s).expect("one");
                b.emit_binary_op("$sel", Opcode::SelectZero, TypeLane::F64X8, "$m", "$one", s).expect("sel");
            } else {
                b.emit_binary_op("$sel", Opcode::SelectZero, TypeLane::F64X8, "$m", "$amt", s).expect("sel");
            }
            b.emit_unary_op("$sum", Opcode::ReduceSum, TypeLane::F64_SCALAR, "$sel", s).expect("reduce");
            wrap(b.finish("$sum").expect("finish"), count)
        }
        Query::GroupAgg { group, count } => {
            let (mut b, s) = builder(n32, layout(q).len(), mc);
            input(&mut b, "$cat", arena_of(q, 1), s);
            input(&mut b, "$amt", arena_of(q, 2), s);
            b.emit_const_f64("$g", group, s).expect("g");
            b.emit_binary_op("$m", Opcode::CmpEq, TypeLane::MASKX8, "$cat", "$g", s).expect("cmp");
            if count {
                b.emit_const_f64("$one", 1.0, s).expect("one");
                b.emit_binary_op("$sel", Opcode::SelectZero, TypeLane::F64X8, "$m", "$one", s).expect("sel");
            } else {
                b.emit_binary_op("$sel", Opcode::SelectZero, TypeLane::F64X8, "$m", "$amt", s).expect("sel");
            }
            b.emit_unary_op("$sum", Opcode::ReduceSum, TypeLane::F64_SCALAR, "$sel", s).expect("reduce");
            wrap(b.finish("$sum").expect("finish"), count)
        }
        Query::PointLookup { target_id } => {
            // rul's columnar engine has NO index. This is a full scan whose
            // SUM over a unique-id equality mask returns the amount (valid
            // because exactly one row matches and amounts > 0). It is a
            // scan, NOT an index lookup — see README.
            let (mut b, s) = builder(n32, layout(q).len(), mc);
            input(&mut b, "$id", arena_of(q, 0), s);
            input(&mut b, "$amt", arena_of(q, 2), s);
            b.emit_const_f64("$t", target_id, s).expect("t");
            b.emit_binary_op("$m", Opcode::CmpEq, TypeLane::MASKX8, "$id", "$t", s).expect("cmp");
            b.emit_binary_op("$sel", Opcode::SelectZero, TypeLane::F64X8, "$m", "$amt", s).expect("sel");
            b.emit_unary_op("$sum", Opcode::ReduceSum, TypeLane::F64_SCALAR, "$sel", s).expect("reduce");
            (Some(b.finish("$sum").expect("finish")), None)
        }
    }
}

/// Execute a program on the Tier-2 fused engine and return its scalar
/// output. (rul re-verifies inside every execute — measured in the
/// perf audit at 1.4–1.9 µs for 1M-row scans.)
pub fn run_scalar(prog: &RulProgram, inputs: &[&[f64]]) -> f64 {
    let rep = execute_tier2_fused(prog, inputs).expect("rul tier2 execution");
    match rep.output {
        rul::engine::RuntimeValue::Scalar(v) => v,
        other => panic!("expected scalar output, got {other:?}"),
    }
}

/// Execute with a zone map (tile skipping) over the arena-0 column.
pub fn run_scalar_zm(prog: &RulProgram, inputs: &[&[f64]], zm: &ArenaZoneMap) -> f64 {
    let rep = rul::engine::execute_tier2_with_zonemap(prog, inputs, Some(zm)).expect("rul tier2+zonemap");
    match rep.output {
        rul::engine::RuntimeValue::Scalar(v) => v,
        other => panic!("expected scalar output, got {other:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rulite_frames::Pred;

    #[test]
    fn sum_program_verifies_and_runs_exactly() {
        let col: Vec<f64> = (1..=1_000).map(|i| i as f64).collect();
        let q = Query::SumAll { value_col: 2 };
        let (sum_prog, count_prog) = build_program(col.len(), &q, false);
        let prog = sum_prog.expect("sum program");
        assert!(count_prog.is_none());
        verify_program(&prog).expect("verify");
        assert_eq!(run_scalar(&prog, &[&col]), 500_500.0);
        assert!(program_size_bytes(&prog) > 0);
    }

    #[test]
    fn filter_program_counts_and_sums() {
        let amt: Vec<f64> = (0..1_000).map(|i| (i % 100) as f64).collect();
        let thr = 90.0;
        let want_count = amt.iter().filter(|&&v| v > thr).count() as f64;
        let want_sum: f64 = amt.iter().filter(|&&v| v > thr).sum();
        let qs = Query::FilterAgg { filter_col: 2, pred: Pred::Gt, thr, count: false };
        let qc = Query::FilterAgg { filter_col: 2, pred: Pred::Gt, thr, count: true };
        let (ps, _) = build_program(amt.len(), &qs, false);
        let (_, pc) = build_program(amt.len(), &qc, false);
        assert_eq!(run_scalar(&ps.unwrap(), &[&amt]), want_sum);
        assert_eq!(run_scalar(&pc.unwrap(), &[&amt]), want_count);
    }

    #[test]
    fn mc_gate_rejects_small_inputs() {
        // The n-gate is deterministic regardless of machine core count.
        assert!(!mc_allowed(0));
        assert!(!mc_allowed(1_000_000));
        assert!(!mc_allowed(3_999_999));
    }
}
