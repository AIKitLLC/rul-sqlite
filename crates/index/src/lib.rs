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

use std::time::Duration;

use rulite_columns::Dataset;

pub struct PkIndex {
    pub ids: Vec<f64>,     // sorted ascending, unique
    pub amounts: Vec<f64>, // payload, permuted with ids
    pub build_time: Duration,
}

pub fn build_pk_index(ds: &Dataset) -> PkIndex {
    let t = std::time::Instant::now();
    let mut order: Vec<usize> = (0..ds.n).collect();
    order.sort_by(|&a, &b| ds.id[a].partial_cmp(&ds.id[b]).unwrap());
    let ids: Vec<f64> = order.iter().map(|&i| ds.id[i]).collect();
    let amounts: Vec<f64> = order.iter().map(|&i| ds.amount[i]).collect();
    PkIndex { ids, amounts, build_time: t.elapsed() }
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
        let end = self.ids.partition_point(|&v| v < hi);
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
        // contract: lo <= hi (an inverted range is a caller error, as in
        // the pre-refactor harness — bounds would cross and not slice).
        for (lo, hi) in [(0.0, 1_000.0), (10.0, 20.0), (500.0, 500.0), (999.0, 5_000.0), (0.5, 999.5)] {
            let (s, e) = pk.range_bounds(lo, hi);
            let brute: Vec<f64> = (0..ds.n)
                .filter(|&i| ds.id[i] >= lo && ds.id[i] < hi)
                .map(|i| ds.amount[i])
                .collect();
            assert_eq!(&pk.amounts[s..e], &brute[..], "range {lo}..{hi}");
        }
    }

    #[test]
    fn index_is_sorted() {
        let ds = gen_dataset(500);
        let pk = build_pk_index(&ds);
        assert!(pk.ids.windows(2).all(|w| w[0] < w[1]));
        assert_eq!(pk.ids.len(), ds.n);
    }
}
