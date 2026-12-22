//! rul-sqlite-wasm — the rul-sqlite engine core as WebAssembly.
//!
//! Same execution model as the native product (`src/main.rs`): typed
//! frame shapes are translated into real rul programs via
//! `SymbolicGraphBuilder`, verified by rul's verifier, and executed by
//! rul's Tier-2 fused columnar engine over SoA `f64` columns. Group-by
//! uses the v3 single-pass glue kernel. The v2 PK index (sorted SoA +
//! binary search) answers point/range frames when built.
//!
//! WASM constraints honoured here: in-memory only (columns arrive as
//! JS `Float64Array`s), no `std::fs`, no `Instant` (the JS host times),
//! single-threaded (no MultiCore schedule is ever requested — on
//! wasm32-unknown-unknown there are no threads to spawn).

#[path = "../../crates/kernels/src/groups.rs"]
mod groups;
#[path = "../../crates/rul-adapter/src/tree.rs"]
mod tree;
#[cfg(feature = "vec")]
mod vec;
use std::cell::RefCell;
use std::collections::HashMap;
#[cfg(feature = "vec")]
pub use vec::VectorIndex;

use js_sys::{Float64Array, Object, Reflect};
use rul::bytecode::{Opcode, RulProgram, ScheduleHint, TypeLane, CAP_NONE};
use rul::engine::{RuntimeValue, VerifiedProgram};
use rul::transpiler::SymbolicGraphBuilder;
use wasm_bindgen::prelude::*;

/// Module start hook. Required by the current wasm-bindgen bundler/web
/// glue, which calls `__wbindgen_start` unconditionally — without a
/// `#[wasm_bindgen(start)]` function the export does not exist and
/// workerd fails at load with "__wbindgen_start is not a function"
/// (found by actually running the Workers example, 2026-12-09).
#[wasm_bindgen(start)]
pub fn start() {}

// ---------------------------------------------------------------------------
// Table state
// ---------------------------------------------------------------------------

/// v2 PK index, generalised from the native harness: ALL columns are
/// permuted into key order, so point/range frames can read any value
/// column from the sorted layout directly.
struct PkIndex {
    key_col: usize,
    sorted_cols: Vec<Vec<f64>>, // sorted_cols[c] is column c in key order
}

struct GroupIndex {
    keys: Vec<f64>,      // sorted unique group keys
    row_group: Vec<u32>, // per-row index into `keys`
}

fn build_group_index(gcol: &[f64]) -> Result<GroupIndex, JsError> {
    const DENSE_MAX: usize = 4096;
    const EMPTY: u32 = u32::MAX;

    let mut dense = [EMPTY; DENSE_MAX];
    let mut keys: Vec<f64> = Vec::new();
    let mut row_group: Vec<u32> = Vec::with_capacity(gcol.len());
    let mut dense_ok = true;

    for &v in gcol {
        if v.is_nan() {
            return Err(JsError::new("NaN group key"));
        }
        if v >= 0.0 && v < DENSE_MAX as f64 && (v as usize) as f64 == v {
            let idx = v as usize;
            let mut slot = dense[idx];
            if slot == EMPTY {
                slot = keys.len() as u32;
                dense[idx] = slot;
                keys.push(if v == 0.0 { 0.0 } else { v });
            }
            row_group.push(slot);
        } else {
            dense_ok = false;
            break;
        }
    }

    if !dense_ok {
        keys.clear();
        row_group.clear();
        let mut pos: HashMap<u64, u32> = HashMap::new();
        for &v in gcol {
            if v.is_nan() {
                return Err(JsError::new("NaN group key"));
            }
            let b = if v == 0.0 { 0u64 } else { v.to_bits() };
            let slot = *pos.entry(b).or_insert_with(|| {
                let next = keys.len() as u32;
                keys.push(if v == 0.0 { 0.0 } else { v });
                next
            });
            row_group.push(slot);
        }
    }

    let k = keys.len();
    let mut order: Vec<usize> = (0..k).collect();
    order.sort_by(|&a, &b| keys[a].partial_cmp(&keys[b]).unwrap());
    if !order.iter().enumerate().all(|(i, &o)| i == o) {
        let sorted_keys: Vec<f64> = order.iter().map(|&i| keys[i]).collect();
        let mut remap = vec![0u32; k];
        for (new_idx, &old_idx) in order.iter().enumerate() {
            remap[old_idx] = new_idx as u32;
        }
        for rg in &mut row_group {
            *rg = remap[*rg as usize];
        }
        keys = sorted_keys;
    }

    Ok(GroupIndex { keys, row_group })
}

// Programs only capture arena length, layout and literal operands. The
// table owns the cache and supplies fresh slices on every execution.
// Separate COUNT and SUM plans. Compare floating-point literals by bits.
#[derive(PartialEq)]
enum Plan {
    Sum(usize),
    Filter(u8, u64, bool, bool),
    Range(u64, u64, bool, bool),
    Point(u64, bool),
}

#[derive(Default)]
struct Plans {
    slots: Vec<(Plan, VerifiedProgram)>,
    builds: u32,
}

struct Table {
    plans: RefCell<Plans>,
    cols: Vec<Vec<f64>>,
    n: usize,
    pk: Option<PkIndex>,
    groups: HashMap<usize, GroupIndex>, // by group column index
}

impl Table {
    fn run(&self, key: Plan, inputs: &[&[f64]]) -> Result<f64, JsError> {
        const LIMIT: usize = 16;
        let mut plans = self.plans.borrow_mut();
        if let Some((_, p)) = plans.slots.iter().find(|(id, _)| id == &key) {
            // Plan was already verified before insertion into the cache.
            return execute_verified(p, inputs);
        }
        let program = match key {
            Plan::Sum(n) => prog_sum_all(n),
            Plan::Filter(op, threshold, same, count) => {
                prog_filter(self.n, op, f64::from_bits(threshold), same, count)
            }
            Plan::Range(lo, hi, same, count) => {
                prog_range(self.n, f64::from_bits(lo), f64::from_bits(hi), same, count)
            }
            Plan::Point(id, same) => prog_point_scan(self.n, f64::from_bits(id), same),
        };
        let verified = VerifiedProgram::verify(program)
            .map_err(|e| JsError::new(&format!("rul verify failed: {e:?}")))?;
        let result = execute_verified(&verified, inputs)?;
        if plans.slots.len() == LIMIT {
            plans.slots.remove(0);
        }
        plans.slots.push((key, verified));
        plans.builds = plans.builds.saturating_add(1);
        Ok(result)
    }

    fn col(&self, idx: usize) -> Result<&[f64], JsError> {
        self.cols.get(idx).map(|c| c.as_slice()).ok_or_else(|| {
            JsError::new(&format!("no column {idx} (table has {})", self.cols.len()))
        })
    }
}

// ---------------------------------------------------------------------------
// rul program building — trimmed, table-general versions of the native
// harness builders (src/main.rs). One rul program = one scalar output,
// so COUNT+SUM is two programs, exactly as natively.
// ---------------------------------------------------------------------------

fn builder(n: u32, ncols: usize) -> (SymbolicGraphBuilder, ScheduleHint) {
    let mut b = SymbolicGraphBuilder::new(CAP_NONE);
    for _ in 0..ncols {
        b.add_arena(n, TypeLane::F64X8, false);
    }
    (b, ScheduleHint::fused_simd(1))
}

fn execute_verified(prog: &VerifiedProgram, inputs: &[&[f64]]) -> Result<f64, JsError> {
    if let Some(sum) = tree::sum_verified(prog, inputs, None, 1) {
        return sum.map_err(|e| JsError::new(&format!("rul execution failed: {e:?}")));
    }
    let rep = prog
        .execute_tier2(inputs)
        .map_err(|e| JsError::new(&format!("rul execution failed: {e:?}")))?;
    match rep.output {
        RuntimeValue::Scalar(v) => Ok(v),
        other => Err(JsError::new(&format!(
            "expected scalar output, got {other:?}"
        ))),
    }
}

fn prog_sum_all(n: usize) -> RulProgram {
    let (mut b, s) = builder(n as u32, 1);
    b.emit_arena_input("$v", 0, 1, s).expect("arena input");
    b.emit_unary_op("$sum", Opcode::ReduceSum, TypeLane::F64_SCALAR, "$v", s)
        .expect("reduce");
    b.finish("$sum").expect("finish")
}

/// Filter aggregate over columns laid out as [filter] (filter == value)
/// or [filter, value]. pred: 0 Gt | 1 Lt | 2 Eq | 3 Ge | 4 Le | 5 Ne.
/// Ge/Le have no rul opcode: composed as MaskOr(CmpGt, CmpEq) /
/// MaskOr(CmpLt, CmpEq), exactly as `rulite_frames::Pred` / the native
/// rul-adapter do. Ne (#267) is the exact complement of Eq, NOT
/// MaskOr(CmpGt, CmpLt): under IEEE semantics Gt/Lt are both false for
/// NaN, so the composed form silently dropped NaN rows and returned
/// [0, 0] for a NaN threshold, while the SQL path's `CmpOp::Ne`
/// evaluates `v != thr` — true for NaN rows and for every row when
/// `thr` is NaN. MaskNot(CmpEq) is NOT usable here either: the rul
/// verifier rejects a column MaskNot (ShapeMismatch Scalar vs Column,
/// verified 2026-12-16, #261). So Ne selects via arithmetic inside the
/// program: `sel = base - SelectZero(CmpEq, base)` where `base` is the
/// value (or 1.0 for COUNT) — per-element exact (0 or base), and the
/// canonical ReduceSum then runs over exactly the `v != thr` subset,
/// NaN values included (a selected NaN value sums to NaN, as in SQL).
/// The composed forms run two compare passes over the filter column
/// (O(N) time / O(N) mask space, unchanged Big O; ~2x constant on the
/// compare step only).
fn prog_filter(n: usize, pred: u8, thr: f64, same_col: bool, count: bool) -> RulProgram {
    let (mut b, s) = builder(n as u32, if same_col { 1 } else { 2 });
    b.emit_arena_input("$f", 0, 1, s).expect("filter input");
    if !same_col {
        b.emit_arena_input("$amt", 1, 1, s).expect("value input");
    }
    b.emit_const_f64("$thr", thr, s).expect("const");
    match pred {
        0 | 1 | 2 => {
            let op = [Opcode::CmpGt, Opcode::CmpLt, Opcode::CmpEq][pred as usize];
            b.emit_binary_op("$m", op, TypeLane::MASKX8, "$f", "$thr", s)
                .expect("cmp");
        }
        3 | 4 => {
            let strict = if pred == 3 {
                Opcode::CmpGt
            } else {
                Opcode::CmpLt
            };
            b.emit_binary_op("$ms", strict, TypeLane::MASKX8, "$f", "$thr", s)
                .expect("cmp strict");
            b.emit_binary_op("$me", Opcode::CmpEq, TypeLane::MASKX8, "$f", "$thr", s)
                .expect("cmp eq");
            b.emit_binary_op("$m", Opcode::MaskOr, TypeLane::MASKX8, "$ms", "$me", s)
                .expect("mask or");
        }
        5 => {
            // Ne = complement of Eq (#267, see doc comment above).
            let val_sym = if same_col { "$f" } else { "$amt" };
            let base = if count {
                b.emit_const_f64("$one", 1.0, s).expect("one");
                "$one"
            } else {
                val_sym
            };
            b.emit_binary_op("$me", Opcode::CmpEq, TypeLane::MASKX8, "$f", "$thr", s)
                .expect("cmp eq");
            b.emit_binary_op("$seq", Opcode::SelectZero, TypeLane::F64X8, "$me", base, s)
                .expect("sel eq");
            b.emit_binary_op("$sel", Opcode::Sub, TypeLane::F64X8, base, "$seq", s)
                .expect("sel ne");
            b.emit_unary_op("$sum", Opcode::ReduceSum, TypeLane::F64_SCALAR, "$sel", s)
                .expect("reduce");
            return b.finish("$sum").expect("finish");
        }
        _ => unreachable!("filter_count_sum validates the predicate code"),
    }
    let val_sym = if same_col { "$f" } else { "$amt" };
    if count {
        b.emit_const_f64("$one", 1.0, s).expect("one");
        b.emit_binary_op("$sel", Opcode::SelectZero, TypeLane::F64X8, "$m", "$one", s)
            .expect("sel");
    } else {
        b.emit_binary_op(
            "$sel",
            Opcode::SelectZero,
            TypeLane::F64X8,
            "$m",
            val_sym,
            s,
        )
        .expect("sel");
    }
    b.emit_unary_op("$sum", Opcode::ReduceSum, TypeLane::F64_SCALAR, "$sel", s)
        .expect("reduce");
    b.finish("$sum").expect("finish")
}

/// Range aggregate over columns laid out as [key] (key == value) or
/// [key, value]: lo <= key < hi for every f64 bound (#268). Ge has no
/// rul opcode, so the lower bound is composed as MaskOr(CmpGt, CmpEq)
/// exactly as in `prog_filter` — the old `key > lo - 1.0` trick was
/// only equivalent for integer keys and broke fractional bounds and
/// lo >= 2^53 (where lo - 1.0 == lo). The composed form runs two
/// compare passes over the key column (O(N) time / O(N) mask space,
/// unchanged Big O; ~2x constant on the lower-bound compare only),
/// matching the PK-index path bit-for-bit in membership.
fn prog_range(n: usize, lo: f64, hi: f64, same_col: bool, count: bool) -> RulProgram {
    let (mut b, s) = builder(n as u32, if same_col { 1 } else { 2 });
    b.emit_arena_input("$k", 0, 1, s).expect("key input");
    if !same_col {
        b.emit_arena_input("$amt", 1, 1, s).expect("value input");
    }
    b.emit_const_f64("$lo", lo, s).expect("lo");
    b.emit_const_f64("$hi", hi, s).expect("hi");
    b.emit_binary_op("$mgt", Opcode::CmpGt, TypeLane::MASKX8, "$k", "$lo", s)
        .expect("cmpgt");
    b.emit_binary_op("$meq", Opcode::CmpEq, TypeLane::MASKX8, "$k", "$lo", s)
        .expect("cmpeq");
    b.emit_binary_op("$mlo", Opcode::MaskOr, TypeLane::MASKX8, "$mgt", "$meq", s)
        .expect("mask or");
    b.emit_binary_op("$mhi", Opcode::CmpLt, TypeLane::MASKX8, "$k", "$hi", s)
        .expect("cmphi");
    b.emit_binary_op("$m", Opcode::MaskAnd, TypeLane::MASKX8, "$mlo", "$mhi", s)
        .expect("and");
    let val_sym = if same_col { "$k" } else { "$amt" };
    if count {
        b.emit_const_f64("$one", 1.0, s).expect("one");
        b.emit_binary_op("$sel", Opcode::SelectZero, TypeLane::F64X8, "$m", "$one", s)
            .expect("sel");
    } else {
        b.emit_binary_op(
            "$sel",
            Opcode::SelectZero,
            TypeLane::F64X8,
            "$m",
            val_sym,
            s,
        )
        .expect("sel");
    }
    b.emit_unary_op("$sum", Opcode::ReduceSum, TypeLane::F64_SCALAR, "$sel", s)
        .expect("reduce");
    b.finish("$sum").expect("finish")
}

/// Point lookup as a scan (used only when no PK index exists): SUM over
/// a unique-key equality mask. Valid only for unique keys — the same
/// documented caveat as the native v1 Q4 path.
fn prog_point_scan(n: usize, target: f64, same_col: bool) -> RulProgram {
    let (mut b, s) = builder(n as u32, if same_col { 1 } else { 2 });
    b.emit_arena_input("$k", 0, 1, s).expect("key input");
    if !same_col {
        b.emit_arena_input("$amt", 1, 1, s).expect("value input");
    }
    b.emit_const_f64("$t", target, s).expect("t");
    b.emit_binary_op("$m", Opcode::CmpEq, TypeLane::MASKX8, "$k", "$t", s)
        .expect("cmp");
    let val_sym = if same_col { "$k" } else { "$amt" };
    b.emit_binary_op(
        "$sel",
        Opcode::SelectZero,
        TypeLane::F64X8,
        "$m",
        val_sym,
        s,
    )
    .expect("sel");
    b.emit_unary_op("$sum", Opcode::ReduceSum, TypeLane::F64_SCALAR, "$sel", s)
        .expect("reduce");
    b.finish("$sum").expect("finish")
}

// ---------------------------------------------------------------------------
// Engine — the wasm-bindgen frame API
// ---------------------------------------------------------------------------

#[wasm_bindgen]
pub struct Engine {
    tables: HashMap<String, Table>,
}

impl Engine {
    fn table(&self, name: &str) -> Result<&Table, JsError> {
        self.tables
            .get(name)
            .ok_or_else(|| JsError::new(&format!("no table '{name}'")))
    }
    fn table_mut(&mut self, name: &str) -> Result<&mut Table, JsError> {
        self.tables
            .get_mut(name)
            .ok_or_else(|| JsError::new(&format!("no table '{name}'")))
    }
}

#[wasm_bindgen]
impl Engine {
    #[wasm_bindgen(constructor)]
    pub fn new() -> Engine {
        Engine {
            tables: HashMap::new(),
        }
    }

    /// Create an empty table snapshot. Columns are appended in order
    /// with `add_column`; column indices are positional (0, 1, 2, …),
    /// exactly like the native frame layouts.
    pub fn create_table(&mut self, name: &str) {
        self.tables.insert(
            name.to_string(),
            Table {
                plans: RefCell::default(),
                cols: Vec::new(),
                n: 0,
                pk: None,
                groups: HashMap::new(),
            },
        );
    }

    /// Append one column (copied out of the JS typed array) to a table.
    /// All columns of a table must have equal length.
    pub fn add_column(&mut self, table: &str, data: &Float64Array) -> Result<(), JsError> {
        let col = data.to_vec();
        let t = self.table_mut(table)?;
        if t.cols.is_empty() {
            t.n = col.len();
        } else if col.len() != t.n {
            return Err(JsError::new(&format!(
                "column length {} != table rows {}",
                col.len(),
                t.n
            )));
        }
        t.cols.push(col);
        t.pk = None; // layout changed; any index is stale
        t.groups.clear();
        t.plans.get_mut().slots.clear();
        Ok(())
    }

    /// Successful plan builds since table creation. Eviction never resets it.
    pub fn plan_builds(&self, table: &str) -> Result<u32, JsError> {
        Ok(self.table(table)?.plans.borrow().builds)
    }

    pub fn row_count(&self, table: &str) -> Result<f64, JsError> {
        Ok(self.table(table)?.n as f64)
    }

    pub fn column_count(&self, table: &str) -> Result<f64, JsError> {
        Ok(self.table(table)?.cols.len() as f64)
    }

    /// Build the v2 PK index over `key_col`: sorts every column by the
    /// key (one-time cost, like SQLite's index build at insert time).
    /// Afterwards `point` and `range_count_sum` use binary search +
    /// slice programs instead of scans.
    pub fn build_pk_index(&mut self, table: &str, key_col: usize) -> Result<(), JsError> {
        let t = self.table_mut(table)?;
        let keys = t.col(key_col)?;
        if keys.iter().any(|x| x.is_nan()) {
            return Err(JsError::new("NaN primary key"));
        }
        let already_sorted = keys.windows(2).all(|w| w[0] <= w[1]);
        let sorted_cols: Vec<Vec<f64>> = if already_sorted {
            t.cols.clone()
        } else {
            let keys_owned = keys.to_vec();
            let mut order: Vec<usize> = (0..t.n).collect();
            order.sort_by(|&a, &b| keys_owned[a].partial_cmp(&keys_owned[b]).unwrap());
            t.cols
                .iter()
                .map(|c| order.iter().map(|&i| c[i]).collect())
                .collect()
        };
        t.pk = Some(PkIndex {
            key_col,
            sorted_cols,
        });
        Ok(())
    }

    /// Frame: COUNT(*) over the whole table.
    pub fn count(&self, table: &str) -> Result<f64, JsError> {
        Ok(self.table(table)?.n as f64)
    }

    /// Frame: SUM(value_col) via a rul Tier-2 program (native Q1 shape).
    pub fn sum(&self, table: &str, value_col: usize) -> Result<f64, JsError> {
        let t = self.table(table)?;
        let col = t.col(value_col)?;
        t.run(Plan::Sum(t.n), &[col])
    }

    /// Frame: [COUNT(*), SUM(value_col)].
    pub fn count_sum(&self, table: &str, value_col: usize) -> Result<Float64Array, JsError> {
        let s = self.sum(table, value_col)?;
        Ok(Float64Array::from(&[self.count(table)?, s][..]))
    }

    /// Frame: [COUNT, SUM(value_col)] over rows where
    /// filter_col (gt|lt|eq|ge|le|ne) thr. Native Q2 shape (two rul programs).
    pub fn filter_count_sum(
        &self,
        table: &str,
        filter_col: usize,
        pred: &str,
        thr: f64,
        value_col: usize,
    ) -> Result<Float64Array, JsError> {
        let t = self.table(table)?;
        let f = t.col(filter_col)?;
        let same = filter_col == value_col;
        let inputs: Vec<&[f64]> = if same {
            vec![f]
        } else {
            vec![f, t.col(value_col)?]
        };
        let op = match pred {
            "gt" => 0,
            "lt" => 1,
            "eq" => 2,
            "ge" => 3,
            "le" => 4,
            "ne" => 5,
            other => {
                return Err(JsError::new(&format!(
                    "unknown predicate '{other}' (use gt|lt|eq|ge|le|ne)"
                )))
            }
        };
        let sum = t.run(Plan::Filter(op, thr.to_bits(), same, false), &inputs)?;
        let cnt = t.run(Plan::Filter(op, thr.to_bits(), same, true), &inputs)?;
        Ok(Float64Array::from(&[cnt, sum][..]))
    }

    /// Frame: [COUNT, SUM(value_col)] over lo <= key < hi, where the key
    /// is the PK-index column if an index exists, else column 0 (scan).
    /// Native Q3 / Q3-v2 shapes.
    pub fn range_count_sum(
        &self,
        table: &str,
        lo: f64,
        hi: f64,
        value_col: usize,
    ) -> Result<Float64Array, JsError> {
        let t = self.table(table)?;
        t.col(value_col)?;
        // Empty-range guard applies to BOTH paths (#268): previously it
        // lived only in the PK-index branch, so the scan path returned
        // rows for hi <= lo and disagreed with the indexed path.
        if lo.is_nan() || hi.is_nan() || hi <= lo {
            return Ok(Float64Array::from(&[0., 0.][..]));
        }
        if let Some(pk) = &t.pk {
            let keys = &pk.sorted_cols[pk.key_col];
            let start = keys.partition_point(|&v| v < lo);
            let end = keys.partition_point(|&v| v < hi);
            let slice = &pk.sorted_cols[value_col][start..end];
            let sum = if slice.is_empty() {
                0.0
            } else {
                t.run(Plan::Sum(slice.len()), &[slice])?
            };
            return Ok(Float64Array::from(&[(end - start) as f64, sum][..]));
        }
        let k = t.col(0)?;
        let same = value_col == 0;
        let inputs: Vec<&[f64]> = if same {
            vec![k]
        } else {
            vec![k, t.col(value_col)?]
        };
        let sum = t.run(
            Plan::Range(lo.to_bits(), hi.to_bits(), same, false),
            &inputs,
        )?;
        let cnt = t.run(Plan::Range(lo.to_bits(), hi.to_bits(), same, true), &inputs)?;
        Ok(Float64Array::from(&[cnt, sum][..]))
    }

    /// Frame: value_col of the row whose key == `key`. Uses the PK index
    /// when present (binary search, native Q4-v2); otherwise a scan over
    /// column 0 as key (unique keys only, native Q4 v1 caveat).
    /// Returns NaN when the key is absent (index path).
    pub fn point(&self, table: &str, key: f64, value_col: usize) -> Result<f64, JsError> {
        let t = self.table(table)?;
        t.col(value_col)?;
        if let Some(pk) = &t.pk {
            let keys = &pk.sorted_cols[pk.key_col];
            if key.is_nan() {
                return Ok(f64::NAN);
            }
            return Ok(
                match keys.binary_search_by(|v| v.partial_cmp(&key).unwrap()) {
                    Ok(i) => pk.sorted_cols[value_col][i],
                    Err(_) => f64::NAN,
                },
            );
        }
        let k = t.col(0)?;
        let same = value_col == 0;
        let inputs: Vec<&[f64]> = if same {
            vec![k]
        } else {
            vec![k, t.col(value_col)?]
        };
        t.run(Plan::Point(key.to_bits(), same), &inputs)
    }

    /// Frame: GROUP BY group_col over value_col — v3 single-pass glue
    /// kernel (one pass, all groups). Group keys may be fractional. Both zeros are equal.
    /// NaN keys return an error. Returns a JS object
    /// `{ keys, counts, sums }` of Float64Arrays, keys ascending.
    pub fn group_by(
        &mut self,
        table: &str,
        group_col: usize,
        value_col: usize,
    ) -> Result<JsValue, JsError> {
        // Build (or reuse) the per-row group index for this column.
        if !self.table(table)?.groups.contains_key(&group_col) {
            let t = self.table(table)?;
            let gcol = t.col(group_col)?;
            let gi = build_group_index(gcol)?;
            self.table_mut(table)?.groups.insert(group_col, gi);
        }
        let t = self.table(table)?;
        let gi = &t.groups[&group_col];
        let amount = t.col(value_col)?;
        let mut counts = vec![0f64; gi.keys.len()];
        let mut sums = vec![0f64; gi.keys.len()];
        // Canonical balanced-tree reduction for every group count (#271):
        // the old >16 sequential fallback made float sums depend on the
        // number of groups. `reduce_wide` is bit-identical to the 16-bucket
        // `groups::reduce` where they overlap.
        let (c, s) = groups::reduce_wide(&gi.row_group, amount, gi.keys.len());
        for i in 0..gi.keys.len() {
            counts[i] = c[i] as f64;
            sums[i] = s[i];
        }
        let obj = Object::new();
        Reflect::set(&obj, &"keys".into(), &Float64Array::from(&gi.keys[..])).unwrap();
        Reflect::set(&obj, &"counts".into(), &Float64Array::from(&counts[..])).unwrap();
        Reflect::set(&obj, &"sums".into(), &Float64Array::from(&sums[..])).unwrap();
        Ok(obj.into())
    }
}

// Test-only entry point. Keep the assembler out of the distributed module.
#[cfg(feature = "corpus")]
#[wasm_bindgen]
pub fn corpus_eval(source: &str, x: &[f64]) -> Result<f64, JsError> {
    let p = rul::transpiler::assemble_rul(source)
        .map_err(|e| JsError::new(rul::diagnostics::diagnose_rul_error(&e).code))?;
    if p.capability_mask != CAP_NONE || !p.ffi_meta.is_empty() || !p.export_meta.is_empty() {
        return Err(JsError::new("RUL-H001"));
    }
    if p.arenas.len() != 1 || p.arenas[0].element_count as usize != x.len() {
        return Err(JsError::new("RUL-H005"));
    }
    let vp = VerifiedProgram::verify(p)
        .map_err(|e| JsError::new(rul::diagnostics::diagnose_verify_error_detached(&e).code))?;
    execute_verified(&vp, &[x])
}
