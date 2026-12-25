//! rulite-rul — the ONLY native crate that depends on `rul`.
//!
//! Everything that touches rul lives here: translating a typed
//! [`Query`] into a real rul `.rl` program using rul's own
//! `SymbolicGraphBuilder`, verifying it with rul's `verify_program`,
//! and running it on rul's Tier-2 fused columnar engine
//! (`execute_tier2_fused` / `execute_tier2_with_zonemap`). If rul's API
//! changes, this is the only crate that has to move.
//!
//! Generic COUNT+SUM uses two scalar programs. [`AmountGt`] can encode
//! both in one exact reduction for bounded integer amounts.

mod count_sum;
mod tile_sum;
mod tree;
pub use count_sum::AmountGt;
pub use tile_sum::TileSum;

use std::sync::Arc;

use rul::bytecode::{ExecPolicy, Opcode, ScheduleHint, TypeLane, CAP_NONE};
use rul::engine::execute_tier2_fused;
use rulite_frames::{arena_of, layout, Agg, Pred, Query};

/// Sentinel magnitude for masked MIN/MAX (Phase 1). rul has ReduceMin/
/// ReduceMax opcodes but no general `Select` (only `SelectZero`), so a
/// filtered MIN is built as `ReduceMin(SelectZero(m, v) + SelectZero(!m
/// as mask, SENTINEL))`: excluded rows contribute +SENTINEL (for MIN)
/// or −SENTINEL (for MAX) and never win, selected rows contribute
/// exactly their value (+0). Exact for |value| < SENTINEL; the
/// benchmark data is ≤ 1e4. Emptiness is decided by the paired COUNT
/// program, never by comparing against the sentinel.
pub const MINMAX_SENTINEL: f64 = 1e300;

pub use rul::bytecode::RulProgram;
pub use rul::engine::{ArenaZoneMap, TileDecodeError, TileDecodeProvider, L1_TILE_LEN};

/// Build a zone map over one column (for `execute_tier2_with_zonemap`).
pub fn build_zone_map(col: &[f64]) -> ArenaZoneMap {
    ArenaZoneMap::build(col)
}

/// Build a zone map enriched with per-tile 256-bit partitioned Bloom filters (`rul-lang/rul#108`)
/// for `CmpEq` / point-lookup tile pruning even when `[min, max]` spans the whole domain.
///
/// Effective on low-cardinality tiles (e.g. status/category/bucket codes); high-cardinality
/// tiles (~1,000+ distinct values per 1,024-row tile) saturate the 256-bit filter and
/// gracefully fall back to scanning without false negatives.
pub fn build_zone_map_with_bloom(col: &[f64]) -> ArenaZoneMap {
    ArenaZoneMap::build_with_bloom(col)
}

/// Result of [`group_by_segmented_sorted_f64`] (single-pass segmented group-by
/// over a sorted `f64` key column, twin of `rul`'s `stdlib/group_by.rul`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SortedGroupBy {
    pub keys: Vec<f64>,
    pub counts: Vec<i64>,
    pub sums: Vec<f64>,
    pub mins: Vec<f64>,
    pub maxs: Vec<f64>,
}

/// Exact `COUNT(DISTINCT keys)` over a **sorted** `f64` column via
/// `rul::cas::exec_count_distinct_sorted_f64` (`O(N)` time, `O(1)` extra space;
/// measured `16.91×` faster than hash-set on 100k sorted rows in `#387`).
///
/// Returns `None` (fail-closed, zero allocation) when the column is unsorted or
/// contains a `NaN` key so the caller can fall back to `rulite_kernels::count_distinct`.
/// `-0.0` and `+0.0` coalesce as one distinct key.
pub fn count_distinct_sorted_f64(keys: &[f64]) -> Option<i64> {
    if keys.len() >= 2
        && !matches!(
            keys[0].partial_cmp(&keys[1]),
            Some(std::cmp::Ordering::Less | std::cmp::Ordering::Equal)
        )
    {
        return None;
    }
    let n = rul::cas::exec_count_distinct_sorted_f64(keys);
    (n >= 0).then_some(n)
}

/// Single-pass segmented `GROUP BY` over a **sorted** `f64` key column via
/// `rul::cas::exec_group_by_segmented_f64` (twin of `stdlib/group_by.rul`;
/// measured `2.22×`–`7.41×` faster on 100k sorted rows in `#387`).
///
/// Returns `None` (fail-closed, never truncates) when `keys` and `vals` differ
/// in length, `keys` is unsorted, `keys` contains `NaN`, or the distinct group
/// count exceeds `max_groups`. Emitted `-0.0` keys are canonicalized to `+0.0`
/// (matching `stdlib/group_by.rul`). Checks `keys[0] <= keys[1]` before allocating
/// output buffers so typical unsorted columns pay zero heap allocation.
pub fn group_by_segmented_sorted_f64(
    keys: &[f64],
    vals: &[f64],
    max_groups: usize,
) -> Option<SortedGroupBy> {
    if keys.len() != vals.len() {
        return None;
    }
    if keys.is_empty() {
        return Some(SortedGroupBy::default());
    }
    if max_groups == 0 {
        return None;
    }
    if keys.len() >= 2
        && !matches!(
            keys[0].partial_cmp(&keys[1]),
            Some(std::cmp::Ordering::Less | std::cmp::Ordering::Equal)
        )
    {
        return None;
    }
    let cap = max_groups.min(keys.len());
    let mut out_keys = vec![0.0f64; cap];
    let mut out_counts = vec![0i64; cap];
    let mut out_sums = vec![0.0f64; cap];
    let mut out_mins = vec![0.0f64; cap];
    let mut out_maxs = vec![0.0f64; cap];
    let g = rul::cas::exec_group_by_segmented_f64(
        keys,
        vals,
        &mut out_keys,
        &mut out_counts,
        &mut out_sums,
        &mut out_mins,
        &mut out_maxs,
    );
    if g < 0 {
        return None;
    }
    let g = g as usize;
    out_keys.truncate(g);
    out_counts.truncate(g);
    out_sums.truncate(g);
    out_mins.truncate(g);
    out_maxs.truncate(g);
    Some(SortedGroupBy {
        keys: out_keys,
        counts: out_counts,
        sums: out_sums,
        mins: out_mins,
        maxs: out_maxs,
    })
}

/// Verify a built program with rul's verifier.
pub fn verify_program(prog: &RulProgram) -> Result<(), String> {
    rul::verifier::verify_program(prog)
        .map(|_| ())
        .map_err(|e| {
            format!(
                "[{}] {e:?}",
                rul::diagnostics::diagnose_verify_error_detached(&e).code
            )
        })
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
    let cores = std::thread::available_parallelism()
        .map(|v| v.get())
        .unwrap_or(1);
    n >= 4_000_000 && cores >= 4
}

fn sched_mc() -> ScheduleHint {
    ScheduleHint {
        fusion_group: 1,
        policy: ExecPolicy::MultiCore,
    }
}

fn builder(
    n: u32,
    ncols: usize,
    mc: bool,
) -> (rul::transpiler::SymbolicGraphBuilder, ScheduleHint) {
    let mut b = rul::transpiler::SymbolicGraphBuilder::new(CAP_NONE);
    for _ in 0..ncols {
        b.add_arena(n, TypeLane::F64X8, false);
    }
    let s = if mc {
        sched_mc()
    } else {
        ScheduleHint::fused_simd(1)
    };
    (b, s)
}

fn input(b: &mut rul::transpiler::SymbolicGraphBuilder, label: &str, arena: u32, s: ScheduleHint) {
    b.emit_arena_input(label, arena, 1, s).expect("arena input");
}

/// Emit a comparison mask `label = col_sym <pred> thr_sym`. Ge/Le have
/// no rul opcode: they are composed as MaskOr(CmpGt, CmpEq) /
/// MaskOr(CmpLt, CmpEq) — two extra nodes per predicate (upstream gap:
/// no CmpGe/CmpLe, no column MaskNot to derive them by negation).
fn emit_cmp(
    b: &mut rul::transpiler::SymbolicGraphBuilder,
    label: &str,
    pred: Pred,
    col_sym: &str,
    thr_sym: &str,
    s: ScheduleHint,
) {
    let op = match pred {
        Pred::Gt => Opcode::CmpGt,
        Pred::Lt => Opcode::CmpLt,
        Pred::Eq => Opcode::CmpEq,
        Pred::Ge | Pred::Le => {
            let strict = if pred == Pred::Ge {
                Opcode::CmpGt
            } else {
                Opcode::CmpLt
            };
            let a = format!("{label}_s");
            let e = format!("{label}_e");
            b.emit_binary_op(&a, strict, TypeLane::MASKX8, col_sym, thr_sym, s)
                .expect("cmp strict");
            b.emit_binary_op(&e, Opcode::CmpEq, TypeLane::MASKX8, col_sym, thr_sym, s)
                .expect("cmp eq");
            b.emit_binary_op(label, Opcode::MaskOr, TypeLane::MASKX8, &a, &e, s)
                .expect("mask or");
            return;
        }
    };
    b.emit_binary_op(label, op, TypeLane::MASKX8, col_sym, thr_sym, s)
        .expect("cmp");
}

/// Which reduction tail a reduce program ends in.
#[derive(Clone, Copy, PartialEq)]
enum Tail {
    Count,
    Sum,
    Min,
    Max,
}

/// Build ONE reduce program: arenas for `layout_cols`, inputs, the AND
/// of all predicate masks, then the requested reduction tail over the
/// amount column. Rebuilt per tail because a rul program has exactly
/// one scalar output.
fn build_masked_reduce(
    n: u32,
    layout_cols: &[usize],
    preds: &[(usize, Pred, f64)],
    tail: Tail,
    mc: bool,
) -> RulProgram {
    let (mut b, s) = builder(n, layout_cols.len(), mc);
    let sym = |col: usize| format!("$in{col}");
    for (arena, &col) in layout_cols.iter().enumerate() {
        input(&mut b, &sym(col), arena as u32, s);
    }
    let mut mask: Option<String> = None;
    for (i, &(col, pred, thr)) in preds.iter().enumerate() {
        let t = format!("$t{i}");
        b.emit_const_f64(&t, thr, s).expect("thr const");
        let m = format!("$m{i}");
        emit_cmp(&mut b, &m, pred, &sym(col), &t, s);
        mask = Some(match mask {
            None => m,
            Some(prev) => {
                let a = format!("$mand{i}");
                b.emit_binary_op(&a, Opcode::MaskAnd, TypeLane::MASKX8, &prev, &m, s)
                    .expect("mask and");
                a
            }
        });
    }
    let m = mask.expect("at least one predicate");
    let amt = sym(rulite_frames::COL_AMOUNT);
    match tail {
        Tail::Count => {
            b.emit_const_f64("$one", 1.0, s).expect("one");
            b.emit_binary_op("$sel", Opcode::SelectZero, TypeLane::F64X8, &m, "$one", s)
                .expect("sel");
            b.emit_unary_op("$out", Opcode::ReduceSum, TypeLane::F64_SCALAR, "$sel", s)
                .expect("reduce");
        }
        Tail::Sum => {
            b.emit_binary_op("$sel", Opcode::SelectZero, TypeLane::F64X8, &m, &amt, s)
                .expect("sel");
            b.emit_unary_op("$out", Opcode::ReduceSum, TypeLane::F64_SCALAR, "$sel", s)
                .expect("reduce");
        }
        Tail::Min | Tail::Max => {
            // sel = selected values (0 elsewhere); sel1 = 1.0 on selected
            // rows; cm = mask of EXCLUDED rows (sel1 == 0); comp =
            // ±SENTINEL on excluded rows, 0 on selected; masked = sel +
            // comp is exactly the value on selected rows and ±SENTINEL
            // on excluded rows, so ReduceMin/ReduceMax ignore them.
            b.emit_binary_op("$sel", Opcode::SelectZero, TypeLane::F64X8, &m, &amt, s)
                .expect("sel");
            b.emit_const_f64("$one", 1.0, s).expect("one");
            b.emit_binary_op("$sel1", Opcode::SelectZero, TypeLane::F64X8, &m, "$one", s)
                .expect("sel1");
            b.emit_const_f64("$zero", 0.0, s).expect("zero");
            b.emit_binary_op("$cm", Opcode::CmpEq, TypeLane::MASKX8, "$sel1", "$zero", s)
                .expect("cm");
            let sentinel = if tail == Tail::Min {
                MINMAX_SENTINEL
            } else {
                -MINMAX_SENTINEL
            };
            b.emit_const_f64("$sent", sentinel, s).expect("sent");
            b.emit_binary_op(
                "$comp",
                Opcode::SelectZero,
                TypeLane::F64X8,
                "$cm",
                "$sent",
                s,
            )
            .expect("comp");
            b.emit_binary_op("$masked", Opcode::Add, TypeLane::F64X8, "$sel", "$comp", s)
                .expect("masked");
            let op = if tail == Tail::Min {
                Opcode::ReduceMin
            } else {
                Opcode::ReduceMax
            };
            b.emit_unary_op("$out", op, TypeLane::F64_SCALAR, "$masked", s)
                .expect("reduce");
        }
    }
    b.finish("$out").expect("finish")
}

/// Build the program pair for a FilterReduce / MultiFilterAgg shape,
/// in build_program's (sum_slot, count_slot) convention:
/// Count → (None, count); Sum → (sum, count) — count included so the
/// caller can apply SQLite's SUM-of-empty = NULL rule; Min/Max →
/// (minmax, count); Avg → (sum, count), divided by the caller.
fn build_reduce_pair(n: usize, q: &Query, mc: bool) -> (Option<RulProgram>, Option<RulProgram>) {
    let (preds, agg): (Vec<(usize, Pred, f64)>, Agg) = match q {
        Query::FilterReduce {
            filter_col,
            pred,
            thr,
            agg,
        } => (vec![(*filter_col, *pred, *thr)], *agg),
        Query::MultiFilterAgg { preds, agg } => (preds.clone(), *agg),
        // L1: text equality IS code equality — the same masked-reduce
        // program over the code column, no text anywhere in the engine.
        Query::TextEqAgg {
            text_col,
            code,
            agg,
        } => (vec![(*text_col, Pred::Eq, *code)], *agg),
        _ => unreachable!("reduce pair only for reduce shapes"),
    };
    let cols = layout(q);
    let n32 = n as u32;
    let prog = |tail: Tail| build_masked_reduce(n32, &cols, &preds, tail, mc);
    match agg {
        Agg::Count => (None, Some(prog(Tail::Count))),
        Agg::Sum => (Some(prog(Tail::Sum)), Some(prog(Tail::Count))),
        Agg::Min => (Some(prog(Tail::Min)), Some(prog(Tail::Count))),
        Agg::Max => (Some(prog(Tail::Max)), Some(prog(Tail::Count))),
        Agg::Avg => (Some(prog(Tail::Sum)), Some(prog(Tail::Count))),
    }
}

/// Translate a query into rul program(s). Returns (sum_program,
/// count_program); exactly one is Some for filter-like queries, only
/// sum for SumAll/PointLookup. For the Phase-1 reduce shapes the pair
/// follows [`build_reduce_pair`]'s convention; glue-only shapes
/// (CountDistinct, GroupMulti) return (None, None) — they have no rul
/// program by design and are executed by rulite-kernels.
pub fn build_program(n: usize, q: &Query, mc: bool) -> (Option<RulProgram>, Option<RulProgram>) {
    let n32 = n as u32;
    let wrap = |p: RulProgram, count: bool| {
        if count {
            (None, Some(p))
        } else {
            (Some(p), None)
        }
    };
    // Vec-carrying shapes first (cannot be matched out of *q).
    if matches!(q, Query::MultiFilterAgg { .. }) {
        return build_reduce_pair(n, q, mc);
    }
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
            emit_cmp(&mut b, "$m", pred, "$f", "$thr", s);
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
        Query::MinMaxAll { value_col, max } => {
            let (mut b, s) = builder(n32, layout(q).len(), mc);
            input(&mut b, "$v", arena_of(q, value_col), s);
            let op = if max { Opcode::ReduceMax } else { Opcode::ReduceMin };
            b.emit_unary_op("$out", op, TypeLane::F64_SCALAR, "$v", s).expect("reduce min/max");
            (Some(b.finish("$out").expect("finish")), None)
        }
        Query::AvgAll { value_col } => {
            // The SUM half of the composed AVG frame; the engine divides
            // by the arena length (the COUNT half) in the same call.
            let (mut b, s) = builder(n32, layout(q).len(), mc);
            input(&mut b, "$v", arena_of(q, value_col), s);
            b.emit_unary_op("$sum", Opcode::ReduceSum, TypeLane::F64_SCALAR, "$v", s).expect("reduce");
            (Some(b.finish("$sum").expect("finish")), None)
        }
        Query::FilterReduce { .. } | Query::TextEqAgg { .. } => build_reduce_pair(n, q, mc),
        // Glue-only shapes: no rul program by design (rul's DAG has
        // no set-membership, group-by or index node) — executed by
        // rulite-kernels / rulite-index.
        Query::CountDistinct { .. } | Query::GroupMulti { .. } | Query::TextInAgg { .. }
        | Query::TextGroupBy { .. } | Query::TextPoint { .. }
        // F4: approximate shapes are pure glue sketches (rul has no
        // sketch/approx-reduction opcodes — upstream gap, see the F4
        // PR); they build NO rul program, exactly like the other
        // glue shapes above, and are executed by the engine's
        // approx_* methods, never by run_scalar.
        | Query::ApproxCountDistinct { .. } | Query::ApproxQuantile { .. } => (None, None),
        Query::MultiFilterAgg { .. } => unreachable!("handled before the match"),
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
/// output. For repeated executions of the same program, prefer
/// [`VerifiedHandle`] + [`run_verified_scalar`] so static verification
/// runs once (`telemetry.verify_ns == 0`).
pub fn run_scalar(prog: &RulProgram, inputs: &[&[f64]]) -> f64 {
    run_scalar_workers(prog, inputs, frame_workers(prog))
}

/// Execute a pre-verified [`VerifiedHandle`] with the same fixed-tree
/// reduction topology as [`run_scalar`], skipping per-call static
/// re-verification (`telemetry.verify_ns == 0`).
pub fn run_verified_scalar(handle: &VerifiedHandle, inputs: &[&[f64]]) -> f64 {
    run_verified_scalar_workers(handle, inputs, frame_workers(handle.program()))
}

/// Fixed-leaf worker form of [`run_verified_scalar`].
pub fn run_verified_scalar_workers(
    handle: &VerifiedHandle,
    inputs: &[&[f64]],
    workers: usize,
) -> f64 {
    if let Some(sum) = tree::sum_verified(&handle.inner, inputs, None, workers) {
        return sum.expect("fixed Rul reduction");
    }
    handle
        .execute_scalar(inputs)
        .expect("verified rul tier2 execution")
}

fn frame_workers(prog: &RulProgram) -> usize {
    if prog
        .nodes
        .iter()
        .any(|v| v.schedule.policy == ExecPolicy::MultiCore)
    {
        std::thread::available_parallelism().map_or(1, usize::from)
    } else {
        1
    }
}

/// The worker count only schedules fixed leaves. It cannot move a split.
pub fn run_scalar_workers(prog: &RulProgram, inputs: &[&[f64]], workers: usize) -> f64 {
    if let Some(sum) = tree::sum(prog, inputs, None, workers) {
        return sum.expect("fixed Rul reduction");
    }
    let rep = execute_tier2_fused(prog, inputs).expect("rul tier2 execution");
    match rep.output {
        rul::engine::RuntimeValue::Scalar(v) => v,
        other => panic!("expected scalar output, got {other:?}"),
    }
}

/// Execute and return the full report (output + rul telemetry, incl.
/// the verifier/executor nanosecond split). Used by the F8 plan-cache
/// work to attribute per-execute overhead honestly.
pub fn run_scalar_report(
    prog: &RulProgram,
    inputs: &[&[f64]],
) -> (f64, rul::engine::ExecutionReport) {
    let rep = execute_tier2_fused(prog, inputs).expect("rul tier2 execution");
    match rep.output {
        rul::engine::RuntimeValue::Scalar(v) => (v, rep),
        other => panic!("expected scalar output, got {other:?}"),
    }
}

/// Decompile a program to its canonical `.rul` text (lossless:
/// `assemble_rul(program_to_rul(p)) == p` upstream).
pub fn program_to_rul(prog: &RulProgram) -> String {
    rul::transpiler::program_to_rul(prog)
}

/// Compatibility alias for [`program_to_rul`].
#[doc(alias = "program_to_rul")]
pub fn program_to_rls(prog: &RulProgram) -> String {
    program_to_rul(prog)
}

/// The CAP_NONE gate for externally supplied (hand-written)
/// programs: a program may run on a rulite snapshot ONLY if it
/// declares no capability at all (`capability_mask == CAP_NONE`)
/// and carries no FFI import table and no C-ABI export table.
/// Anything else is rejected before verification and before
/// execution — a snapshot is data, and a program that can touch
/// the host is not a query.
pub fn check_cap_none(prog: &RulProgram) -> Result<(), String> {
    if prog.capability_mask != CAP_NONE {
        return Err(format!(
            "[RUL-H001] rejected: capability_mask {:#x} != CAP_NONE ({:#x}); only CAP_NONE programs may run on a snapshot",
            prog.capability_mask, CAP_NONE
        ));
    }
    if !prog.ffi_meta.is_empty() {
        return Err(
            "[RUL-H002] rejected: program carries an FFI import table (ffi_meta); FFI is not CAP_NONE"
                .to_string(),
        );
    }
    if !prog.export_meta.is_empty() {
        return Err("[RUL-H003] rejected: program carries a C-ABI export table (export_meta); exports are not CAP_NONE".to_string());
    }
    Ok(())
}

/// Assemble hand-written `.rul` source into a program that is
/// allowed to run on a snapshot: assemble → CAP_NONE gate →
/// [`verify_program`]. Every failure is a clean `Err` (never a
/// panic): malformed source, a non-CAP_NONE request, or a program
/// the verifier refuses. This is the entry point for the
/// owner-directive Rul ports (issue #104): logic authored as
/// `.rul` / `.rl` source files, executed by the rul engine, with Rust as
/// a thin host only.
pub fn assemble_rul(source: &str) -> Result<RulProgram, String> {
    let prog = rul::transpiler::assemble_rul(source).map_err(|e| {
        format!(
            "[{}] assemble failed: {e}",
            rul::diagnostics::diagnose_rul_error(&e).code
        )
    })?;
    check_cap_none(&prog)?;
    verify_program(&prog)?;
    Ok(prog)
}

/// Execute a program obtained from [`assemble_rul`] against
/// explicit column inputs (one slice per declared arena, in
/// arena order) and return the full runtime value (scalar OR
/// column — a program whose output node is a vector yields
/// `RuntimeValue::ColumnF64`). Re-checks the CAP_NONE gate,
/// checks arena lengths against the inputs, and converts any
/// engine panic into a clean `Err`.
pub fn run_assembled_value(
    prog: &RulProgram,
    inputs: &[&[f64]],
) -> Result<rul::engine::RuntimeValue, String> {
    check_cap_none(prog)?;
    if inputs.len() != prog.arenas.len() {
        return Err(format!(
            "[RUL-H004] input count {} does not match program arena count {}",
            inputs.len(),
            prog.arenas.len()
        ));
    }
    for (i, (arena, col)) in prog.arenas.iter().zip(inputs.iter()).enumerate() {
        if arena.element_count as usize != col.len() {
            return Err(format!(
                "[RUL-H005] arena {i} expects {} rows, input column has {}",
                arena.element_count,
                col.len()
            ));
        }
    }
    let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        rul::engine::execute_tier2_fused(prog, inputs)
    }));
    match out {
        Ok(Ok(rep)) => Ok(rep.output),
        Ok(Err(e)) => Err(format!(
            "[{}] rul execution failed: {e}",
            diagnostics::runtime_code(&e)
        )),
        Err(_) => {
            Err("[RUL-H006] rul execution panicked (caught at the host boundary)".to_string())
        }
    }
}

/// Execute a verified vector program with the same capability and shape checks as scalar runs.
pub fn run_assembled_column(prog: &RulProgram, inputs: &[&[f64]]) -> Result<Vec<f64>, String> {
    match run_assembled_value(prog, inputs)? {
        rul::engine::RuntimeValue::ColumnF64(values) => Ok(values),
        _ => Err("[RUL-H007] expected f64 column output".into()),
    }
}

/// Scalar form of [`run_assembled_value`]: the program's output
/// must be a scalar, anything else is a clean `Err`.
pub fn run_assembled(prog: &RulProgram, inputs: &[&[f64]]) -> Result<f64, String> {
    match run_assembled_value(prog, inputs)? {
        rul::engine::RuntimeValue::Scalar(v) => Ok(v),
        other => Err(format!("[RUL-H008] expected scalar output, got {other:?}")),
    }
}

/// Build a program whose output is the AND of all predicate masks
/// over the given columns — the filter half of a filter-then-search
/// composition (issue #102, rulite-vec Slice 1). Same construction
/// as [`build_masked_reduce`] minus the reduction tail: the program
/// finishes AT the mask node, so execution returns
/// `RuntimeValue::ColumnMask` (one bool per row).
///
/// `layout_cols` are the column ids loaded as arenas, in arena
/// order; every predicate's column must appear in it. Inputs to
/// [`run_assembled_mask`] are the layout columns' data, in the same
/// order. At least one predicate is required — an empty filter is
/// the caller's "no filter" case and builds no program.
///
/// Complexity: the program is O(N · P) row work for P predicates
/// (one comparison pass per predicate plus the AND chain), O(N)
/// mask output; the program itself is O(P) nodes.
pub fn build_filter_mask_program(
    n: usize,
    layout_cols: &[usize],
    preds: &[(usize, Pred, f64)],
) -> RulProgram {
    assert!(
        !preds.is_empty(),
        "mask program needs at least one predicate"
    );
    for &(col, _, _) in preds {
        assert!(
            layout_cols.contains(&col),
            "predicate column {col} not in layout {layout_cols:?}"
        );
    }
    let (mut b, s) = builder(n as u32, layout_cols.len(), false);
    let sym = |col: usize| format!("$in{col}");
    for (arena, &col) in layout_cols.iter().enumerate() {
        input(&mut b, &sym(col), arena as u32, s);
    }
    let mut mask: Option<String> = None;
    for (i, &(col, pred, thr)) in preds.iter().enumerate() {
        let t = format!("$t{i}");
        b.emit_const_f64(&t, thr, s).expect("thr const");
        let m = format!("$m{i}");
        emit_cmp(&mut b, &m, pred, &sym(col), &t, s);
        mask = Some(match mask {
            None => m,
            Some(prev) => {
                let a = format!("$mand{i}");
                b.emit_binary_op(&a, Opcode::MaskAnd, TypeLane::MASKX8, &prev, &m, s)
                    .expect("mask and");
                a
            }
        });
    }
    let m = mask.expect("at least one predicate");
    b.finish(&m).expect("finish mask program")
}

/// Execute a program obtained from [`assemble_rul`] whose output
/// is a column mask (see [`build_filter_mask_program`]) and return
/// the mask, one bool per input row. The mask twin of
/// [`run_assembled`]: same CAP_NONE re-check, same arena-length
/// checks, same panic-to-`Err` conversion — an external program
/// must never take the host down with it.
pub fn run_assembled_mask(prog: &RulProgram, inputs: &[&[f64]]) -> Result<Vec<bool>, String> {
    match run_assembled_value(prog, inputs)? {
        rul::engine::RuntimeValue::ColumnMask(m) => Ok(m),
        other => Err(format!(
            "[RUL-H012] expected column-mask output, got {other:?}"
        )),
    }
}

/// The rul CAS builtin `std::group_by_bucket_sum_i64` (issue #108
/// P2c prototype): sums `vals` into `bucket_count` buckets indexed
/// by `key.rem_euclid(bucket_count)`, in ONE pass over the input.
///
/// Exactness contract: the bucket mapping is the identity — and
/// the result therefore an exact per-key group sum — IFF every key
/// satisfies `0 <= key < bucket_count`. Upstream clamps
/// `bucket_count` to 65,536, so exact grouping is available for at
/// most 65,536 dense groups. Callers must check the precondition
/// themselves; this wrapper adds nothing over the upstream exec
/// function beyond a single documented home.
///
/// Honest status: at the pinned rul rev this intrinsic is a
/// host-side CAS catalog function — no `.rl` program can invoke it
/// yet (no opcode / assembler syntax / executor dispatch), which
/// is exactly what upstream RFC Discussion #78 asks to fix. Using
/// it does not touch the CAP_NONE program gate: no program is
/// involved.
pub fn group_by_bucket_sum_i64(keys: &[i64], vals: &[i64], bucket_count: usize) -> Vec<i64> {
    rul::cas::exec_group_by_bucket_sum_i64(keys, vals, bucket_count)
}

/// Execute with a zone map (tile skipping) over the arena-0 column.
pub fn run_scalar_zm(prog: &RulProgram, inputs: &[&[f64]], zm: &ArenaZoneMap) -> f64 {
    if let Some(sum) = tree::sum(prog, inputs, Some(zm), frame_workers(prog)) {
        return sum.expect("fixed zoned reduction");
    }
    run_exact_zm(prog, inputs, zm)
}

/// Execute a pre-verified [`VerifiedHandle`] with a zone map over Arena 0
/// (`telemetry.verify_ns == 0`), matching [`run_scalar_zm`] bit-for-bit.
pub fn run_verified_scalar_zm(
    handle: &VerifiedHandle,
    inputs: &[&[f64]],
    zm: &ArenaZoneMap,
) -> f64 {
    if let Some(sum) = tree::sum_verified(
        &handle.inner,
        inputs,
        Some(zm),
        frame_workers(handle.program()),
    ) {
        return sum.expect("fixed zoned reduction");
    }
    handle
        .execute_scalar_zm(inputs, zm)
        .expect("verified rul tier2+zonemap")
}

fn run_exact_zm(prog: &RulProgram, inputs: &[&[f64]], zm: &ArenaZoneMap) -> f64 {
    let rep =
        rul::engine::execute_tier2_with_zonemap(prog, inputs, Some(zm)).expect("rul tier2+zonemap");
    match rep.output {
        rul::engine::RuntimeValue::Scalar(v) => v,
        other => panic!("expected scalar output, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// F8 — pre-verified plan cache backed by Rul v1.3.1 VerifiedProgram.
//
// Each entry is built and verified ONCE via `VerifiedHandle::prepare`
// (which enforces `CAP_NONE`, runs static verification, and precomputes
// live nodes + the L1 tile plan). Cache hits return `Arc<VerifiedHandle>`
// so repeated executions run with `telemetry.verify_ns == 0` while still
// enforcing runtime arena count and slice bounds checks on every call.
// ---------------------------------------------------------------------------

/// FNV-1a hash of a query's encoded frame bytes. The frame encoding
/// covers kind, columns, predicate codes, thresholds and the agg code,
/// so two queries with different semantics never share a hash input;
/// the remaining key fields below cover everything else that affects
/// program validity.
pub fn frame_hash(q: &Query) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for f in q.encode() {
        for byte in f.to_bytes() {
            h ^= byte as u64;
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    h
}

/// Everything that affects a cached program's validity: the frame
/// hash (query semantics incl. thresholds/constants baked into the
/// program), the arena length `n` (baked into the program), the
/// MultiCore schedule flag, the schema epoch and the dataset version
/// (either changing invalidates every entry, conservatively — dataset
/// VALUES do not affect validity, but a dataset swap bumps the
/// version in `Engine::set_dataset`, so stale programs built for a
/// previous dataset generation are never served).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PlanKey {
    pub frame_hash: u64,
    pub n: u32,
    pub mc: bool,
    pub schema_epoch: u64,
    pub dataset_version: u64,
}

/// Cached pair of pre-verified `(primary/sum, count)` handles.
pub type VerifiedPlanPair = (Option<Arc<VerifiedHandle>>, Option<Arc<VerifiedHandle>>);

/// A cache of built + verified [`VerifiedHandle`] pairs, keyed by [`PlanKey`].
#[derive(Default)]
pub struct PlanCache {
    entries: std::collections::HashMap<PlanKey, VerifiedPlanPair>,
    pub hits: u64,
    pub misses: u64,
    /// `VerifiedProgram::verify` calls performed at insert time.
    /// Cache hits execute via [`VerifiedHandle`] with `telemetry.verify_ns == 0`.
    pub verifications: u64,
}

impl PlanCache {
    pub fn new() -> PlanCache {
        PlanCache::default()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Return the cached [`VerifiedHandle`] pair for `key`, or build it,
    /// verify each program once via [`VerifiedHandle::prepare`], store it,
    /// and return `Arc`-cloned handles (`telemetry.verify_ns == 0` on execute).
    /// Panics if a freshly built program fails verification (a builder bug —
    /// fail loud, never cache or serve an unverified program).
    pub fn get_or_build_verified(
        &mut self,
        key: PlanKey,
        build: impl FnOnce() -> (Option<RulProgram>, Option<RulProgram>),
    ) -> VerifiedPlanPair {
        if let Some((a, b)) = self.entries.get(&key) {
            self.hits += 1;
            return (a.clone(), b.clone());
        }
        self.misses += 1;
        let (p0, p1) = build();
        let mut prepare_slot = |slot: Option<RulProgram>| -> Option<Arc<VerifiedHandle>> {
            slot.map(|p| {
                let handle =
                    VerifiedHandle::prepare(p).expect("plan cache: built program must verify");
                self.verifications += 1;
                Arc::new(handle)
            })
        };
        let pair = (prepare_slot(p0), prepare_slot(p1));
        self.entries.insert(key, (pair.0.clone(), pair.1.clone()));
        pair
    }

    /// Backwards-compatible wrapper over [`Self::get_or_build_verified`] returning
    /// cloned [`RulProgram`] values for legacy callers. Prefer
    /// [`Self::get_or_build_verified`] on hot paths to avoid re-verification.
    pub fn get_or_build(
        &mut self,
        key: PlanKey,
        build: impl FnOnce() -> (Option<RulProgram>, Option<RulProgram>),
    ) -> (Option<RulProgram>, Option<RulProgram>) {
        let (a, b) = self.get_or_build_verified(key, build);
        (
            a.map(|h| h.program().clone()),
            b.map(|h| h.program().clone()),
        )
    }

    /// Drop every entry (schema/dataset invalidation).
    pub fn invalidate(&mut self) {
        self.entries.clear();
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
        let qs = Query::FilterAgg {
            filter_col: 2,
            pred: Pred::Gt,
            thr,
            count: false,
        };
        let qc = Query::FilterAgg {
            filter_col: 2,
            pred: Pred::Gt,
            thr,
            count: true,
        };
        let (ps, _) = build_program(amt.len(), &qs, false);
        let (_, pc) = build_program(amt.len(), &qc, false);
        assert_eq!(run_scalar(&ps.unwrap(), &[&amt]), want_sum);
        assert_eq!(run_scalar(&pc.unwrap(), &[&amt]), want_count);
    }

    #[test]
    fn minmax_programs_exact_including_negatives() {
        // negative values included: ReduceMin/ReduceMax are genuine
        // rul reductions, not the SelectZero trick (which would clamp
        // at 0 and fail here).
        let col: Vec<f64> = (0..2_000)
            .map(|i| ((i * 37 % 500) as f64) - 250.0)
            .collect();
        for max in [false, true] {
            let q = Query::MinMaxAll { value_col: 2, max };
            let (p, _) = build_program(col.len(), &q, false);
            let got = run_scalar(&p.unwrap(), &[&col]);
            let want = if max {
                col.iter().copied().reduce(f64::max)
            } else {
                col.iter().copied().reduce(f64::min)
            }
            .unwrap();
            assert_eq!(got, want, "max={max}");
        }
    }

    #[test]
    fn filter_reduce_all_aggs_exact() {
        use rulite_frames::Agg;
        let n = 3_000;
        let cat: Vec<f64> = (0..n).map(|i| ((i * 7 + 3) % 16) as f64).collect();
        let amt: Vec<f64> = (0..n).map(|i| ((i * 13) % 10_000 + 1) as f64).collect();
        let sel: Vec<f64> = (0..n)
            .filter(|&i| amt[i] > 5000.0 && cat[i] == 7.0)
            .map(|i| amt[i])
            .collect();
        let preds_q = |agg: Agg| Query::MultiFilterAgg {
            preds: vec![(2, Pred::Gt, 5000.0), (1, Pred::Eq, 7.0)],
            agg,
        };
        let inputs: Vec<&[f64]> = vec![&amt, &cat]; // layout = [2, 1]
        let run = |q: &Query| {
            let (sum_p, cnt_p) = build_program(n, q, false);
            (
                sum_p.map(|p| run_scalar(&p, &inputs)),
                cnt_p.map(|p| run_scalar(&p, &inputs)),
            )
        };
        let (s, c) = run(&preds_q(Agg::Sum));
        assert_eq!(c, Some(sel.len() as f64));
        assert_eq!(s, Some(sel.iter().sum::<f64>()));
        let (mn, _) = run(&preds_q(Agg::Min));
        assert_eq!(mn, sel.iter().copied().reduce(f64::min));
        let (mx, _) = run(&preds_q(Agg::Max));
        assert_eq!(mx, sel.iter().copied().reduce(f64::max));
        let (sum2, c2) = run(&preds_q(Agg::Avg));
        assert_eq!(
            sum2.unwrap() / c2.unwrap(),
            sel.iter().sum::<f64>() / sel.len() as f64
        );
        // single-predicate FilterReduce with Ge (composed opcode path)
        let q = Query::FilterReduce {
            filter_col: 2,
            pred: Pred::Ge,
            thr: 9900.0,
            agg: Agg::Min,
        };
        let (p, c) = build_program(n, &q, false);
        let want: Vec<f64> = amt.iter().copied().filter(|&v| v >= 9900.0).collect();
        assert!(!want.is_empty());
        assert_eq!(run_scalar(&c.unwrap(), &[&amt]), want.len() as f64);
        assert_eq!(
            run_scalar(&p.unwrap(), &[&amt]),
            want.iter().copied().reduce(f64::min).unwrap()
        );
        // BETWEEN via Ge + Lt on id, Le variant too
        let q = Query::MultiFilterAgg {
            preds: vec![(0, Pred::Ge, 100.0), (0, Pred::Le, 199.0)],
            agg: Agg::Count,
        };
        let (_, c) = build_program(n, &q, false);
        let id: Vec<f64> = (0..n).map(|i| i as f64).collect();
        let inputs2: Vec<&[f64]> = vec![&id, &amt]; // layout = [0, 2]
        assert_eq!(run_scalar(&c.unwrap(), &inputs2), 100.0);
    }

    #[test]
    fn text_eq_program_is_code_equality() {
        use rulite_frames::Agg;
        let n = 3_000;
        // a "city code" column (duplicate-heavy) + amount
        let codes: Vec<f64> = (0..n).map(|i| ((i * 11 + 5) % 7) as f64).collect();
        let amt: Vec<f64> = (0..n).map(|i| ((i * 13) % 10_000 + 1) as f64).collect();
        let inputs: Vec<&[f64]> = vec![&codes, &amt]; // layout = [text_col, amount]
        for agg in [Agg::Count, Agg::Sum, Agg::Min, Agg::Max, Agg::Avg] {
            let q = Query::TextEqAgg {
                text_col: 3,
                code: 4.0,
                agg,
            };
            let (sum_p, cnt_p) = build_program(n, &q, false);
            let sel: Vec<f64> = (0..n)
                .filter(|&i| codes[i] == 4.0)
                .map(|i| amt[i])
                .collect();
            assert_eq!(
                run_scalar(&cnt_p.unwrap(), &inputs),
                sel.len() as f64,
                "agg {agg:?} count"
            );
            if agg != Agg::Count {
                let primary = run_scalar(&sum_p.unwrap(), &inputs);
                let want = match agg {
                    Agg::Sum | Agg::Avg => sel.iter().sum::<f64>(),
                    Agg::Min => sel.iter().copied().reduce(f64::min).unwrap(),
                    Agg::Max => sel.iter().copied().reduce(f64::max).unwrap(),
                    Agg::Count => unreachable!(),
                };
                assert_eq!(primary, want, "agg {agg:?}");
            }
        }
        // glue-only text shapes build no program
        let (a, b) = build_program(n, &Query::TextGroupBy { text_col: 3 }, false);
        assert!(a.is_none() && b.is_none());
    }

    #[test]
    fn plan_cache_verifies_once_and_keys_correctly() {
        let q = Query::SumAll { value_col: 2 };
        let key = |n: u32, epoch: u64, ver: u64| PlanKey {
            frame_hash: frame_hash(&q),
            n,
            mc: false,
            schema_epoch: epoch,
            dataset_version: ver,
        };
        let mut cache = PlanCache::new();
        let col: Vec<f64> = (1..=100).map(|i| i as f64).collect();
        let build = |cache: &mut PlanCache, k: PlanKey| {
            cache.get_or_build(k, || build_program(100, &q, false))
        };
        let (p1, _) = build(&mut cache, key(100, 0, 0));
        assert_eq!(run_scalar(&p1.unwrap(), &[&col]), 5050.0);
        assert_eq!((cache.misses, cache.hits, cache.verifications), (1, 0, 1));
        // same key → hit, no re-verify, no rebuild
        let (p2, _) = build(&mut cache, key(100, 0, 0));
        assert!(p2.is_some());
        assert_eq!((cache.misses, cache.hits, cache.verifications), (1, 1, 1));
        // schema epoch bump → miss + re-verify
        let _ = build(&mut cache, key(100, 1, 0));
        assert_eq!((cache.misses, cache.verifications), (2, 2));
        // dataset version bump → miss
        let _ = build(&mut cache, key(100, 1, 7));
        assert_eq!(cache.misses, 3);
        // different n → miss (arena length is baked into the program)
        let _ = build(&mut cache, key(50, 1, 7));
        assert_eq!(cache.misses, 4);
        // different threshold → different frame hash → miss
        let q2 = Query::FilterAgg {
            filter_col: 2,
            pred: Pred::Gt,
            thr: 5.0,
            count: false,
        };
        assert_ne!(frame_hash(&q), frame_hash(&q2));
        cache.invalidate();
        assert!(cache.is_empty());
    }

    #[test]
    fn assemble_rul_roundtrip_runs_exactly() {
        // A frame-built program decompiled to .rul and re-assembled
        // through the external-program gate runs bit-exactly.
        let col: Vec<f64> = (1..=1_000).map(|i| i as f64).collect();
        let q = Query::SumAll { value_col: 2 };
        let (built, _) = build_program(col.len(), &q, false);
        let built = built.unwrap();
        let src = program_to_rul(&built);
        assert_eq!(program_to_rls(&built), src);
        let prog = assemble_rul(&src).expect("round-tripped .rul must assemble + verify");
        assert_eq!(prog, built);
        assert_eq!(run_assembled(&prog, &[&col]), Ok(500_500.0));
    }

    #[test]
    fn assemble_rul_rejects_garbage_and_capabilities() {
        // malformed source: clean Err, no panic
        assert!(assemble_rul("this is not rul at all $$$").is_err());
        assert!(assemble_rul("").is_err());
        // a real program that asks for a capability: the .rul `cap`
        // directive carries the mask — flip it to CAP_FS_READ (0x10).
        let col: Vec<f64> = (1..=100).map(|i| i as f64).collect();
        let q = Query::SumAll { value_col: 2 };
        let (built, _) = build_program(col.len(), &q, false);
        let src = program_to_rul(&built.unwrap());
        assert!(
            src.contains("cap 0x0"),
            "built programs are CAP_NONE: {src}"
        );
        let cap_src = src.replacen("cap 0x0", "cap 0x10", 1);
        let err = assemble_rul(&cap_src).expect_err("CAP_FS_READ program must be rejected");
        assert!(err.contains("CAP_NONE"), "gate message: {err}");
        // FFI meta on an otherwise CAP_NONE program: also rejected,
        // at both the assemble gate and the run gate.
        let (built2, _) = build_program(col.len(), &q, false);
        let mut ffi_prog = built2.unwrap();
        ffi_prog.ffi_meta = b"RLFF".to_vec();
        assert!(check_cap_none(&ffi_prog).is_err());
        assert!(run_assembled(&ffi_prog, &[&col]).is_err());
        // arena/input mismatch is a clean error too
        let ok_prog = assemble_rul(&src).unwrap();
        assert!(run_assembled(&ok_prog, &[]).is_err());
        assert!(run_assembled(&ok_prog, &[&col[..50]]).is_err());
    }

    #[test]
    fn mc_gate_rejects_small_inputs() {
        // The n-gate is deterministic regardless of machine core count.
        assert!(!mc_allowed(0));
        assert!(!mc_allowed(1_000_000));
        assert!(!mc_allowed(3_999_999));
    }

    #[test]
    fn filter_mask_program_matches_naive_predicates() {
        // Issue #102: the filter half of filter-then-search as a rul
        // program. Two predicate columns (ids 3 and 5, deliberately
        // not the frame demo layout), AND of Gt + Le, checked
        // against a naive per-row evaluation; the program must also
        // survive the external-program gate: decompile to .rul,
        // re-assemble via assemble_rul, run via run_assembled_mask.
        let n = 5_000usize;
        let col_a: Vec<f64> = (0..n).map(|i| (i % 97) as f64).collect();
        let col_b: Vec<f64> = (0..n).map(|i| ((i * 31) % 89) as f64).collect();
        let layout = vec![3usize, 5usize];
        let preds = vec![(3usize, Pred::Gt, 50.0), (5usize, Pred::Le, 20.0)];
        let built = build_filter_mask_program(n, &layout, &preds);
        verify_program(&built).expect("mask program must verify");
        let src = program_to_rul(&built);
        let prog = assemble_rul(&src).expect("round-tripped mask .rul must assemble + verify");
        assert_eq!(prog, built);
        let mask = run_assembled_mask(&prog, &[&col_a, &col_b]).expect("mask run");
        assert_eq!(mask.len(), n);
        for i in 0..n {
            let want = col_a[i] > 50.0 && col_b[i] <= 20.0;
            assert_eq!(mask[i], want, "row {i}");
        }
        // Ge composition (MaskOr(CmpGt, CmpEq)) through the same path.
        let preds_ge = vec![(3usize, Pred::Ge, 50.0)];
        let built_ge = build_filter_mask_program(n, &layout, &preds_ge);
        let mask_ge = run_assembled_mask(&built_ge, &[&col_a, &col_b]).expect("ge mask run");
        for i in 0..n {
            assert_eq!(mask_ge[i], col_a[i] >= 50.0, "ge row {i}");
        }
        // wrong-arena inputs are a clean error, never a panic
        assert!(run_assembled_mask(&prog, &[&col_a]).is_err());
        assert!(run_assembled_mask(&prog, &[&col_a, &col_b[..100]]).is_err());
    }
}

mod diagnostics;
pub use diagnostics::ERROR_CATALOG;

/// Output-first traversal of the verified column DAG. Stop at complete records.
pub fn program_context(source: &str, budget: usize) -> Result<(String, bool), String> {
    use std::collections::VecDeque;
    use Opcode::*;
    let program = assemble_rul(source)?;
    let mut queue = VecDeque::from([program.output_node]);
    let mut seen = vec![false; program.nodes.len()];
    let mut digest = String::new();
    while let Some(id) = queue.pop_front() {
        if std::mem::replace(&mut seen[id as usize], true) {
            continue;
        }
        let node = &program.nodes[id as usize];
        let mut line = format!("{id} {:?}", node.opcode);
        match node.opcode {
            ArenaInput => line.push_str(&format!(
                " arena={} rows={}",
                node.in_a, program.arenas[node.in_a as usize].element_count
            )),
            ConstF64 | ConstI64 => {}
            Abs | Sqrt | Floor | Ceil | Ln | Exp | MaskNot | Cast | ReduceSum | ReduceMax
            | ReduceMin => {
                queue.push_back(node.in_a);
                line.push_str(&format!(" <- {}", node.in_a));
            }
            Add | Sub | Mul | Div | CmpGt | CmpLt | CmpEq | SelectZero | MaskAnd | MaskOr
            | Gather => {
                queue.extend([node.in_a, node.in_b]);
                line.push_str(&format!(" <- {} {}", node.in_a, node.in_b));
            }
            other => return Err(format!("unsupported context opcode {other:?}")),
        }
        if digest.len() + line.len() + 1 > budget {
            return Ok((digest, true));
        }
        digest.push_str(&line);
        digest.push('\n');
    }
    Ok((digest, false))
}

/// Immutable verify-once execution handle backed by upstream
/// `rul::engine::VerifiedProgram` (Rul v1.3.1 #93/#97).
///
/// Enforces `check_cap_none` at `prepare()` time so externally supplied or
/// frame-built programs are verified and L1-tile-planned once, while every
/// execution validates input slice bounds with `telemetry.verify_ns == 0`.
#[derive(Debug, Clone)]
pub struct VerifiedHandle {
    inner: rul::engine::VerifiedProgram,
}

impl VerifiedHandle {
    /// Enforce `CAP_NONE` and prepare an immutable, unforgeable verified program handle.
    pub fn prepare(prog: RulProgram) -> Result<Self, String> {
        check_cap_none(&prog)?;
        let inner = rul::engine::VerifiedProgram::verify(prog).map_err(|e| {
            format!(
                "[{}] VerifiedProgram::verify failed: {e:?}",
                rul::diagnostics::diagnose_verify_error_detached(&e).code
            )
        })?;
        Ok(Self { inner })
    }

    /// Assemble `.rul` source, enforce `CAP_NONE`, and verify once into a [`VerifiedHandle`].
    /// Preserves the exact diagnostic error codes of [`assemble_rul`].
    pub fn assemble(source: &str) -> Result<Self, String> {
        let prog = rul::transpiler::assemble_rul(source).map_err(|e| {
            format!(
                "[{}] assemble failed: {e}",
                rul::diagnostics::diagnose_rul_error(&e).code
            )
        })?;
        Self::prepare(prog)
    }

    /// Read-only access to the verified program.
    pub fn program(&self) -> &RulProgram {
        self.inner.program()
    }

    /// Verification time recorded once during `prepare()`, in nanoseconds.
    pub fn prepare_verify_ns(&self) -> u64 {
        self.inner.verify_ns()
    }

    /// Execute against `inputs` on Tier 2 and return the scalar result (`verify_ns == 0`).
    pub fn execute_scalar(&self, inputs: &[&[f64]]) -> Result<f64, String> {
        let rep = self
            .inner
            .execute_tier2(inputs)
            .map_err(|e| format!("VerifiedHandle::execute_tier2 failed: {e:?}"))?;
        match rep.output {
            rul::engine::RuntimeValue::Scalar(v) => Ok(v),
            other => Err(format!("expected scalar output, got {other:?}")),
        }
    }

    /// Execute against `inputs` and return `(scalar, ExecutionReport)` for telemetry checks.
    pub fn execute_report(
        &self,
        inputs: &[&[f64]],
    ) -> Result<(f64, rul::engine::ExecutionReport), String> {
        let rep = self
            .inner
            .execute_tier2(inputs)
            .map_err(|e| format!("VerifiedHandle::execute_tier2 failed: {e:?}"))?;
        match rep.output {
            rul::engine::RuntimeValue::Scalar(v) => Ok((v, rep)),
            other => Err(format!("expected scalar output, got {other:?}")),
        }
    }

    /// Execute with an optional `ArenaZoneMap` on Arena 0 (`verify_ns == 0`).
    pub fn execute_scalar_zm(&self, inputs: &[&[f64]], zm: &ArenaZoneMap) -> Result<f64, String> {
        let rep = self
            .inner
            .execute_tier2_with_zonemap(inputs, Some(zm))
            .map_err(|e| format!("VerifiedHandle::execute_tier2_with_zonemap failed: {e:?}"))?;
        match rep.output {
            rul::engine::RuntimeValue::Scalar(v) => Ok(v),
            other => Err(format!("expected scalar output, got {other:?}")),
        }
    }

    /// Execute with per-arena optional [`ArenaZoneMap`]s (`verify_ns == 0`), enabling
    /// multi-column tile pruning across `AND`-ed predicates on different arenas.
    pub fn execute_value_report_with_zonemaps(
        &self,
        inputs: &[&[f64]],
        zonemaps: &[Option<&ArenaZoneMap>],
    ) -> Result<rul::engine::ExecutionReport, String> {
        let prog = self.inner.program();
        if inputs.len() != prog.arenas.len() {
            return Err(format!(
                "[RUL-H004] input count {} does not match program arena count {}",
                inputs.len(),
                prog.arenas.len()
            ));
        }
        if zonemaps.len() != prog.arenas.len() {
            return Err(format!(
                "[RUL-H004] zonemap count {} does not match program arena count {}",
                zonemaps.len(),
                prog.arenas.len()
            ));
        }
        for (i, (arena, col)) in prog.arenas.iter().zip(inputs.iter()).enumerate() {
            if arena.element_count as usize != col.len() {
                return Err(format!(
                    "[RUL-H005] arena {i} expects {} rows, input column has {}",
                    arena.element_count,
                    col.len()
                ));
            }
        }
        let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.inner.execute_tier2_with_zonemaps(inputs, zonemaps)
        }));
        match out {
            Ok(Ok(rep)) => Ok(rep),
            Ok(Err(e)) => Err(format!(
                "[{}] rul execution failed: {e}",
                diagnostics::runtime_code(&e)
            )),
            Err(_) => {
                Err("[RUL-H006] rul execution panicked (caught at the host boundary)".to_string())
            }
        }
    }

    /// Execute with per-arena optional [`ArenaZoneMap`]s and return
    /// `(scalar, ExecutionReport)` (`telemetry.verify_ns == 0`).
    pub fn execute_scalar_with_zonemaps(
        &self,
        inputs: &[&[f64]],
        zonemaps: &[Option<&ArenaZoneMap>],
    ) -> Result<(f64, rul::engine::ExecutionReport), String> {
        let rep = self.execute_value_report_with_zonemaps(inputs, zonemaps)?;
        match rep.output {
            rul::engine::RuntimeValue::Scalar(v) => Ok((v, rep)),
            other => Err(format!("[RUL-H008] expected scalar output, got {other:?}")),
        }
    }

    /// Count how many `L1_TILE_LEN` execution tiles in this verified program's Tier 2
    /// plan can be skipped entirely using `zonemaps` without reading column payloads.
    pub fn count_prunable_tiles(&self, zonemaps: &[Option<&ArenaZoneMap>]) -> usize {
        self.inner.count_prunable_tiles(zonemaps)
    }

    /// Execute with per-arena optional [`ArenaZoneMap`]s and [`TileDecodeProvider`]s
    /// (Discussion #68 Gap E, `rul-lang/rul#115`).
    ///
    /// Provider-backed arenas may pass an empty slice (`&[]`) in `inputs` so callers
    /// avoid allocating a full-column decoded buffer in RAM. Pruned tiles incur zero
    /// `decode_tile` calls; provider failures fail closed with `[RUL-R017]`.
    pub fn execute_value_report_with_tile_providers(
        &self,
        inputs: &[&[f64]],
        zonemaps: &[Option<&ArenaZoneMap>],
        providers: &[Option<&dyn TileDecodeProvider>],
    ) -> Result<rul::engine::ExecutionReport, String> {
        let prog = self.inner.program();
        if inputs.len() != prog.arenas.len() {
            return Err(format!(
                "[RUL-H004] input count {} does not match program arena count {}",
                inputs.len(),
                prog.arenas.len()
            ));
        }
        if zonemaps.len() != prog.arenas.len() {
            return Err(format!(
                "[RUL-H004] zonemap count {} does not match program arena count {}",
                zonemaps.len(),
                prog.arenas.len()
            ));
        }
        if providers.len() != prog.arenas.len() {
            return Err(format!(
                "[RUL-H004] provider count {} does not match program arena count {}",
                providers.len(),
                prog.arenas.len()
            ));
        }
        for (i, ((arena, col), prov)) in prog
            .arenas
            .iter()
            .zip(inputs.iter())
            .zip(providers.iter())
            .enumerate()
        {
            let empty_ok = prov.is_some() && col.is_empty();
            if !empty_ok && arena.element_count as usize != col.len() {
                return Err(format!(
                    "[RUL-H005] arena {i} expects {} rows, input column has {}",
                    arena.element_count,
                    col.len()
                ));
            }
        }
        let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.inner
                .execute_tier2_with_tile_providers(inputs, zonemaps, providers)
        }));
        match out {
            Ok(Ok(rep)) => Ok(rep),
            Ok(Err(e)) => Err(format!(
                "[{}] rul execution failed: {e}",
                diagnostics::runtime_code(&e)
            )),
            Err(_) => {
                Err("[RUL-H006] rul execution panicked (caught at the host boundary)".to_string())
            }
        }
    }

    /// Execute with per-arena optional [`ArenaZoneMap`]s and [`TileDecodeProvider`]s
    /// and return `(scalar, ExecutionReport)` (`telemetry.verify_ns == 0`).
    pub fn execute_scalar_with_tile_providers(
        &self,
        inputs: &[&[f64]],
        zonemaps: &[Option<&ArenaZoneMap>],
        providers: &[Option<&dyn TileDecodeProvider>],
    ) -> Result<(f64, rul::engine::ExecutionReport), String> {
        let rep = self.execute_value_report_with_tile_providers(inputs, zonemaps, providers)?;
        match rep.output {
            rul::engine::RuntimeValue::Scalar(v) => Ok((v, rep)),
            other => Err(format!("[RUL-H008] expected scalar output, got {other:?}")),
        }
    }

    /// Execute against `inputs` with host-boundary arena checks (`[RUL-H004]` /
    /// `[RUL-H005]`) and panic catching (`[RUL-H006]`), returning the full
    /// [`rul::engine::ExecutionReport`] (`telemetry.verify_ns == 0`).
    pub fn execute_value_report(
        &self,
        inputs: &[&[f64]],
    ) -> Result<rul::engine::ExecutionReport, String> {
        let prog = self.inner.program();
        if inputs.len() != prog.arenas.len() {
            return Err(format!(
                "[RUL-H004] input count {} does not match program arena count {}",
                inputs.len(),
                prog.arenas.len()
            ));
        }
        for (i, (arena, col)) in prog.arenas.iter().zip(inputs.iter()).enumerate() {
            if arena.element_count as usize != col.len() {
                return Err(format!(
                    "[RUL-H005] arena {i} expects {} rows, input column has {}",
                    arena.element_count,
                    col.len()
                ));
            }
        }
        let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.inner.execute_tier2(inputs)
        }));
        match out {
            Ok(Ok(rep)) => Ok(rep),
            Ok(Err(e)) => Err(format!(
                "[{}] rul execution failed: {e}",
                diagnostics::runtime_code(&e)
            )),
            Err(_) => {
                Err("[RUL-H006] rul execution panicked (caught at the host boundary)".to_string())
            }
        }
    }

    /// Execute against `inputs` with host-boundary checks and return the runtime value
    /// (`telemetry.verify_ns == 0`).
    pub fn execute_value(&self, inputs: &[&[f64]]) -> Result<rul::engine::RuntimeValue, String> {
        Ok(self.execute_value_report(inputs)?.output)
    }

    /// Host-boundary scalar twin of [`run_assembled`] (`telemetry.verify_ns == 0`).
    pub fn execute_assembled_scalar(&self, inputs: &[&[f64]]) -> Result<f64, String> {
        match self.execute_value(inputs)? {
            rul::engine::RuntimeValue::Scalar(v) => Ok(v),
            other => Err(format!("[RUL-H008] expected scalar output, got {other:?}")),
        }
    }

    /// Host-boundary vector twin of [`run_assembled_column`] (`telemetry.verify_ns == 0`).
    pub fn execute_column(&self, inputs: &[&[f64]]) -> Result<Vec<f64>, String> {
        match self.execute_value(inputs)? {
            rul::engine::RuntimeValue::ColumnF64(values) => Ok(values),
            _ => Err("[RUL-H007] expected f64 column output".into()),
        }
    }

    /// Host-boundary mask twin of [`run_assembled_mask`] (`telemetry.verify_ns == 0`).
    pub fn execute_mask(&self, inputs: &[&[f64]]) -> Result<Vec<bool>, String> {
        match self.execute_value(inputs)? {
            rul::engine::RuntimeValue::ColumnMask(m) => Ok(m),
            other => Err(format!(
                "[RUL-H012] expected column-mask output, got {other:?}"
            )),
        }
    }
}

#[cfg(test)]
mod verify_once_tests {
    use super::*;
    use rulite_frames::COL_AMOUNT;

    #[test]
    fn verified_handle_rejects_non_cap_none_at_prepare() {
        let mut prog = build_program(
            16,
            &Query::SumAll {
                value_col: COL_AMOUNT,
            },
            false,
        )
        .0
        .expect("sum program");
        prog.capability_mask = 1; // non-CAP_NONE
        let err = VerifiedHandle::prepare(prog).expect_err("must reject non-CAP_NONE");
        assert!(err.contains("RUL-H001"), "unexpected error: {err}");
    }

    #[test]
    fn verified_handle_matches_execute_tier2_fused_bit_exact_and_zero_verify_ns() {
        let n = 1_000usize;
        let data: Vec<f64> = (0..n).map(|i| ((i * 37) % 10_000) as f64).collect();

        for q in [
            Query::SumAll {
                value_col: COL_AMOUNT,
            },
            Query::FilterAgg {
                filter_col: COL_AMOUNT,
                pred: Pred::Gt,
                thr: 5_000.0,
                count: false,
            },
        ] {
            let prog = build_program(n, &q, false).0.expect("build program");
            let (base_val, _base_rep) = run_scalar_report(&prog, &[data.as_slice()]);
            let handle = VerifiedHandle::prepare(prog).expect("prepare");
            let (prep_val, prep_rep) = handle
                .execute_report(&[data.as_slice()])
                .expect("execute_report");

            assert_eq!(
                base_val.to_bits(),
                prep_val.to_bits(),
                "bit-exact parity failed for {q:?}"
            );
            assert_eq!(prep_rep.telemetry.verify_ns, 0);

            // Runtime bounds check must still reject short slice.
            assert!(handle.execute_scalar(&[&data[..500]]).is_err());
        }
    }

    #[test]
    fn plan_cache_verified_handle_zero_verify_ns_and_tree_parity() {
        let n = 1_000usize;
        let data: Vec<f64> = (0..n).map(|i| ((i * 29) % 5_000) as f64).collect();
        let q = Query::FilterAgg {
            filter_col: COL_AMOUNT,
            pred: Pred::Gt,
            thr: 2_000.0,
            count: false,
        };
        let key = PlanKey {
            frame_hash: frame_hash(&q),
            n: n as u32,
            mc: false,
            schema_epoch: 0,
            dataset_version: 0,
        };
        let mut cache = PlanCache::new();
        let (h1, _) = cache.get_or_build_verified(key, || build_program(n, &q, false));
        let (h2, _) = cache.get_or_build_verified(key, || build_program(n, &q, false));
        let h1 = h1.expect("filter program");
        let h2 = h2.expect("cached filter program");
        assert!(
            Arc::ptr_eq(&h1, &h2),
            "cache hit must reuse Arc<VerifiedHandle>"
        );
        assert_eq!((cache.misses, cache.hits, cache.verifications), (1, 1, 1));

        let (v, rep) = h2.execute_report(&[&data]).expect("execute cached handle");
        assert_eq!(rep.telemetry.verify_ns, 0);
        let expected = run_scalar(h2.program(), &[&data]);
        assert_eq!(v.to_bits(), expected.to_bits());
        assert_eq!(
            run_verified_scalar(&h2, &[&data]).to_bits(),
            expected.to_bits()
        );

        // Large (> BLOCK = 262_144) reduction must keep bit-exact parity with run_scalar.
        let big_n = 256 * 1024 + 9;
        let big: Vec<f64> = (0..big_n).map(|i| ((i * 13) % 1_000) as f64).collect();
        let big_q = Query::FilterAgg {
            filter_col: COL_AMOUNT,
            pred: Pred::Gt,
            thr: 500.0,
            count: false,
        };
        let big_prog = build_program(big_n, &big_q, false).0.expect("big filter");
        let big_expected = run_scalar(&big_prog, &[&big]);
        let big_handle = VerifiedHandle::prepare(big_prog).expect("prepare big");
        assert_eq!(
            run_verified_scalar(&big_handle, &[&big]).to_bits(),
            big_expected.to_bits()
        );
    }

    #[test]
    fn verified_handle_assemble_mask_and_bounds_preserve_codes() {
        let n = 64usize;
        let col_a: Vec<f64> = (0..n).map(|i| (i % 10) as f64).collect();
        let col_b: Vec<f64> = (0..n).map(|i| ((i * 3) % 10) as f64).collect();
        let built =
            build_filter_mask_program(n, &[3, 5], &[(3, Pred::Gt, 4.0), (5, Pred::Le, 7.0)]);
        let src = program_to_rul(&built);
        let handle = VerifiedHandle::assemble(&src).expect("assemble mask");
        let rep = handle
            .execute_value_report(&[&col_a, &col_b])
            .expect("execute_value_report");
        assert_eq!(rep.telemetry.verify_ns, 0);
        let mask = handle
            .execute_mask(&[&col_a, &col_b])
            .expect("execute_mask");
        assert_eq!(mask, run_assembled_mask(&built, &[&col_a, &col_b]).unwrap());

        assert!(handle
            .execute_mask(&[&col_a])
            .unwrap_err()
            .starts_with("[RUL-H004]"));
        assert!(handle
            .execute_mask(&[&col_a, &col_b[..32]])
            .unwrap_err()
            .starts_with("[RUL-H005]"));
        assert!(handle
            .execute_assembled_scalar(&[&col_a, &col_b])
            .unwrap_err()
            .starts_with("[RUL-H008]"));
        assert!(handle
            .execute_column(&[&col_a, &col_b])
            .unwrap_err()
            .starts_with("[RUL-H007]"));
        let cap_src = src.replacen("cap 0x0", "cap 0x10", 1);
        assert!(VerifiedHandle::assemble(&cap_src)
            .unwrap_err()
            .starts_with("[RUL-H001]"));
    }

    #[test]
    fn verified_handle_tile_decode_provider_skips_pruned_tiles_and_fails_closed() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountingProvider<'a> {
            data: &'a [f64],
            decoded_tiles: AtomicUsize,
            fail_tile: Option<usize>,
        }

        impl TileDecodeProvider for CountingProvider<'_> {
            fn decode_tile(
                &self,
                _arena_id: usize,
                tile_start: usize,
                out: &mut [f64],
            ) -> Result<(), TileDecodeError> {
                if self.fail_tile == Some(tile_start) {
                    return Err(TileDecodeError::new(format!(
                        "corrupt tile at {tile_start}"
                    )));
                }
                self.decoded_tiles.fetch_add(1, Ordering::Relaxed);
                out.copy_from_slice(&self.data[tile_start..tile_start + out.len()]);
                Ok(())
            }
        }

        // 8 L1 tiles: only the final tile (index 7) exceeds threshold 5000.0.
        let n = L1_TILE_LEN * 8;
        let data: Vec<f64> = (0..n)
            .map(|i| {
                let tile = i / L1_TILE_LEN;
                if tile == 7 {
                    6_000.0 + (i % L1_TILE_LEN) as f64
                } else {
                    (tile as f64) * 100.0 + (i % 100) as f64
                }
            })
            .collect();
        let zm = build_zone_map(&data);

        let q = Query::FilterReduce {
            filter_col: 2,
            pred: Pred::Gt,
            thr: 5_000.0,
            agg: Agg::Sum,
        };
        let prog = build_program(n, &q, false).0.expect("filter sum program");
        let handle = VerifiedHandle::prepare(prog).expect("prepare filter sum");
        let want = handle.execute_scalar(&[&data]).expect("full-column oracle");

        // Empty `&[]` input slice: zero full-column decoded buffer allocated for arena 0!
        let ok_provider = CountingProvider {
            data: &data,
            decoded_tiles: AtomicUsize::new(0),
            fail_tile: None,
        };
        let (got, rep) = handle
            .execute_scalar_with_tile_providers(&[&[]], &[Some(&zm)], &[Some(&ok_provider)])
            .expect("provider execution");
        assert_eq!(rep.telemetry.verify_ns, 0);
        assert_eq!(got.to_bits(), want.to_bits());
        assert_eq!(
            ok_provider.decoded_tiles.load(Ordering::Relaxed),
            1,
            "only surviving tile 7 should be decoded; 7 pruned tiles must incur 0 decode calls"
        );

        // Corrupt surviving tile fails closed with [RUL-R017].
        let bad_provider = CountingProvider {
            data: &data,
            decoded_tiles: AtomicUsize::new(0),
            fail_tile: Some(7 * L1_TILE_LEN),
        };
        let err = handle
            .execute_scalar_with_tile_providers(&[&[]], &[Some(&zm)], &[Some(&bad_provider)])
            .unwrap_err();
        assert!(
            err.starts_with("[RUL-R017]"),
            "expected [RUL-R017] TileDecodeFailed, got: {err}"
        );

        // Mismatched provider/zonemap slice lengths fail closed with [RUL-H004].
        assert!(handle
            .execute_scalar_with_tile_providers(&[&[]], &[], &[Some(&ok_provider)])
            .unwrap_err()
            .starts_with("[RUL-H004]"));
        assert!(handle
            .execute_scalar_with_tile_providers(&[&[]], &[Some(&zm)], &[])
            .unwrap_err()
            .starts_with("[RUL-H004]"));
    }
}
