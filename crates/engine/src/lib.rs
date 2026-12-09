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
pub use rulite_frames::{Frame, Pred, Query};
pub use rulite_index::build_pk_index;
pub use rulite_kernels::{categories_u8, group_by_parallel, group_by_single_pass};
pub use rulite_rul::{
    build_program, build_zone_map, mc_allowed, program_size_bytes, run_scalar, run_scalar_zm,
    verify_program, ArenaZoneMap, RulProgram,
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
pub struct Engine {
    ds: Dataset,
    pk: PkIndex,
}

impl Engine {
    /// Build the engine (and its one-time PK index) over a dataset.
    pub fn new(ds: Dataset) -> Engine {
        let pk = rulite_index::build_pk_index(&ds);
        Engine { ds, pk }
    }

    pub fn dataset(&self) -> &Dataset {
        &self.ds
    }

    pub fn pk_index(&self) -> &PkIndex {
        &self.pk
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
