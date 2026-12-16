//! rulite-index — the v2 PK sorted-array index (OUR glue, not rul).
//!
//! v1 lost Q3/Q4 by 29–107× for one reason: rul has no index, so every
//! lookup was a full scan, while SQLite answered from its B-tree. v2
//! gives rul-sqlite the equivalent pre-built structure, first-principles
//! style:
//!
//!   * The PK column is stored SORTED (ids ascending) in its own SoA
//!     arrays, with the payload column (amount) permuted to match.
//!   * Point lookup  = binary search over the sorted id array: O(log n),
//!     ~20 probes over 1M rows, then one direct payload fetch. No scan.
//!   * Range lookup  = two binary searches (partition_point on lo/hi)
//!     to find the contiguous slice [start, end); the SUM over that
//!     slice is computed by the caller (a genuine rul Tier-2 program
//!     built for the slice length). COUNT is slice length.
//!   * Index build is a one-time O(n log n) sort, timed and reported by
//!     the harness (never hidden inside query timings) — exactly like
//!     SQLite's B-tree, which is also built before queries run (at
//!     CREATE TABLE / INSERT time) and whose build cost is likewise not
//!     in the query timings. Apples-to-apples: both engines get a
//!     pre-built index.
//!
//! Memory cost: 2 extra f64 arrays (sorted ids + sorted amounts) =
//! 16 MB per 1M rows, plus the sort permutation. Read-only, PK-only,
//! RAM-resident; category is not indexed.

pub mod fts;
pub use fts::{tokenize, FtsIndex, MatchMode, TextMatch};
pub mod hnsw;
pub use hnsw::{HnswIndex, HnswParams};
pub mod ivf;
pub use ivf::{IvfIndex, IvfParams};
pub mod vector;
pub use vector::{nearest_k, Metric as VectorMetric, NearestK, Neighbor};
pub mod pruning;
pub use pruning::{
    count_via_zone_map, exists_via_bloom, filter_agg_pruned, ColumnPruning, ColumnZoneMap,
    ExistenceResult, PrunePred, PruneStats, SparsePkIndex, TablePruning, TableZoneMaps, TileBloom,
    TileDecision, BLOOM_BITS, BLOOM_K, TILE,
};

use std::time::Duration;

use rulite_columns::Dataset;

pub struct PkIndex {
    pub ids: Vec<f64>,     // sorted ascending, unique
    pub amounts: Vec<f64>, // payload, permuted with ids
    pub build_time: Duration,
}

pub fn build_pk_index(ds: &Dataset) -> PkIndex {
    let t = std::time::Instant::now();
    // A monotone input already has stable key order. Avoid the row permutation
    // and sort workspace, preserving payload order even for equal keys.
    if ds.id.len() == ds.n
        && ds.amount.len() == ds.n
        && ds.id.windows(2).all(|pair| pair[0] <= pair[1])
    {
        return PkIndex {
            ids: ds.id.clone(),
            amounts: ds.amount.clone(),
            build_time: t.elapsed(),
        };
    }
    let mut order: Vec<usize> = (0..ds.n).collect();
    order.sort_by(|&a, &b| ds.id[a].partial_cmp(&ds.id[b]).unwrap());
    let ids: Vec<f64> = order.iter().map(|&i| ds.id[i]).collect();
    let amounts: Vec<f64> = order.iter().map(|&i| ds.amount[i]).collect();
    PkIndex {
        ids,
        amounts,
        build_time: t.elapsed(),
    }
}

// ---------------------------------------------------------------------------
// L1 — code index over a dictionary code column (same idea as the PK
// index, generalised: keys repeat, so a lookup returns a contiguous
// SLICE of row indices instead of one row).
//
// Rows are stored sorted by (code, row): all rows carrying one code
// form a contiguous run, found with two partition_points — the text
// point lookup never scans the column. Build is a one-time
// O(n log n) sort, like the PK index.
// ---------------------------------------------------------------------------

pub struct CodeIndex {
    /// Codes in sorted order, one per row.
    pub codes: Vec<f64>,
    /// Row indices, permuted so `rows[i]` is a row whose code is
    /// `codes[i]`; within one code, rows are ascending.
    pub rows: Vec<usize>,
    pub build_time: Duration,
}

pub fn build_code_index(code_col: &[f64]) -> CodeIndex {
    let t = std::time::Instant::now();
    let mut order: Vec<usize> = (0..code_col.len()).collect();
    order.sort_by(|&a, &b| {
        code_col[a]
            .partial_cmp(&code_col[b])
            .unwrap()
            .then(a.cmp(&b))
    });
    let codes: Vec<f64> = order.iter().map(|&i| code_col[i]).collect();
    CodeIndex {
        codes,
        rows: order,
        build_time: t.elapsed(),
    }
}

impl CodeIndex {
    /// All rows whose code equals `code`, ascending — the contiguous
    /// run for that code (empty slice for a code with no rows).
    pub fn rows_for_code(&self, code: f64) -> &[usize] {
        let start = self.codes.partition_point(|&v| v < code);
        let end = self.codes.partition_point(|&v| v <= code);
        &self.rows[start..end]
    }

    /// All rows with `lo <= code < hi` (grouped by code, ascending
    /// within a code) — range access over the code column.
    pub fn rows_in_code_range(&self, lo: f64, hi: f64) -> &[usize] {
        let start = self.codes.partition_point(|&v| v < lo);
        let end = self.codes.partition_point(|&v| v < hi);
        if start >= end {
            &[]
        } else {
            &self.rows[start..end]
        }
    }

    /// Number of distinct codes present.
    pub fn distinct(&self) -> usize {
        self.codes.windows(2).filter(|w| w[0] != w[1]).count() + usize::from(!self.codes.is_empty())
    }
}

impl PkIndex {
    pub fn point(&self, target: f64) -> Option<f64> {
        self.ids
            .binary_search_by(|v| v.partial_cmp(&target).unwrap())
            .ok()
            .map(|i| self.amounts[i])
    }

    /// Contiguous [start, end) slice of rows with lo <= id < hi.
    pub fn range_bounds(&self, lo: f64, hi: f64) -> (usize, usize) {
        let start = self.ids.partition_point(|&v| v < lo);
        if hi.is_nan() || lo.is_nan() || hi <= lo {
            return (start, start);
        }
        let end = start + self.ids[start..].partition_point(|&v| v < hi);
        (start, end)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rulite_columns::gen_dataset;

    #[test]
    fn point_lookup_matches_source_rows() {
        let ds = gen_dataset(1_000);
        let pk = build_pk_index(&ds);
        // ids are sequential in the generated dataset, so the expected
        // payload is a direct read — an independent reference.
        for target in [0.0, 1.0, 42.0, 731.0, 999.0] {
            assert_eq!(pk.point(target), Some(ds.amount[target as usize]));
        }
        assert_eq!(pk.point(1_000.0), None);
        assert_eq!(pk.point(-1.0), None);
        assert_eq!(pk.point(42.5), None);
    }

    #[test]
    fn range_bounds_match_brute_force() {
        let ds = gen_dataset(1_000);
        let pk = build_pk_index(&ds);
        // Empty and inverted intervals must produce a sliceable range.
        for (lo, hi) in [
            (0.0, 1_000.0),
            (10.0, 20.0),
            (500.0, 500.0),
            (999.0, 5_000.0),
            (0.5, 999.5),
            (900., 100.),
        ] {
            let (s, e) = pk.range_bounds(lo, hi);
            let brute: Vec<f64> = (0..ds.n)
                .filter(|&i| ds.id[i] >= lo && ds.id[i] < hi)
                .map(|i| ds.amount[i])
                .collect();
            assert_eq!(&pk.amounts[s..e], &brute[..], "range {lo}..{hi}");
        }
    }

    #[test]
    fn code_index_rows_match_brute_force() {
        // duplicate-heavy code column with gaps (code 2 absent)
        let col: Vec<f64> = vec![3.0, 0.0, 3.0, 1.0, 3.0, 0.0, 4.0, 1.0];
        let idx = build_code_index(&col);
        for code in [0.0, 1.0, 2.0, 3.0, 4.0, 9.0] {
            let want: Vec<usize> = (0..col.len()).filter(|&i| col[i] == code).collect();
            assert_eq!(idx.rows_for_code(code), &want[..], "code {code}");
        }
        assert_eq!(idx.distinct(), 4);
        // range [1, 4): codes 1 and 3, grouped by code
        assert_eq!(idx.rows_in_code_range(1.0, 4.0), &[3usize, 7, 0, 2, 4][..]);
        assert_eq!(idx.rows_in_code_range(2.0, 3.0), &[] as &[usize]);
        assert!(idx.build_time >= Duration::ZERO);
    }

    #[test]
    fn index_is_sorted() {
        let ds = gen_dataset(500);
        let pk = build_pk_index(&ds);
        assert!(pk.ids.windows(2).all(|w| w[0] < w[1]));
        assert_eq!(pk.ids.len(), ds.n);
    }
}
