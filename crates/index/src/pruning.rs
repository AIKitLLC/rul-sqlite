//! F5 — pruning & membership structures (docs/compatibility_roadmap.md).
//!
//! Snapshot metadata, built once per column (at load/commit time by the
//! caller), read-only at query time:
//!  (a) zone maps on ANY column: per-tile (1024-row) min/max for every
//!      column, used by the glue filter-agg scan regardless of the
//!      column's arena position (the rul `ArenaZoneMap` fast path only
//!      covers arena 0 with a matching single-column DAG);
//!  (b) sparse primary index: per-tile min/max over the SORTED PK
//!      column — tile-granular bounds for scan paths;
//!  (c) per-tile bloom filters for equality membership: a missing key
//!      is answered from bloom metadata alone (0 column bytes read)
//!      whenever no tile's filter false-positives.
//!
//! Correctness invariant: metadata NEVER changes results. Zone/bloom
//! may only skip work that provably cannot contribute; bloom false
//! positives only cost a tile scan that then finds nothing.

use rulite_zonemap::ZoneMap;

pub const TILE: usize = 1024;
/// Bloom bits per tile: 65536 bits = 8 KiB. With <=1024 keys/tile and
/// k=7, per-tile FP ~= (1-e^{-7*1024/65536})^7 ~= 1.3e-7, so a missing
/// key survives ~977 tiles at 1M rows with FP prob ~1.3e-4 (measured
/// in the harness Q23 gate, target >=99% bloom-only negatives).
pub const BLOOM_BITS: usize = 65_536;
pub const BLOOM_K: usize = 7;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PrunePred {
    Eq(f64),
    Lt(f64),
    Le(f64),
    Gt(f64),
    Ge(f64),
    /// lo <= v < hi
    Range(f64, f64),
}

impl PrunePred {
    pub fn matches(&self, v: f64) -> bool {
        match *self {
            PrunePred::Eq(x) => v == x,
            PrunePred::Lt(x) => v < x,
            PrunePred::Le(x) => v <= x,
            PrunePred::Gt(x) => v > x,
            PrunePred::Ge(x) => v >= x,
            PrunePred::Range(lo, hi) => v >= lo && v < hi,
        }
    }
    /// True iff NO value in [min,max] can match — the only skip rule.
    /// Returns `false` conservatively for NaN bounds, inverted
    /// `(+inf, -inf)` sentinels (all-NaN / empty), or NaN predicate args.
    #[cfg(test)]
    fn disjoint(&self, min: f64, max: f64) -> bool {
        if min.is_nan() || max.is_nan() || min > max {
            return false;
        }
        match *self {
            PrunePred::Eq(x) => !x.is_nan() && (x < min || x > max),
            PrunePred::Lt(x) => !x.is_nan() && min >= x,
            PrunePred::Le(x) => !x.is_nan() && min > x,
            PrunePred::Gt(x) => !x.is_nan() && max <= x,
            PrunePred::Ge(x) => !x.is_nan() && max < x,
            PrunePred::Range(lo, hi) => {
                !lo.is_nan() && !hi.is_nan() && (lo >= hi || max < lo || min >= hi)
            }
        }
    }
    /// NaN-conservative disjointness check backed by `rulite_zonemap::ZoneMap`.
    #[inline]
    fn disjoint_zone(&self, z: &ZoneMap) -> bool {
        if z.has_nan() {
            return false;
        }
        match *self {
            PrunePred::Eq(x) => z.skips_eq(x),
            PrunePred::Lt(x) => z.skips_lt(x),
            PrunePred::Le(x) => z.skips_le(x),
            PrunePred::Gt(x) => z.skips_gt(x),
            PrunePred::Ge(x) => z.skips_ge(x),
            PrunePred::Range(lo, hi) => {
                if lo.is_nan() || hi.is_nan() {
                    return false;
                }
                if lo >= hi {
                    return true;
                }
                z.skips_ge(lo) || z.skips_lt(hi)
            }
        }
    }
    /// True iff EVERY value in [min,max] matches — the full-tile dual
    /// of `disjoint`. Together they decide a tile from metadata alone;
    /// a tile that is neither disjoint nor covered is `Partial` and
    /// must be scanned (NaN bounds and inverted `(+inf, -inf)` sentinels
    /// land there too so nothing is ever decided on a NaN or sentinel tile).
    fn covers(&self, min: f64, max: f64) -> bool {
        if min.is_nan() || max.is_nan() || min > max {
            return false;
        }
        match *self {
            PrunePred::Eq(x) => min == x && max == x,
            PrunePred::Lt(x) => max < x,
            PrunePred::Le(x) => max <= x,
            PrunePred::Gt(x) => min > x,
            PrunePred::Ge(x) => min >= x,
            PrunePred::Range(lo, hi) => min >= lo && max < hi,
        }
    }
    /// NaN-conservative full-tile coverage check backed by `rulite_zonemap::ZoneMap`.
    #[inline]
    fn covers_zone(&self, z: &ZoneMap) -> bool {
        if z.non_null_count() == 0 || z.has_nan() {
            return false;
        }
        let mn = if z.has_neg_inf() {
            f64::NEG_INFINITY
        } else {
            z.min
        };
        let mx = if z.has_pos_inf() {
            f64::INFINITY
        } else {
            z.max
        };
        self.covers(mn, mx)
    }
}

/// What a zone map can prove about one tile under a predicate,
/// without reading any column bytes (#48).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TileDecision {
    /// Every row in the tile matches (tile min/max both satisfy pred).
    All,
    /// No row in the tile matches (the pre-#48 skip rule).
    None,
    /// Metadata cannot decide this tile; it must be scanned.
    Partial,
}

#[derive(Clone, Debug, Default)]
pub struct PruneStats {
    pub tiles_total: usize,
    pub tiles_skipped: usize,
    pub rows_scanned: usize,
    pub column_bytes_read: u64,
}

/// (a) Per-tile min/max for one column, any column.
#[derive(Clone, Debug)]
pub struct ColumnZoneMap {
    pub mins: Vec<f64>,
    pub maxs: Vec<f64>,
    pub n: usize,
    zones: Vec<ZoneMap>,
}

impl ColumnZoneMap {
    pub fn build(col: &[f64]) -> Self {
        let tiles = col.len().div_ceil(TILE);
        let mut mins = Vec::with_capacity(tiles);
        let mut maxs = Vec::with_capacity(tiles);
        let mut zones = Vec::with_capacity(tiles);
        for tile in col.chunks(TILE) {
            let z = ZoneMap::from_f64(tile);
            if z.has_nan() {
                mins.push(f64::NAN);
                maxs.push(f64::NAN);
            } else {
                let mn = if z.has_neg_inf() {
                    f64::NEG_INFINITY
                } else {
                    z.min
                };
                let mx = if z.has_pos_inf() {
                    f64::INFINITY
                } else {
                    z.max
                };
                mins.push(mn);
                maxs.push(mx);
            }
            zones.push(z);
        }
        ColumnZoneMap {
            mins,
            maxs,
            n: col.len(),
            zones,
        }
    }
    pub fn tiles(&self) -> usize {
        self.mins.len()
    }
    pub fn tile_range(&self, t: usize) -> (usize, usize) {
        (t * TILE, ((t + 1) * TILE).min(self.n))
    }
    pub fn can_skip(&self, t: usize, pred: PrunePred) -> bool {
        pred.disjoint_zone(&self.zones[t])
    }
    /// The #48 three-way decision for tile `t`: `All`/`None` are
    /// proven from (min, max) alone, `Partial` means "scan the tile".
    pub fn tile_decision(&self, t: usize, pred: PrunePred) -> TileDecision {
        let z = &self.zones[t];
        if pred.disjoint_zone(z) {
            TileDecision::None
        } else if pred.covers_zone(z) {
            TileDecision::All
        } else {
            TileDecision::Partial
        }
    }
}

/// Zone maps for every column of a table.
#[derive(Clone, Debug)]
pub struct TableZoneMaps {
    pub columns: Vec<ColumnZoneMap>,
}
impl TableZoneMaps {
    pub fn build(cols: &[&[f64]]) -> Self {
        TableZoneMaps {
            columns: cols.iter().map(|c| ColumnZoneMap::build(c)).collect(),
        }
    }
}

/// COUNT/SUM(filter_col pred, value_col) with zone-map tile skipping.
/// With `prune=false` this is the plain brute-force scan (reference).
pub fn filter_agg_pruned(
    filter_col: &[f64],
    value_col: &[f64],
    pred: PrunePred,
    zm: Option<&ColumnZoneMap>,
    prune: bool,
) -> (i64, f64, PruneStats) {
    assert_eq!(filter_col.len(), value_col.len());
    let mut st = PruneStats {
        tiles_total: filter_col.len().div_ceil(TILE),
        ..Default::default()
    };
    let mut count = 0i64;
    let mut sum = 0.0f64;
    for t in 0..st.tiles_total {
        if prune {
            if let Some(z) = zm {
                if z.n == filter_col.len() && z.tiles() == st.tiles_total && z.can_skip(t, pred) {
                    st.tiles_skipped += 1;
                    continue;
                }
            }
        }
        let (s, e) = (t * TILE, ((t + 1) * TILE).min(filter_col.len()));
        st.rows_scanned += e - s;
        st.column_bytes_read += ((e - s) * 16) as u64; // filter + value cols
        for i in s..e {
            if pred.matches(filter_col[i]) {
                count += 1;
                sum += value_col[i];
            }
        }
    }
    (count, sum, st)
}

/// COUNT(filter_col pred) answered from zone-map metadata ALONE (#48):
/// the COUNT histogram over tiles. Returns `Some((count, stats))` iff
/// EVERY tile is decidable — `TileDecision::All` contributes its full
/// tile length, `TileDecision::None` contributes 0 — in which case the
/// stats prove the metadata path touched no data: `rows_scanned == 0`
/// and `column_bytes_read == 0` (the same 0-bytes contract as
/// `exists_via_bloom`'s negative path). If any tile is `Partial`, or
/// `zm` was built over a different column length, returns `None` and
/// the caller MUST fall back to the normal scan (`filter_agg_pruned`)
/// — metadata never changes results, it only avoids work that is
/// provably unnecessary. SUM is never answered here: a zone map
/// carries no per-tile sums.
pub fn count_via_zone_map(
    filter_col: &[f64],
    pred: PrunePred,
    zm: &ColumnZoneMap,
) -> Option<(i64, PruneStats)> {
    if zm.n != filter_col.len() {
        return None;
    }
    let mut st = PruneStats {
        tiles_total: zm.tiles(),
        ..Default::default()
    };
    let mut count = 0i64;
    for t in 0..st.tiles_total {
        match zm.tile_decision(t, pred) {
            TileDecision::All => {
                let (s, e) = zm.tile_range(t);
                count += (e - s) as i64;
            }
            TileDecision::None => {
                st.tiles_skipped += 1;
            }
            TileDecision::Partial => return None,
        }
    }
    Some((count, st))
}

// ---------------------------------------------------------------------------
// (b) Sparse primary index over the SORTED PK column.
// ---------------------------------------------------------------------------

/// One min/max entry per tile over a column the caller asserts is
/// sorted ascending (the PK layout). Honest scope: for point/range on
/// the sorted array itself, `PkIndex` binary search dominates this
/// everywhere (O(log n) probes vs O(tiles) metadata scan + tile scan).
/// Where it helps: SCAN-shaped paths over PK-sorted data (e.g. a
/// filter-agg whose arena layout is the stored order) — tiles outside
/// the range are skipped without touching column bytes, exactly like
/// a zone map specialised to the PK, and range tile bounds are found
/// by binary search over tile maxs/mins.
#[derive(Clone, Debug)]
pub struct SparsePkIndex {
    pub zm: ColumnZoneMap,
}
impl SparsePkIndex {
    pub fn build(sorted_pk: &[f64]) -> Self {
        debug_assert!(sorted_pk.windows(2).all(|w| w[0] <= w[1]));
        SparsePkIndex {
            zm: ColumnZoneMap::build(sorted_pk),
        }
    }
    /// Tile range [t0, t1) that may contain values in [lo, hi).
    pub fn tile_bounds(&self, lo: f64, hi: f64) -> (usize, usize) {
        if lo.is_nan() || hi.is_nan() {
            return (0, 0);
        }
        let t0 = self.zm.maxs.partition_point(|&mx| mx < lo);
        let t1 = self.zm.mins.partition_point(|&mn| mn < hi).max(t0);
        (t0, t1.min(self.zm.tiles()))
    }
    /// Row bounds via tile bounds + binary search inside edge tiles
    /// only. Column bytes "touched" are bounded to <=2 tiles + the
    /// result slice, vs a full scan.
    pub fn range_bounds(&self, sorted_pk: &[f64], lo: f64, hi: f64) -> (usize, usize) {
        if lo.is_nan() || hi.is_nan() {
            return (0, 0);
        }
        let (t0, t1) = self.tile_bounds(lo, hi);
        if t0 >= t1 {
            let p = sorted_pk.partition_point(|&v| v < lo);
            return (p, p);
        }
        let start_tile_start = t0 * TILE;
        let start = start_tile_start
            + sorted_pk[start_tile_start..self.zm.tile_range(t0).1].partition_point(|&v| v < lo);
        let end_tile_end = self.zm.tile_range(t1 - 1).1;
        let end_tile_start = (t1 - 1) * TILE;
        let end =
            end_tile_start + sorted_pk[end_tile_start..end_tile_end].partition_point(|&v| v < hi);
        (start, end)
    }
    /// Candidate tile for a point key, or None if outside all tiles.
    pub fn point_tile(&self, key: f64) -> Option<usize> {
        if self.zm.tiles() == 0 || key.is_nan() {
            return None;
        }
        let t = self.zm.maxs.partition_point(|&mx| mx < key);
        if t < self.zm.tiles() && self.zm.mins[t] <= key {
            Some(t)
        } else {
            None
        }
    }
}

// ---------------------------------------------------------------------------
// (c) Per-tile bloom filters for equality membership.
// ---------------------------------------------------------------------------

fn hash_pair(v: f64) -> (u64, u64) {
    // Normalize -0.0 to +0.0 so Bloom membership agrees with IEEE 754 `==` (FN = 0).
    let bits = if v == 0.0 { 0u64 } else { v.to_bits() };
    // splitmix64 finaliser over the value's bits, two independent seeds.
    let mut z = bits ^ 0x9E37_79B9_7F4A_7C15;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    let h1 = z ^ (z >> 31);
    let mut z2 = bits.rotate_left(32) ^ 0xD1B5_4A32_D192_ED03;
    z2 = (z2 ^ (z2 >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z2 = (z2 ^ (z2 >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    (h1, z2 ^ (z2 >> 31))
}

#[derive(Clone, Debug)]
pub struct TileBloom {
    pub bits: Vec<u64>, // BLOOM_BITS/64 words per tile, tiles concatenated
    pub n: usize,
}
impl TileBloom {
    pub fn build(col: &[f64]) -> Self {
        let tiles = col.len().div_ceil(TILE);
        let words = BLOOM_BITS / 64;
        let mut bits = vec![0u64; tiles * words];
        for (i, &v) in col.iter().enumerate() {
            let base = (i / TILE) * words;
            let (h1, h2) = hash_pair(v);
            for k in 0..BLOOM_K as u64 {
                let p = h1.wrapping_add(k.wrapping_mul(h2)) % (BLOOM_BITS as u64);
                bits[base + (p / 64) as usize] |= 1u64 << (p % 64);
            }
        }
        TileBloom { bits, n: col.len() }
    }
    pub fn tiles(&self) -> usize {
        self.n.div_ceil(TILE)
    }
    pub fn positions(v: f64) -> [u64; BLOOM_K] {
        let (h1, h2) = hash_pair(v);
        let mut out = [0u64; BLOOM_K];
        for (k, p) in out.iter_mut().enumerate() {
            *p = h1.wrapping_add((k as u64).wrapping_mul(h2)) % (BLOOM_BITS as u64);
        }
        out
    }
    pub fn tile_maybe_contains(&self, t: usize, v: f64) -> bool {
        self.tile_maybe_contains_pos(t, &Self::positions(v))
    }
    fn tile_maybe_contains_pos(&self, t: usize, pos: &[u64; BLOOM_K]) -> bool {
        let base = t * (BLOOM_BITS / 64);
        pos.iter().all(|&p| bits_get(&self.bits, base, p))
    }
    pub fn memory_bytes(&self) -> usize {
        self.bits.len() * 8
    }
}
fn bits_get(bits: &[u64], base: usize, p: u64) -> bool {
    bits[base + (p / 64) as usize] >> (p % 64) & 1 == 1
}

#[derive(Clone, Debug, Default)]
pub struct ExistenceResult {
    pub present: bool,
    /// Column bytes actually read. 0 iff answered from bloom alone.
    pub column_bytes_read: u64,
    pub tiles_scanned: usize,
    pub bloom_positive_tiles: usize,
}

/// Point-existence: is `key` present in `col`? Bloom first; only
/// bloom-positive tiles are scanned (and counted in bytes read).
/// A negative with no bloom-positive tile reads 0 column bytes.
pub fn exists_via_bloom(col: &[f64], bloom: &TileBloom, key: f64) -> ExistenceResult {
    let mut r = ExistenceResult::default();
    let pos = TileBloom::positions(key);
    for t in 0..bloom.tiles() {
        if !bloom.tile_maybe_contains_pos(t, &pos) {
            continue;
        }
        r.bloom_positive_tiles += 1;
        let (s, e) = (t * TILE, ((t + 1) * TILE).min(col.len()));
        r.tiles_scanned += 1;
        r.column_bytes_read += ((e - s) * 8) as u64;
        if col[s..e].contains(&key) {
            r.present = true;
            return r;
        }
    }
    r
}

/// Full per-column pruning metadata (zone map + bloom) for one column.
#[derive(Clone, Debug)]
pub struct ColumnPruning {
    pub zone: ColumnZoneMap,
    pub bloom: TileBloom,
}
impl ColumnPruning {
    pub fn build(col: &[f64]) -> Self {
        ColumnPruning {
            zone: ColumnZoneMap::build(col),
            bloom: TileBloom::build(col),
        }
    }
}

/// Pruning metadata for every column of a table (engine-loaded dataset
/// or a store snapshot's columns — caller builds at load/commit).
#[derive(Clone, Debug)]
pub struct TablePruning {
    pub columns: Vec<ColumnPruning>,
}
impl TablePruning {
    pub fn build(cols: &[&[f64]]) -> Self {
        TablePruning {
            columns: cols.iter().map(|c| ColumnPruning::build(c)).collect(),
        }
    }
    pub fn exists(&self, col_idx: usize, col: &[f64], key: f64) -> ExistenceResult {
        exists_via_bloom(col, &self.columns[col_idx].bloom, key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rulite_columns::{gen_dataset, SplitMix64, SEED};

    fn brute(col: &[f64], pred: PrunePred) -> (i64, f64) {
        let mut c = 0;
        let mut s = 0.0;
        for (i, &v) in col.iter().enumerate() {
            if pred.matches(v) {
                c += 1;
                s += col[i];
            }
        }
        (c, s)
    }

    #[test]
    fn zone_pruning_equals_bruteforce_adversarial() {
        // adversarial layouts: all-equal tiles, single-row tile (tail),
        // boundary values exactly at tile edges, clustered + random.
        let mut cases: Vec<Vec<f64>> = vec![
            vec![5.0; 3000],                                        // all-equal
            (0..1025).map(|i| i as f64).collect(),                  // single-row tail tile
            (0..2048).map(|i| (i / TILE) as f64 * 100.0).collect(), // constant per tile, boundary jumps
            vec![42.0],                                             // single row total
            vec![],                                                 // empty
        ];
        let ds = gen_dataset(5000);
        cases.push(ds.amount.clone());
        cases.push(ds.clustered().amount);
        let preds = [
            PrunePred::Eq(5.0),
            PrunePred::Eq(0.0),
            PrunePred::Lt(5.0),
            PrunePred::Le(5.0),
            PrunePred::Gt(99.0),
            PrunePred::Ge(100.0),
            PrunePred::Range(100.0, 200.0),
            PrunePred::Range(0.0, 0.0),
            PrunePred::Eq(10_000.0),
        ];
        for col in &cases {
            let zm = ColumnZoneMap::build(col);
            for p in preds {
                let (c1, s1, _) = filter_agg_pruned(col, col, p, Some(&zm), true);
                let (c2, s2, _) = filter_agg_pruned(col, col, p, None, false);
                assert_eq!((c1, s1), (c2, s2), "pruned != brute pred={p:?}");
                assert_eq!((c1, s1), brute(col, p));
            }
        }
    }

    #[test]
    fn zone_skips_clustered_tiles() {
        let ds = gen_dataset(100_000);
        let cl = ds.clustered();
        let zm = ColumnZoneMap::build(&cl.amount);
        let (_, _, st) = filter_agg_pruned(
            &cl.amount,
            &cl.amount,
            PrunePred::Gt(9900.0),
            Some(&zm),
            true,
        );
        assert!(
            st.tiles_skipped as f64 / st.tiles_total as f64 > 0.9,
            "skipped {}/{}",
            st.tiles_skipped,
            st.tiles_total
        );
    }

    #[test]
    fn zone_map_count_metadata_only_zero_bytes() {
        // #48: fully decidable layouts are answered from (min,max)
        // alone — count exact vs the full scan, and the stats prove
        // the metadata path read 0 column bytes and scanned 0 rows.
        let cases: Vec<(Vec<f64>, PrunePred, i64)> = vec![
            (vec![5.0; 3000], PrunePred::Eq(5.0), 3000), // all-match tiles
            (vec![5.0; 3000], PrunePred::Eq(7.0), 0),    // no-match tiles
            (vec![5.0; 3000], PrunePred::Lt(5.0), 0),
            (vec![5.0; 3000], PrunePred::Le(5.0), 3000),
            (vec![42.0], PrunePred::Eq(42.0), 1), // single row total
            (vec![], PrunePred::Eq(1.0), 0),      // empty column
            // constant per tile, boundary jumps: tiles are 0,100,200
            (
                (0..2048).map(|i| (i / TILE) as f64 * 100.0).collect(),
                PrunePred::Ge(100.0),
                1024,
            ),
            (
                (0..2048).map(|i| (i / TILE) as f64 * 100.0).collect(),
                PrunePred::Range(100.0, 200.0),
                1024,
            ),
            (
                (0..2048).map(|i| (i / TILE) as f64 * 100.0).collect(),
                PrunePred::Range(0.0, 0.0),
                0,
            ),
        ];
        for (col, pred, want) in &cases {
            let zm = ColumnZoneMap::build(col);
            let (count, st) = count_via_zone_map(col, *pred, &zm)
                .unwrap_or_else(|| panic!("pred {pred:?} must be metadata-decidable"));
            assert_eq!(count, *want, "pred {pred:?}");
            assert_eq!(count, brute(col, *pred).0, "vs full scan, pred {pred:?}");
            assert_eq!(st.column_bytes_read, 0, "metadata path read column bytes");
            assert_eq!(st.rows_scanned, 0, "metadata path scanned rows");
            assert_eq!(st.tiles_total, zm.tiles());
        }
    }

    #[test]
    fn zone_map_count_equals_full_scan_whenever_decidable() {
        // #48 adversarial sweep (same layouts/preds as the scan gate):
        // whenever the metadata path answers, its COUNT is exactly the
        // full-scan COUNT; Partial tiles may only ever cause fallback.
        let mut cases: Vec<Vec<f64>> = vec![
            vec![5.0; 3000],
            (0..1025).map(|i| i as f64).collect(),
            (0..2048).map(|i| (i / TILE) as f64 * 100.0).collect(),
            vec![42.0],
            vec![],
        ];
        let ds = gen_dataset(5000);
        cases.push(ds.amount.clone());
        cases.push(ds.clustered().amount);
        // tile-constant synthetic: every tile decidable for Ge cuts
        let mut synth = vec![0.0f64; 5000];
        for t in 0..synth.len().div_ceil(TILE) {
            let (s, e) = (t * TILE, ((t + 1) * TILE).min(synth.len()));
            for v in &mut synth[s..e] {
                *v = (t * 7) as f64;
            }
        }
        cases.push(synth);
        let preds = [
            PrunePred::Eq(5.0),
            PrunePred::Eq(0.0),
            PrunePred::Lt(5.0),
            PrunePred::Le(5.0),
            PrunePred::Gt(99.0),
            PrunePred::Ge(100.0),
            PrunePred::Ge(14.0),
            PrunePred::Range(100.0, 200.0),
            PrunePred::Range(0.0, 0.0),
            PrunePred::Eq(10_000.0),
        ];
        let mut answered = 0usize;
        for col in &cases {
            let zm = ColumnZoneMap::build(col);
            for p in preds {
                if let Some((count, st)) = count_via_zone_map(col, p, &zm) {
                    answered += 1;
                    assert_eq!(count, brute(col, p).0, "metadata != scan pred={p:?}");
                    assert_eq!(st.column_bytes_read, 0);
                    assert_eq!(st.rows_scanned, 0);
                }
            }
        }
        // the sweep must actually exercise the metadata path, not
        // vacuously fall back everywhere
        assert!(answered > 20, "only {answered} metadata answers in sweep");
    }

    #[test]
    fn zone_map_count_mixed_falls_back() {
        // #48: any Partial tile -> None, so the caller falls back to
        // the exact scan (whose result the fallback then returns).
        let col: Vec<f64> = (0..2048).map(|i| i as f64).collect(); // tile 1 spans the cut
        let zm = ColumnZoneMap::build(&col);
        let pred = PrunePred::Ge(1500.0);
        assert!(count_via_zone_map(&col, pred, &zm).is_none());
        let (c, _, _) = filter_agg_pruned(&col, &col, pred, Some(&zm), true);
        assert_eq!(c, brute(&col, pred).0);

        // a zone map built over a different column must never answer
        let other = ColumnZoneMap::build(&[1.0; 10]);
        assert!(count_via_zone_map(&col, pred, &other).is_none());

        // random data: tiles are ~always Partial for in-domain preds
        let ds = gen_dataset(5000);
        let zmr = ColumnZoneMap::build(&ds.amount);
        assert!(count_via_zone_map(&ds.amount, PrunePred::Gt(5000.0), &zmr).is_none());
    }

    #[test]
    fn tile_decision_agrees_with_tile_rows() {
        // All => every row matches; None => no row matches. (Partial
        // makes no row-level promise: [min,max] can straddle a Range
        // window without any row inside it — fallback covers it.)
        let mut cases: Vec<Vec<f64>> = vec![
            vec![5.0; 3000],
            (0..2048).map(|i| (i / TILE) as f64 * 100.0).collect(),
            (0..3000).map(|i| i as f64).collect(),
        ];
        cases.push(gen_dataset(5000).amount);
        let preds = [
            PrunePred::Eq(5.0),
            PrunePred::Lt(5.0),
            PrunePred::Ge(100.0),
            PrunePred::Range(100.0, 200.0),
        ];
        for col in &cases {
            let zm = ColumnZoneMap::build(col);
            for p in preds {
                for t in 0..zm.tiles() {
                    let (s, e) = zm.tile_range(t);
                    match zm.tile_decision(t, p) {
                        TileDecision::All => {
                            assert!(
                                col[s..e].iter().all(|&v| p.matches(v)),
                                "tile {t} pred {p:?}"
                            )
                        }
                        TileDecision::None => {
                            assert!(
                                !col[s..e].iter().any(|&v| p.matches(v)),
                                "tile {t} pred {p:?}"
                            )
                        }
                        TileDecision::Partial => {}
                    }
                }
            }
        }
    }

    #[test]
    fn sparse_pk_matches_binary_search_bounds() {
        let pk: Vec<f64> = (0..10_000).map(|i| i as f64 * 2.0).collect();
        let sp = SparsePkIndex::build(&pk);
        for (lo, hi) in [
            (0.0, 20_000.0),
            (100.0, 200.0),
            (1024.0, 1026.0),
            (2048.0, 2048.0),
            (19_998.0, 99_999.0),
            (3.0, 5.0),
            (20_000.0, 30_000.0),
        ] {
            let want = (
                pk.partition_point(|&v| v < lo),
                pk.partition_point(|&v| v < hi),
            );
            assert_eq!(sp.range_bounds(&pk, lo, hi), want, "range {lo}..{hi}");
        }
        assert_eq!(sp.point_tile(0.0), Some(0));
        assert_eq!(sp.point_tile(19_998.0), Some(9));
        assert_eq!(sp.point_tile(20_000.0), None);
        assert_eq!(sp.point_tile(-1.0), None);
    }

    #[test]
    fn bloom_never_false_negative_and_negatives_read_zero_bytes_usually() {
        let ds = gen_dataset(100_000);
        let bloom = TileBloom::build(&ds.amount);
        // every present value must be found (no false negatives, ever)
        for i in (0..ds.n).step_by(613) {
            let r = exists_via_bloom(&ds.amount, &bloom, ds.amount[i]);
            assert!(
                r.present,
                "false negative for present value {}",
                ds.amount[i]
            );
        }
        // missing keys: values outside the amount domain are certainly missing
        let mut zero_byte = 0;
        let trials = 500;
        for i in 0..trials {
            let missing = 20_000.0 + i as f64;
            let r = exists_via_bloom(&ds.amount, &bloom, missing);
            assert!(!r.present);
            if r.column_bytes_read == 0 {
                zero_byte += 1;
            }
        }
        assert!(
            zero_byte as f64 / trials as f64 >= 0.99,
            "zero-byte {zero_byte}/{trials}"
        );
    }

    #[test]
    fn bloom_fp_rate_at_1m() {
        // The acceptance measurement, as a (slower) test: 1M rows,
        // 2000 missing keys drawn like real amount values (in-domain,
        // the hard case), >=99% must resolve with 0 column bytes read.
        let ds = gen_dataset(1_000_000);
        let bloom = TileBloom::build(&ds.amount);
        // amount domain is 1..=10000 integer: an in-domain "missing key"
        // must be a non-integer (never present, same magnitude range).
        let mut rng = SplitMix64(SEED ^ 0xB100_0000_0000_0001);
        let trials = 2000;
        let mut zero_byte = 0usize;
        for _ in 0..trials {
            let missing = (1 + rng.next_u64() % 10_000) as f64 + 0.5;
            let r = exists_via_bloom(&ds.amount, &bloom, missing);
            assert!(!r.present);
            if r.column_bytes_read == 0 {
                zero_byte += 1;
            }
        }
        let rate = zero_byte as f64 / trials as f64;
        assert!(
            rate >= 0.99,
            "bloom-only negative rate {rate} ({zero_byte}/{trials})"
        );
    }

    #[test]
    fn prune_pred_disjoint_and_covers_reject_inverted_sentinel() {
        for pred in [
            PrunePred::Eq(5.0),
            PrunePred::Eq(f64::INFINITY),
            PrunePred::Lt(5.0),
            PrunePred::Le(5.0),
            PrunePred::Gt(5.0),
            PrunePred::Ge(5.0),
            PrunePred::Range(0.0, 10.0),
        ] {
            assert!(
                !pred.disjoint(f64::INFINITY, f64::NEG_INFINITY),
                "sentinel disjoint must be false for {pred:?}"
            );
            assert!(
                !pred.covers(f64::INFINITY, f64::NEG_INFINITY),
                "sentinel covers must be false for {pred:?}"
            );
        }
        assert!(PrunePred::Range(3.0, 2.0).disjoint(0.0, 5.0));
        assert!(!PrunePred::Range(3.0, 2.0).covers(0.0, 5.0));
    }
}
