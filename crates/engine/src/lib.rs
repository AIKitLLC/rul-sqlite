//! rulite-engine — the thin facade over the rul-sqlite modules.
//!
//! Composes frames + columns + index + kernels + rul-adapter into the
//! query API the benchmark harness (and later, agents) call. The facade
//! owns exactly one piece of logic of its own — [`inputs_for`], mapping
//! a query's arena layout onto dataset columns — plus the [`Engine`]
//! state object (dataset + its PK index). Everything else is a curated
//! re-export, so callers depend on this crate alone.
//!
//! Dependency direction is one-way and acyclic:
//! `engine -> {frames, columns, index, kernels, rul-adapter}`,
//! `index -> columns`, `rul-adapter -> frames`, and frames/columns/
//! kernels depend on nothing. SQLite (rusqlite) is NOT here — it lives
//! only in the bench crate and test code.

use std::sync::Arc;

use rulite_frames::layout;

pub use rulite_columns::{
    gen_columns, gen_dataset, gen_join_dataset, gen_text_dataset, read_col, write_col,
    ClusteredDataset, Dataset, Dictionary, JoinDataset, SplitMix64, TextColumn, TextDataset, SEED,
};
pub use rulite_columns::{VectorColumn, VectorError};
pub use rulite_frames::{Agg, Frame, Pred, Query, COL_CITY, COL_STATUS};
pub use rulite_index::PkIndex;
pub use rulite_index::{build_code_index, build_pk_index, CodeIndex};
pub use rulite_index::{
    count_via_zone_map, exists_via_bloom, filter_agg_pruned, ColumnPruning, ColumnZoneMap,
    ExistenceResult, PrunePred, PruneStats, SparsePkIndex, TablePruning, TableZoneMaps, TileBloom,
    TileDecision,
};
pub use rulite_index::{
    nearest_k, plan_vector_search, probe_data_shape, probe_data_shape_le_bytes, AnnPolicy,
    DataRegime, DataShapeProfile, HnswIndex, HnswParams, HnswSearchScratch, IvfIndex, IvfParams,
    NearestK, Neighbor, PlanReason, PlannerInput, QualityTarget, QuantCodec, RowFilter,
    SearchBackend, SearchPlan, Sq4Index, Sq8Index, VectorMetric,
};
pub use rulite_index::{tokenize as fts_tokenize, FtsIndex, MatchMode, TextMatch};
pub use rulite_kernels::{
    agg_over_indices, avg as kernel_avg, count_distinct, filter_agg_in, filter_agg_multi,
    gather_f64, group_by_codes, group_by_multi, hash_join_pairs, min_max, AggSet, JoinPairs,
};
pub use rulite_kernels::{
    approx_count_distinct, approx_quantile, HyperLogLog, QuantileSketch, HLL_STATE_BYTES,
    TDIGEST_MAX_STATE_BYTES,
};
pub use rulite_kernels::{categories_u8, group_by_parallel, group_by_single_pass};
pub use rulite_kernels::{cmp_eq, cmp_ge, cmp_gt, cmp_le, cmp_lt, select_indices, PredSpec};
pub mod ccol_provider;
pub use ccol_provider::{CcolLazyStats, CcolTileProvider};
pub use rulite_rul::{
    assemble_rul, build_program, build_zone_map, build_zone_map_with_bloom, check_cap_none,
    count_distinct_sorted_f64, frame_hash, group_by_segmented_sorted_f64, mc_allowed,
    program_context, program_size_bytes, program_to_rls, program_to_rul, run_assembled, run_scalar,
    run_scalar_report, run_scalar_zm, run_verified_scalar, run_verified_scalar_workers,
    run_verified_scalar_zm, verify_program, AmountGt, ArenaZoneMap, PlanCache, PlanKey, RulProgram,
    SortedGroupBy, TileDecodeError, TileDecodeProvider, TileSum, VerifiedHandle, ERROR_CATALOG,
};
pub use rulite_store::{
    CcolTileEntry, CcolTileIndex, ColKind, Column, ColumnBatch, ColumnDef, ForeignKey,
    Reader as StoreReader, Store, TableData,
};

/// Column slices in the query's arena order (see `rulite_frames::layout`).
///
/// v3 (audit DO NOW #2): borrows the dataset columns — v1/v2 cloned
/// every column on every call (304–374 µs and 8 MB alloc per 1M-row
/// column, measured in docs/perf_audit_2026-12-09.md). Zero-copy now:
/// callers pass the returned slices straight to the rul engine.
///
/// Pass `Some(clustered)` to read the clustered layout's columns.
pub fn inputs_for<'a>(
    q: &Query,
    ds: &'a Dataset,
    clustered: Option<&'a ClusteredDataset>,
) -> Vec<&'a [f64]> {
    let cols: Vec<&'a [f64]> = match clustered {
        Some(c) => vec![&c.id, &c.category, &c.amount],
        None => vec![&ds.id, &ds.category, &ds.amount],
    };
    layout(q).iter().map(|&ci| cols[ci]).collect()
}

/// Engine state: a dataset plus its pre-built PK index. Query flow for
/// callers: `prepare` a query into rul program(s) once, feed it
/// `inputs(...)` slices per run, execute via `run_scalar`.
///
/// F8: the engine also owns the pre-verified [`PlanCache`], the schema
/// epoch and the dataset version. `prepare_cached` verifies a program
/// pair once and serves it from the cache afterwards; bumping the
/// schema epoch or swapping the dataset invalidates every entry (the
/// key carries both counters, and the map is cleared as well).
///
/// # Example
///
/// Prepare a sum once and supply the column slices in frame order.
///
/// ```
/// use rulite_engine::{gen_dataset, run_scalar, Engine, Query};
/// let engine = Engine::new(gen_dataset(100));
/// let query = Query::SumAll { value_col: 2 };
/// let plan = engine.prepare_cached(&query, false).0.unwrap();
/// let inputs = engine.inputs(&query, None);
/// let sum = run_scalar(&plan, &inputs);
/// assert_eq!(sum, engine.dataset().amount.iter().sum::<f64>());
/// ```
pub struct Engine {
    ds: Dataset,
    pk: PkIndex,
    layout: KeyLayout,
    /// Interior-mutable so the cached query paths stay `&self`, like
    /// the rest of the read API (callers hold dataset borrows across
    /// queries; the cache is not Sync and the engine is single-thread
    /// per instance by design, as before).
    cache: std::cell::RefCell<PlanCache>,
    schema_epoch: u64,
    dataset_version: u64,
}

// Checked once per immutable snapshot. The public index also supports
// arbitrary sorted keys, including fractional values and gaps.
#[derive(Clone, Copy, PartialEq)]
enum KeyLayout {
    DenseSource,
    DenseIndex,
    Sparse,
}

fn key_layout(ds: &Dataset, pk: &PkIndex) -> KeyLayout {
    let dense = |ids: &[f64]| ids.iter().enumerate().all(|(i, &id)| id == i as f64);
    if ds.id.len() == ds.n && ds.amount.len() == ds.n && dense(&ds.id) {
        KeyLayout::DenseSource
    } else if dense(&pk.ids) {
        KeyLayout::DenseIndex
    } else {
        KeyLayout::Sparse
    }
}

impl Engine {
    /// Build the engine (and its one-time PK index) over a dataset.
    pub fn new(ds: Dataset) -> Engine {
        let pk = rulite_index::build_pk_index(&ds);
        Engine {
            layout: key_layout(&ds, &pk),
            ds,
            pk,
            cache: std::cell::RefCell::new(PlanCache::new()),
            schema_epoch: 0,
            dataset_version: 0,
        }
    }

    /// Borrow the current snapshot in its original row order.
    pub fn dataset(&self) -> &Dataset {
        &self.ds
    }

    /// The current schema epoch (bumps on every recorded schema
    /// change; see [`Engine::bump_schema_epoch`]). External readers
    /// (e.g. the MCP snapshot server) report this as the snapshot
    /// epoch so a client can tell two generations of a snapshot
    /// apart.
    pub fn schema_epoch(&self) -> u64 {
        self.schema_epoch
    }

    /// The current dataset version (bumps on every dataset swap;
    /// see [`Engine::set_dataset`]).
    pub fn dataset_version(&self) -> u64 {
        self.dataset_version
    }

    /// The snapshot epoch: the pair (schema epoch, dataset version)
    /// packed as schema_epoch * 2^32 + dataset_version. Changes iff
    /// either counter changes.
    pub fn epoch(&self) -> u64 {
        (self.schema_epoch << 32) | self.dataset_version
    }

    /// Borrow the sorted primary keys and the amounts in key order.
    pub fn pk_index(&self) -> &PkIndex {
        &self.pk
    }

    /// Replace the dataset (new snapshot): rebuilds the PK index,
    /// bumps the dataset version and invalidates the plan cache, so
    /// no program built for the old dataset generation is served.
    pub fn set_dataset(&mut self, ds: Dataset) {
        self.pk = rulite_index::build_pk_index(&ds);
        self.layout = key_layout(&ds, &self.pk);
        self.ds = ds;
        self.dataset_version += 1;
        self.cache.borrow_mut().invalidate();
    }

    /// Record a schema change: bumps the schema epoch and invalidates
    /// the plan cache.
    pub fn bump_schema_epoch(&mut self) {
        self.schema_epoch += 1;
        self.cache.borrow_mut().invalidate();
    }

    /// (hits, misses, verifications, entries) of the plan cache.
    pub fn plan_cache_stats(&self) -> (u64, u64, u64, usize) {
        let c = self.cache.borrow();
        (c.hits, c.misses, c.verifications, c.len())
    }

    /// Translate a query into rul program(s) sized for the full dataset.
    pub fn prepare(&self, q: &Query, mc: bool) -> (Option<RulProgram>, Option<RulProgram>) {
        build_program(self.ds.n, q, mc)
    }

    /// Translate a query into rul program(s) sized for `n` rows — e.g.
    /// the slice a PK-index range lookup lands on.
    pub fn prepare_sized(
        n: usize,
        q: &Query,
        mc: bool,
    ) -> (Option<RulProgram>, Option<RulProgram>) {
        build_program(n, q, mc)
    }

    /// F8 cached verified prepare: build + verify once per (frame hash, n, mc,
    /// schema epoch, dataset version), then serve `Arc<VerifiedHandle>` clones
    /// from the plan cache so repeated executions run with `telemetry.verify_ns == 0`.
    pub fn prepare_verified(
        &self,
        q: &Query,
        mc: bool,
    ) -> (Option<Arc<VerifiedHandle>>, Option<Arc<VerifiedHandle>>) {
        self.prepare_sized_verified(self.ds.n, q, mc)
    }

    /// [`Engine::prepare_verified`] for an explicit arena length (the
    /// Q3-v2 slice path: the slice length is part of the key).
    pub fn prepare_sized_verified(
        &self,
        n: usize,
        q: &Query,
        mc: bool,
    ) -> (Option<Arc<VerifiedHandle>>, Option<Arc<VerifiedHandle>>) {
        let Ok(n32) = u32::try_from(n) else {
            return (None, None);
        };
        let key = PlanKey {
            frame_hash: frame_hash(q),
            n: n32,
            mc,
            schema_epoch: self.schema_epoch,
            dataset_version: self.dataset_version,
        };
        self.cache
            .borrow_mut()
            .get_or_build_verified(key, || build_program(n, q, mc))
    }

    /// F8 cached prepare (backwards-compatible [`RulProgram`] wrapper over
    /// [`Engine::prepare_verified`]): build + verify once per key, then serve
    /// clones from the plan cache. Prefer [`Engine::prepare_verified`] +
    /// [`run_verified_scalar`] on hot paths (`telemetry.verify_ns == 0`).
    pub fn prepare_cached(&self, q: &Query, mc: bool) -> (Option<RulProgram>, Option<RulProgram>) {
        self.prepare_sized_cached(self.ds.n, q, mc)
    }

    /// [`Engine::prepare_cached`] for an explicit arena length (the
    /// Q3-v2 slice path: the slice length is part of the key).
    pub fn prepare_sized_cached(
        &self,
        n: usize,
        q: &Query,
        mc: bool,
    ) -> (Option<RulProgram>, Option<RulProgram>) {
        let Ok(n32) = u32::try_from(n) else {
            return (None, None);
        };
        let key = PlanKey {
            frame_hash: frame_hash(q),
            n: n32,
            mc,
            schema_epoch: self.schema_epoch,
            dataset_version: self.dataset_version,
        };
        self.cache
            .borrow_mut()
            .get_or_build(key, || build_program(n, q, mc))
    }

    // -- Phase 1 executions (SQLite semantics: empty selection → None
    //    for SUM/MIN/MAX/AVG, Some(0) for COUNT) ----------------------

    /// MIN or MAX over a whole column via a cached [`VerifiedHandle`]
    /// ReduceMin/ReduceMax program (`verify_ns == 0`). `None` iff the dataset is empty.
    pub fn minmax_all(&self, value_col: usize, max: bool) -> Option<f64> {
        if self.ds.n == 0 {
            return None;
        }
        let q = Query::MinMaxAll { value_col, max };
        let (p, _) = self.prepare_verified(&q, false);
        let inp = self.inputs(&q, None);
        Some(run_verified_scalar(&p.unwrap(), &inp))
    }

    /// AVG over a whole column as one composed call: cached [`VerifiedHandle`]
    /// SUM program + the arena length as COUNT, divided here. `None` iff
    /// the dataset is empty (SQLite AVG of no rows is NULL).
    pub fn avg_all(&self, value_col: usize) -> Option<f64> {
        if self.ds.n == 0 {
            return None;
        }
        let q = Query::AvgAll { value_col };
        let (p, _) = self.prepare_verified(&q, false);
        let inp = self.inputs(&q, None);
        Some(run_verified_scalar(&p.unwrap(), &inp) / self.ds.n as f64)
    }

    /// Execute a FilterReduce or MultiFilterAgg query end-to-end
    /// through the verified plan cache (`verify_ns == 0`), returning the
    /// aggregate with SQLite NULL semantics. COUNT returns Some(0) on an empty selection.
    pub fn filter_reduce(&self, q: &Query) -> Option<f64> {
        let agg = match q {
            Query::FilterReduce { agg, .. } => *agg,
            Query::MultiFilterAgg { preds, agg } if preds.is_empty() => {
                // Empty conjunction is TRUE (matches `filter_agg_glue`): aggregate all rows.
                return match *agg {
                    Agg::Count => Some(self.ds.n as f64),
                    _ if self.ds.n == 0 => None,
                    Agg::Sum => {
                        let sum_q = Query::SumAll { value_col: 2 };
                        let (p, _) = self.prepare_verified(&sum_q, false);
                        let inp = self.inputs(&sum_q, None);
                        p.map(|h| run_verified_scalar(&h, &inp))
                    }
                    Agg::Min => self.minmax_all(2, false),
                    Agg::Max => self.minmax_all(2, true),
                    Agg::Avg => self.avg_all(2),
                };
            }
            Query::MultiFilterAgg { agg, .. } => *agg,
            _ => panic!("filter_reduce only for reduce shapes, got {q:?}"),
        };
        let (sum_p, cnt_p) = self.prepare_verified(q, false);
        let inp = self.inputs(q, None);
        let cnt = run_verified_scalar(
            &cnt_p.expect("reduce shapes always build a count program"),
            &inp,
        );
        if agg == Agg::Count {
            return Some(cnt);
        }
        if cnt == 0.0 {
            return None;
        }
        let primary = run_verified_scalar(
            &sum_p.expect("non-count reduce shapes build a primary program"),
            &inp,
        );
        match agg {
            Agg::Sum | Agg::Min | Agg::Max => Some(primary),
            Agg::Avg => Some(primary / cnt),
            Agg::Count => unreachable!("count returned above"),
        }
    }

    /// Exact COUNT DISTINCT over a dataset column.
    ///
    /// Tries the `O(1)`-space `rul::cas::exec_count_distinct_sorted_f64` fast-path
    /// first (`16.91×` faster on 100k sorted rows; see `docs/bench_rul_cas_ab_2026-12-22.md`)
    /// and falls back fail-closed to `rulite_kernels::count_distinct` if unsorted or `NaN`.
    pub fn count_distinct(&self, col: usize) -> i64 {
        let slice = self.column(col);
        count_distinct_sorted_f64(slice).unwrap_or_else(|| count_distinct(slice))
    }

    // -- F4 approximate aggregates (issue #6) -------------------------
    // APPROXIMATE by design: these return HyperLogLog / t-digest-style
    // estimates with measured error bounds (see rulite_kernels::approx
    // for the acceptance measurements). They are the execution path
    // for Query::ApproxCountDistinct / Query::ApproxQuantile ONLY —
    // no exact method calls them, and their results must never be
    // compared with exact equality.

    /// The HyperLogLog sketch over a dataset column (mergeable
    /// partial state, exactly 16,384 bytes serialised).
    pub fn approx_count_distinct_sketch(&self, col: usize) -> HyperLogLog {
        HyperLogLog::from_column(self.column(col))
    }

    /// APPROXIMATE distinct count over a dataset column (HyperLogLog
    /// estimate; for the exact count use [`Engine::count_distinct`]).
    pub fn approx_count_distinct(&self, col: usize) -> f64 {
        self.approx_count_distinct_sketch(col).estimate()
    }

    /// The quantile sketch over a dataset column (mergeable partial
    /// state, at most 16,016 bytes serialised).
    pub fn approx_quantile_sketch(&self, col: usize) -> QuantileSketch {
        QuantileSketch::from_column(self.column(col))
    }

    /// APPROXIMATE quantile `q` over a dataset column (t-digest-style
    /// sketch estimate; `None` iff the dataset is empty or q is
    /// outside [0, 1]). There is no exact quantile method — exact
    /// quantiles require sorting the column.
    pub fn approx_quantile(&self, col: usize, q: f64) -> Option<f64> {
        self.approx_quantile_sketch(col).quantile(q)
    }

    /// Multi-column GROUP BY over dataset columns (single pass), value = amount column.
    ///
    /// For single-column group-by on sorted keys with `<= 4,096` distinct groups,
    /// delegates to `rul::cas::exec_group_by_segmented_f64` (`2.22×`–`7.41×` faster on
    /// 100k sorted rows; twin of `stdlib/group_by.rul`). Falls back fail-closed to
    /// `rulite_kernels::group_by_multi` on unsorted, `NaN`, or high-cardinality keys.
    pub fn group_by_multi(&self, group_cols: &[usize]) -> Vec<(Vec<f64>, i64, f64)> {
        if group_cols.len() == 1 {
            let k = self.column(group_cols[0]);
            if let Some(gb) = group_by_segmented_sorted_f64(k, &self.ds.amount, 4_096) {
                return gb
                    .keys
                    .into_iter()
                    .zip(gb.counts)
                    .zip(gb.sums)
                    .map(|((key, cnt), sum)| (vec![key], cnt, sum))
                    .collect();
            }
        }
        let keys: Vec<&[f64]> = group_cols.iter().map(|&c| self.column(c)).collect();
        group_by_multi(&keys, &self.ds.amount)
    }

    /// The full AggSet (count/sum/min/max/avg) for a MultiFilterAgg
    /// query via the glue kernel — the single-pass counterpart of
    /// [`Engine::filter_reduce`], cross-checked against it in tests.
    pub fn filter_agg_glue(&self, q: &Query) -> AggSet {
        let preds = match q {
            Query::MultiFilterAgg { preds, .. } => preds,
            _ => panic!("filter_agg_glue only for MultiFilterAgg, got {q:?}"),
        };
        let specs: Vec<rulite_kernels::PredSpec> = preds
            .iter()
            .map(|&(col, pred, thr)| rulite_kernels::PredSpec {
                col: self.column(col),
                cmp: match pred {
                    Pred::Gt => rulite_kernels::cmp_gt,
                    Pred::Lt => rulite_kernels::cmp_lt,
                    Pred::Eq => rulite_kernels::cmp_eq,
                    Pred::Ge => rulite_kernels::cmp_ge,
                    Pred::Le => rulite_kernels::cmp_le,
                },
                thr,
            })
            .collect();
        filter_agg_multi(&specs, &self.ds.amount)
    }

    fn column(&self, col: usize) -> &[f64] {
        match col {
            0 => &self.ds.id,
            1 => &self.ds.category,
            2 => &self.ds.amount,
            _ => panic!("dataset has columns 0..=2, got {col}"),
        }
    }

    /// Arena-ordered column slices for a query (see [`inputs_for`]).
    pub fn inputs<'a>(
        &'a self,
        q: &Query,
        clustered: Option<&'a ClusteredDataset>,
    ) -> Vec<&'a [f64]> {
        inputs_for(q, &self.ds, clustered)
    }

    /// Prepare both aggregates for amount > threshold against this snapshot.
    pub fn prepare_amount_gt(&self, threshold: f64) -> Result<AmountGt<'_>, String> {
        AmountGt::prepare(&self.ds.amount, threshold)
    }

    /// Direct offsets for verified zero-based IDs, binary search otherwise.
    pub fn point(&self, target_id: f64) -> Option<f64> {
        let amounts = match self.layout {
            // Reuse the payload touched by scans instead of a second working set.
            KeyLayout::DenseSource => &self.ds.amount,
            KeyLayout::DenseIndex => &self.pk.amounts,
            KeyLayout::Sparse if target_id.is_nan() => return None,
            KeyLayout::Sparse => return self.pk.point(target_id),
        };
        // Casts saturate and truncate. Reject non-integers and preserve -0.
        let row = target_id as usize;
        if row as f64 != target_id {
            return None;
        }
        amounts.get(row).copied()
    }

    /// PK-index range bounds: contiguous [start, end) with lo <= id < hi.
    pub fn range_bounds(&self, lo: f64, hi: f64) -> (usize, usize) {
        if self.layout != KeyLayout::Sparse {
            let bound = |x: f64| (x.ceil() as usize).min(self.pk.ids.len());
            let start = bound(lo);
            // Float-to-usize conversion saturates at both ends. As on
            // the binary-search path NaN denotes an empty interval.
            let end = if hi > lo { bound(hi) } else { start };
            return (start, end);
        }
        self.pk.range_bounds(lo, hi)
    }

    /// The u8 category codes for the glue group-by kernel.
    pub fn categories_u8(&self) -> Vec<u8> {
        categories_u8(&self.ds.category)
    }
}

// ---------------------------------------------------------------------------
// L1 — TEXT facade over a [`TextDataset`].
//
// Strings never enter the execution path: the facade resolves a
// query string through the column's dictionary ONCE, then runs the
// existing machinery on the f64 code column — rul masked-reduce
// programs for equality aggregates (via the plan cache), glue
// kernels for IN and GROUP BY, the code index for point lookups.
// A string with no dictionary code is an empty selection with
// SQLite semantics (COUNT → 0, SUM/MIN/MAX/AVG → NULL/None), never
// an error and never a panic.
// ---------------------------------------------------------------------------

/// Error for text operations L1 deliberately does not support.
/// LIKE / substring / collation / case-insensitive compare break
/// the fixed-width code layout (roadmap L1 scope) — they return
/// this error rather than ever producing a wrong result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TextError {
    /// The operation requires text semantics outside dictionary equality.
    Unsupported(String),
}

impl std::fmt::Display for TextError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TextError::Unsupported(what) => write!(f, "UNSUPPORTED (L1 dictionary TEXT): {what}"),
        }
    }
}

impl std::error::Error for TextError {}

/// Engine over a text dataset: the base numeric columns plus the
/// dictionary-encoded city/status columns, their code indexes, and
/// a plan cache for the text-equality rul programs. Immutable after
/// construction (snapshot semantics, like the rest of the engine).
pub struct TextEngine {
    tds: TextDataset,
    city_index: CodeIndex,
    status_index: CodeIndex,
    cache: std::cell::RefCell<PlanCache>,
}

impl TextEngine {
    /// Build both code indexes for an immutable text snapshot.
    ///
    /// ```
    /// use rulite_engine::{gen_text_dataset, TextEngine, COL_CITY};
    /// let engine = TextEngine::new(gen_text_dataset(100));
    /// let groups = engine.text_group_by(COL_CITY);
    /// let rows: i64 = groups.iter().map(|(_, count, _)| *count).sum();
    /// assert_eq!(rows, 100);
    /// ```
    pub fn new(tds: TextDataset) -> TextEngine {
        let city_index = build_code_index(&tds.city.codes);
        let status_index = build_code_index(&tds.status.codes);
        TextEngine {
            tds,
            city_index,
            status_index,
            cache: std::cell::RefCell::new(PlanCache::new()),
        }
    }

    /// Borrow the numeric data and both dictionary-encoded columns.
    pub fn text_dataset(&self) -> &TextDataset {
        &self.tds
    }

    /// Borrow just the numeric columns in the same row order as the text codes.
    pub fn dataset(&self) -> &Dataset {
        &self.tds.base
    }

    fn text_column(&self, text_col: usize) -> &TextColumn {
        match text_col {
            rulite_frames::COL_CITY => &self.tds.city,
            rulite_frames::COL_STATUS => &self.tds.status,
            _ => panic!("not a text column index (expected COL_CITY/COL_STATUS), got {text_col}"),
        }
    }

    fn code_index(&self, text_col: usize) -> &CodeIndex {
        match text_col {
            rulite_frames::COL_CITY => &self.city_index,
            rulite_frames::COL_STATUS => &self.status_index,
            _ => panic!("not a text column index, got {text_col}"),
        }
    }

    /// Arena-ordered slices over all five columns of the text table.
    fn inputs<'a>(&'a self, q: &Query) -> Vec<&'a [f64]> {
        let cols: Vec<&'a [f64]> = vec![
            &self.tds.base.id,
            &self.tds.base.category,
            &self.tds.base.amount,
            &self.tds.city.codes,
            &self.tds.status.codes,
        ];
        layout(q).iter().map(|&ci| cols[ci]).collect()
    }

    fn prepare_verified(
        &self,
        q: &Query,
    ) -> (Option<Arc<VerifiedHandle>>, Option<Arc<VerifiedHandle>>) {
        let Ok(n32) = u32::try_from(self.tds.base.n) else {
            return (None, None);
        };
        let key = PlanKey {
            frame_hash: frame_hash(q),
            n: n32,
            mc: false,
            schema_epoch: 0,
            dataset_version: 0,
        };
        self.cache
            .borrow_mut()
            .get_or_build_verified(key, || build_program(self.tds.base.n, q, false))
    }

    /// `text_col = value` feeding one aggregate over amount, through
    /// the cached [`VerifiedHandle`] masked-reduce programs (`verify_ns == 0`).
    /// SQLite NULL semantics: a value absent from the dictionary (or an empty
    /// selection) gives COUNT = Some(0), everything else None.
    pub fn text_eq_agg(&self, text_col: usize, value: &str, agg: Agg) -> Option<f64> {
        let col = self.text_column(text_col);
        let Some(code) = col.code_of(value) else {
            return if agg == Agg::Count { Some(0.0) } else { None };
        };
        let q = Query::TextEqAgg {
            text_col,
            code: code as f64,
            agg,
        };
        let (sum_p, cnt_p) = self.prepare_verified(&q);
        let inp = self.inputs(&q);
        let cnt = run_verified_scalar(
            &cnt_p.expect("text-eq shapes always build a count program"),
            &inp,
        );
        if agg == Agg::Count {
            return Some(cnt);
        }
        if cnt == 0.0 {
            return None;
        }
        let primary = run_verified_scalar(
            &sum_p.expect("non-count text-eq shapes build a primary program"),
            &inp,
        );
        match agg {
            Agg::Sum | Agg::Min | Agg::Max => Some(primary),
            Agg::Avg => Some(primary / cnt),
            Agg::Count => unreachable!("count returned above"),
        }
    }

    /// The glue single-pass counterpart of [`TextEngine::text_eq_agg`]
    /// returning the whole [`AggSet`] — cross-checked against the rul
    /// path and SQLite in the harness/tests.
    pub fn text_eq_agg_glue(&self, text_col: usize, value: &str) -> AggSet {
        let col = self.text_column(text_col);
        let Some(code) = col.code_of(value) else {
            return AggSet {
                count: 0,
                sum: 0.0,
                min: None,
                max: None,
            };
        };
        let spec = rulite_kernels::PredSpec {
            col: &col.codes,
            cmp: rulite_kernels::cmp_eq,
            thr: code as f64,
        };
        filter_agg_multi(&[spec], &self.tds.base.amount)
    }

    /// `text_col IN (values...)` feeding one aggregate over amount
    /// (glue kernel). Values absent from the dictionary match no row
    /// and are silently dropped, exactly as in SQLite.
    pub fn text_in_agg(&self, text_col: usize, values: &[&str], agg: Agg) -> Option<f64> {
        let col = self.text_column(text_col);
        let set: std::collections::HashSet<u32> =
            values.iter().filter_map(|v| col.code_of(v)).collect();
        let got = filter_agg_in(&col.codes, &set, &self.tds.base.amount);
        match agg {
            Agg::Count => Some(got.count as f64),
            Agg::Sum => {
                if got.count == 0 {
                    None
                } else {
                    Some(got.sum)
                }
            }
            Agg::Min => got.min,
            Agg::Max => got.max,
            Agg::Avg => got.avg(),
        }
    }

    /// GROUP BY on a text column over amount: (key, count, sum)
    /// sorted by key in SQLite BINARY collation order (byte order —
    /// Rust's `str` ordering on UTF-8 is byte order).
    pub fn text_group_by(&self, text_col: usize) -> Vec<(String, i64, f64)> {
        let col = self.text_column(text_col);
        let mut rows: Vec<(String, i64, f64)> = group_by_codes(&col.codes, &self.tds.base.amount)
            .into_iter()
            .map(|(code, cnt, sum)| {
                (
                    col.dict
                        .value(code)
                        .expect("group code in dictionary")
                        .to_string(),
                    cnt,
                    sum,
                )
            })
            .collect();
        rows.sort_by(|a, b| a.0.cmp(&b.0));
        rows
    }

    /// Point lookup by text key through the dictionary + code index
    /// (no scan): the FIRST row carrying `value` as (row index,
    /// amount). `None` iff the value is not in the dictionary.
    pub fn text_point(&self, text_col: usize, value: &str) -> Option<(usize, f64)> {
        let rows = self.text_rows(text_col, value);
        rows.first()
            .and_then(|&row| self.tds.base.amount.get(row).copied().map(|amt| (row, amt)))
    }

    /// All rows carrying `value` on `text_col`, ascending, from the
    /// code index. Empty slice iff the value is not in the dictionary.
    pub fn text_rows(&self, text_col: usize, value: &str) -> &[usize] {
        let col = self.text_column(text_col);
        match col.code_of(value) {
            Some(code) => self.code_index(text_col).rows_for_code(code as f64),
            None => &[],
        }
    }

    /// Rows whose code on `text_col` lies in `[lo, hi)` (dictionary
    /// codes), from the code index — range access over the code
    /// column through the existing index layer.
    pub fn text_code_range(&self, text_col: usize, lo: u32, hi: u32) -> &[usize] {
        self.code_index(text_col)
            .rows_in_code_range(lo as f64, hi as f64)
    }

    // -- F9 — full-text search (issue #12). The index is built over
    // an immutable snapshot of one text column and owned by the
    // caller (build-at-load, in-RAM, like the F5 metadata); these
    // methods are the TextMatch frame's execution path.

    /// Build an F9 inverted index over `text_col`'s decoded values.
    pub fn build_fts(&self, text_col: usize) -> FtsIndex {
        FtsIndex::build(self.text_column(text_col))
    }

    /// Execute a [`TextMatch`] against an index built from the SAME
    /// column: matching row ids, sorted ascending. The index does
    /// not record which column it was built over, so pairing index
    /// and column is the caller's responsibility; `text_col` is
    /// validated as a text column here.
    pub fn text_match(&self, index: &FtsIndex, m: &TextMatch) -> Vec<u32> {
        let _ = self.text_column(m.text_col);
        index.search(m)
    }

    /// Search-then-aggregate composition: the [`TextMatch`] row ids
    /// feed [`agg_over_indices`] over the amount column — the F9
    /// counterpart of the join composition in [`JoinEngine`].
    /// COUNT of an empty match is 0 and SUM/MIN/MAX are `None`,
    /// matching the AggSet convention (see `agg_over_indices`).
    pub fn text_match_agg(&self, index: &FtsIndex, m: &TextMatch) -> AggSet {
        let rows = self.text_match(index, m);
        agg_over_indices(&rows, &self.tds.base.amount)
    }

    // -- Out of L1 scope: clear UNSUPPORTED errors, never wrong results.

    /// LIKE is out of L1 scope (roadmap): patterns need substring
    /// semantics that fixed-width codes cannot express.
    pub fn text_like_agg(
        &self,
        _text_col: usize,
        _pattern: &str,
        _agg: Agg,
    ) -> Result<Option<f64>, TextError> {
        Err(TextError::Unsupported(
            "LIKE pattern matching on TEXT columns (needs substring semantics; see roadmap F9/L1 scope)".to_string(),
        ))
    }

    /// Substring search (`instr(col, x) > 0`) is out of L1 scope.
    pub fn text_substring_agg(
        &self,
        _text_col: usize,
        _needle: &str,
        _agg: Agg,
    ) -> Result<Option<f64>, TextError> {
        Err(TextError::Unsupported(
            "substring search on TEXT columns (out of L1 scope: fixed-width dictionary codes carry no substring structure)".to_string(),
        ))
    }

    /// Case-insensitive comparison is out of L1 scope: dictionary
    /// codes are exact-string codes; folding case would need a
    /// separate collation dictionary.
    pub fn text_ilike_agg(
        &self,
        _text_col: usize,
        _value: &str,
        _agg: Agg,
    ) -> Result<Option<f64>, TextError> {
        Err(TextError::Unsupported(
            "case-insensitive TEXT comparison (dictionary codes are exact; no collation in L1)"
                .to_string(),
        ))
    }
}

// ---------------------------------------------------------------------------
// F2 — vector search facade (issue #9, exact stage).
//
// The facade owns one immutable vector column (snapshot semantics,
// like the rest of the engine) and executes [`NearestK`] frames
// against it. The ANN stage is deliberately absent (roadmap: only
// when a measured workload needs it) — every result here is exact.
// ---------------------------------------------------------------------------

/// Exact nearest-neighbor search over an immutable vector column.
///
/// ```
/// use rulite_engine::{NearestK, VectorColumn, VectorEngine, VectorMetric};
/// let col = VectorColumn::from_flat(2, vec![0., 0., 3., 4.]).unwrap();
/// let engine = VectorEngine::new(col);
/// let hits = engine.nearest_k(&NearestK {
///     vector_col: 0, query: vec![3., 3.], k: 1,
///     metric: VectorMetric::L2Squared, filter: None,
/// }).unwrap();
/// assert_eq!((hits[0].row, hits[0].distance), (1, 1.));
/// ```
pub struct VectorEngine {
    col: VectorColumn,
}

impl VectorEngine {
    /// Take ownership of a validated vector column without building an ANN index.
    pub fn new(col: VectorColumn) -> VectorEngine {
        VectorEngine { col }
    }

    /// Borrow the vectors in the row order used by search results.
    pub fn column(&self) -> &VectorColumn {
        &self.col
    }

    /// Execute a [`NearestK`] frame exactly (brute force; see
    /// `rulite_index::vector` for the normative distance and
    /// tie-break definitions).
    pub fn nearest_k(&self, q: &NearestK) -> Result<Vec<Neighbor>, VectorError> {
        nearest_k(&self.col, q)
    }

    /// Filter-then-search composition: select rows with the
    /// existing multi-predicate path (`rulite_kernels::select_indices`
    /// over companion f64 columns — the same selection an F5-pruned
    /// scan produces), then run the exact search over ONLY those
    /// rows. `preds` columns must have one entry per vector row.
    pub fn nearest_k_filtered(
        &self,
        preds: &[rulite_kernels::PredSpec],
        query: Vec<f32>,
        k: usize,
        metric: VectorMetric,
    ) -> Result<Vec<Neighbor>, VectorError> {
        let sel = rulite_kernels::select_indices(preds, self.col.len());
        self.nearest_k(&NearestK {
            vector_col: 0,
            query,
            k,
            metric,
            filter: Some(sel),
        })
    }
}

// ---------------------------------------------------------------------------
// L2 — JOIN facade over a [`JoinDataset`].
//
// The join itself is a glue kernel ([`hash_join_pairs`]): rul's DAG
// has no join node. The facade owns the two dataset joins and the
// aggregate-over-join compositions; every aggregate runs over the
// emitted row-index pairs — [`agg_over_indices`] for whole-join
// aggregates, gather + [`group_by_multi`] for GROUP BY over a column
// from either side. Immutable after construction (snapshot
// semantics, like the rest of the engine).
// ---------------------------------------------------------------------------

/// Hash joins between events and their dimension or fact table.
///
/// ```
/// use rulite_engine::{gen_join_dataset, JoinEngine};
/// let engine = JoinEngine::new(gen_join_dataset(100));
/// let pairs = engine.events_dim_join();
/// let ds = engine.join_dataset();
/// assert_eq!(pairs.left.len(), 100);
/// for (&event, &dim) in pairs.left.iter().zip(&pairs.right) {
///     assert_eq!(ds.events.category[event as usize], ds.dim_key[dim as usize]);
/// }
/// ```
pub struct JoinEngine {
    jds: JoinDataset,
}

impl JoinEngine {
    /// Take ownership of the input tables. Each join builds its own hash table.
    pub fn new(jds: JoinDataset) -> JoinEngine {
        JoinEngine { jds }
    }

    /// Borrow the inputs for looking up rows by the indices in a join result.
    pub fn join_dataset(&self) -> &JoinDataset {
        &self.jds
    }

    /// events ⋈ dim on category (dim = build side, 20 rows).
    pub fn events_dim_join(&self) -> JoinPairs {
        hash_join_pairs(&self.jds.events.category, &self.jds.dim_key)
    }

    /// events ⋈ facts on bucket = fact_key (facts = build side).
    /// Fans out: duplicate keys on both sides.
    pub fn events_facts_join(&self) -> JoinPairs {
        hash_join_pairs(&self.jds.bucket, &self.jds.fact_key)
    }

    /// COUNT/SUM/MIN/MAX/AVG over one column of the LEFT table,
    /// gathered through the join pairs.
    pub fn join_agg_left(&self, pairs: &JoinPairs, value: &[f64]) -> AggSet {
        agg_over_indices(&pairs.left, value)
    }

    /// COUNT/SUM/MIN/MAX/AVG over one column of the RIGHT table,
    /// gathered through the join pairs.
    pub fn join_agg_right(&self, pairs: &JoinPairs, value: &[f64]) -> AggSet {
        agg_over_indices(&pairs.right, value)
    }

    /// GROUP BY a key column from either side over the joined rows:
    /// gather the key column (through the pairs of its side) and the
    /// value column (through the pairs of its side), then the usual
    /// single-pass multi-key group-by kernel. Returns
    /// (key, count, sum) sorted ascending by key — SQLite's
    /// `GROUP BY k ORDER BY k` order on this data.
    pub fn join_group_by(
        &self,
        pairs: &JoinPairs,
        key: (&[f64], bool),   // (column, is_left)
        value: (&[f64], bool), // (column, is_left)
    ) -> Vec<(Vec<f64>, i64, f64)> {
        let key_col = gather_f64(if key.1 { &pairs.left } else { &pairs.right }, key.0);
        let val_col = gather_f64(if value.1 { &pairs.left } else { &pairs.right }, value.0);
        group_by_multi(&[&key_col], &val_col)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rulite_columns::gen_dataset;
    use rulite_frames::Query;

    #[test]
    fn facade_end_to_end_sum_matches_direct() {
        let engine = Engine::new(gen_dataset(2_000));
        let ds = engine.dataset();
        let q = Query::SumAll { value_col: 2 };
        let (prog, _) = engine.prepare(&q, false);
        let prog = prog.unwrap();
        verify_program(&prog).expect("verify");
        let inp = engine.inputs(&q, None);
        let direct: f64 = ds.amount.iter().sum();
        assert_eq!(run_scalar(&prog, &inp), direct);
    }

    #[test]
    fn facade_index_paths_match_brute_force() {
        let engine = Engine::new(gen_dataset(2_000));
        let ds = engine.dataset();
        assert_eq!(engine.point(42.0), Some(ds.amount[42]));
        let (s, e) = engine.range_bounds(100.0, 200.0);
        assert_eq!(e - s, 100);
        let slice_sum: f64 = engine.pk_index().amounts[s..e].iter().sum();
        let brute: f64 = ds.amount[100..200].iter().sum();
        assert_eq!(slice_sum, brute);
    }

    #[test]
    fn phase1_executions_match_brute_force() {
        let mut engine = Engine::new(gen_dataset(5_000));
        let ds = engine.dataset();
        let amt = ds.amount.clone();
        let cat = ds.category.clone();
        // MIN/MAX / AVG over the whole column
        assert_eq!(
            engine.minmax_all(2, false),
            amt.iter().copied().reduce(f64::min)
        );
        assert_eq!(
            engine.minmax_all(2, true),
            amt.iter().copied().reduce(f64::max)
        );
        assert_eq!(
            engine.avg_all(2),
            Some(amt.iter().sum::<f64>() / amt.len() as f64)
        );
        // COUNT DISTINCT
        assert_eq!(engine.count_distinct(1), 16);
        let mut uniq = amt.clone();
        uniq.sort_by(|a, b| a.partial_cmp(b).unwrap());
        uniq.dedup();
        assert_eq!(engine.count_distinct(2), uniq.len() as i64);
        // multi-predicate AND feeding every aggregate: rul path AND glue path
        let q = |agg: Agg| Query::MultiFilterAgg {
            preds: vec![
                (2, Pred::Gt, 5000.0),
                (1, Pred::Eq, 7.0),
                (0, Pred::Ge, 1000.0),
                (0, Pred::Lt, 4000.0),
            ],
            agg,
        };
        let sel: Vec<f64> = (0..5_000)
            .filter(|&i| amt[i] > 5000.0 && cat[i] == 7.0 && (1000.0..4000.0).contains(&(i as f64)))
            .map(|i| amt[i])
            .collect();
        assert_eq!(engine.filter_reduce(&q(Agg::Count)), Some(sel.len() as f64));
        assert_eq!(
            engine.filter_reduce(&q(Agg::Sum)),
            Some(sel.iter().sum::<f64>())
        );
        assert_eq!(
            engine.filter_reduce(&q(Agg::Min)),
            sel.iter().copied().reduce(f64::min)
        );
        assert_eq!(
            engine.filter_reduce(&q(Agg::Max)),
            sel.iter().copied().reduce(f64::max)
        );
        assert_eq!(
            engine.filter_reduce(&q(Agg::Avg)),
            Some(sel.iter().sum::<f64>() / sel.len() as f64)
        );
        let glue = engine.filter_agg_glue(&q(Agg::Count));
        assert_eq!(glue.count, sel.len() as i64);
        assert_eq!(glue.sum, sel.iter().sum::<f64>());
        assert_eq!(glue.min, sel.iter().copied().reduce(f64::min));
        assert_eq!(glue.max, sel.iter().copied().reduce(f64::max));
        // empty selection → SQLite NULL semantics (COUNT still 0)
        let empty = Query::FilterReduce {
            filter_col: 2,
            pred: Pred::Gt,
            thr: 99_999.0,
            agg: Agg::Sum,
        };
        assert_eq!(engine.filter_reduce(&empty), None);
        let empty_c = Query::FilterReduce {
            filter_col: 2,
            pred: Pred::Gt,
            thr: 99_999.0,
            agg: Agg::Count,
        };
        assert_eq!(engine.filter_reduce(&empty_c), Some(0.0));
        // multi-column group-by vs the single-pass kernel on (category)
        let rows = engine.group_by_multi(&[1]);
        assert_eq!(rows.len(), 16);
        assert_eq!(rows.iter().map(|r| r.1).sum::<i64>(), 5_000);
        // plan cache: repeated prepares verify once; verified handles execute with verify_ns == 0;
        // epoch bump invalidates
        let (_, _, v_before, _) = engine.plan_cache_stats();
        let (h_before, _, _, _) = engine.plan_cache_stats();
        let sum_q = Query::SumAll { value_col: 2 };
        let (h1, _) = engine.prepare_verified(&sum_q, false);
        let (h2, _) = engine.prepare_verified(&sum_q, false);
        let h1 = h1.expect("verified SumAll");
        let h2 = h2.expect("cached verified SumAll");
        assert!(Arc::ptr_eq(&h1, &h2));
        let inp = engine.inputs(&sum_q, None);
        let (v, rep) = h2.execute_report(&inp).expect("execute verified handle");
        assert_eq!(rep.telemetry.verify_ns, 0);
        assert_eq!(v.to_bits(), run_scalar(h2.program(), &inp).to_bits());
        let (hits, _, verifs, _) = engine.plan_cache_stats();
        assert_eq!(verifs, v_before + 1);
        assert!(hits > h_before);
        engine.bump_schema_epoch();
        assert_eq!(engine.plan_cache_stats().3, 0);
        // dataset swap invalidates too
        let _ = engine.prepare_cached(&sum_q, false);
        assert!(engine.plan_cache_stats().3 > 0);
        engine.set_dataset(gen_dataset(100));
        assert_eq!(engine.plan_cache_stats().3, 0);
        assert_eq!(engine.dataset().n, 100);
    }

    #[test]
    fn f4_approx_engine_methods_are_estimates_within_bounds() {
        let engine = Engine::new(gen_dataset(100_000));
        // category: exactly 16 distinct; amount: 10,000 distinct.
        assert_eq!(engine.count_distinct(1), 16);
        let est_cat = engine.approx_count_distinct(1);
        assert!(
            (est_cat - 16.0).abs() / 16.0 < 0.02,
            "category approx {est_cat}"
        );
        let exact_amt = engine.count_distinct(2) as f64;
        let est_amt = engine.approx_count_distinct(2);
        assert!(
            (est_amt - exact_amt).abs() / exact_amt < 0.02,
            "amount approx {est_amt} vs exact {exact_amt}"
        );
        // quantile estimates land on real column values near the
        // sorted reference's median / p99 (rank-interval check).
        let mut sorted = engine.dataset().amount.clone();
        sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
        for q in [0.5, 0.99] {
            let e = engine.approx_quantile(2, q).unwrap();
            let lo = sorted.partition_point(|&x| x < e) as f64;
            let hi = sorted.partition_point(|&x| x <= e) as f64;
            let target = q * sorted.len() as f64;
            let dist = if target < lo {
                lo - target
            } else if target > hi {
                target - hi
            } else {
                0.0
            };
            assert!(
                dist / sorted.len() as f64 <= 0.01,
                "q={q} rank err {}",
                dist / sorted.len() as f64
            );
        }
        // sketch state sizes are the F4 budget numbers.
        assert_eq!(
            engine.approx_count_distinct_sketch(2).state_bytes(),
            HLL_STATE_BYTES
        );
        assert!(engine.approx_quantile_sketch(2).state_bytes() <= TDIGEST_MAX_STATE_BYTES);
        // the frame shapes build no rul program (glue-only) and the
        // exact shape stays a different query.
        let (p, _) = engine.prepare(&Query::ApproxCountDistinct { col: 2 }, false);
        assert!(p.is_none(), "approx shapes must not build rul programs");
        assert_ne!(
            Query::ApproxCountDistinct { col: 2 },
            Query::CountDistinct { col: 2 }
        );
    }

    fn small_text_engine() -> TextEngine {
        // duplicate-heavy status, unicode + empty-string cities
        let cities: Vec<String> = [
            "Zürich",
            "Oslo",
            "Zürich",
            "",
            "Oslo",
            "Zürich",
            "Đà Nẵng",
            "",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let statuses: Vec<String> = [
            "paid", "paid", "unpaid", "paid", "paid", "unpaid", "paid", "paid",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let n = cities.len();
        let base = Dataset {
            n,
            id: (0..n).map(|i| i as f64).collect(),
            category: vec![0.0; n],
            amount: vec![100.0, 200.0, 300.0, 400.0, 500.0, 600.0, 700.0, 800.0],
        };
        TextEngine::new(TextDataset {
            base,
            city: TextColumn::from_strings(&cities),
            status: TextColumn::from_strings(&statuses),
        })
    }

    #[test]
    fn text_engine_shapes_match_brute_force() {
        use rulite_frames::{COL_CITY, COL_STATUS};
        let e = small_text_engine();
        // equality aggregates, rul path and glue path agree
        for agg in [Agg::Count, Agg::Sum, Agg::Min, Agg::Max, Agg::Avg] {
            assert_eq!(
                e.text_eq_agg(COL_CITY, "Zürich", agg),
                {
                    let sel = [100.0, 300.0, 600.0];
                    match agg {
                        Agg::Count => Some(3.0),
                        Agg::Sum => Some(sel.iter().sum()),
                        Agg::Min => Some(100.0),
                        Agg::Max => Some(600.0),
                        Agg::Avg => Some(sel.iter().sum::<f64>() / 3.0),
                    }
                },
                "agg {agg:?}"
            );
        }
        let glue = e.text_eq_agg_glue(COL_CITY, "Zürich");
        assert_eq!((glue.count, glue.sum), (3, 1000.0));
        // empty string is a value
        assert_eq!(e.text_eq_agg(COL_CITY, "", Agg::Count), Some(2.0));
        assert_eq!(e.text_eq_agg(COL_CITY, "", Agg::Sum), Some(1200.0));
        // value not in dictionary: empty result, no panic
        assert_eq!(e.text_eq_agg(COL_CITY, "Atlantis", Agg::Count), Some(0.0));
        assert_eq!(e.text_eq_agg(COL_CITY, "Atlantis", Agg::Sum), None);
        assert_eq!(e.text_eq_agg(COL_CITY, "Atlantis", Agg::Avg), None);
        assert_eq!(e.text_point(COL_CITY, "Atlantis"), None);
        assert!(e.text_rows(COL_CITY, "Atlantis").is_empty());
        // IN: mixes present + absent values; absent match nothing
        assert_eq!(
            e.text_in_agg(COL_CITY, &["Oslo", "Atlantis"], Agg::Count),
            Some(2.0)
        );
        assert_eq!(
            e.text_in_agg(COL_CITY, &["Oslo", "Đà Nẵng"], Agg::Sum),
            Some(1400.0)
        );
        assert_eq!(e.text_in_agg(COL_CITY, &[], Agg::Count), Some(0.0));
        assert_eq!(e.text_in_agg(COL_CITY, &[], Agg::Sum), None);
        assert_eq!(e.text_in_agg(COL_STATUS, &["paid"], Agg::Count), Some(6.0));
        // GROUP BY: string keys, SQLite BINARY (byte) order: "" < "Oslo" < "Zürich" < "Đà Nẵng"
        let groups = e.text_group_by(COL_CITY);
        assert_eq!(
            groups,
            vec![
                ("".to_string(), 2, 1200.0),
                ("Oslo".to_string(), 2, 700.0),
                ("Zürich".to_string(), 3, 1000.0),
                ("Đà Nẵng".to_string(), 1, 700.0),
            ]
        );
        // point lookup: first row carrying the key
        assert_eq!(e.text_point(COL_CITY, "Zürich"), Some((0, 100.0)));
        assert_eq!(e.text_point(COL_CITY, ""), Some((3, 400.0)));
        assert_eq!(e.text_rows(COL_CITY, "Zürich"), &[0usize, 2, 5][..]);
        // code range over the status column: codes are first-appearance
        // (paid=0, unpaid=1); range [0,1) = paid rows only
        let paid_rows = e.text_code_range(COL_STATUS, 0, 1);
        assert_eq!(paid_rows.len(), 6);
        assert!(paid_rows
            .iter()
            .all(|&r| e.text_dataset().status.value_at(r) == "paid"));
    }

    #[test]
    fn text_unsupported_ops_error_never_answer() {
        use rulite_frames::COL_CITY;
        let e = small_text_engine();
        for r in [
            e.text_like_agg(COL_CITY, "Zür%", Agg::Count),
            e.text_substring_agg(COL_CITY, "ür", Agg::Count),
            e.text_ilike_agg(COL_CITY, "zürich", Agg::Count),
        ] {
            match r {
                Err(TextError::Unsupported(msg)) => assert!(
                    msg.contains("L1") || msg.contains("scope") || msg.contains("collation")
                ),
                other => panic!("expected Unsupported, got {other:?}"),
            }
        }
    }

    #[test]
    fn join_engine_matches_brute_force() {
        let e = JoinEngine::new(gen_join_dataset(20_000));
        let j = e.join_dataset();
        // events ⋈ dim: every event matches exactly one dim row
        // (categories 0..15 ⊆ dim keys 0..19), dim keys 16..19 drop.
        let pairs = e.events_dim_join();
        assert_eq!(pairs.len(), 20_000);
        assert!(!pairs.build_on_left, "dim (20 rows) is the build side");
        for i in 0..pairs.len() {
            assert_eq!(
                j.events.category[pairs.left[i] as usize],
                j.dim_key[pairs.right[i] as usize]
            );
        }
        let agg_amt = e.join_agg_left(&pairs, &j.events.amount);
        assert_eq!(agg_amt.count, 20_000);
        assert_eq!(agg_amt.sum, j.events.amount.iter().sum::<f64>());
        let agg_bonus = e.join_agg_right(&pairs, &j.dim_bonus);
        let want_bonus: f64 = j
            .events
            .category
            .iter()
            .map(|&c| j.dim_bonus[c as usize])
            .sum();
        assert_eq!(agg_bonus.sum, want_bonus);
        // GROUP BY from the dim side (tier) and from the events side (category)
        let by_tier = e.join_group_by(&pairs, ((&j.dim_tier), false), ((&j.events.amount), true));
        assert_eq!(by_tier.len(), 4);
        assert_eq!(by_tier.iter().map(|r| r.1).sum::<i64>(), 20_000);
        let by_cat = e.join_group_by(
            &pairs,
            ((&j.events.category), true),
            ((&j.events.amount), true),
        );
        assert_eq!(by_cat.len(), 16);
        // fan-out join vs brute-force count
        let fpairs = e.events_facts_join();
        let brute: usize = j
            .bucket
            .iter()
            .map(|&b| j.fact_key.iter().filter(|&&k| k == b).count())
            .sum();
        assert_eq!(fpairs.len(), brute);
        assert!(
            fpairs.len() > j.fact_key.len(),
            "duplicate keys on both sides must fan out beyond the fact row count"
        );
        let fagg = e.join_agg_right(&fpairs, &j.fact_score);
        assert_eq!(fagg.count, brute as i64);
    }

    #[test]
    fn f2_vector_engine_exact_and_filtered() {
        use rulite_columns::gen_embeddings;
        // companion f64 column: category = row % 16, like the events dataset
        let n = 4_000usize;
        let col = gen_embeddings(n, 64, rulite_columns::EMBED_SEED);
        let ve = VectorEngine::new(col.clone());
        let query = gen_embeddings(1, 64, rulite_columns::EMBED_SEED ^ 0x51EED)
            .row(0)
            .to_vec();
        // unfiltered exact search matches the index crate directly
        let frame = NearestK {
            vector_col: 0,
            query: query.clone(),
            k: 10,
            metric: VectorMetric::L2Squared,
            filter: None,
        };
        assert_eq!(
            ve.nearest_k(&frame).unwrap(),
            nearest_k(&col, &frame).unwrap()
        );
        // filter-then-search via the predicate path: category == 7
        let category: Vec<f64> = (0..n).map(|i| (i % 16) as f64).collect();
        let spec = rulite_kernels::PredSpec {
            col: &category,
            cmp: rulite_kernels::cmp_eq,
            thr: 7.0,
        };
        let got = ve
            .nearest_k_filtered(&[spec], query.clone(), 10, VectorMetric::Cosine)
            .unwrap();
        assert_eq!(got.len(), 10);
        assert!(
            got.iter().all(|nb| nb.row % 16 == 7),
            "filtered results must be category-7 rows only"
        );
        // and it equals a direct filtered frame over the same selection
        let sel = rulite_kernels::select_indices(&[spec], n);
        let direct = ve
            .nearest_k(&NearestK {
                vector_col: 0,
                query,
                k: 10,
                metric: VectorMetric::Cosine,
                filter: Some(sel),
            })
            .unwrap();
        assert_eq!(got, direct);
        // dimension mismatch is a hard error through the facade too
        let bad = NearestK {
            vector_col: 0,
            query: vec![0.0; 3],
            k: 1,
            metric: VectorMetric::L2Squared,
            filter: None,
        };
        assert!(matches!(
            ve.nearest_k(&bad),
            Err(VectorError::DimMismatch {
                expected: 64,
                got: 3
            })
        ));
    }

    #[test]
    fn inputs_for_respects_layout_and_clustered() {
        let ds = gen_dataset(100);
        let cl = ds.clustered();
        let q = Query::GroupAgg {
            group: 0.0,
            count: false,
        };
        let base = inputs_for(&q, &ds, None);
        assert_eq!(base.len(), 2);
        assert_eq!(base[0], &ds.category[..]);
        assert_eq!(base[1], &ds.amount[..]);
        let clustered = inputs_for(&q, &ds, Some(&cl));
        assert_eq!(clustered[1], &cl.amount[..]);
    }

    #[test]
    fn sorted_cas_fast_paths_exact_and_fail_closed_fallback() {
        // Sorted column with -0.0 / +0.0 coalescing.
        let sorted_keys = vec![-0.0, 0.0, 2.0, 2.0, 2.0, 5.0, 9.0, 9.0];
        let ids: Vec<f64> = (0..sorted_keys.len()).map(|i| i as f64).collect();
        let amts = vec![1.5, 2.25, 10.0, -3.5, 4.125, 8.0, 2.0, 9.5];
        let eng_sorted = Engine::new(Dataset {
            n: sorted_keys.len(),
            id: ids,
            category: sorted_keys.clone(),
            amount: amts.clone(),
        });
        assert_eq!(eng_sorted.count_distinct(1), 4);
        let gb = eng_sorted.group_by_multi(&[1]);
        let ref_gb = rulite_kernels::group_by_multi(&[&sorted_keys], &amts);
        assert_eq!(gb.len(), ref_gb.len());
        for (got, want) in gb.iter().zip(ref_gb.iter()) {
            // `rul::cas::exec_group_by_segmented_f64` canonicalizes -0.0 -> +0.0
            // (whereas `rulite_kernels::group_by_multi` keeps the first raw key bit).
            assert_eq!(got.0[0], want.0[0]);
            if got.0[0] == 0.0 {
                assert_eq!(got.0[0].to_bits(), 0.0f64.to_bits());
            } else {
                assert_eq!(got.0[0].to_bits(), want.0[0].to_bits());
            }
            assert_eq!(got.1, want.1);
            assert_eq!(got.2.to_bits(), want.2.to_bits());
        }

        // Unsorted fallback (including out-of-order after sorted prefix).
        let unsorted = vec![1.0, 2.0, 3.0, 1.0, 4.0];
        assert_eq!(count_distinct_sorted_f64(&unsorted), None);
        assert_eq!(
            group_by_segmented_sorted_f64(&unsorted, &amts[..5], 16),
            None
        );
        // NaN key fallback.
        assert_eq!(count_distinct_sorted_f64(&[1.0, f64::NAN]), None);
        assert_eq!(
            group_by_segmented_sorted_f64(&[1.0, f64::NAN], &[1.0, 2.0], 16),
            None
        );
        // Overflow capacity fails closed (never truncates).
        assert_eq!(group_by_segmented_sorted_f64(&sorted_keys, &amts, 2), None);
        // Empty input returns empty result.
        assert_eq!(count_distinct_sorted_f64(&[]), Some(0));
        assert_eq!(
            group_by_segmented_sorted_f64(&[], &[], 8),
            Some(SortedGroupBy::default())
        );
        // Engine produces exact answers on unsorted data too.
        let eng_unsorted = Engine::new(Dataset {
            n: unsorted.len(),
            id: (0..unsorted.len()).map(|i| i as f64).collect(),
            category: unsorted.clone(),
            amount: amts[..5].to_vec(),
        });
        assert_eq!(eng_unsorted.count_distinct(1), 4);
        assert_eq!(
            eng_unsorted.group_by_multi(&[1]),
            rulite_kernels::group_by_multi(&[&unsorted], &amts[..5])
        );
    }
}
