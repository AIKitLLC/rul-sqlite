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

use rulite_frames::layout;

pub use rulite_columns::{gen_columns, gen_dataset, read_col, write_col, ClusteredDataset, Dataset, SplitMix64, SEED};
pub use rulite_index::PkIndex;
pub use rulite_frames::{Agg, Frame, Pred, Query};
pub use rulite_index::build_pk_index;
pub use rulite_kernels::{categories_u8, group_by_parallel, group_by_single_pass};
pub use rulite_kernels::{avg as kernel_avg, count_distinct, filter_agg_multi, group_by_multi, min_max, AggSet};
pub use rulite_rul::{
    build_program, build_zone_map, frame_hash, mc_allowed, program_size_bytes, run_scalar,
    run_scalar_report, run_scalar_zm, verify_program, ArenaZoneMap, PlanCache, PlanKey, RulProgram,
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
pub struct Engine {
    ds: Dataset,
    pk: PkIndex,
    /// Interior-mutable so the cached query paths stay `&self`, like
    /// the rest of the read API (callers hold dataset borrows across
    /// queries; the cache is not Sync and the engine is single-thread
    /// per instance by design, as before).
    cache: std::cell::RefCell<PlanCache>,
    schema_epoch: u64,
    dataset_version: u64,
}

impl Engine {
    /// Build the engine (and its one-time PK index) over a dataset.
    pub fn new(ds: Dataset) -> Engine {
        let pk = rulite_index::build_pk_index(&ds);
        Engine { ds, pk, cache: std::cell::RefCell::new(PlanCache::new()), schema_epoch: 0, dataset_version: 0 }
    }

    pub fn dataset(&self) -> &Dataset {
        &self.ds
    }

    pub fn pk_index(&self) -> &PkIndex {
        &self.pk
    }

    /// Replace the dataset (new snapshot): rebuilds the PK index,
    /// bumps the dataset version and invalidates the plan cache, so
    /// no program built for the old dataset generation is served.
    pub fn set_dataset(&mut self, ds: Dataset) {
        self.pk = rulite_index::build_pk_index(&ds);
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
    pub fn prepare_sized(n: usize, q: &Query, mc: bool) -> (Option<RulProgram>, Option<RulProgram>) {
        build_program(n, q, mc)
    }

    /// F8 cached prepare: build + verify once per (frame hash, n, mc,
    /// schema epoch, dataset version), then serve clones from the
    /// plan cache without rebuilding or re-verifying at our layer.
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
        let key = PlanKey {
            frame_hash: frame_hash(q),
            n: n as u32,
            mc,
            schema_epoch: self.schema_epoch,
            dataset_version: self.dataset_version,
        };
        self.cache.borrow_mut().get_or_build(key, || build_program(n, q, mc))
    }

    // -- Phase 1 executions (SQLite semantics: empty selection → None
    //    for SUM/MIN/MAX/AVG, Some(0) for COUNT) ----------------------

    /// MIN or MAX over a whole column via a rul ReduceMin/ReduceMax
    /// program (cached). `None` iff the dataset is empty.
    pub fn minmax_all(&self, value_col: usize, max: bool) -> Option<f64> {
        if self.ds.n == 0 {
            return None;
        }
        let q = Query::MinMaxAll { value_col, max };
        let (p, _) = self.prepare_cached(&q, false);
        let inp = self.inputs(&q, None);
        Some(run_scalar(&p.unwrap(), &inp))
    }

    /// AVG over a whole column as one composed call: cached SUM
    /// program + the arena length as COUNT, divided here. `None` iff
    /// the dataset is empty (SQLite AVG of no rows is NULL).
    pub fn avg_all(&self, value_col: usize) -> Option<f64> {
        if self.ds.n == 0 {
            return None;
        }
        let q = Query::AvgAll { value_col };
        let (p, _) = self.prepare_cached(&q, false);
        let inp = self.inputs(&q, None);
        Some(run_scalar(&p.unwrap(), &inp) / self.ds.n as f64)
    }

    /// Execute a FilterReduce or MultiFilterAgg query end-to-end
    /// through the plan cache, returning the aggregate with SQLite
    /// NULL semantics. COUNT returns Some(0) on an empty selection.
    pub fn filter_reduce(&self, q: &Query) -> Option<f64> {
        let agg = match q {
            Query::FilterReduce { agg, .. } => *agg,
            Query::MultiFilterAgg { agg, .. } => *agg,
            _ => panic!("filter_reduce only for reduce shapes, got {q:?}"),
        };
        let (sum_p, cnt_p) = self.prepare_cached(q, false);
        let inp = self.inputs(q, None);
        let cnt = run_scalar(&cnt_p.expect("reduce shapes always build a count program"), &inp);
        if agg == Agg::Count {
            return Some(cnt);
        }
        if cnt == 0.0 {
            return None;
        }
        let primary = run_scalar(&sum_p.expect("non-count reduce shapes build a primary program"), &inp);
        match agg {
            Agg::Sum | Agg::Min | Agg::Max => Some(primary),
            Agg::Avg => Some(primary / cnt),
            Agg::Count => unreachable!("count returned above"),
        }
    }

    /// Exact COUNT DISTINCT over a dataset column (glue kernel).
    pub fn count_distinct(&self, col: usize) -> i64 {
        count_distinct(self.column(col))
    }

    /// Multi-column GROUP BY over dataset columns (glue kernel,
    /// single pass), value = amount column.
    pub fn group_by_multi(&self, group_cols: &[usize]) -> Vec<(Vec<f64>, i64, f64)> {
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
    pub fn inputs<'a>(&'a self, q: &Query, clustered: Option<&'a ClusteredDataset>) -> Vec<&'a [f64]> {
        inputs_for(q, &self.ds, clustered)
    }

    /// PK-index point lookup (binary search, no scan).
    pub fn point(&self, target_id: f64) -> Option<f64> {
        self.pk.point(target_id)
    }

    /// PK-index range bounds: contiguous [start, end) with lo <= id < hi.
    pub fn range_bounds(&self, lo: f64, hi: f64) -> (usize, usize) {
        self.pk.range_bounds(lo, hi)
    }

    /// The u8 category codes for the glue group-by kernel.
    pub fn categories_u8(&self) -> Vec<u8> {
        categories_u8(&self.ds.category)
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
        assert_eq!(engine.minmax_all(2, false), amt.iter().copied().reduce(f64::min));
        assert_eq!(engine.minmax_all(2, true), amt.iter().copied().reduce(f64::max));
        assert_eq!(engine.avg_all(2), Some(amt.iter().sum::<f64>() / amt.len() as f64));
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
        assert_eq!(engine.filter_reduce(&q(Agg::Sum)), Some(sel.iter().sum::<f64>()));
        assert_eq!(engine.filter_reduce(&q(Agg::Min)), sel.iter().copied().reduce(f64::min));
        assert_eq!(engine.filter_reduce(&q(Agg::Max)), sel.iter().copied().reduce(f64::max));
        assert_eq!(engine.filter_reduce(&q(Agg::Avg)), Some(sel.iter().sum::<f64>() / sel.len() as f64));
        let glue = engine.filter_agg_glue(&q(Agg::Count));
        assert_eq!(glue.count, sel.len() as i64);
        assert_eq!(glue.sum, sel.iter().sum::<f64>());
        assert_eq!(glue.min, sel.iter().copied().reduce(f64::min));
        assert_eq!(glue.max, sel.iter().copied().reduce(f64::max));
        // empty selection → SQLite NULL semantics (COUNT still 0)
        let empty = Query::FilterReduce { filter_col: 2, pred: Pred::Gt, thr: 99_999.0, agg: Agg::Sum };
        assert_eq!(engine.filter_reduce(&empty), None);
        let empty_c = Query::FilterReduce { filter_col: 2, pred: Pred::Gt, thr: 99_999.0, agg: Agg::Count };
        assert_eq!(engine.filter_reduce(&empty_c), Some(0.0));
        // multi-column group-by vs the single-pass kernel on (category)
        let rows = engine.group_by_multi(&[1]);
        assert_eq!(rows.len(), 16);
        assert_eq!(rows.iter().map(|r| r.1).sum::<i64>(), 5_000);
        // plan cache: repeated prepares verify once; epoch bump invalidates
        let (_, _, v_before, _) = engine.plan_cache_stats();
        let (h_before, _, _, _) = engine.plan_cache_stats();
        let _ = engine.prepare_cached(&Query::SumAll { value_col: 2 }, false);
        let _ = engine.prepare_cached(&Query::SumAll { value_col: 2 }, false);
        let (hits, _, verifs, _) = engine.plan_cache_stats();
        assert_eq!(verifs, v_before + 1);
        assert!(hits > h_before);
        engine.bump_schema_epoch();
        assert_eq!(engine.plan_cache_stats().3, 0);
        // dataset swap invalidates too
        let _ = engine.prepare_cached(&Query::SumAll { value_col: 2 }, false);
        assert!(engine.plan_cache_stats().3 > 0);
        engine.set_dataset(gen_dataset(100));
        assert_eq!(engine.plan_cache_stats().3, 0);
        assert_eq!(engine.dataset().n, 100);
    }

    #[test]
    fn inputs_for_respects_layout_and_clustered() {
        let ds = gen_dataset(100);
        let cl = ds.clustered();
        let q = Query::GroupAgg { group: 0.0, count: false };
        let base = inputs_for(&q, &ds, None);
        assert_eq!(base.len(), 2);
        assert_eq!(base[0], &ds.category[..]);
        assert_eq!(base[1], &ds.amount[..]);
        let clustered = inputs_for(&q, &ds, Some(&cl));
        assert_eq!(clustered[1], &cl.amount[..]);
    }
}
