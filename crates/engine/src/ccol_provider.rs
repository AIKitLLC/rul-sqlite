//! Bridges `rulite-store`'s lazy [`CcolTileIndex`] directly to `rul`'s
//! [`TileDecodeProvider`] trait (Discussion #68 Gap E, `rul-lang/rul#115`).
//!
//! Surviving tiles are decompressed on demand into `rul`'s stack scratch buffer;
//! tiles skipped by zone-map / Bloom pruning incur **zero** decompression work.

use std::sync::atomic::{AtomicUsize, Ordering};

use rulite_rul::{TileDecodeError, TileDecodeProvider};
use rulite_store::CcolTileIndex;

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
        self.index
            .decode_range_into(tile_start, out)
            .map_err(|e| TileDecodeError::new(e.to_string()))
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
}
