//! Lazy random-access tile index over F1 `.ccol` (`RULC1`) compressed column bytes.
//!
//! Parses only the 21-byte header and 5-byte per-tile headers in a single `O(tiles)`
//! pass without decompressing any tile payloads into RAM. Individual tiles are
//! decoded on demand via [`CcolTileIndex::decode_range_into`], enabling zero-decode
//! pruning when paired with `rul::engine::TileDecodeProvider` (Discussion #68 Gap E).

use std::path::Path;

use rulite_columns::codec::{try_decode_tile, CodecId, TILE};

use crate::{Result, StoreError};

/// Byte offset, length, codec, and row span of one compressed tile inside a `.ccol` file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CcolTileEntry {
    pub codec: CodecId,
    pub payload_offset: usize,
    pub payload_len: usize,
    pub row_start: usize,
    pub row_len: usize,
}

/// Owned, immutable, `Send + Sync` random-access index over a `RULC1` `.ccol` column.
#[derive(Clone, Debug)]
pub struct CcolTileIndex {
    raw: Vec<u8>,
    rows: usize,
    tile_size: usize,
    tiles: Vec<CcolTileEntry>,
}

impl CcolTileIndex {
    /// Reads a `.ccol` file from disk and builds its tile offset index without
    /// decompressing any tile payloads.
    pub fn open_file(path: &Path) -> Result<Self> {
        let raw = std::fs::read(path)?;
        Self::from_bytes(raw)
    }

    /// Validates a `RULC1` byte buffer and builds its per-tile offset index in `O(tiles)`.
    pub fn from_bytes(raw: Vec<u8>) -> Result<Self> {
        if raw.len() < 21 || &raw[0..5] != b"RULC1" {
            return Err(StoreError::Corrupt("bad ccol header".into()));
        }
        let rows = usize::try_from(u64::from_le_bytes(raw[5..13].try_into().unwrap()))
            .map_err(|_| StoreError::Corrupt("row count overflow".into()))?;
        let tile_size = u32::from_le_bytes(raw[13..17].try_into().unwrap()) as usize;
        let n_tiles = u32::from_le_bytes(raw[17..21].try_into().unwrap()) as usize;
        let remaining_bytes = raw.len() - 21;
        if tile_size == 0
            || tile_size > TILE
            || n_tiles != rows.div_ceil(tile_size)
            || (n_tiles as u64) > (remaining_bytes as u64) / 5
        {
            return Err(StoreError::Corrupt("ccol tile count mismatch".into()));
        }

        let mut tiles = Vec::with_capacity(n_tiles);
        let mut pos = 21usize;
        let mut row_start = 0usize;
        let mut remaining_rows = rows;
        for _ in 0..n_tiles {
            if raw.len().saturating_sub(pos) < 5 {
                return Err(StoreError::Corrupt("ccol truncated tile header".into()));
            }
            let codec = CodecId::from_u8(raw[pos])
                .ok_or_else(|| StoreError::Corrupt("ccol bad codec id".into()))?;
            let plen = u32::from_le_bytes(raw[pos + 1..pos + 5].try_into().unwrap()) as usize;
            pos += 5;
            let end = pos
                .checked_add(plen)
                .ok_or_else(|| StoreError::Corrupt("ccol tile payload overflow".into()))?;
            if end > raw.len() {
                return Err(StoreError::Corrupt("ccol truncated tile payload".into()));
            }
            let row_len = remaining_rows.min(tile_size);
            tiles.push(CcolTileEntry {
                codec,
                payload_offset: pos,
                payload_len: plen,
                row_start,
                row_len,
            });
            pos = end;
            row_start += row_len;
            remaining_rows -= row_len;
        }
        if pos != raw.len() || remaining_rows != 0 {
            return Err(StoreError::Corrupt("trailing ccol bytes".into()));
        }
        Ok(Self {
            raw,
            rows,
            tile_size,
            tiles,
        })
    }

    /// Encodes `values` into an in-memory `RULC1` `.ccol` buffer and indexes it.
    pub fn from_f64_slice(values: &[f64]) -> Result<Self> {
        let mut buf = Vec::new();
        let _ = crate::write_ccol(&mut buf, values)?;
        Self::from_bytes(buf)
    }

    /// Atomically encodes `values` to a `RULC1` `.ccol` file on disk
    /// (temp file -> flush -> `sync_all` -> rename -> parent dir sync) and
    /// returns the FNV-1a checksum over the encoded `f64` values.
    pub fn write_f64_file(path: &Path, values: &[f64]) -> Result<u64> {
        let mut checksum = 0u64;
        let mut encode_err: Option<StoreError> = None;
        crate::write_atomic_bytes_with(path, |bw| match crate::write_ccol_to_writer(bw, values) {
            Ok(h) => {
                checksum = h;
                Ok(())
            }
            Err(e) => {
                encode_err = Some(e);
                Err(std::io::Error::other("ccol encode failed"))
            }
        })
        .map_err(|io_err| encode_err.take().unwrap_or(io_err))?;
        Ok(checksum)
    }

    pub fn rows(&self) -> usize {
        self.rows
    }

    pub fn tile_size(&self) -> usize {
        self.tile_size
    }

    pub fn tile_count(&self) -> usize {
        self.tiles.len()
    }

    pub fn compressed_bytes(&self) -> usize {
        self.raw.len()
    }

    pub fn tile_entry(&self, tile_idx: usize) -> Option<CcolTileEntry> {
        self.tiles.get(tile_idx).copied()
    }

    /// Decodes the exact range `[row_start..row_start + out.len())` into `out`.
    /// Only tiles overlapping the requested range are decompressed.
    pub fn decode_range_into(&self, row_start: usize, out: &mut [f64]) -> Result<()> {
        let mut scratch = Vec::with_capacity(self.tile_size);
        self.decode_range_into_with_scratch(row_start, out, &mut scratch)
    }

    /// Same as [`Self::decode_range_into`], reusing caller-provided `scratch`
    /// to avoid per-tile heap allocations on repeated `TileDecodeProvider` calls.
    ///
    /// On error, `scratch` is cleared and `out` may contain a partial prefix of
    /// earlier successfully decoded tiles.
    pub fn decode_range_into_with_scratch(
        &self,
        row_start: usize,
        out: &mut [f64],
        scratch: &mut Vec<f64>,
    ) -> Result<()> {
        let row_end = row_start
            .checked_add(out.len())
            .ok_or_else(|| StoreError::Corrupt("ccol decode range overflow".into()))?;
        if row_end > self.rows {
            return Err(StoreError::Corrupt(format!(
                "ccol decode range {row_start}..{row_end} exceeds {} rows",
                self.rows
            )));
        }
        if out.is_empty() {
            return Ok(());
        }

        let first_tile = row_start / self.tile_size;
        let last_tile = (row_end - 1) / self.tile_size;
        scratch.clear();
        if scratch.capacity() < self.tile_size {
            scratch.reserve(self.tile_size);
        }
        let mut written = 0usize;
        for tile_idx in first_tile..=last_tile {
            let entry = self
                .tiles
                .get(tile_idx)
                .ok_or_else(|| StoreError::Corrupt("ccol tile index out of range".into()))?;
            let payload = &self.raw[entry.payload_offset..entry.payload_offset + entry.payload_len];
            if try_decode_tile(entry.codec, payload, entry.row_len, scratch).is_none() {
                scratch.clear();
                return Err(StoreError::Corrupt(format!("invalid ccol tile {tile_idx}")));
            }
            let tile_lo = row_start.saturating_sub(entry.row_start);
            let tile_hi = (row_end - entry.row_start).min(entry.row_len);
            let take = tile_hi - tile_lo;
            out[written..written + take].copy_from_slice(&scratch[tile_lo..tile_hi]);
            written += take;
        }
        debug_assert_eq!(written, out.len());
        Ok(())
    }

    /// Corrupts one bit inside `tile_idx`'s payload (test helper).
    #[cfg(test)]
    fn flip_tile_bit_for_test(&mut self, tile_idx: usize) {
        let off = self.tiles[tile_idx].payload_offset;
        self.raw[off] ^= 0x01;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ccol_tile_index_decodes_exact_ranges_without_full_column_decode() {
        let vals: Vec<f64> = (0..(TILE * 3 + 17))
            .map(|i| (i as f64) * 1.25 - 10.0)
            .collect();
        let idx = CcolTileIndex::from_f64_slice(&vals).unwrap();
        assert_eq!(idx.rows(), vals.len());
        assert_eq!(idx.tile_size(), TILE);
        assert_eq!(idx.tile_count(), 4);

        // Single tile decode
        let mut t1 = vec![0.0; TILE];
        idx.decode_range_into(TILE, &mut t1).unwrap();
        for i in 0..TILE {
            assert_eq!(t1[i].to_bits(), vals[TILE + i].to_bits());
        }

        // Cross-tile unaligned range decode + ragged tail
        let mut span = vec![0.0; 200];
        idx.decode_range_into(TILE - 50, &mut span).unwrap();
        for i in 0..200 {
            assert_eq!(span[i].to_bits(), vals[TILE - 50 + i].to_bits());
        }

        let mut tail = vec![0.0; 17];
        idx.decode_range_into(TILE * 3, &mut tail).unwrap();
        for i in 0..17 {
            assert_eq!(tail[i].to_bits(), vals[TILE * 3 + i].to_bits());
        }

        // Out-of-bounds fails closed
        assert!(idx.decode_range_into(vals.len(), &mut [0.0]).is_err());

        // Corrupt tile payload fails closed only when decoded
        let mut bad = idx;
        bad.flip_tile_bit_for_test(2);
        let mut ok_buf = vec![0.0; TILE];
        assert!(bad.decode_range_into(0, &mut ok_buf).is_ok());
        assert!(bad.decode_range_into(TILE * 2, &mut ok_buf).is_err());
    }

    #[test]
    fn write_f64_file_open_file_roundtrip_and_scratch_reuse() {
        let vals: Vec<f64> = (0..(TILE * 2 + 19))
            .map(|i| (i as f64) * 0.5 - 3.0)
            .collect();
        let dir =
            std::env::temp_dir().join(format!("rulite_ccol_tiles_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("col.ccol");

        let csum = CcolTileIndex::write_f64_file(&path, &vals).unwrap();
        assert_ne!(csum, 0);
        let idx = CcolTileIndex::open_file(&path).unwrap();
        assert_eq!(idx.rows(), vals.len());
        let _ = std::fs::remove_dir_all(&dir);

        // Dirty scratch + capacity smaller than tile_size (previously hit reserve bug:
        // cap=600, tile_size=1024 made reserve(424) a no-op).
        let mut scratch = Vec::with_capacity(600);
        scratch.extend(std::iter::repeat_n(999.0, 200));
        let mut out = vec![0.0; TILE];
        idx.decode_range_into_with_scratch(0, &mut out, &mut scratch)
            .unwrap();
        assert!(scratch.capacity() >= TILE);
        for i in 0..TILE {
            assert_eq!(out[i].to_bits(), vals[i].to_bits());
        }

        // Failed decode clears scratch; subsequent decode still succeeds cleanly.
        let mut bad = idx.clone();
        bad.flip_tile_bit_for_test(1);
        assert!(bad
            .decode_range_into_with_scratch(TILE, &mut out, &mut scratch)
            .is_err());
        assert!(scratch.is_empty());
        let mut tail = vec![0.0; 19];
        idx.decode_range_into_with_scratch(TILE * 2, &mut tail, &mut scratch)
            .unwrap();
        for i in 0..19 {
            assert_eq!(tail[i].to_bits(), vals[TILE * 2 + i].to_bits());
        }
    }
}
