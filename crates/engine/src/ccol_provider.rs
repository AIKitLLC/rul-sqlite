//! Bridges `rulite-store`'s lazy [`CcolTileIndex`] directly to `rul`'s
//! [`TileDecodeProvider`] trait (Discussion #68 Gap E, `rul-lang/rul#115`).
//!
//! Surviving tiles are decompressed on demand into `rul`'s stack scratch buffer;
//! tiles skipped by zone-map / Bloom pruning incur **zero** decompression work.

use std::cell::RefCell;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

use rulite_rul::{ArenaZoneMap, TileDecodeError, TileDecodeProvider, VerifiedHandle};
use rulite_store::CcolTileIndex;

thread_local! {
    static TILE_SCRATCH: RefCell<Vec<f64>> = const { RefCell::new(Vec::new()) };
}

/// Telemetry returned by [`CcolTileProvider::execute_scalar_lazy`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CcolLazyStats {
    pub total_tiles: usize,
    pub pruned_tiles: usize,
    pub decoded_tiles: usize,
    pub decoded_rows: usize,
    pub compressed_bytes: usize,
    pub raw_bytes: usize,
    pub verify_ns: u64,
}

/// `Sync` per-tile decode provider backed by a compressed `RULC1` `.ccol` column.
#[derive(Debug)]
pub struct CcolTileProvider {
    index: CcolTileIndex,
    decoded_tiles: AtomicUsize,
    decoded_rows: AtomicUsize,
}

impl CcolTileProvider {
    pub fn new(index: CcolTileIndex) -> Self {
        Self {
            index,
            decoded_tiles: AtomicUsize::new(0),
            decoded_rows: AtomicUsize::new(0),
        }
    }

    /// Opens a `.ccol` file on disk in `O(tiles)` without decompressing payloads.
    pub fn open_file(path: &Path) -> rulite_store::Result<Self> {
        Ok(Self::new(CcolTileIndex::open_file(path)?))
    }

    /// Executes a single-arena `VerifiedHandle` lazily over this compressed `.ccol`
    /// column using `zm` for tile pruning (zero full-column buffer allocated).
    pub fn execute_scalar_lazy(
        &self,
        handle: &VerifiedHandle,
        zm: &ArenaZoneMap,
    ) -> Result<(f64, CcolLazyStats), String> {
        self.reset_counters();
        let pruned_tiles = handle.count_prunable_tiles(&[Some(zm)]);
        let (val, rep) =
            handle.execute_scalar_with_tile_providers(&[&[]], &[Some(zm)], &[Some(self)])?;
        Ok((
            val,
            CcolLazyStats {
                total_tiles: self.index.tile_count(),
                pruned_tiles,
                decoded_tiles: self.decoded_tiles(),
                decoded_rows: self.decoded_rows(),
                compressed_bytes: self.index.compressed_bytes(),
                raw_bytes: self.index.rows() * std::mem::size_of::<f64>(),
                verify_ns: rep.telemetry.verify_ns,
            },
        ))
    }

    pub fn index(&self) -> &CcolTileIndex {
        &self.index
    }

    /// Number of tile-decode invocations performed so far (0 for pruned tiles).
    pub fn decoded_tiles(&self) -> usize {
        self.decoded_tiles.load(Ordering::Relaxed)
    }

    /// Total rows decoded across all surviving tiles so far.
    pub fn decoded_rows(&self) -> usize {
        self.decoded_rows.load(Ordering::Relaxed)
    }

    pub fn reset_counters(&self) {
        self.decoded_tiles.store(0, Ordering::Relaxed);
        self.decoded_rows.store(0, Ordering::Relaxed);
    }
}

impl TileDecodeProvider for CcolTileProvider {
    fn decode_tile(
        &self,
        _arena_id: usize,
        tile_start: usize,
        out: &mut [f64],
    ) -> Result<(), TileDecodeError> {
        self.decoded_tiles.fetch_add(1, Ordering::Relaxed);
        self.decoded_rows.fetch_add(out.len(), Ordering::Relaxed);
        TILE_SCRATCH.with(|cell| {
            let mut scratch = cell.borrow_mut();
            self.index
                .decode_range_into_with_scratch(tile_start, out, &mut scratch)
                .map_err(|e| TileDecodeError::new(e.to_string()))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rulite_frames::{Agg, Pred, Query};
    use rulite_rul::{build_program, build_zone_map, VerifiedHandle, L1_TILE_LEN};

    #[test]
    fn ccol_provider_executes_tier2_lazily_and_matches_full_column_bit_exact() {
        // 8 tiles: only tile 6 has values > 5000.0; all other 7 tiles stay <= 700.0.
        let n = L1_TILE_LEN * 8;
        let col: Vec<f64> = (0..n)
            .map(|i| {
                let tile = i / L1_TILE_LEN;
                if tile == 6 {
                    6_000.0 + (i % L1_TILE_LEN) as f64
                } else {
                    (tile as f64) * 100.0 + (i % 100) as f64
                }
            })
            .collect();
        let zm = build_zone_map(&col);
        let ccol_idx = CcolTileIndex::from_f64_slice(&col).expect("compress ccol");
        assert!(
            ccol_idx.compressed_bytes() < col.len() * 8,
            "compressed .ccol must be smaller than raw f64 bytes"
        );
        let provider = CcolTileProvider::new(ccol_idx);

        let q = Query::FilterReduce {
            filter_col: 2,
            pred: Pred::Gt,
            thr: 5_000.0,
            agg: Agg::Sum,
        };
        let prog = build_program(n, &q, false).0.expect("filter sum program");
        let handle = VerifiedHandle::prepare(prog).expect("prepare");
        let want = handle.execute_scalar(&[&col]).expect("full-column oracle");

        // Multi-column zonemap count check
        assert_eq!(handle.count_prunable_tiles(&[Some(&zm)]), 7);

        // Lazy execution with empty `&[]` input slice (zero full-column RAM buffer)
        let (got, rep) = handle
            .execute_scalar_with_tile_providers(&[&[]], &[Some(&zm)], &[Some(&provider)])
            .expect("ccol provider execution");
        assert_eq!(rep.telemetry.verify_ns, 0);
        assert_eq!(got.to_bits(), want.to_bits());
        assert_eq!(provider.decoded_tiles(), 1);
        assert_eq!(provider.decoded_rows(), L1_TILE_LEN);

        // Multi-column execute_scalar_with_zonemaps parity check
        let (got_zm, rep_zm) = handle
            .execute_scalar_with_zonemaps(&[&col], &[Some(&zm)])
            .expect("multi-col zonemap execution");
        assert_eq!(rep_zm.telemetry.verify_ns, 0);
        assert_eq!(got_zm.to_bits(), want.to_bits());
    }

    #[test]
    fn bloom_zonemap_prunes_cmpeq_tiles_and_skips_ccol_decode() {
        use rulite_rul::build_zone_map_with_bloom;

        // Every tile spans [0.0, 10_000.0] with low cardinality (so plain (min, max)
        // zone-map prunes 0 tiles while rul's 256-bit per-tile Bloom filter stays
        // well below saturation); only tile 3 contains 4_242.5.
        let n = L1_TILE_LEN * 8;
        let col: Vec<f64> = (0..n)
            .map(|i| {
                let tile = i / L1_TILE_LEN;
                let off = i % L1_TILE_LEN;
                if off == 0 {
                    0.0
                } else if off == 1 {
                    10_000.0
                } else if tile == 3 && off == 77 {
                    4_242.5
                } else {
                    // 4 distinct filler values per tile (disjoint by tile offset)
                    ((tile * 10 + (off % 4)) * 2 + 2) as f64
                }
            })
            .collect();

        let zm_plain = build_zone_map(&col);
        let zm_bloom = build_zone_map_with_bloom(&col);
        let provider = CcolTileProvider::new(CcolTileIndex::from_f64_slice(&col).unwrap());

        // Present key (only in tile 3)
        let q_hit = Query::FilterReduce {
            filter_col: 2,
            pred: Pred::Eq,
            thr: 4_242.5,
            agg: Agg::Sum,
        };
        let h_hit = VerifiedHandle::prepare(build_program(n, &q_hit, false).0.unwrap()).unwrap();
        assert_eq!(h_hit.count_prunable_tiles(&[Some(&zm_plain)]), 0);
        let pruned_hit = h_hit.count_prunable_tiles(&[Some(&zm_bloom)]);
        assert!(
            pruned_hit >= 6,
            "expected Bloom filter to prune most non-matching tiles, got {pruned_hit}/8"
        );

        let want_hit = h_hit.execute_scalar(&[&col]).unwrap();
        let (got_hit, rep_hit) = h_hit
            .execute_scalar_with_tile_providers(&[&[]], &[Some(&zm_bloom)], &[Some(&provider)])
            .unwrap();
        assert_eq!(rep_hit.telemetry.verify_ns, 0);
        assert_eq!(got_hit.to_bits(), want_hit.to_bits());
        assert_eq!(provider.decoded_tiles(), 8 - pruned_hit);

        // Absent in-domain key (between 0.0 and 10_000.0): majority/all tiles pruned.
        provider.reset_counters();
        let q_miss = Query::FilterReduce {
            filter_col: 2,
            pred: Pred::Eq,
            thr: 7_777.5,
            agg: Agg::Sum,
        };
        let h_miss = VerifiedHandle::prepare(build_program(n, &q_miss, false).0.unwrap()).unwrap();
        assert_eq!(h_miss.count_prunable_tiles(&[Some(&zm_plain)]), 0);
        let pruned_miss = h_miss.count_prunable_tiles(&[Some(&zm_bloom)]);
        assert!(
            pruned_miss >= 6,
            "expected Bloom filter to prune most tiles for absent key, got {pruned_miss}/8"
        );

        let want_miss = h_miss.execute_scalar(&[&col]).unwrap();
        let (got_miss, rep_miss) = h_miss
            .execute_scalar_with_tile_providers(&[&[]], &[Some(&zm_bloom)], &[Some(&provider)])
            .unwrap();
        assert_eq!(rep_miss.telemetry.verify_ns, 0);
        assert_eq!(got_miss.to_bits(), want_miss.to_bits());
        assert_eq!(provider.decoded_tiles(), 8 - pruned_miss);
    }
}
