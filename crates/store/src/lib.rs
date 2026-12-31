//! rulite-store — L4 persistence + write path (roadmap L4, issue #4).
//!
//! # On-disk format
//! A store directory holds:
//! - `MANIFEST` — the only mutable-named file; a line-based manifest
//!   listing the current epoch, every table (id, name, row count),
//!   every column (kind, immutable data file, row count, FNV-1a
//!   checksum) and, for TEXT columns, its dictionary file.
//! - Immutable column files `t<table>_c<col>_e<epoch>.col` (raw format
//!   of `rulite_columns::write_col`: u64 LE row count + f64 LE values)
//!   — or, in a compression-enabled store (F1, [`Store::open_compressed`]),
//!   `t<table>_c<col>_e<epoch>.ccol` sidecar files holding per-tile
//!   codec ids + payloads (`rulite_columns::codec`); the manifest
//!   (v4 since F2; v1/v2/v3 still parse) records a per-column `enc` flag selecting
//!   the format, and checksums are always over the decoded values —
//!   and dictionary files `t<table>_c<col>_e<epoch>.dict`
//!   — and, for F2 vector columns, `t<table>_c<col>_e<epoch>.vec`
//!   files ("RULV1" magic + u64 row count + u32 dim + f32 LE
//!   row-major data; vector columns are never F1-compressed in v1,
//!   so their `enc` flag is always 0).
//!   (u32 count, then per string u32 byte-len + UTF-8 bytes).
//!
//! Column files are never overwritten: each commit writes new files
//! for the tables it changes; unchanged tables keep referencing the
//! files of the epoch that produced them.
//!
//! # Crash-safe commit protocol (exact ordering + fsync points)
//! 1. Build the new snapshots in RAM (no locks on readers).
//! 2. For each changed table, for each column: write the data to
//!    `<final>.tmp-<pid>-<epoch>`, `sync_all` (fsync) the file, then
//!    `rename` it to its final immutable name.
//! 3. `sync_all` the store directory (fsync) so the renames are durable.
//! 4. Serialise the new manifest (all tables, new global epoch) to
//!    `MANIFEST.tmp-<pid>-<epoch>`, fsync that file.
//! 5. `rename(MANIFEST.tmp-…, MANIFEST)` — the single atomic publish
//!    point — then fsync the directory again.
//!
//! A crash before step 5 leaves the old MANIFEST in place (the new
//! column files are orphans, ignored on open). A crash after step 5
//! leaves the new MANIFEST pointing only at files already fsynced in
//! steps 2–3. There is no interleaving in which MANIFEST references a
//! partially written file. On open, every referenced file's row count
//! and checksum are verified; a mismatch is a hard error, never a
//! silently torn read. Leftover `*.tmp-*` files are ignored.
//!
//! # Write model (Tony decision 2026-12-09, roadmap L4)
//! - Single writer PER TABLE: each table has its own writer mutex;
//!   a second writer on the same table queues on that mutex, writers
//!   on different tables build concurrently. Only the short publish
//!   phase (epoch assignment + manifest write) is serialised by a
//!   commit mutex — unavoidable, as there is one MANIFEST.
//! - Multi-table commits acquire table locks in strictly increasing
//!   table-id order (deadlock-free by construction), swap all tables,
//!   and only then publish one global epoch.
//! - Readers pin an epoch at read start and read the immutable
//!   snapshots of exactly that epoch — old or new, never torn.
//!   In-RAM history for the session is retained so pinned epochs stay
//!   readable; on disk only the latest epoch is the manifest.
//! - DDL (create table) takes a separate global DDL lock.
//! - Cross-table FK checks run at commit time against the post-commit
//!   state (the commit epoch): every FK value must exist in the
//!   referenced column. A failed check aborts the commit — no epoch
//!   is published and no table is swapped. (FK *declarations* are
//!   stored in the manifest; this is the cheap enforcement the
//!   roadmap allows — no cascading actions.)
//!
//! UPDATE / DELETE are snapshot-rebuild commits: the predicate
//! (existing frame predicate shapes: column, `Pred`, threshold; AND
//! of several) selects rows, a new column set is built, and it is
//! committed atomically as a new epoch. Snapshots stay immutable.
//!
//! # F3 — maintained aggregates (roadmap F3, issue #10)
//! A table may register maintained aggregates ([`AggSpec`]) via
//! [`Store::register_aggregate`]. Registrations are persisted in the
//! manifest (v3; v1/v2 still parse) and survive reopen. On the append
//! path the writer updates each registered state for the appended
//! rows ONLY (per-row accumulation in row order, so an incrementally
//! maintained sum is bit-identical to a from-scratch single pass over
//! the same rows), and the updated state is written to its own
//! immutable file (`t<table>_a<agg>_e<epoch>.agg`, fsynced before the
//! manifest rename) and referenced by the SAME manifest publish as
//! the data — there is no epoch at which data and aggregate state
//! disagree. States live inside [`TableData`], so they are versioned
//! by epoch exactly like snapshots: a reader pinned to an old epoch
//! sees that epoch's aggregate state (session history; on disk only
//! the latest epoch's state files are referenced, as with columns).
//! UPDATE / DELETE commits REBUILD each registered state from
//! scratch over the rebuilt snapshot (documented v1 behaviour:
//! incremental maintenance applies to appends only). Readers answer
//! a maintained aggregate in O(groups) — O(1) for COUNT/SUM and the
//! HLL estimate — by reading the precomputed state, never by
//! scanning rows.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use rulite_columns::codec::{
    compress_tile, compress_tile_with_config, try_decode_tile, CodecId, TILE,
};
pub use rulite_columns::codec::{AdaptiveTransferPolicy, CompressionConfig, CompressionProfile};
use rulite_columns::{Dictionary, TextColumn, VectorColumn};
use rulite_frames::Pred;
use rulite_kernels::HyperLogLog;

pub mod bundle;
pub mod bundle_range;
pub mod ccol_tiles;
pub mod f_small;
pub mod mmap;

pub use bundle::{
    build_bundle_bytes, build_bundle_bytes_with_config, build_bundle_bytes_zstd, crc32c_bytes,
    crc32c_update, digest_to_hex, pack_store_dir_to_bundle, pack_store_dir_to_bundle_with_config,
    pack_store_dir_to_bundle_zstd, sha256_bytes, BundleEntry, BundleEntryKind, BundleError,
    BundlePackStats, BundleView, BUNDLE_MAGIC, BUNDLE_TRAILER_LEN, MAX_DECOMPRESSED_ENTRY_BYTES,
};
pub use bundle_range::{
    build_bundle_with_prune_meta, build_bundle_with_prune_meta_v2,
    build_bundle_with_prune_meta_v2_with_config, build_bundle_with_prune_meta_v2_zstd,
    build_bundle_with_prune_meta_v3, build_bundle_with_prune_meta_v3_with_config,
    build_bundle_with_prune_meta_v3_zstd, build_bundle_with_prune_meta_with_config,
    build_bundle_with_prune_meta_zstd, decode_prune_index, decode_prune_index_any,
    decode_prune_index_v2, decode_prune_index_v3, encode_prune_index, encode_prune_index_v2,
    encode_prune_index_v3, BundleBloom, BundleRangeSource, PrefixBounds, PruneIndex,
    RangeBundleClient, RangeReadMetrics, SliceBundleRangeSource, SplitBlockBloom,
    SubGroupPruneEntry, SubGroupPruneEntryV2, SubGroupPruneEntryV3, PRUNE_INDEX_ENTRY,
    PRUNE_INDEX_MAGIC, PRUNE_INDEX_V2_MAGIC, PRUNE_INDEX_V3_MAGIC, SBBF_BLOCK_BYTES, SBBF_SALT,
};
pub use ccol_tiles::{CcolTileEntry, CcolTileIndex};
use f_small::{eval_generated_range, parse_gen_tokens, render_gen_line, validate_generated_expr};
pub use f_small::{GenPredOp, GeneratedCol, GeneratedExpr, TableTtl};
pub use mmap::{
    write_atomic_bytes_with, MmapBytes, MmapColumn, MmapF64Column, MmapSnapshot, MmapTable,
    MmapVecColumn,
};

// ---------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColKind {
    F64,
    Text,
    /// F2: fixed-dimension f32 vector column; the payload is the
    /// dimension, fixed at table creation.
    Vector(u32),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Column {
    F64(Vec<f64>),
    Text(TextColumn),
    /// F2: fixed-dimension f32 vectors (row-major; see
    /// `rulite_columns::vector`).
    Vector(VectorColumn),
}

impl Column {
    pub fn len(&self) -> usize {
        match self {
            Column::F64(v) => v.len(),
            Column::Text(t) => t.len(),
            Column::Vector(v) => v.len(),
        }
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    pub fn kind(&self) -> ColKind {
        match self {
            Column::F64(_) => ColKind::F64,
            Column::Text(_) => ColKind::Text,
            Column::Vector(v) => ColKind::Vector(v.dim() as u32),
        }
    }
    /// Numeric view (TEXT columns expose their dictionary codes).
    /// Vector columns have NO f64 view — aggregates, predicates and
    /// FK checks over them are unsupported by design (F2 v1), and
    /// the store's schema-checked paths reject them before reaching
    /// here; this panics rather than fabricate a view.
    pub fn as_f64(&self) -> &[f64] {
        match self {
            Column::F64(v) => v,
            Column::Text(t) => &t.codes,
            Column::Vector(_) => {
                panic!("vector columns have no f64 view (F2: use the NearestK path)")
            }
        }
    }
    /// The vector view, for F2 NearestK over a stored snapshot.
    pub fn as_vector(&self) -> Option<&VectorColumn> {
        match self {
            Column::Vector(v) => Some(v),
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct ColumnDef {
    pub name: String,
    pub kind: ColKind,
}

/// Foreign key: `column` of the owning table must exist in
/// `ref_column` of `ref_table`. Checked at commit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ForeignKey {
    pub column: usize,
    pub ref_table: u64,
    pub ref_column: usize,
}

/// F3: a maintained-aggregate registration (the spec; the state is
/// [`AggState`]). Column indices refer to the owning table's defs.
/// `value_col` (COUNT/SUM and GROUP BY) must be an f64 column;
/// a GROUP BY key column may be f64 or TEXT (TEXT groups by its
/// dictionary code, stable within a table's snapshots because
/// appends only ever extend the dictionary).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AggSpec {
    /// Whole-table COUNT + SUM over one f64 column.
    CountSum { value_col: usize },
    /// Per-group COUNT + SUM: one key column → per-group state.
    GroupBy { key_col: usize, value_col: usize },
    /// F4 HyperLogLog approx-count-distinct state, merge-on-append.
    ApproxDistinct { col: usize },
}

/// F3: the precomputed state of one maintained aggregate at one
/// epoch. Group keys are the f64 bit patterns of the key column's
/// numeric view (dictionary codes for TEXT keys).
#[derive(Clone, Debug, PartialEq)]
pub enum AggState {
    CountSum { count: i64, sum: f64 },
    GroupBy(HashMap<u64, (i64, f64)>),
    ApproxDistinct(HyperLogLog),
}

impl AggState {
    pub fn empty(spec: &AggSpec) -> AggState {
        match spec {
            AggSpec::CountSum { .. } => AggState::CountSum { count: 0, sum: 0.0 },
            AggSpec::GroupBy { .. } => AggState::GroupBy(HashMap::new()),
            AggSpec::ApproxDistinct { .. } => AggState::ApproxDistinct(HyperLogLog::new()),
        }
    }

    /// Fold rows `start..len` of `columns` into the state, per row,
    /// in row order. Used incrementally on the append path with
    /// `start` = the row count before the append (only the appended
    /// tail is touched) and by [`compute_agg_state`] with `start=0`.
    pub fn apply_appended(&mut self, spec: &AggSpec, columns: &[Column], start: usize) {
        match (spec, self) {
            (AggSpec::CountSum { value_col }, AggState::CountSum { count, sum }) => {
                let v = columns[*value_col].as_f64();
                for &x in &v[start..] {
                    *count += 1;
                    *sum += x;
                }
            }
            (AggSpec::GroupBy { key_col, value_col }, AggState::GroupBy(groups)) => {
                let keys = columns[*key_col].as_f64();
                let vals = columns[*value_col].as_f64();
                // Large categorical batches avoid a hash lookup per row.
                // Seed each touched slot from the existing state to preserve
                // the exact order of floating-point additions across commits.
                let mut i = start;
                if keys.len().saturating_sub(start) >= 128 {
                    let mut slots = [None; 16];
                    while i < keys.len() {
                        let key = keys[i];
                        let k = key as usize;
                        // Bit identity matters for -0.0, NaNs and fractional keys.
                        if k >= slots.len() || (k as f64).to_bits() != key.to_bits() {
                            break;
                        }
                        let e = slots[k].get_or_insert_with(|| {
                            groups.get(&key.to_bits()).copied().unwrap_or((0, 0.0))
                        });
                        e.0 += 1;
                        e.1 += vals[i];
                        i += 1;
                    }
                    for (k, entry) in slots.into_iter().enumerate() {
                        if let Some(e) = entry {
                            groups.insert((k as f64).to_bits(), e);
                        }
                    }
                }
                // Resume at the first non-dense key without reprocessing rows.
                for i in i..keys.len() {
                    let e = groups.entry(keys[i].to_bits()).or_insert((0, 0.0));
                    e.0 += 1;
                    e.1 += vals[i];
                }
            }
            (AggSpec::ApproxDistinct { col }, AggState::ApproxDistinct(hll)) => {
                hll.add_all(&columns[*col].as_f64()[start..]);
            }
            _ => unreachable!("state kind must match spec kind"),
        }
    }

    /// (count, sum) for a CountSum state; `None` for other kinds.
    pub fn count_sum(&self) -> Option<(i64, f64)> {
        match self {
            AggState::CountSum { count, sum } => Some((*count, *sum)),
            _ => None,
        }
    }
    /// Per-group (key bits, count, sum) for a GroupBy state.
    pub fn groups(&self) -> Option<&HashMap<u64, (i64, f64)>> {
        match self {
            AggState::GroupBy(g) => Some(g),
            _ => None,
        }
    }
    /// Approximate distinct count for an ApproxDistinct state.
    pub fn distinct_estimate(&self) -> Option<f64> {
        match self {
            AggState::ApproxDistinct(h) => Some(h.estimate()),
            _ => None,
        }
    }

    /// Serialised form persisted in the per-epoch `.agg` file:
    /// kind byte, then CountSum: i64 count + f64 sum bits;
    /// GroupBy: u64 group count + per group (sorted by key bits for
    /// determinism) u64 key bits + i64 count + f64 sum bits;
    /// ApproxDistinct: the raw HLL register bytes.
    #[allow(dead_code)]
    fn to_bytes(&self) -> Vec<u8> {
        let mut buf = Vec::new();
        match self {
            AggState::CountSum { count, sum } => {
                buf.push(0u8);
                buf.extend_from_slice(&count.to_le_bytes());
                buf.extend_from_slice(&sum.to_bits().to_le_bytes());
            }
            AggState::GroupBy(groups) => {
                buf.push(1u8);
                buf.extend_from_slice(&(groups.len() as u64).to_le_bytes());
                let mut keys: Vec<u64> = groups.keys().copied().collect();
                keys.sort_unstable();
                for k in keys {
                    let (c, s) = groups[&k];
                    buf.extend_from_slice(&k.to_le_bytes());
                    buf.extend_from_slice(&c.to_le_bytes());
                    buf.extend_from_slice(&s.to_bits().to_le_bytes());
                }
            }
            AggState::ApproxDistinct(hll) => {
                buf.push(2u8);
                buf.extend_from_slice(hll.to_bytes());
            }
        }
        buf
    }

    fn write_to(&self, mut w: impl Write) -> Result<u64> {
        let mut h = Fnv::new();
        {
            let mut hw = HashingWriter {
                inner: BufWriter::with_capacity(64 * 1024, &mut w),
                hasher: &mut h,
            };
            match self {
                AggState::CountSum { count, sum } => {
                    hw.write_all(&[0u8])?;
                    hw.write_all(&count.to_le_bytes())?;
                    hw.write_all(&sum.to_bits().to_le_bytes())?;
                }
                AggState::GroupBy(groups) => {
                    hw.write_all(&[1u8])?;
                    hw.write_all(&(groups.len() as u64).to_le_bytes())?;
                    let mut keys: Vec<u64> = groups.keys().copied().collect();
                    keys.sort_unstable();
                    let mut row = [0u8; 24];
                    for k in keys {
                        let (c, s) = groups[&k];
                        row[0..8].copy_from_slice(&k.to_le_bytes());
                        row[8..16].copy_from_slice(&c.to_le_bytes());
                        row[16..24].copy_from_slice(&s.to_bits().to_le_bytes());
                        hw.write_all(&row)?;
                    }
                }
                AggState::ApproxDistinct(hll) => {
                    hw.write_all(&[2u8])?;
                    hw.write_all(hll.to_bytes())?;
                }
            }
            hw.inner.flush()?;
        }
        Ok(h.0)
    }

    fn read_checked(path: &Path, spec: &AggSpec, expected_checksum: u64) -> Result<AggState> {
        let file = std::fs::File::open(path)?;
        let len = file.metadata()?.len();
        if len == 0 {
            return Err(StoreError::Corrupt("agg state: empty file".into()));
        }
        let mut h = Fnv::new();
        let mut hr = HashingReader {
            inner: BufReader::with_capacity(64 * 1024, file),
            hasher: &mut h,
        };
        let corrupt = |m: &str| StoreError::Corrupt(format!("agg state: {m}"));
        let mut kind = [0u8; 1];
        hr.read_exact(&mut kind)?;
        let state = match (spec, kind[0]) {
            (AggSpec::CountSum { .. }, 0) => {
                if len != 17 {
                    return Err(corrupt("countsum length"));
                }
                let mut buf = [0u8; 16];
                hr.read_exact(&mut buf)?;
                AggState::CountSum {
                    count: i64::from_le_bytes(buf[0..8].try_into().unwrap()),
                    sum: f64::from_bits(u64::from_le_bytes(buf[8..16].try_into().unwrap())),
                }
            }
            (AggSpec::GroupBy { .. }, 1) => {
                if len < 9 {
                    return Err(corrupt("groupby length"));
                }
                let mut nbuf = [0u8; 8];
                hr.read_exact(&mut nbuf)?;
                let declared = u64::from_le_bytes(nbuf);
                let payload = len - 9;
                if payload % 24 != 0 || declared != payload / 24 {
                    return Err(corrupt("groupby length"));
                }
                let n = usize::try_from(declared).map_err(|_| corrupt("groupby count overflow"))?;
                let mut groups = HashMap::new();
                groups.try_reserve(n).map_err(std::io::Error::other)?;
                let mut entry = [0u8; 24];
                for _ in 0..n {
                    hr.read_exact(&mut entry)?;
                    let k = u64::from_le_bytes(entry[0..8].try_into().unwrap());
                    let c = i64::from_le_bytes(entry[8..16].try_into().unwrap());
                    let s = f64::from_bits(u64::from_le_bytes(entry[16..24].try_into().unwrap()));
                    groups.insert(k, (c, s));
                }
                AggState::GroupBy(groups)
            }
            (AggSpec::ApproxDistinct { .. }, 2) => {
                let hll_len = usize::try_from(len - 1).map_err(|_| corrupt("hll length"))?;
                if hll_len != rulite_kernels::HLL_STATE_BYTES {
                    return Err(corrupt("hll length"));
                }
                let mut buf = vec![0u8; hll_len];
                hr.read_exact(&mut buf)?;
                let hll = HyperLogLog::from_bytes(&buf).ok_or_else(|| corrupt("hll length"))?;
                AggState::ApproxDistinct(hll)
            }
            _ => return Err(corrupt("kind byte does not match spec")),
        };
        let mut extra = [0u8; 1];
        if hr.read(&mut extra)? != 0 {
            return Err(corrupt("trailing bytes"));
        }
        if h.0 != expected_checksum {
            return Err(corrupt("checksum mismatch"));
        }
        Ok(state)
    }

    #[allow(dead_code)]
    fn from_bytes(spec: &AggSpec, bytes: &[u8]) -> Result<AggState> {
        let corrupt = |m: &str| StoreError::Corrupt(format!("agg state: {m}"));
        match (spec, bytes.first()) {
            (AggSpec::CountSum { .. }, Some(0)) => {
                if bytes.len() != 17 {
                    return Err(corrupt("countsum length"));
                }
                Ok(AggState::CountSum {
                    count: i64::from_le_bytes(bytes[1..9].try_into().unwrap()),
                    sum: f64::from_bits(u64::from_le_bytes(bytes[9..17].try_into().unwrap())),
                })
            }
            (AggSpec::GroupBy { .. }, Some(1)) => {
                if bytes.len() < 9 {
                    return Err(corrupt("groupby length"));
                }
                let n = (bytes.len() - 9) / 24;
                if u64::from_le_bytes(bytes[1..9].try_into().unwrap()) != n as u64
                    || bytes.len() != 9 + n * 24
                {
                    return Err(corrupt("groupby length"));
                }
                let mut groups = HashMap::with_capacity(n);
                let mut off = 9;
                for _ in 0..n {
                    let k = u64::from_le_bytes(bytes[off..off + 8].try_into().unwrap());
                    let c = i64::from_le_bytes(bytes[off + 8..off + 16].try_into().unwrap());
                    let s = f64::from_bits(u64::from_le_bytes(
                        bytes[off + 16..off + 24].try_into().unwrap(),
                    ));
                    groups.insert(k, (c, s));
                    off += 24;
                }
                Ok(AggState::GroupBy(groups))
            }
            (AggSpec::ApproxDistinct { .. }, Some(2)) => {
                let h =
                    HyperLogLog::from_bytes(&bytes[1..]).ok_or_else(|| corrupt("hll length"))?;
                Ok(AggState::ApproxDistinct(h))
            }
            _ => Err(corrupt("kind byte does not match spec")),
        }
    }
}

/// F3: one registered maintained aggregate: name + spec + the
/// precomputed state at the owning snapshot's epoch.
#[derive(Clone, Debug, PartialEq)]
pub struct MaintainedAgg {
    pub name: String,
    pub spec: AggSpec,
    pub state: AggState,
}

/// From-scratch single-pass computation of an aggregate state over
/// a full column set — the reference the incremental path must
/// equal exactly, and the rebuild used by registration and by
/// UPDATE/DELETE commits.
pub fn compute_agg_state(spec: &AggSpec, columns: &[Column]) -> AggState {
    let mut s = AggState::empty(spec);
    s.apply_appended(spec, columns, 0);
    s
}

#[derive(Clone, Debug)]
pub struct TableData {
    pub id: u64,
    pub name: String,
    pub defs: Vec<ColumnDef>,
    pub fks: Vec<ForeignKey>,
    pub columns: Vec<Column>,
    /// F3 maintained aggregates, maintained alongside `columns` at
    /// every commit (incrementally on append, rebuilt on U/D).
    pub aggs: Vec<MaintainedAgg>,
}

impl TableData {
    pub fn rows(&self) -> usize {
        self.columns.first().map(|c| c.len()).unwrap_or(0)
    }
    /// Deterministic FNV-1a checksum over all column values (and text
    /// dictionaries) — used by tests to assert snapshot identity.
    pub fn checksum(&self) -> u64 {
        let mut h = Fnv::new();
        for c in &self.columns {
            match c {
                Column::F64(v) => {
                    for x in v {
                        h.write(&x.to_bits().to_le_bytes());
                    }
                }
                Column::Text(t) => {
                    for x in &t.codes {
                        h.write(&x.to_bits().to_le_bytes());
                    }
                    for s in t.dict.values() {
                        h.write(s.as_bytes());
                        h.write(&[0xff]);
                    }
                }
                Column::Vector(v) => {
                    h.write(&(v.dim() as u64).to_le_bytes());
                    for x in v.as_slice() {
                        h.write(&x.to_bits().to_le_bytes());
                    }
                }
            }
        }
        h.0
    }
    pub fn agg(&self, col: usize) -> (i64, f64) {
        let v = self.columns[col].as_f64();
        (v.len() as i64, v.iter().sum())
    }
}

struct Fnv(u64);
impl Fnv {
    fn new() -> Fnv {
        Fnv(0xcbf29ce484222325)
    }
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 ^= b as u64;
            self.0 = self.0.wrapping_mul(0x100000001b3);
        }
    }
    fn write_f64s(&mut self, values: &[f64]) {
        #[cfg(target_endian = "little")]
        {
            use zerocopy::IntoBytes;
            self.write(values.as_bytes());
        }
        #[cfg(target_endian = "big")]
        for x in values {
            self.write(&x.to_bits().to_le_bytes());
        }
    }
}

struct HashingWriter<'a, W> {
    inner: W,
    hasher: &'a mut Fnv,
}

impl<W: Write> Write for HashingWriter<'_, W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.hasher.write(&buf[..n]);
        Ok(n)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

struct HashingReader<'a, R> {
    inner: R,
    hasher: &'a mut Fnv,
}

impl<R: Read> Read for HashingReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.hasher.write(&buf[..n]);
        Ok(n)
    }
}

#[derive(Clone, Debug)]
pub enum ColumnBatch {
    F64(Vec<f64>),
    Text(Vec<String>),
    /// F2: flat row-major f32 batch for a vector column; its length
    /// must be a multiple of the column dimension (rows = len/dim),
    /// validated in `build_append` — a mismatch is a schema error.
    Vector(Vec<f32>),
}

pub type Predicates = Vec<(usize, Pred, f64)>;

fn row_matches(cols: &[Column], preds: &Predicates, row: usize) -> bool {
    preds
        .iter()
        .all(|&(ci, p, thr)| p.apply(cols[ci].as_f64()[row], thr))
}

#[derive(Debug)]
pub enum StoreError {
    Io(std::io::Error),
    Corrupt(String),
    NoSuchTable(u64),
    Schema(String),
    FkViolation(String),
}
impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StoreError::Io(e) => write!(f, "io: {e}"),
            StoreError::Corrupt(m) => write!(f, "corrupt store: {m}"),
            StoreError::NoSuchTable(id) => write!(f, "no such table id {id}"),
            StoreError::Schema(m) => write!(f, "schema: {m}"),
            StoreError::FkViolation(m) => write!(f, "FK violation at commit: {m}"),
        }
    }
}
impl std::error::Error for StoreError {}
impl From<std::io::Error> for StoreError {
    fn from(e: std::io::Error) -> Self {
        StoreError::Io(e)
    }
}
pub type Result<T> = std::result::Result<T, StoreError>;

fn is_safe_store_filename(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\\', '\0'])
}

fn valid_name(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

// ---------------------------------------------------------------------------
// Manifest
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct ColMeta {
    kind: ColKind,
    file: String,
    dict_file: Option<String>,
    rows: usize,
    checksum: u64,
    /// F1: 0 = raw `.col` file, 1 = per-tile compressed sidecar file
    /// (`.ccol`, format in [`ccol_bytes`]); the per-tile codec ids live
    /// in the sidecar header, and the manifest references it via this
    /// flag + the file name. The checksum above is always over the
    /// DECODED values, so verification is identical either way.
    enc: u8,
}
/// F3 per-aggregate manifest metadata: the registration (name +
/// spec) plus the immutable state file the current epoch references
/// and the FNV-1a checksum over its serialised bytes.
#[derive(Clone, Debug)]
struct AggMeta {
    name: String,
    spec: AggSpec,
    file: String,
    checksum: u64,
}

#[derive(Clone, Debug)]
struct TableMeta {
    id: u64,
    name: String,
    rows: usize,
    defs: Vec<ColumnDef>,
    fks: Vec<ForeignKey>,
    cols: Vec<ColMeta>,
    aggs: Vec<AggMeta>,
    generated: Vec<GeneratedCol>,
    ttl: Option<TableTtl>,
}
#[derive(Clone, Debug)]
struct Manifest {
    epoch: u64,
    snapshot_ttl_ms: Option<u64>,
    tables: Vec<TableMeta>,
}

#[allow(dead_code)]
fn numeric_checksum(values: &[f64]) -> u64 {
    let mut h = Fnv::new();
    h.write_f64s(values);
    h.0
}

#[allow(dead_code)]
fn col_checksum(col: &Column) -> u64 {
    let mut h = Fnv::new();
    match col {
        Column::F64(v) => return numeric_checksum(v),
        Column::Text(t) => {
            for x in &t.codes {
                h.write(&x.to_bits().to_le_bytes());
            }
            for s in t.dict.values() {
                h.write(s.as_bytes());
                h.write(&[0xff]);
            }
        }
        Column::Vector(v) => {
            h.write(&(v.dim() as u64).to_le_bytes());
            for x in v.as_slice() {
                h.write(&x.to_bits().to_le_bytes());
            }
        }
    }
    h.0
}

// ---------------------------------------------------------------------------
// Store
// ---------------------------------------------------------------------------

// Pin a whole published epoch with one reference count, even for wide catalogs.
type PublishedTables = Arc<BTreeMap<u64, Arc<TableData>>>;

struct State {
    epoch: u64,
    tables: PublishedTables,
    /// epoch -> tables snapshot, for pinned-epoch readers (session).
    history: BTreeMap<u64, PublishedTables>,
    /// F-small (#13): epoch -> commit timestamp in unix ms.
    epoch_timestamps: BTreeMap<u64, u64>,
    /// F-small (#13): optional retention TTL for session history snapshots.
    snapshot_ttl_ms: Option<u64>,
    /// F-small (#13): per-table registered generated column specs.
    generated: BTreeMap<u64, Vec<GeneratedCol>>,
    /// F-small (#13): per-table TTL policies enforced on the commit path.
    table_ttls: BTreeMap<u64, TableTtl>,
    /// Per-table manifest metadata for the files the current epoch
    /// references (unchanged tables keep their original epoch files).
    metas: BTreeMap<u64, TableMeta>,
}

pub struct Store {
    dir: PathBuf,
    /// F1 / transfer compression configuration applied on subsequent commits.
    compression: CompressionConfig,
    /// F-small (#13): optional deterministic clock override in ms (0 = wall clock).
    clock_override_ms: AtomicU64,
    state: RwLock<State>,
    // Invalidation marker only. A refresh always pins the epoch and catalog
    // together under the original state lock.
    published_epoch: AtomicU64,
    changed: Condvar,
    wait_lock: Mutex<()>,
    table_locks: RwLock<HashMap<u64, Arc<Mutex<()>>>>,
    ddl_lock: Mutex<()>,
    commit_lock: Mutex<()>,
}

pub(crate) fn fsync_dir(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        let f = std::fs::File::open(dir)?;
        f.sync_all()?;
    }
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

fn write_fsynced(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut f = std::fs::File::create(path)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    Ok(())
}

/// F1 compressed-column sidecar format (`.ccol`):
/// `"RULC1"` magic (5 B) + u64 LE row count + u32 LE tile size +
/// u32 LE tile count, then per tile: u8 codec id + u32 LE payload
/// length + payload bytes (payload formats: `rulite_columns::codec`).
/// Streams one 1,024-row tile at a time through a 64 KiB `BufWriter`
/// and returns the FNV-1a checksum over the decoded values, keeping
/// extra RAM O(1 tile) instead of O(column).
fn write_ccol(writer: impl Write, col: &[f64]) -> Result<u64> {
    let mut bw = BufWriter::with_capacity(64 * 1024, writer);
    let checksum = write_ccol_to_writer(&mut bw, col)?;
    bw.flush()?;
    Ok(checksum)
}

fn write_ccol_with_config(writer: impl Write, col: &[f64], cfg: &CompressionConfig) -> Result<u64> {
    let mut bw = BufWriter::with_capacity(64 * 1024, writer);
    let checksum = write_ccol_to_writer_with_config(&mut bw, col, cfg)?;
    bw.flush()?;
    Ok(checksum)
}

/// Streams a `RULC1` `.ccol` column into an already-buffered writer using an
/// explicit [`CompressionConfig`], returning the FNV-1a checksum over the
/// encoded `f64` values (no inner `BufWriter`).
pub(crate) fn write_ccol_to_writer_with_config(
    bw: &mut impl Write,
    col: &[f64],
    cfg: &CompressionConfig,
) -> Result<u64> {
    let n_tiles = u32::try_from(col.len().div_ceil(TILE))
        .map_err(|_| StoreError::Schema("ccol tile count exceeds u32".into()))?;
    let mut header = [0u8; 21];
    header[0..5].copy_from_slice(b"RULC1");
    header[5..13].copy_from_slice(&(col.len() as u64).to_le_bytes());
    header[13..17].copy_from_slice(&(TILE as u32).to_le_bytes());
    header[17..21].copy_from_slice(&n_tiles.to_le_bytes());
    bw.write_all(&header)?;
    let mut h = Fnv::new();
    for chunk in col.chunks(TILE) {
        h.write_f64s(chunk);
        let t = if cfg.profile == CompressionProfile::Balanced
            && cfg.zstd_level == rulite_columns::codec::ZSTD_LEVEL
            && !cfg.allow_zstd_over_delta
            && cfg.min_savings_bytes == 0
        {
            compress_tile(chunk)
        } else {
            compress_tile_with_config(chunk, cfg)
        };
        let plen = u32::try_from(t.data.len())
            .map_err(|_| StoreError::Schema("ccol tile payload exceeds u32".into()))?;
        let mut th = [0u8; 5];
        th[0] = t.codec as u8;
        th[1..5].copy_from_slice(&plen.to_le_bytes());
        bw.write_all(&th)?;
        bw.write_all(&t.data)?;
    }
    Ok(h.0)
}

/// Streams a `RULC1` `.ccol` column into an already-buffered writer, returning
/// the FNV-1a checksum over the encoded `f64` values (no inner `BufWriter`).
pub(crate) fn write_ccol_to_writer(bw: &mut impl Write, col: &[f64]) -> Result<u64> {
    let n_tiles = u32::try_from(col.len().div_ceil(TILE))
        .map_err(|_| StoreError::Schema("ccol tile count exceeds u32".into()))?;
    let mut header = [0u8; 21];
    header[0..5].copy_from_slice(b"RULC1");
    header[5..13].copy_from_slice(&(col.len() as u64).to_le_bytes());
    header[13..17].copy_from_slice(&(TILE as u32).to_le_bytes());
    header[17..21].copy_from_slice(&n_tiles.to_le_bytes());
    bw.write_all(&header)?;
    let mut h = Fnv::new();
    for chunk in col.chunks(TILE) {
        h.write_f64s(chunk);
        let t = compress_tile(chunk);
        let plen = u32::try_from(t.data.len())
            .map_err(|_| StoreError::Schema("ccol tile payload exceeds u32".into()))?;
        let mut th = [0u8; 5];
        th[0] = t.codec as u8;
        th[1..5].copy_from_slice(&plen.to_le_bytes());
        bw.write_all(&th)?;
        bw.write_all(&t.data)?;
    }
    Ok(h.0)
}

#[cfg(test)]
fn ccol_bytes(col: &[f64]) -> Vec<u8> {
    let mut buf = Vec::new();
    write_ccol(&mut buf, col).expect("in-memory ccol write");
    buf
}

#[cfg(test)]
fn read_ccol_from_reader(
    reader: impl Read,
    file_len: u64,
    expected_rows: Option<usize>,
) -> Result<(Vec<f64>, Fnv)> {
    read_ccol_from_reader_with_threads(reader, file_len, expected_rows, 1)
}

/// Multi-threaded `.ccol` decode helper for in-memory buffers (`0 unsafe`).
pub fn read_ccol_bytes_parallel(bytes: &[u8], cfg: &CompressionConfig) -> Result<Vec<f64>> {
    cfg.validate()
        .map_err(|m| StoreError::Schema(format!("invalid compression config: {m}")))?;
    read_ccol_from_reader_with_threads(
        std::io::Cursor::new(bytes),
        bytes.len() as u64,
        None,
        cfg.effective_decode_threads(),
    )
    .map(|(v, _)| v)
}

fn read_ccol_from_reader_with_threads(
    reader: impl Read,
    file_len: u64,
    expected_rows: Option<usize>,
    decode_threads: usize,
) -> Result<(Vec<f64>, Fnv)> {
    if file_len < 21 {
        return Err(StoreError::Corrupt("bad ccol header".into()));
    }
    let mut br = BufReader::with_capacity(64 * 1024, reader);
    let mut header = [0u8; 21];
    br.read_exact(&mut header)?;
    if &header[0..5] != b"RULC1" {
        return Err(StoreError::Corrupt("bad ccol header".into()));
    }
    let rows = usize::try_from(u64::from_le_bytes(header[5..13].try_into().unwrap()))
        .map_err(|_| StoreError::Corrupt("row count overflow".into()))?;
    if expected_rows.is_some_and(|exp| exp != rows) {
        return Err(StoreError::Corrupt("compressed row count mismatch".into()));
    }
    let tile_size = u32::from_le_bytes(header[13..17].try_into().unwrap()) as usize;
    let n_tiles = u32::from_le_bytes(header[17..21].try_into().unwrap()) as usize;
    let mut remaining_bytes = file_len - 21;
    if tile_size == 0
        || tile_size > TILE
        || n_tiles != rows.div_ceil(tile_size)
        || (n_tiles as u64) > remaining_bytes / 5
    {
        return Err(StoreError::Corrupt("ccol tile count mismatch".into()));
    }
    let mut values = Vec::<f64>::new();
    values
        .try_reserve_exact(rows)
        .map_err(std::io::Error::other)?;
    let mut h = Fnv::new();
    let mut remaining_rows = rows;
    let mut th = [0u8; 5];

    #[cfg(not(target_arch = "wasm32"))]
    let use_parallel = decode_threads > 1 && n_tiles >= 8;
    #[cfg(target_arch = "wasm32")]
    let use_parallel = {
        let _ = decode_threads;
        false
    };

    if use_parallel {
        #[cfg(not(target_arch = "wasm32"))]
        {
            const BATCH_TILES: usize = 64;
            type EncodedTile = (CodecId, usize, Vec<u8>);
            let mut tiles_left = n_tiles;
            let mut batch: Vec<EncodedTile> = Vec::with_capacity(BATCH_TILES);
            let mut batch_out: Vec<f64> = Vec::with_capacity(BATCH_TILES * tile_size);

            while tiles_left > 0 {
                batch.clear();
                let take = tiles_left.min(BATCH_TILES);
                let mut batch_rows = 0usize;
                for _ in 0..take {
                    if remaining_bytes < 5 {
                        return Err(StoreError::Corrupt("ccol truncated tile header".into()));
                    }
                    br.read_exact(&mut th)?;
                    remaining_bytes -= 5;
                    let codec = CodecId::from_u8(th[0])
                        .ok_or_else(|| StoreError::Corrupt("ccol bad codec id".into()))?;
                    let plen_u64 = u32::from_le_bytes(th[1..5].try_into().unwrap()) as u64;
                    if plen_u64 > remaining_bytes {
                        return Err(StoreError::Corrupt("ccol truncated tile payload".into()));
                    }
                    let plen = usize::try_from(plen_u64)
                        .map_err(|_| StoreError::Corrupt("ccol tile payload overflow".into()))?;
                    let mut raw_tile = Vec::new();
                    raw_tile
                        .try_reserve_exact(plen)
                        .map_err(std::io::Error::other)?;
                    raw_tile.resize(plen, 0);
                    br.read_exact(&mut raw_tile)?;
                    remaining_bytes -= plen_u64;
                    let len = remaining_rows.min(tile_size);
                    remaining_rows -= len;
                    batch_rows += len;
                    batch.push((codec, len, raw_tile));
                }
                tiles_left -= take;

                batch_out.resize(batch_rows, 0.0);
                let workers = decode_threads.min(batch.len());
                let per_worker = batch.len().div_ceil(workers);
                let mut jobs: Vec<(&[EncodedTile], &mut [f64])> = Vec::with_capacity(workers);
                let mut rest = batch_out.as_mut_slice();
                for group in batch.chunks(per_worker) {
                    let g_rows: usize = group.iter().map(|t| t.1).sum();
                    let (head, tail) = rest.split_at_mut(g_rows);
                    rest = tail;
                    jobs.push((group, head));
                }
                debug_assert!(rest.is_empty());

                let results: Vec<Result<()>> = std::thread::scope(|s| {
                    let handles: Vec<_> = jobs
                        .into_iter()
                        .map(|(group, dst)| {
                            s.spawn(move || -> Result<()> {
                                let mut scratch = Vec::with_capacity(tile_size);
                                let mut off = 0usize;
                                for (codec, len, raw_tile) in group {
                                    try_decode_tile(*codec, raw_tile, *len, &mut scratch)
                                        .ok_or_else(|| {
                                            StoreError::Corrupt("invalid ccol tile".into())
                                        })?;
                                    dst[off..off + *len].copy_from_slice(&scratch);
                                    off += *len;
                                }
                                Ok(())
                            })
                        })
                        .collect();
                    handles.into_iter().map(|jh| jh.join().unwrap()).collect()
                });
                for r in results {
                    r?;
                }
                h.write_f64s(&batch_out);
                values.extend_from_slice(&batch_out);
            }
        }
    } else {
        let mut raw_tile = Vec::<u8>::new();
        let mut scratch = Vec::<f64>::with_capacity(tile_size);
        for _ in 0..n_tiles {
            if remaining_bytes < 5 {
                return Err(StoreError::Corrupt("ccol truncated tile header".into()));
            }
            br.read_exact(&mut th)?;
            remaining_bytes -= 5;
            let codec = CodecId::from_u8(th[0])
                .ok_or_else(|| StoreError::Corrupt("ccol bad codec id".into()))?;
            let plen_u64 = u32::from_le_bytes(th[1..5].try_into().unwrap()) as u64;
            if plen_u64 > remaining_bytes {
                return Err(StoreError::Corrupt("ccol truncated tile payload".into()));
            }
            let plen = usize::try_from(plen_u64)
                .map_err(|_| StoreError::Corrupt("ccol tile payload overflow".into()))?;
            if raw_tile.len() < plen {
                raw_tile
                    .try_reserve(plen - raw_tile.len())
                    .map_err(std::io::Error::other)?;
            }
            raw_tile.resize(plen, 0);
            br.read_exact(&mut raw_tile)?;
            remaining_bytes -= plen_u64;
            let len = remaining_rows.min(tile_size);
            try_decode_tile(codec, &raw_tile, len, &mut scratch)
                .ok_or_else(|| StoreError::Corrupt("invalid ccol tile".into()))?;
            h.write_f64s(&scratch);
            values.extend_from_slice(&scratch);
            remaining_rows -= len;
        }
    }
    if remaining_bytes != 0 || remaining_rows != 0 {
        return Err(StoreError::Corrupt("trailing ccol bytes".into()));
    }
    let mut extra = [0u8; 1];
    if br.read(&mut extra)? != 0 {
        return Err(StoreError::Corrupt("trailing ccol bytes".into()));
    }
    Ok((values, h))
}

#[cfg(test)]
fn read_ccol(bytes: &[u8]) -> Result<Vec<f64>> {
    read_ccol_from_reader(std::io::Cursor::new(bytes), bytes.len() as u64, None).map(|(v, _)| v)
}

/// F2 vector-column file format (`.vec`): `"RULV1"` magic (5 B) +
/// u64 LE row count + u32 LE dimension + rows*dim f32 LE values,
/// row-major. Written with the same temp→fsync→rename ordering as
/// raw columns; never F1-compressed in v1.
fn write_raw_and_checksum(mut writer: impl Write, col: &[f64]) -> Result<u64> {
    writer.write_all(&(col.len() as u64).to_le_bytes())?;
    let mut h = Fnv::new();
    #[cfg(target_endian = "little")]
    {
        use zerocopy::IntoBytes;
        const CHUNK_BYTES: usize = 64 * 1024;
        for chunk in col.as_bytes().chunks(CHUNK_BYTES) {
            writer.write_all(chunk)?;
            h.write(chunk);
        }
    }
    #[cfg(target_endian = "big")]
    {
        let mut bw = BufWriter::with_capacity(64 * 1024, writer);
        for value in col {
            let le = value.to_le_bytes();
            bw.write_all(&le)?;
            h.write(&le);
        }
        bw.flush()?;
    }
    Ok(h.0)
}

fn write_vec(mut writer: impl Write, col: &VectorColumn) -> Result<u64> {
    let dim = u32::try_from(col.dim())
        .map_err(|_| StoreError::Schema("vector dimension exceeds u32".into()))?;
    let mut header = [0; 17];
    header[..5].copy_from_slice(b"RULV1");
    header[5..13].copy_from_slice(&(col.len() as u64).to_le_bytes());
    header[13..].copy_from_slice(&dim.to_le_bytes());
    writer.write_all(&header)?;
    let mut h = Fnv::new();
    h.write(&(dim as u64).to_le_bytes());
    #[cfg(target_endian = "little")]
    {
        use zerocopy::IntoBytes;
        for chunk in col.as_slice().as_bytes().chunks(1024 * 1024) {
            writer.write_all(chunk)?;
            h.write(chunk);
        }
    }
    #[cfg(target_endian = "big")]
    {
        let mut buffer = BufWriter::with_capacity(64 * 1024, writer);
        for value in col.as_slice() {
            let le = value.to_le_bytes();
            buffer.write_all(&le)?;
            h.write(&le);
        }
        buffer.flush()?;
    }
    Ok(h.0)
}

fn write_cvec(mut writer: impl Write, col: &VectorColumn) -> Result<u64> {
    let dim = u32::try_from(col.dim())
        .map_err(|_| StoreError::Schema("vector dimension exceeds u32".into()))?;
    let mut h = Fnv::new();
    h.write(&(dim as u64).to_le_bytes());
    #[cfg(target_endian = "little")]
    let compressed = {
        use zerocopy::IntoBytes;
        let raw = col.as_slice().as_bytes();
        h.write(raw);
        rulite_columns::codec::lz4_compress_bytes(raw)
    };
    #[cfg(target_endian = "big")]
    let compressed = {
        let mut raw = Vec::with_capacity(col.as_slice().len() * 4);
        for &value in col.as_slice() {
            raw.extend_from_slice(&value.to_le_bytes());
        }
        h.write(&raw);
        rulite_columns::codec::lz4_compress_bytes(&raw)
    };
    let mut header = [0u8; 25];
    header[..5].copy_from_slice(b"RULV2");
    header[5..13].copy_from_slice(&(col.len() as u64).to_le_bytes());
    header[13..17].copy_from_slice(&dim.to_le_bytes());
    header[17..25].copy_from_slice(&(compressed.len() as u64).to_le_bytes());
    writer.write_all(&header)?;
    writer.write_all(&compressed)?;
    Ok(h.0)
}

fn read_cvec(
    path: &Path,
    rows: usize,
    dim: u32,
    expected_checksum: Option<u64>,
) -> Result<VectorColumn> {
    use zerocopy::IntoBytes;
    let mut file = std::fs::File::open(path)?;
    let len = file.metadata()?.len();
    let mut header = [0u8; 25];
    if len < header.len() as u64 {
        return Err(StoreError::Corrupt("short cvec header".into()));
    }
    file.read_exact(&mut header)?;
    if &header[..5] != b"RULV2"
        || u64::from_le_bytes(header[5..13].try_into().unwrap()) != rows as u64
        || u32::from_le_bytes(header[13..17].try_into().unwrap()) != dim
        || dim == 0
    {
        return Err(StoreError::Corrupt(
            "invalid cvec header or manifest mismatch".into(),
        ));
    }
    let comp_len = u64::from_le_bytes(header[17..25].try_into().unwrap());
    if comp_len != len - header.len() as u64 {
        return Err(StoreError::Corrupt(
            "cvec compressed length mismatch".into(),
        ));
    }
    let count = rows
        .checked_mul(dim as usize)
        .ok_or_else(|| StoreError::Corrupt("cvec element count overflow".into()))?;
    let raw_len = count
        .checked_mul(4)
        .ok_or_else(|| StoreError::Corrupt("cvec byte length overflow".into()))?;
    let comp_len_usize = usize::try_from(comp_len)
        .map_err(|_| StoreError::Corrupt("cvec compressed length overflow".into()))?;
    let mut comp = Vec::<u8>::new();
    comp.try_reserve_exact(comp_len_usize)
        .map_err(std::io::Error::other)?;
    comp.resize(comp_len_usize, 0);
    file.read_exact(&mut comp)?;
    // Decompress directly into the final f32 buffer to avoid allocating a
    // second multi-MB byte buffer and copying every f32 element-by-element.
    let mut data = Vec::<f32>::new();
    data.try_reserve_exact(count)
        .map_err(std::io::Error::other)?;
    data.resize(count, 0.0);
    let written = rulite_columns::codec::lz4_decompress_into(&comp, data.as_mut_bytes())
        .ok_or_else(|| StoreError::Corrupt("cvec lz4 decompression failed".into()))?;
    if written != raw_len {
        return Err(StoreError::Corrupt(
            "cvec lz4 decompressed length mismatch".into(),
        ));
    }
    let mut h = Fnv::new();
    h.write(&(dim as u64).to_le_bytes());
    #[cfg(target_endian = "little")]
    h.write(data.as_bytes());
    #[cfg(target_endian = "big")]
    for value in &mut data {
        *value = f32::from_le_bytes(value.to_ne_bytes());
        h.write(&value.to_bits().to_le_bytes());
    }
    if let Some(expected) = expected_checksum {
        if h.0 != expected {
            return Err(StoreError::Corrupt("vec checksum mismatch".into()));
        }
    }
    VectorColumn::from_flat(dim as usize, data)
        .map_err(|e| StoreError::Corrupt(format!("cvec data: {e}")))
}

fn read_vec(
    path: &Path,
    rows: usize,
    dim: u32,
    expected_checksum: Option<u64>,
) -> Result<VectorColumn> {
    use zerocopy::IntoBytes;
    let mut file = std::fs::File::open(path)?;
    let len = file.metadata()?.len();
    let mut header = [0; 17];
    if len < header.len() as u64 {
        return Err(StoreError::Corrupt("short vec header".into()));
    }
    file.read_exact(&mut header)?;
    if &header[..5] != b"RULV1"
        || u64::from_le_bytes(header[5..13].try_into().unwrap()) != rows as u64
        || u32::from_le_bytes(header[13..].try_into().unwrap()) != dim
        || dim == 0
    {
        return Err(StoreError::Corrupt(
            "invalid vec header or manifest mismatch".into(),
        ));
    }
    let count = rows
        .checked_mul(dim as usize)
        .ok_or_else(|| StoreError::Corrupt("vec element count overflow".into()))?;
    if (count as u64).checked_mul(4) != Some(len - header.len() as u64) {
        return Err(StoreError::Corrupt("vec file length mismatch".into()));
    }
    // Read directly into the final, initialized allocation in cache-hot
    // 64 KiB chunks so FNV-1a verification does not re-sweep multi-GB RAM.
    let mut data = Vec::<f32>::new();
    data.try_reserve_exact(count)
        .map_err(std::io::Error::other)?;
    data.resize(count, 0.);
    let mut h = Fnv::new();
    h.write(&(dim as u64).to_le_bytes());
    const CHUNK_BYTES: usize = 1024 * 1024;
    let raw = data.as_mut_bytes();
    let mut off = 0usize;
    while off < raw.len() {
        let end = (off + CHUNK_BYTES).min(raw.len());
        file.read_exact(&mut raw[off..end])?;
        #[cfg(target_endian = "little")]
        h.write(&raw[off..end]);
        off = end;
    }
    #[cfg(target_endian = "big")]
    for value in &mut data {
        *value = f32::from_le_bytes(value.to_ne_bytes());
        h.write(&value.to_bits().to_le_bytes());
    }
    if let Some(expected) = expected_checksum {
        if h.0 != expected {
            return Err(StoreError::Corrupt("vec checksum mismatch".into()));
        }
    }
    VectorColumn::from_flat(dim as usize, data)
        .map_err(|e| StoreError::Corrupt(format!("vec data: {e}")))
}

fn write_dict(writer: impl Write, d: &Dictionary) -> Result<()> {
    let n = u32::try_from(d.len())
        .map_err(|_| StoreError::Schema("dict entry count exceeds u32".into()))?;
    let mut bw = BufWriter::with_capacity(64 * 1024, writer);
    bw.write_all(&n.to_le_bytes())?;
    for s in d.values() {
        let len = u32::try_from(s.len())
            .map_err(|_| StoreError::Schema("dict string length exceeds u32".into()))?;
        bw.write_all(&len.to_le_bytes())?;
        bw.write_all(s.as_bytes())?;
    }
    bw.flush()?;
    Ok(())
}

#[cfg(test)]
fn dict_bytes(d: &Dictionary) -> Vec<u8> {
    let mut buf = Vec::new();
    write_dict(&mut buf, d).expect("in-memory dict write");
    buf
}

fn read_dict_from_reader(reader: impl Read, file_len: u64) -> Result<Dictionary> {
    if file_len < 4 {
        return Err(StoreError::Corrupt("dict too short".into()));
    }
    let mut br = BufReader::with_capacity(64 * 1024, reader);
    let mut nbuf = [0u8; 4];
    br.read_exact(&mut nbuf)?;
    let n = u32::from_le_bytes(nbuf) as usize;
    let mut remaining = file_len - 4;
    if (n as u64) > remaining / 4 {
        return Err(StoreError::Corrupt("dict truncated".into()));
    }
    let mut d = Dictionary::with_capacity(n);
    let mut buf = Vec::<u8>::new();
    let mut lbuf = [0u8; 4];
    for i in 0..n {
        if remaining < 4 {
            return Err(StoreError::Corrupt("dict truncated".into()));
        }
        br.read_exact(&mut lbuf)?;
        remaining -= 4;
        let len_u64 = u32::from_le_bytes(lbuf) as u64;
        if len_u64 > remaining {
            return Err(StoreError::Corrupt("dict string truncated".into()));
        }
        let len = usize::try_from(len_u64)
            .map_err(|_| StoreError::Corrupt("dict string length overflow".into()))?;
        if buf.len() < len {
            buf.try_reserve(len - buf.len())
                .map_err(std::io::Error::other)?;
        }
        buf.resize(len, 0);
        br.read_exact(&mut buf)?;
        remaining -= len_u64;
        let s =
            std::str::from_utf8(&buf).map_err(|_| StoreError::Corrupt("dict not utf8".into()))?;
        d.intern(s);
        if d.len() != i + 1 {
            return Err(StoreError::Corrupt(
                "duplicate entry or trailing dict bytes".into(),
            ));
        }
    }
    if remaining != 0 {
        return Err(StoreError::Corrupt(
            "duplicate entry or trailing dict bytes".into(),
        ));
    }
    let mut extra = [0u8; 1];
    if br.read(&mut extra)? != 0 {
        return Err(StoreError::Corrupt(
            "duplicate entry or trailing dict bytes".into(),
        ));
    }
    Ok(d)
}

fn read_dict_stream(path: &Path) -> Result<Dictionary> {
    let file = std::fs::File::open(path)?;
    let len = file.metadata()?.len();
    read_dict_from_reader(file, len)
}

#[cfg(test)]
fn read_dict(bytes: &[u8]) -> Result<Dictionary> {
    read_dict_from_reader(std::io::Cursor::new(bytes), bytes.len() as u64)
}

/// Read-only numeric frame inputs from one manifest epoch.
#[derive(Debug)]
pub struct NumericProjection {
    /// Epoch of the manifest used for every column.
    pub epoch: u64,
    /// Columns in frame arena order.
    pub inputs: Vec<Vec<f64>>,
    /// Encoded column bytes consumed, including headers, excluding MANIFEST.
    /// This counts file contents, not physical device I/O.
    pub column_bytes: u64,
}

fn read_values(dir: &Path, cm: &ColMeta) -> Result<(Vec<f64>, u64, Fnv)> {
    read_values_with_threads(dir, cm, 1)
}

fn read_values_with_threads(
    dir: &Path,
    cm: &ColMeta,
    tile_threads: usize,
) -> Result<(Vec<f64>, u64, Fnv)> {
    let path = dir.join(&cm.file);
    match cm.enc {
        0 => {
            use zerocopy::IntoBytes;
            let (mut file, n) =
                rulite_columns::open_raw_column(&path, Some(cm.rows)).map_err(|e| {
                    match e.kind() {
                        std::io::ErrorKind::InvalidData | std::io::ErrorKind::UnexpectedEof => {
                            StoreError::Corrupt(e.to_string())
                        }
                        _ => StoreError::Io(e),
                    }
                })?;
            let mut values = Vec::<f64>::new();
            values.try_reserve_exact(n).map_err(std::io::Error::other)?;
            values.resize(n, 0.);
            let mut h = Fnv::new();
            const CHUNK_BYTES: usize = 1024 * 1024;
            let raw = values.as_mut_bytes();
            let mut off = 0usize;
            while off < raw.len() {
                let end = (off + CHUNK_BYTES).min(raw.len());
                file.read_exact(&mut raw[off..end])?;
                #[cfg(target_endian = "little")]
                h.write(&raw[off..end]);
                off = end;
            }
            #[cfg(target_endian = "big")]
            for v in &mut values {
                *v = f64::from_le_bytes(v.to_ne_bytes());
                h.write(&v.to_bits().to_le_bytes());
            }
            let bytes = 8 + std::mem::size_of_val(values.as_slice()) as u64;
            Ok((values, bytes, h))
        }
        1 => {
            let file = std::fs::File::open(&path)?;
            let file_len = file.metadata()?.len();
            let (values, h) =
                read_ccol_from_reader_with_threads(file, file_len, Some(cm.rows), tile_threads)?;
            Ok((values, file_len, h))
        }
        _ => Err(StoreError::Corrupt("unknown column encoding".into())),
    }
}

impl Store {
    /// Fold one raw numeric column from a single manifest epoch, with at
    /// most 65,536 f64s (512 KiB) of input buffering. Returns (epoch, state).
    /// The fold may see unverified bytes. Keep all effects in the returned
    /// accumulator: a late read or checksum error discards the entire result.
    /// Compressed and non-numeric columns are rejected, never materialized.
    pub fn fold_raw_column<T>(
        dir: &Path,
        table: u64,
        column: usize,
        mut state: T,
        mut fold: impl FnMut(&mut T, &[f64]),
    ) -> Result<(u64, T)> {
        use std::io::Read;
        use zerocopy::IntoBytes;
        let manifest = parse_manifest(&std::fs::read_to_string(dir.join("MANIFEST"))?)?;
        let t = manifest
            .tables
            .iter()
            .find(|t| t.id == table)
            .ok_or(StoreError::NoSuchTable(table))?;
        if t.defs.len() != t.cols.len() {
            return Err(StoreError::Corrupt("column count mismatch".into()));
        }
        let cm = t
            .cols
            .get(column)
            .ok_or_else(|| StoreError::Schema(format!("unknown column {column}")))?;
        if cm.kind != t.defs[column].kind || cm.rows != t.rows {
            return Err(StoreError::Corrupt("inconsistent column metadata".into()));
        }
        if cm.kind != ColKind::F64 || cm.enc != 0 {
            return Err(StoreError::Schema(
                "fold requires a raw numeric column".into(),
            ));
        }
        let (mut file, mut left) =
            rulite_columns::open_raw_column(&dir.join(&cm.file), Some(cm.rows))?;
        let mut buffer = vec![0.0_f64; left.min(65536)];
        let mut h = Fnv::new();
        while left != 0 {
            let n = left.min(buffer.len());
            let values = &mut buffer[..n];
            file.read_exact(values.as_mut_bytes())?;
            h.write(values.as_bytes());
            #[cfg(target_endian = "big")]
            for v in values.iter_mut() {
                *v = f64::from_le_bytes(v.to_ne_bytes());
            }
            fold(&mut state, values);
            left -= n;
        }
        if h.0 != cm.checksum {
            return Err(StoreError::Corrupt(format!(
                "table {table} col {column}: checksum mismatch"
            )));
        }
        Ok((manifest.epoch, state))
    }

    /// Load only the f64 columns required by a numeric frame. Reads MANIFEST
    /// once from an existing store. Checksums cover selected files only.
    /// Use a full open to validate unrelated columns and maintained aggregates.
    pub fn read_numeric_projection(
        dir: &Path,
        table: u64,
        query: &rulite_frames::Query,
    ) -> Result<NumericProjection> {
        use rulite_frames::Query;
        if matches!(
            query,
            Query::TextEqAgg { .. }
                | Query::TextInAgg { .. }
                | Query::TextGroupBy { .. }
                | Query::TextPoint { .. }
        ) {
            return Err(StoreError::Schema(
                "numeric projection requires a numeric frame".into(),
            ));
        }
        let manifest = parse_manifest(&std::fs::read_to_string(dir.join("MANIFEST"))?)?;
        let t = manifest
            .tables
            .iter()
            .find(|t| t.id == table)
            .ok_or(StoreError::NoSuchTable(table))?;
        if t.defs.len() != t.cols.len() {
            return Err(StoreError::Corrupt("column count mismatch".into()));
        }
        let layout = rulite_frames::layout(query);
        let mut inputs = Vec::with_capacity(layout.len());
        let mut column_bytes = 0;
        for ci in layout {
            let cm = t
                .cols
                .get(ci)
                .ok_or_else(|| StoreError::Schema(format!("unknown column {ci}")))?;
            if cm.kind != t.defs[ci].kind || cm.rows != t.rows {
                return Err(StoreError::Corrupt(format!(
                    "table {table} col {ci}: inconsistent metadata"
                )));
            }
            if cm.kind != ColKind::F64 {
                return Err(StoreError::Schema(format!("column {ci} is not numeric")));
            }
            let (values, bytes, h) = read_values(dir, cm)?;
            if h.0 != cm.checksum {
                return Err(StoreError::Corrupt(format!(
                    "table {table} col {ci}: checksum mismatch"
                )));
            }
            inputs.push(values);
            column_bytes += bytes;
        }
        Ok(NumericProjection {
            epoch: manifest.epoch,
            inputs,
            column_bytes,
        })
    }

    /// Open (or create) a store directory. Verifies every file the
    /// manifest references (row count + checksum).
    pub fn open(dir: &Path) -> Result<Store> {
        Self::open_inner(dir, CompressionConfig::none())
    }

    /// Open an existing store directory read-only with memory-mapped raw
    /// `.col` and `.vec` columns (#111 Slices 2–3). Validates `MANIFEST`,
    /// column headers, and exact byte lengths in O(columns) without faulting
    /// payload pages into RSS; call [`MmapSnapshot::verify_checksums`] for
    /// full-file FNV-1a verification. On `wasm32`, falls back cleanly to
    /// materialized columns with bit-identical values.
    pub fn open_mmap(dir: &Path) -> Result<MmapSnapshot> {
        mmap::open_mmap_snapshot(dir)
    }

    /// Open with F1 compression enabled for subsequent commits.
    /// Reading is format-driven (per-column `enc` flag in the
    /// manifest), so compressed and raw stores both open through
    /// either constructor; this flag only steers the write path.
    pub fn open_compressed(dir: &Path) -> Result<Store> {
        Self::open_inner(dir, CompressionConfig::balanced())
    }

    /// Open with an explicit, validated [`CompressionConfig`] steering
    /// subsequent commits (`None` writes raw `.col`/`.vec`, enabled presets
    /// write `.ccol`/`.cvec` with the configured zstd profile).
    pub fn open_with_compression(dir: &Path, cfg: CompressionConfig) -> Result<Store> {
        cfg.validate()
            .map_err(|m| StoreError::Schema(format!("invalid compression config: {m}")))?;
        Self::open_inner(dir, cfg)
    }

    /// Returns the active [`CompressionConfig`] used on subsequent commits.
    pub fn compression_config(&self) -> &CompressionConfig {
        &self.compression
    }

    fn open_inner(dir: &Path, compression: CompressionConfig) -> Result<Store> {
        std::fs::create_dir_all(dir)?;
        let mpath = dir.join("MANIFEST");
        let text = if mpath.try_exists()? {
            Some(std::fs::read_to_string(mpath)?)
        } else {
            None
        };
        Self::from_manifest(dir, compression, text.as_deref())
    }

    /// Load immutable tables from the exact manifest bytes verified by a caller.
    /// Never create a store, reopen MANIFEST or expose a writer.
    pub fn read_snapshot(dir: &Path, manifest: &str) -> Result<(u64, Vec<Arc<TableData>>)> {
        let store = Self::from_manifest(dir, CompressionConfig::none(), Some(manifest))?;
        let state = store.state.read().unwrap();
        Ok((state.epoch, state.tables.values().cloned().collect()))
    }

    fn load_manifest_column(
        dir: &Path,
        table_id: u64,
        ci: usize,
        cm: &ColMeta,
        tile_threads: usize,
    ) -> Result<Column> {
        let (col, checksum) = match cm.kind {
            ColKind::Vector(dim) => {
                let vc = match cm.enc {
                    0 => read_vec(&dir.join(&cm.file), cm.rows, dim, Some(cm.checksum)),
                    1 => read_cvec(&dir.join(&cm.file), cm.rows, dim, Some(cm.checksum)),
                    _ => {
                        return Err(StoreError::Corrupt(
                            "vector column with unsupported enc".into(),
                        ));
                    }
                }
                .map_err(|e| match e {
                    StoreError::Corrupt(ref m) if m == "vec checksum mismatch" => {
                        StoreError::Corrupt(format!("table {table_id} col {ci}: checksum mismatch"))
                    }
                    other => other,
                })?;
                (Column::Vector(vc), cm.checksum)
            }
            _ => {
                let (vals, _, mut h) = read_values_with_threads(dir, cm, tile_threads)?;
                match cm.kind {
                    ColKind::F64 => (Column::F64(vals), h.0),
                    ColKind::Text => {
                        let df = cm
                            .dict_file
                            .as_ref()
                            .ok_or_else(|| StoreError::Corrupt("text col without dict".into()))?;
                        let dict = read_dict_stream(&dir.join(df))?;
                        if vals
                            .iter()
                            .any(|&v| v < 0. || v.fract() != 0. || v >= dict.len() as f64)
                        {
                            return Err(StoreError::Corrupt("invalid dictionary code".into()));
                        }
                        for s in dict.values() {
                            h.write(s.as_bytes());
                            h.write(&[0xff]);
                        }
                        (Column::Text(TextColumn { dict, codes: vals }), h.0)
                    }
                    ColKind::Vector(_) => unreachable!("vector handled above"),
                }
            }
        };
        if checksum != cm.checksum {
            return Err(StoreError::Corrupt(format!(
                "table {table_id} col {ci}: checksum mismatch"
            )));
        }
        Ok(col)
    }

    fn from_manifest(
        dir: &Path,
        compression: CompressionConfig,
        manifest: Option<&str>,
    ) -> Result<Store> {
        let (epoch, tables, metas, snapshot_ttl_ms, generated, table_ttls) = if let Some(text) =
            manifest
        {
            let m = parse_manifest(text)?;
            let metas: BTreeMap<u64, TableMeta> =
                m.tables.iter().map(|t| (t.id, t.clone())).collect();
            let mut tables = BTreeMap::new();
            let mut generated = BTreeMap::new();
            let mut table_ttls = BTreeMap::new();

            // Load and verify all columns across tables. On multi-core native
            // targets, decode columns concurrently via work-stealing so large
            // `.cvec` / `.dict` columns overlap with smaller `.ccol` files,
            // while preserving deterministic table/column order and error reporting.
            let mut col_jobs: Vec<(u64, usize, &ColMeta)> = Vec::new();
            for tm in &m.tables {
                for (ci, cm) in tm.cols.iter().enumerate() {
                    col_jobs.push((tm.id, ci, cm));
                }
            }
            let loaded_cols: Vec<Result<Column>> = {
                #[cfg(not(target_arch = "wasm32"))]
                {
                    let workers = std::thread::available_parallelism()
                        .map(|n| n.get())
                        .unwrap_or(1)
                        .clamp(1, 8)
                        .min(col_jobs.len());
                    if col_jobs.len() >= 4 && workers > 1 {
                        use std::sync::atomic::AtomicUsize;
                        let slots: Vec<Mutex<Option<Result<Column>>>> =
                            (0..col_jobs.len()).map(|_| Mutex::new(None)).collect();
                        let next = AtomicUsize::new(0);
                        std::thread::scope(|s| {
                            for _ in 0..workers {
                                let jobs = &col_jobs;
                                let slots_ref = &slots;
                                let next_ref = &next;
                                s.spawn(move || loop {
                                    let idx = next_ref.fetch_add(1, Ordering::Relaxed);
                                    if idx >= jobs.len() {
                                        break;
                                    }
                                    let (tid, ci, cm) = jobs[idx];
                                    let res = Self::load_manifest_column(dir, tid, ci, cm, 1);
                                    *slots_ref[idx].lock().unwrap() = Some(res);
                                });
                            }
                        });
                        slots
                            .into_iter()
                            .map(|slot| slot.into_inner().unwrap().expect("slot filled"))
                            .collect()
                    } else {
                        let tile_threads = if compression.is_enabled() {
                            compression.effective_decode_threads()
                        } else {
                            CompressionConfig::balanced().effective_decode_threads()
                        };
                        col_jobs
                            .iter()
                            .map(|&(tid, ci, cm)| {
                                Self::load_manifest_column(dir, tid, ci, cm, tile_threads)
                            })
                            .collect()
                    }
                }
                #[cfg(target_arch = "wasm32")]
                {
                    col_jobs
                        .iter()
                        .map(|&(tid, ci, cm)| Self::load_manifest_column(dir, tid, ci, cm, 1))
                        .collect()
                }
            };

            let mut col_iter = loaded_cols.into_iter();
            for tm in &m.tables {
                if !tm.generated.is_empty() {
                    generated.insert(tm.id, tm.generated.clone());
                }
                if let Some(ttl) = tm.ttl {
                    table_ttls.insert(tm.id, ttl);
                }
                let mut columns = Vec::with_capacity(tm.cols.len());
                for _ in 0..tm.cols.len() {
                    columns.push(col_iter.next().expect("column job count matches")?);
                }
                let mut aggs = Vec::new();
                for am in &tm.aggs {
                    let state = AggState::read_checked(&dir.join(&am.file), &am.spec, am.checksum)
                        .map_err(|e| match e {
                            StoreError::Corrupt(ref m) if m == "agg state: checksum mismatch" => {
                                StoreError::Corrupt(format!(
                                    "table {} agg {}: checksum mismatch",
                                    tm.id, am.name
                                ))
                            }
                            other => other,
                        })?;
                    aggs.push(MaintainedAgg {
                        name: am.name.clone(),
                        spec: am.spec,
                        state,
                    });
                }
                let td = TableData {
                    id: tm.id,
                    name: tm.name.clone(),
                    defs: tm.defs.clone(),
                    fks: tm.fks.clone(),
                    columns,
                    aggs,
                };
                if td.rows() != tm.rows {
                    return Err(StoreError::Corrupt(format!(
                        "table {} row count mismatch",
                        tm.id
                    )));
                }
                tables.insert(tm.id, Arc::new(td));
            }
            (
                m.epoch,
                tables,
                metas,
                m.snapshot_ttl_ms,
                generated,
                table_ttls,
            )
        } else {
            (
                0,
                BTreeMap::new(),
                BTreeMap::new(),
                None,
                BTreeMap::new(),
                BTreeMap::new(),
            )
        };
        let locks: HashMap<u64, Arc<Mutex<()>>> = tables
            .keys()
            .map(|&id| (id, Arc::new(Mutex::new(()))))
            .collect();
        let tables = Arc::new(tables);
        let mut history = BTreeMap::new();
        history.insert(epoch, tables.clone());
        let mut epoch_timestamps = BTreeMap::new();
        epoch_timestamps.insert(epoch, wall_clock_ms());
        Ok(Store {
            dir: dir.to_path_buf(),
            compression,
            clock_override_ms: AtomicU64::new(0),
            published_epoch: AtomicU64::new(epoch),
            changed: Condvar::new(),
            wait_lock: Mutex::new(()),
            state: RwLock::new(State {
                epoch,
                tables,
                history,
                epoch_timestamps,
                snapshot_ttl_ms,
                generated,
                table_ttls,
                metas,
            }),
            table_locks: RwLock::new(locks),
            ddl_lock: Mutex::new(()),
            commit_lock: Mutex::new(()),
        })
    }

    /// Current store clock in milliseconds (wall clock unless overridden via
    /// [`Store::set_clock_ms`]).
    pub fn now_ms(&self) -> u64 {
        let ov = self.clock_override_ms.load(Ordering::Acquire);
        if ov != 0 {
            ov
        } else {
            wall_clock_ms()
        }
    }

    /// Override the store clock with a deterministic millisecond timestamp
    /// (pass `None` to restore the real system wall clock; `Some(0)` is
    /// clamped to `1` so `0` remains the wall-clock sentinel).
    pub fn set_clock_ms(&self, now_ms: Option<u64>) {
        let v = match now_ms {
            Some(ms) => ms.max(1),
            None => 0,
        };
        self.clock_override_ms.store(v, Ordering::Release);
    }

    pub fn epoch(&self) -> u64 {
        self.state.read().unwrap().epoch
    }

    pub fn table_ids(&self) -> Vec<u64> {
        self.state.read().unwrap().tables.keys().copied().collect()
    }

    /// Consume this [`Store`] and unwrap its latest epoch's tables without
    /// cloning when no external [`Reader`] holds a snapshot reference.
    pub fn into_tables(self) -> BTreeMap<u64, TableData> {
        let mut state = self.state.into_inner().unwrap();
        state.history.clear();
        let map = Arc::try_unwrap(state.tables).unwrap_or_else(|a| (*a).clone());
        map.into_iter()
            .map(|(id, arc)| (id, Arc::try_unwrap(arc).unwrap_or_else(|a| (*a).clone())))
            .collect()
    }

    /// Pin the current epoch for reading.
    pub fn reader(&self) -> Reader {
        let st = self.state.read().unwrap();
        Reader {
            epoch: st.epoch,
            tables: st.tables.clone(),
        }
    }

    /// Create a reusable per-consumer cursor for polling published epochs.
    /// Use reader() when a snapshot must outlive the next refresh.
    pub fn cursor(&self) -> ReadCursor<'_> {
        ReadCursor {
            store: self,
            pinned: self.reader(),
        }
    }

    /// Pin a specific epoch (must be retained in session history, or
    /// be the on-disk epoch after open).
    pub fn reader_at(&self, epoch: u64) -> Option<Reader> {
        let st = self.state.read().unwrap();
        st.history.get(&epoch).map(|t| Reader {
            epoch,
            tables: t.clone(),
        })
    }

    fn lock_for(&self, id: u64) -> Arc<Mutex<()>> {
        let mut m = self.table_locks.write().unwrap();
        m.entry(id)
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    fn snapshot(&self, id: u64) -> Result<Arc<TableData>> {
        self.state
            .read()
            .unwrap()
            .tables
            .get(&id)
            .cloned()
            .ok_or(StoreError::NoSuchTable(id))
    }

    // -- DDL ------------------------------------------------------------
    pub fn create_table(
        &self,
        id: u64,
        name: &str,
        defs: Vec<ColumnDef>,
        fks: Vec<ForeignKey>,
    ) -> Result<u64> {
        self.create_table_inner(id, name, defs, fks, None)
    }

    /// Validate a new table and its initial rows before publishing either.
    /// A failed validation leaves the table ID free. A successful import
    /// publishes exactly one epoch through the normal durable commit path.
    pub fn create_table_with_batch(
        &self,
        id: u64,
        name: &str,
        defs: Vec<ColumnDef>,
        batch: Vec<ColumnBatch>,
    ) -> Result<u64> {
        self.create_table_inner(id, name, defs, vec![], Some(batch))
    }

    fn create_table_inner(
        &self,
        id: u64,
        name: &str,
        defs: Vec<ColumnDef>,
        fks: Vec<ForeignKey>,
        initial: Option<Vec<ColumnBatch>>,
    ) -> Result<u64> {
        let _ddl = self.ddl_lock.lock().unwrap();
        if !valid_name(name) || defs.iter().any(|d| !valid_name(&d.name)) {
            return Err(StoreError::Schema("names must be [A-Za-z0-9_-]+".into()));
        }
        if self.state.read().unwrap().tables.contains_key(&id) {
            return Err(StoreError::Schema(format!("table id {id} already exists")));
        }
        for fk in &fks {
            match defs.get(fk.column) {
                Some(d) if d.kind == ColKind::F64 => {}
                _ => return Err(StoreError::Schema("FK columns must be f64 columns".into())),
            }
        }
        let mut columns = Vec::with_capacity(defs.len());
        for d in &defs {
            columns.push(match d.kind {
                ColKind::F64 => Column::F64(Vec::new()),
                ColKind::Text => Column::Text(TextColumn::from_strs(&[])),
                ColKind::Vector(dim) => Column::Vector(
                    VectorColumn::new(dim as usize)
                        .map_err(|e| StoreError::Schema(e.to_string()))?,
                ),
            });
        }
        let td = TableData {
            id,
            name: name.to_string(),
            defs,
            fks,
            columns,
            aggs: Vec::new(),
        };
        let td = match initial {
            Some(batch) => build_append(&td, batch, &[])?,
            None => td,
        };
        self.commit(vec![td])
    }

    /// F-small (#13): register a generated column on `table`, defined as a pure
    /// frame expression over preceding sibling `f64` columns. Materialised
    /// immediately for existing rows and on every subsequent append/update by
    /// the writer (never computed at read time); persisted in MANIFEST v5.
    pub fn register_generated_column(
        &self,
        table: u64,
        name: &str,
        expr: GeneratedExpr,
    ) -> Result<u64> {
        let lock = self.lock_for(table);
        let _g = lock.lock().unwrap();
        let cur = self.snapshot(table)?;
        if !valid_name(name) {
            return Err(StoreError::Schema(
                "column names must be [A-Za-z0-9_-]+".into(),
            ));
        }
        if cur.defs.iter().any(|d| d.name == name) {
            return Err(StoreError::Schema(format!(
                "column {name} already exists on table {table}"
            )));
        }
        let col_index = cur.defs.len();
        validate_generated_expr(&expr, &cur.defs, col_index)?;
        let values = eval_generated_range(&expr, &cur.columns, 0, cur.rows());
        let mut new = (*cur).clone();
        new.defs.push(ColumnDef {
            name: name.to_string(),
            kind: ColKind::F64,
        });
        new.columns.push(Column::F64(values));
        let mut gens = self.generated_columns(table);
        gens.push(GeneratedCol {
            col_index,
            name: name.to_string(),
            expr,
        });
        let mut gen_updates = BTreeMap::new();
        gen_updates.insert(table, gens);
        self.commit_locked_with_policy(vec![new], gen_updates, BTreeMap::new(), None)
    }

    /// F-small (#13): generated columns registered on `table` at the current epoch.
    pub fn generated_columns(&self, table: u64) -> Vec<GeneratedCol> {
        self.state
            .read()
            .unwrap()
            .generated
            .get(&table)
            .cloned()
            .unwrap_or_default()
    }

    /// F-small (#13): configure an optional TTL (in milliseconds) for `table`.
    /// When expired at a later commit, the commit path drops the table so it is
    /// unreachable by readers pinning that or any later epoch.
    pub fn set_table_ttl(&self, table: u64, ttl_ms: Option<u64>) -> Result<u64> {
        let lock = self.lock_for(table);
        let _g = lock.lock().unwrap();
        let _ = self.snapshot(table)?;
        let now = self.now_ms();
        let policy = ttl_ms.map(|ttl| TableTtl {
            ttl_ms: ttl,
            expires_at_ms: now.saturating_add(ttl),
        });
        let mut ttl_updates = BTreeMap::new();
        ttl_updates.insert(table, policy);
        self.commit_locked_with_policy(Vec::new(), BTreeMap::new(), ttl_updates, None)
    }

    /// F-small (#13): current TTL policy on `table`, if any.
    pub fn table_ttl(&self, table: u64) -> Option<TableTtl> {
        self.state.read().unwrap().table_ttls.get(&table).copied()
    }

    /// F-small (#13): configure an optional retention TTL (in milliseconds) for
    /// historical epoch snapshots held in memory for `reader_at(epoch)`.
    /// Expired snapshots are dropped by the commit path.
    pub fn set_snapshot_ttl(&self, ttl_ms: Option<u64>) -> Result<u64> {
        self.commit_locked_with_policy(Vec::new(), BTreeMap::new(), BTreeMap::new(), Some(ttl_ms))
    }

    /// F-small (#13): configured snapshot history retention TTL in milliseconds.
    pub fn snapshot_ttl(&self) -> Option<u64> {
        self.state.read().unwrap().snapshot_ttl_ms
    }

    /// F-small (#13): run commit-path TTL expiry now. Drops expired tables
    /// (publishing a new durable epoch when any table expires) and prunes
    /// expired history snapshots so `reader_at(expired_epoch)` returns `None`.
    pub fn purge_expired(&self) -> Result<u64> {
        let now = self.now_ms();
        let any_table_expired = {
            let st = self.state.read().unwrap();
            st.table_ttls.values().any(|ttl| ttl.expires_at_ms <= now)
        };
        if any_table_expired {
            return self.commit_locked_with_policy(
                Vec::new(),
                BTreeMap::new(),
                BTreeMap::new(),
                None,
            );
        }
        let mut st = self.state.write().unwrap();
        let cur_epoch = st.epoch;
        if let Some(ttl_ms) = st.snapshot_ttl_ms {
            prune_expired_history(&mut st, cur_epoch, now, ttl_ms);
        }
        Ok(cur_epoch)
    }

    /// F3: register a maintained aggregate on a table. The initial
    /// state is built from scratch over the table's current snapshot
    /// and committed in its own epoch; the registration is persisted
    /// in the manifest, so it survives reopen. From then on appends
    /// maintain the state incrementally (see the module docs).
    pub fn register_aggregate(&self, table: u64, name: &str, spec: AggSpec) -> Result<u64> {
        let lock = self.lock_for(table);
        let _g = lock.lock().unwrap();
        let cur = self.snapshot(table)?;
        if !valid_name(name) {
            return Err(StoreError::Schema(
                "aggregate names must be [A-Za-z0-9_-]+".into(),
            ));
        }
        if cur.aggs.iter().any(|a| a.name == name) {
            return Err(StoreError::Schema(format!(
                "aggregate {name} already registered on table {table}"
            )));
        }
        let need_f64 = |ci: usize, what: &str| -> Result<()> {
            match cur.defs.get(ci) {
                Some(d) if d.kind == ColKind::F64 => Ok(()),
                Some(_) => Err(StoreError::Schema(format!(
                    "{what} column {ci} must be f64"
                ))),
                None => Err(StoreError::Schema(format!(
                    "{what} column {ci} out of range"
                ))),
            }
        };
        let need_col = |ci: usize, what: &str| -> Result<()> {
            match cur.defs.get(ci) {
                Some(d) if !matches!(d.kind, ColKind::Vector(_)) => Ok(()),
                Some(_) => Err(StoreError::Schema(format!(
                    "{what} column {ci} is a vector column (no f64 view)"
                ))),
                None => Err(StoreError::Schema(format!(
                    "{what} column {ci} out of range"
                ))),
            }
        };
        match spec {
            AggSpec::CountSum { value_col } => need_f64(value_col, "value")?,
            AggSpec::GroupBy { key_col, value_col } => {
                need_col(key_col, "key")?;
                need_f64(value_col, "value")?;
            }
            AggSpec::ApproxDistinct { col } => need_col(col, "distinct")?,
        }
        let mut new = (*cur).clone();
        new.aggs.push(MaintainedAgg {
            name: name.to_string(),
            spec,
            state: compute_agg_state(&spec, &cur.columns),
        });
        self.commit_locked(vec![new])
    }

    /// F3: the maintained aggregates registered on a table at the
    /// current epoch (empty if none / no such table).
    pub fn maintained_aggs(&self, table: u64) -> Vec<MaintainedAgg> {
        self.state
            .read()
            .unwrap()
            .tables
            .get(&table)
            .map(|t| t.aggs.clone())
            .unwrap_or_default()
    }

    // -- Write path -------------------------------------------------------
    /// Append a row batch to one table (the C of CRUD).
    /// When the table has registered F-small generated columns, callers pass
    /// only the base (non-generated) columns and the writer materialises all
    /// generated columns before commit.
    pub fn append(&self, table: u64, batch: Vec<ColumnBatch>) -> Result<u64> {
        let lock = self.lock_for(table);
        let _g = lock.lock().unwrap();
        let cur = self.snapshot(table)?;
        let gens = self.generated_columns(table);
        let new = build_append(&cur, batch, &gens)?;
        self.commit_locked(vec![new])
    }

    /// Append to several tables as ONE commit: locks in increasing
    /// table-id order, one epoch published after all swaps.
    pub fn append_multi(&self, parts: Vec<(u64, Vec<ColumnBatch>)>) -> Result<u64> {
        let mut ids: Vec<u64> = parts.iter().map(|p| p.0).collect();
        ids.sort_unstable();
        ids.dedup();
        let locks: Vec<Arc<Mutex<()>>> = ids.iter().map(|&i| self.lock_for(i)).collect();
        let _guards: Vec<_> = locks.iter().map(|l| l.lock().unwrap()).collect();
        let mut news = Vec::new();
        for (id, batch) in parts {
            let gens = self.generated_columns(id);
            news.push(build_append(&*self.snapshot(id)?, batch, &gens)?);
        }
        self.commit_locked(news)
    }

    /// UPDATE: set `assignments` (f64 columns, by column index) on rows
    /// matching all predicates; snapshot-rebuild commit. Recomputes any
    /// registered F-small generated columns before commit.
    pub fn update(
        &self,
        table: u64,
        preds: Predicates,
        assignments: Vec<(usize, f64)>,
    ) -> Result<u64> {
        let lock = self.lock_for(table);
        let _g = lock.lock().unwrap();
        let cur = self.snapshot(table)?;
        check_pred_cols(&cur, &preds)?;
        let gens = self.generated_columns(table);
        let new = build_update(&cur, &preds, &assignments, &gens)?;
        self.commit_locked(vec![new])
    }

    /// DELETE: drop rows matching all predicates; snapshot-rebuild commit.
    pub fn delete(&self, table: u64, preds: Predicates) -> Result<u64> {
        let lock = self.lock_for(table);
        let _g = lock.lock().unwrap();
        let cur = self.snapshot(table)?;
        check_pred_cols(&cur, &preds)?;
        let new = build_filter(&cur, &preds, false)?;
        self.commit_locked(vec![new])
    }

    /// Generic multi-table commit of pre-built snapshots, honouring
    /// lock ordering. Used by tests for epoch-pinning scenarios.
    pub fn commit_tables(&self, news: Vec<TableData>) -> Result<u64> {
        let mut ids: Vec<u64> = news.iter().map(|t| t.id).collect();
        ids.sort_unstable();
        ids.dedup();
        let locks: Vec<Arc<Mutex<()>>> = ids.iter().map(|&i| self.lock_for(i)).collect();
        let _guards: Vec<_> = locks.iter().map(|l| l.lock().unwrap()).collect();
        self.commit_locked(news)
    }

    fn commit(&self, news: Vec<TableData>) -> Result<u64> {
        // DDL / internal path: still take the per-table locks in order.
        let mut ids: Vec<u64> = news.iter().map(|t| t.id).collect();
        ids.sort_unstable();
        ids.dedup();
        let locks: Vec<Arc<Mutex<()>>> = ids.iter().map(|&i| self.lock_for(i)).collect();
        let _guards: Vec<_> = locks.iter().map(|l| l.lock().unwrap()).collect();
        self.commit_locked(news)
    }

    /// Atomically replace ALL tables in `dir` with `news` without loading the
    /// prior generation's column payloads (reads only `MANIFEST` to advance the
    /// epoch and identify superseded files). Uses the exact same crash-safe
    /// temp → fsync → rename → dir-fsync → MANIFEST-publish protocol, and
    /// best-effort unlinks superseded files strictly AFTER the new `MANIFEST`
    /// is durably published and synced so repeated refreshes keep O(1) disk.
    pub fn replace_all_compressed(dir: &Path, news: Vec<TableData>) -> Result<u64> {
        Self::replace_all_inner(dir, &CompressionConfig::balanced(), true, news)
    }

    /// Atomically replace ALL tables in `dir` with `news` using an explicit,
    /// validated [`CompressionConfig`].
    pub fn replace_all_with_compression(
        dir: &Path,
        cfg: CompressionConfig,
        news: Vec<TableData>,
    ) -> Result<u64> {
        cfg.validate()
            .map_err(|m| StoreError::Schema(format!("invalid compression config: {m}")))?;
        Self::replace_all_inner(dir, &cfg, true, news)
    }

    /// Derived-cache variant of [`Store::replace_all_compressed`] that keeps
    /// atomic `temp → rename` publication, full FNV-1a column checksums, and
    /// O(1) old-epoch garbage collection while omitting per-file `sync_all()`
    /// barriers. Intended ONLY for deterministically rebuildable caches where
    /// power-loss recovery is fail-closed checksum validation + rebuild;
    /// primary durable tables MUST use [`Store::commit_tables`] or
    /// [`Store::replace_all_compressed`].
    pub fn replace_all_cache_compressed(dir: &Path, news: Vec<TableData>) -> Result<u64> {
        Self::replace_all_inner(dir, &CompressionConfig::balanced(), false, news)
    }

    fn replace_all_inner(
        dir: &Path,
        compression: &CompressionConfig,
        durable_sync: bool,
        news: Vec<TableData>,
    ) -> Result<u64> {
        std::fs::create_dir_all(dir)?;
        let mpath = dir.join("MANIFEST");
        let (cur_epoch, prev_files): (u64, Vec<String>) = if mpath.try_exists()? {
            match std::fs::read_to_string(&mpath)
                .ok()
                .and_then(|txt| parse_manifest(&txt).ok())
            {
                Some(prev_m) => {
                    let mut files = Vec::new();
                    for tm in &prev_m.tables {
                        for cm in &tm.cols {
                            files.push(cm.file.clone());
                            if let Some(df) = &cm.dict_file {
                                files.push(df.clone());
                            }
                        }
                        for am in &tm.aggs {
                            files.push(am.file.clone());
                        }
                    }
                    (prev_m.epoch, files)
                }
                None => (0, Vec::new()),
            }
        } else {
            (0, Vec::new())
        };

        let news: Vec<Arc<TableData>> = news.into_iter().map(Arc::new).collect();
        let mut post: BTreeMap<u64, Arc<TableData>> = BTreeMap::new();
        for t in &news {
            post.insert(t.id, Arc::clone(t));
        }
        check_fks(&post)?;

        let new_epoch = cur_epoch + 1;
        let metas = Self::write_commit_tables(
            dir,
            compression,
            durable_sync,
            new_epoch,
            &news,
            &BTreeMap::new(),
            &BTreeMap::new(),
        )?;
        if durable_sync {
            fsync_dir(dir)?;
        }

        let mut all_map: BTreeMap<u64, TableMeta> = BTreeMap::new();
        for (id, m) in metas {
            all_map.insert(id, m);
        }
        let mut live_files: HashSet<String> = HashSet::new();
        for tm in all_map.values() {
            for cm in &tm.cols {
                live_files.insert(cm.file.clone());
                if let Some(df) = &cm.dict_file {
                    live_files.insert(df.clone());
                }
            }
            for am in &tm.aggs {
                live_files.insert(am.file.clone());
            }
        }
        let manifest = Manifest {
            epoch: new_epoch,
            snapshot_ttl_ms: None,
            tables: all_map.into_values().collect(),
        };
        let mtmp = dir.join(format!("MANIFEST.tmp-{}-{}", std::process::id(), new_epoch));
        let rendered = render_manifest(&manifest);
        if durable_sync {
            write_fsynced(&mtmp, rendered.as_bytes())?;
        } else {
            std::fs::write(&mtmp, rendered.as_bytes())?;
        }
        std::fs::rename(&mtmp, &mpath)?;
        if durable_sync {
            fsync_dir(dir)?;
        }

        // Best-effort garbage collection of files superseded by the new
        // published MANIFEST so derived caches stay O(1) on disk.
        for old in prev_files {
            if !live_files.contains(&old) {
                let _ = std::fs::remove_file(dir.join(old));
            }
        }
        Ok(new_epoch)
    }

    fn write_commit_column(
        dir: &Path,
        compression: &CompressionConfig,
        durable_sync: bool,
        table_id: u64,
        ci: usize,
        new_epoch: u64,
        col: &Column,
    ) -> Result<ColMeta> {
        let compress = compression.is_enabled();
        let (ext, enc) = match col {
            Column::Vector(_) if compress => ("cvec", 1),
            Column::Vector(_) => ("vec", 0),
            _ if compress => ("ccol", 1),
            _ => ("col", 0),
        };
        let fname = format!("t{table_id}_c{ci}_e{new_epoch}.{ext}");
        let tmp = dir.join(format!("{fname}.tmp-{}-{}", std::process::id(), new_epoch));
        let checksum = {
            let mut f = std::fs::File::create(&tmp)?;
            let csum = match col {
                Column::Vector(vc) if compress => write_cvec(&mut f, vc)?,
                Column::Vector(vc) => write_vec(&mut f, vc)?,
                _ if compress => {
                    let csum = write_ccol_with_config(&mut f, col.as_f64(), compression)?;
                    if let Column::Text(tc) = col {
                        let mut h = Fnv(csum);
                        for s in tc.dict.values() {
                            h.write(s.as_bytes());
                            h.write(&[0xff]);
                        }
                        h.0
                    } else {
                        csum
                    }
                }
                _ => {
                    let csum = write_raw_and_checksum(&mut f, col.as_f64())?;
                    if let Column::Text(tc) = col {
                        let mut h = Fnv(csum);
                        for s in tc.dict.values() {
                            h.write(s.as_bytes());
                            h.write(&[0xff]);
                        }
                        h.0
                    } else {
                        csum
                    }
                }
            };
            if durable_sync {
                f.sync_all()?;
            }
            csum
        };
        std::fs::rename(&tmp, dir.join(&fname))?;
        let dict_file = match col {
            Column::Text(tc) => {
                let df = format!("t{table_id}_c{ci}_e{new_epoch}.dict");
                let dtmp = dir.join(format!("{df}.tmp-{}-{}", std::process::id(), new_epoch));
                let mut df_file = std::fs::File::create(&dtmp)?;
                write_dict(&mut df_file, &tc.dict)?;
                if durable_sync {
                    df_file.sync_all()?;
                }
                drop(df_file);
                std::fs::rename(&dtmp, dir.join(&df))?;
                Some(df)
            }
            _ => None,
        };
        Ok(ColMeta {
            kind: col.kind(),
            file: fname,
            dict_file,
            rows: col.len(),
            checksum,
            enc,
        })
    }

    fn write_commit_tables(
        dir: &Path,
        compression: &CompressionConfig,
        durable_sync: bool,
        new_epoch: u64,
        news: &[Arc<TableData>],
        next_generated: &BTreeMap<u64, Vec<GeneratedCol>>,
        next_ttls: &BTreeMap<u64, TableTtl>,
    ) -> Result<HashMap<u64, TableMeta>> {
        let mut col_jobs: Vec<(u64, usize, &Column)> = Vec::new();
        for t in news {
            for (ci, col) in t.columns.iter().enumerate() {
                col_jobs.push((t.id, ci, col));
            }
        }
        let written_cols: Vec<Result<ColMeta>> = {
            #[cfg(not(target_arch = "wasm32"))]
            {
                let workers = std::thread::available_parallelism()
                    .map(|n| n.get())
                    .unwrap_or(1)
                    .clamp(1, 8)
                    .min(col_jobs.len());
                if col_jobs.len() >= 4 && workers > 1 {
                    use std::sync::atomic::AtomicUsize;
                    let slots: Vec<Mutex<Option<Result<ColMeta>>>> =
                        (0..col_jobs.len()).map(|_| Mutex::new(None)).collect();
                    let next = AtomicUsize::new(0);
                    std::thread::scope(|s| {
                        for _ in 0..workers {
                            let jobs = &col_jobs;
                            let slots_ref = &slots;
                            let next_ref = &next;
                            s.spawn(move || loop {
                                let idx = next_ref.fetch_add(1, Ordering::Relaxed);
                                if idx >= jobs.len() {
                                    break;
                                }
                                let (tid, ci, col) = jobs[idx];
                                let res = Self::write_commit_column(
                                    dir,
                                    compression,
                                    durable_sync,
                                    tid,
                                    ci,
                                    new_epoch,
                                    col,
                                );
                                *slots_ref[idx].lock().unwrap() = Some(res);
                            });
                        }
                    });
                    slots
                        .into_iter()
                        .map(|slot| slot.into_inner().unwrap().expect("col write slot filled"))
                        .collect()
                } else {
                    col_jobs
                        .iter()
                        .map(|&(tid, ci, col)| {
                            Self::write_commit_column(
                                dir,
                                compression,
                                durable_sync,
                                tid,
                                ci,
                                new_epoch,
                                col,
                            )
                        })
                        .collect()
                }
            }
            #[cfg(target_arch = "wasm32")]
            {
                col_jobs
                    .iter()
                    .map(|&(tid, ci, col)| {
                        Self::write_commit_column(
                            dir,
                            compression,
                            durable_sync,
                            tid,
                            ci,
                            new_epoch,
                            col,
                        )
                    })
                    .collect()
            }
        };

        let mut col_iter = written_cols.into_iter();
        let mut metas: HashMap<u64, TableMeta> = HashMap::new();
        for t in news {
            let mut cols = Vec::with_capacity(t.columns.len());
            for _ in 0..t.columns.len() {
                cols.push(col_iter.next().expect("column job count matches")?);
            }
            // F3: write each maintained-aggregate state file with
            // the same temp→fsync→rename ordering, BEFORE the
            // manifest publish below — so the published epoch's
            // manifest references data and aggregate state that are
            // both already durable, and no published epoch can pair
            // new data with a stale aggregate (or vice versa).
            let mut agg_metas = Vec::new();
            for (ai, agg) in t.aggs.iter().enumerate() {
                let fname = format!("t{}_a{}_e{}.agg", t.id, ai, new_epoch);
                let tmp = dir.join(format!("{fname}.tmp-{}-{}", std::process::id(), new_epoch));
                let mut af = std::fs::File::create(&tmp)?;
                let checksum = agg.state.write_to(&mut af)?;
                if durable_sync {
                    af.sync_all()?;
                }
                drop(af);
                std::fs::rename(&tmp, dir.join(&fname))?;
                agg_metas.push(AggMeta {
                    name: agg.name.clone(),
                    spec: agg.spec,
                    file: fname,
                    checksum,
                });
            }
            metas.insert(
                t.id,
                TableMeta {
                    id: t.id,
                    name: t.name.clone(),
                    rows: t.rows(),
                    defs: t.defs.clone(),
                    fks: t.fks.clone(),
                    cols,
                    aggs: agg_metas,
                    generated: next_generated.get(&t.id).cloned().unwrap_or_default(),
                    ttl: next_ttls.get(&t.id).copied(),
                },
            );
        }
        Ok(metas)
    }

    /// Publish phase. Caller holds the relevant table locks.
    /// FK checks run against the post-commit state before anything is
    /// written; the epoch is published only after all file writes,
    /// the manifest rename, and all in-RAM swaps are done.
    fn commit_locked(&self, news: Vec<TableData>) -> Result<u64> {
        self.commit_locked_with_policy(news, BTreeMap::new(), BTreeMap::new(), None)
    }

    fn commit_locked_with_policy(
        &self,
        news: Vec<TableData>,
        gen_updates: BTreeMap<u64, Vec<GeneratedCol>>,
        ttl_updates: BTreeMap<u64, Option<TableTtl>>,
        snapshot_ttl_update: Option<Option<u64>>,
    ) -> Result<u64> {
        let _commit = self.commit_lock.lock().unwrap();
        let now = self.now_ms();
        // The FK check and publication share the same immutable tables.
        // Cloning TableData here would duplicate every column until commit.
        let news: Vec<_> = news.into_iter().map(Arc::new).collect();
        let written_ids: HashSet<u64> = news.iter().map(|t| t.id).collect();
        let (mut post, mut next_generated, mut next_ttls, next_snap_ttl, cur_epoch, mut all_map) = {
            let st = self.state.read().unwrap();
            (
                st.tables.as_ref().clone(),
                st.generated.clone(),
                st.table_ttls.clone(),
                snapshot_ttl_update.unwrap_or(st.snapshot_ttl_ms),
                st.epoch,
                st.metas.clone(),
            )
        };
        for (tid, gens) in gen_updates {
            if gens.is_empty() {
                next_generated.remove(&tid);
            } else {
                next_generated.insert(tid, gens);
            }
        }
        for (tid, policy) in ttl_updates {
            match policy {
                Some(t) => {
                    next_ttls.insert(tid, t);
                }
                None => {
                    next_ttls.remove(&tid);
                }
            }
        }
        for t in &news {
            post.insert(t.id, Arc::clone(t));
            // Refresh TTL on active non-expired writes to the table.
            if let Some(ttl) = next_ttls.get_mut(&t.id) {
                if ttl.expires_at_ms > now {
                    ttl.expires_at_ms = now.saturating_add(ttl.ttl_ms);
                }
            }
        }
        // F-small (#13): drop expired tables at the commit path so any reader
        // pinning the new (or later) epoch cannot observe expired snapshots.
        let expired_tables: Vec<u64> = next_ttls
            .iter()
            .filter(|(tid, ttl)| ttl.expires_at_ms <= now && !written_ids.contains(tid))
            .map(|(&tid, _)| tid)
            .collect();
        for tid in &expired_tables {
            post.remove(tid);
            all_map.remove(tid);
            next_generated.remove(tid);
            next_ttls.remove(tid);
        }
        check_fks(&post)?;
        let new_epoch = cur_epoch + 1;
        // Steps 2–3: write + fsync new column files (in parallel on native), fsync dir.
        let metas = Self::write_commit_tables(
            &self.dir,
            &self.compression,
            true,
            new_epoch,
            &news,
            &next_generated,
            &next_ttls,
        )?;
        fsync_dir(&self.dir)?;
        #[cfg(all(test, unix))]
        crash_gate::checkpoint(&self.dir, "columns");
        // Steps 4–5: manifest tmp + fsync, atomic rename, dir fsync.
        for (id, m) in &metas {
            all_map.insert(*id, m.clone());
        }
        for (id, m) in all_map.iter_mut() {
            m.generated = next_generated.get(id).cloned().unwrap_or_default();
            m.ttl = next_ttls.get(id).copied();
        }
        let all: Vec<TableMeta> = all_map.values().cloned().collect();
        let manifest = Manifest {
            epoch: new_epoch,
            snapshot_ttl_ms: next_snap_ttl,
            tables: all,
        };
        let mtmp = self
            .dir
            .join(format!("MANIFEST.tmp-{}-{}", std::process::id(), new_epoch));
        write_fsynced(&mtmp, render_manifest(&manifest).as_bytes())?;
        #[cfg(all(test, unix))]
        crash_gate::checkpoint(&self.dir, "staged");
        std::fs::rename(&mtmp, self.dir.join("MANIFEST"))?;
        #[cfg(all(test, unix))]
        crash_gate::checkpoint(&self.dir, "renamed");
        fsync_dir(&self.dir)?;
        #[cfg(all(test, unix))]
        crash_gate::checkpoint(&self.dir, "synced");
        // Publish: swap all tables, then bump epoch + record history + prune expired history.
        let mut st = self.state.write().unwrap();
        st.tables = Arc::new(post);
        st.epoch = new_epoch;
        st.metas = all_map;
        st.generated = next_generated;
        st.table_ttls = next_ttls;
        st.snapshot_ttl_ms = next_snap_ttl;
        let snap = st.tables.clone();
        st.history.insert(new_epoch, snap);
        st.epoch_timestamps.insert(new_epoch, now);
        if let Some(ttl_ms) = st.snapshot_ttl_ms {
            prune_expired_history(&mut st, new_epoch, now, ttl_ms);
        }
        // Serialize the predicate transition with entering a wait. A waiter
        // always releases wait_lock before it tries to take the state lock.
        {
            let _guard = self.wait_lock.lock().unwrap();
            self.published_epoch.store(new_epoch, Ordering::Release);
        }
        drop(st);
        self.changed.notify_all();
        Ok(new_epoch)
    }
}

/// UPDATE/DELETE predicates read the f64 view of their columns;
/// a predicate over a vector column is a schema error, not a panic.
fn check_pred_cols(t: &TableData, preds: &Predicates) -> Result<()> {
    for &(ci, _, _) in preds {
        match t.defs.get(ci) {
            Some(d) if matches!(d.kind, ColKind::Vector(_)) => {
                return Err(StoreError::Schema(format!(
                    "predicate over vector column {ci} is unsupported (F2)"
                )));
            }
            Some(_) => {}
            None => {
                return Err(StoreError::Schema(format!(
                    "predicate column {ci} out of range"
                )))
            }
        }
    }
    Ok(())
}

fn check_fks(post: &BTreeMap<u64, Arc<TableData>>) -> Result<()> {
    for t in post.values() {
        for fk in &t.fks {
            let ref_t = post.get(&fk.ref_table).ok_or_else(|| {
                StoreError::FkViolation(format!(
                    "table {} references missing table {}",
                    t.id, fk.ref_table
                ))
            })?;
            let src_def = t.defs.get(fk.column).ok_or_else(|| {
                StoreError::Schema(format!(
                    "FK column {} out of range on table {}",
                    fk.column, t.id
                ))
            })?;
            if src_def.kind != ColKind::F64 {
                return Err(StoreError::Schema(format!(
                    "FK column {} on table {} must be an f64 column",
                    fk.column, t.id
                )));
            }
            let ref_def = ref_t.defs.get(fk.ref_column).ok_or_else(|| {
                StoreError::Schema(format!(
                    "FK ref_column {} out of range on table {}",
                    fk.ref_column, fk.ref_table
                ))
            })?;
            if ref_def.kind != ColKind::F64 {
                return Err(StoreError::Schema(format!(
                    "FK ref_column {} on table {} must be an f64 column",
                    fk.ref_column, fk.ref_table
                )));
            }
            let ref_vals: HashSet<u64> = ref_t.columns[fk.ref_column]
                .as_f64()
                .iter()
                .map(|v| v.to_bits())
                .collect();
            for v in t.columns[fk.column].as_f64() {
                if !ref_vals.contains(&v.to_bits()) {
                    return Err(StoreError::FkViolation(format!(
                        "table {} col {} value {v} not in table {} col {}",
                        t.id, fk.column, fk.ref_table, fk.ref_column
                    )));
                }
            }
        }
    }
    Ok(())
}

fn wall_clock_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(1)
        .max(1)
}

fn prune_expired_history(st: &mut State, latest_epoch: u64, now_ms: u64, ttl_ms: u64) {
    let expired: Vec<u64> = st
        .epoch_timestamps
        .iter()
        .filter(|(&ep, &ts)| ep < latest_epoch && now_ms.saturating_sub(ts) >= ttl_ms)
        .map(|(&ep, _)| ep)
        .collect();
    for ep in expired {
        st.history.remove(&ep);
        st.epoch_timestamps.remove(&ep);
    }
}

fn build_append(
    cur: &TableData,
    batch: Vec<ColumnBatch>,
    gen_cols: &[GeneratedCol],
) -> Result<TableData> {
    let base_count = cur
        .columns
        .len()
        .checked_sub(gen_cols.len())
        .ok_or_else(|| StoreError::Schema("generated column count exceeds table columns".into()))?;
    if batch.len() != base_count {
        return Err(StoreError::Schema("batch column count mismatch".into()));
    }
    let mut columns = Vec::with_capacity(cur.columns.len());
    let mut nrows: Option<usize> = None;
    for (col, b) in cur.columns.iter().take(base_count).zip(batch) {
        let blen = match (&col, &b) {
            (Column::Vector(vc), ColumnBatch::Vector(v)) => {
                if v.len() % vc.dim() != 0 {
                    return Err(StoreError::Schema(format!(
                        "vector batch length {} is not a multiple of the column dimension {}",
                        v.len(),
                        vc.dim()
                    )));
                }
                v.len() / vc.dim()
            }
            (_, ColumnBatch::F64(v)) => v.len(),
            (_, ColumnBatch::Text(v)) => v.len(),
            (_, ColumnBatch::Vector(_)) => {
                return Err(StoreError::Schema(
                    "vector batch for a non-vector column".into(),
                ));
            }
        };
        if let Some(n) = nrows {
            if n != blen {
                return Err(StoreError::Schema(
                    "batch columns have differing lengths".into(),
                ));
            }
        }
        nrows = Some(blen);
        columns.push(match (col, b) {
            (Column::F64(old), ColumnBatch::F64(v)) => {
                if old.is_empty() {
                    Column::F64(v)
                } else {
                    let total = old
                        .len()
                        .checked_add(v.len())
                        .ok_or_else(|| StoreError::Schema("column length overflow".into()))?;
                    let mut nv = Vec::<f64>::new();
                    nv.try_reserve_exact(total).map_err(std::io::Error::other)?;
                    nv.extend_from_slice(old);
                    nv.extend_from_slice(&v);
                    Column::F64(nv)
                }
            }
            (Column::Text(old), ColumnBatch::Text(vals)) => {
                let total = old
                    .codes
                    .len()
                    .checked_add(vals.len())
                    .ok_or_else(|| StoreError::Schema("text column length overflow".into()))?;
                let mut dict = old.dict.clone();
                let mut codes = Vec::<f64>::new();
                codes
                    .try_reserve_exact(total)
                    .map_err(std::io::Error::other)?;
                codes.extend_from_slice(&old.codes);
                for s in &vals {
                    let c = dict.intern(s);
                    codes.push(c as f64);
                }
                Column::Text(TextColumn { dict, codes })
            }
            (Column::Vector(old), ColumnBatch::Vector(v)) => {
                let data = if old.is_empty() {
                    v
                } else {
                    let total = old.as_slice().len().checked_add(v.len()).ok_or_else(|| {
                        StoreError::Schema("vector column length overflow".into())
                    })?;
                    let mut buf = Vec::<f32>::new();
                    buf.try_reserve_exact(total)
                        .map_err(std::io::Error::other)?;
                    buf.extend_from_slice(old.as_slice());
                    buf.extend_from_slice(&v);
                    buf
                };
                let nv = VectorColumn::from_flat(old.dim(), data)
                    .map_err(|e| StoreError::Schema(e.to_string()))?;
                Column::Vector(nv)
            }
            _ => {
                return Err(StoreError::Schema(
                    "batch kind does not match column kind".into(),
                ))
            }
        });
    }
    // F-small (#13): materialise registered generated columns for the appended
    // tail ONLY at write time (never at read time), before F3 agg maintenance.
    let new_total = cur
        .rows()
        .checked_add(nrows.unwrap_or(0))
        .ok_or_else(|| StoreError::Schema("row count overflow".into()))?;
    for g in gen_cols {
        if g.col_index != columns.len() {
            return Err(StoreError::Schema(format!(
                "generated column {} index {} out of order",
                g.name, g.col_index
            )));
        }
        let tail = eval_generated_range(&g.expr, &columns, cur.rows(), new_total);
        let old = cur.columns[g.col_index].as_f64();
        let mut nv = Vec::<f64>::new();
        nv.try_reserve_exact(new_total)
            .map_err(std::io::Error::other)?;
        nv.extend_from_slice(old);
        nv.extend_from_slice(&tail);
        columns.push(Column::F64(nv));
    }
    // F3 incremental maintenance: fold ONLY the appended tail
    // (rows cur.rows()..) of the new columns into each registered
    // state. Per-row accumulation in row order keeps maintained
    // sums bit-identical to a from-scratch single pass.
    let mut aggs = cur.aggs.clone();
    for agg in &mut aggs {
        agg.state.apply_appended(&agg.spec, &columns, cur.rows());
    }
    Ok(TableData {
        id: cur.id,
        name: cur.name.clone(),
        defs: cur.defs.clone(),
        fks: cur.fks.clone(),
        columns,
        aggs,
    })
}

fn build_update(
    cur: &TableData,
    preds: &Predicates,
    assignments: &[(usize, f64)],
    gen_cols: &[GeneratedCol],
) -> Result<TableData> {
    for &(ci, _) in assignments {
        if gen_cols.iter().any(|g| g.col_index == ci) {
            return Err(StoreError::Schema(format!(
                "cannot UPDATE generated column {ci}"
            )));
        }
        if ci >= cur.columns.len() || cur.columns[ci].kind() != ColKind::F64 {
            return Err(StoreError::Schema(
                "UPDATE assignments support f64 columns only".into(),
            ));
        }
    }
    let mut columns = cur.columns.clone();
    for row in 0..cur.rows() {
        if row_matches(&cur.columns, preds, row) {
            for &(ci, v) in assignments {
                if let Column::F64(c) = &mut columns[ci] {
                    c[row] = v;
                }
            }
        }
    }
    // F-small (#13): recompute generated columns in registration order after
    // base-column updates so readers always see consistent materialised values.
    let nrows = cur.rows();
    for g in gen_cols {
        let vals = eval_generated_range(&g.expr, &columns, 0, nrows);
        columns[g.col_index] = Column::F64(vals);
    }
    let aggs = rebuild_aggs(cur, &columns);
    Ok(TableData {
        id: cur.id,
        name: cur.name.clone(),
        defs: cur.defs.clone(),
        fks: cur.fks.clone(),
        columns,
        aggs,
    })
}

/// F3 v1 behaviour, stated honestly: UPDATE/DELETE snapshot-rebuild
/// commits REBUILD every registered state from scratch over the
/// rebuilt snapshot (incremental maintenance applies to appends).
fn rebuild_aggs(cur: &TableData, columns: &[Column]) -> Vec<MaintainedAgg> {
    cur.aggs
        .iter()
        .map(|a| MaintainedAgg {
            name: a.name.clone(),
            spec: a.spec,
            state: compute_agg_state(&a.spec, columns),
        })
        .collect()
}

fn build_filter(cur: &TableData, preds: &Predicates, keep_matches: bool) -> Result<TableData> {
    let keep: Vec<usize> = (0..cur.rows())
        .filter(|&r| row_matches(&cur.columns, preds, r) == keep_matches)
        .collect();
    let columns: Vec<Column> = cur
        .columns
        .iter()
        .map(|c| match c {
            Column::F64(v) => Column::F64(keep.iter().map(|&i| v[i]).collect()),
            Column::Text(t) => Column::Text(TextColumn {
                dict: t.dict.clone(),
                codes: keep.iter().map(|&i| t.codes[i]).collect(),
            }),
            Column::Vector(v) => Column::Vector(v.select_rows(&keep)),
        })
        .collect();
    let aggs = rebuild_aggs(cur, &columns);
    Ok(TableData {
        id: cur.id,
        name: cur.name.clone(),
        defs: cur.defs.clone(),
        fks: cur.fks.clone(),
        columns,
        aggs,
    })
}

// ---------------------------------------------------------------------------
// Reader (pinned epoch)
// ---------------------------------------------------------------------------

/// A consumer-local snapshot. No shared lock or reference-count update on
/// an unchanged epoch. The borrowed reader stays pinned until the next poll.
pub struct ReadCursor<'a> {
    store: &'a Store,
    pinned: Reader,
}

impl ReadCursor<'_> {
    /// Wait for a newer publication without spinning. Returns false on
    /// timeout. The next current() pins the latest complete epoch and can
    /// coalesce multiple commits. This method never advances the pin.
    pub fn wait_for_change(&self, timeout: std::time::Duration) -> bool {
        let store = self.store;
        let unchanged = || store.published_epoch.load(Ordering::Acquire) == self.pinned.epoch;
        if !unchanged() {
            return true;
        }
        let guard = store.wait_lock.lock().unwrap();
        let (_guard, _) = store
            .changed
            .wait_timeout_while(guard, timeout, |_| unchanged())
            .unwrap();
        !unchanged()
    }

    /// Poll once. A concurrent commit may yield either complete epoch.
    pub fn current(&mut self) -> &Reader {
        if self.store.published_epoch.load(Ordering::Acquire) != self.pinned.epoch {
            self.pinned = self.store.reader();
        }
        &self.pinned
    }
}

#[derive(Clone)]
pub struct Reader {
    epoch: u64,
    tables: PublishedTables,
}
impl Reader {
    pub fn epoch(&self) -> u64 {
        self.epoch
    }
    /// Borrow table data for the lifetime of this pin without cloning its Arc.
    pub fn table_ref(&self, id: u64) -> Option<&TableData> {
        self.tables.get(&id).map(Arc::as_ref)
    }

    pub fn table(&self, id: u64) -> Option<Arc<TableData>> {
        self.tables.get(&id).cloned()
    }
    pub fn rows(&self, id: u64) -> Option<usize> {
        self.tables.get(&id).map(|t| t.rows())
    }
    /// F3: the maintained aggregate `name` on table `id` AT THIS
    /// READER'S PINNED EPOCH — the precomputed state, read in
    /// O(groups) (O(1) for COUNT/SUM / HLL), never a row scan.
    pub fn maintained_agg(&self, id: u64, name: &str) -> Option<&MaintainedAgg> {
        self.tables.get(&id)?.aggs.iter().find(|a| a.name == name)
    }
    /// F3: all maintained aggregates on a table at the pinned epoch.
    pub fn maintained_aggs(&self, id: u64) -> Option<&[MaintainedAgg]> {
        self.tables.get(&id).map(|t| t.aggs.as_slice())
    }
}

// ---------------------------------------------------------------------------
// Manifest render / parse
// ---------------------------------------------------------------------------

fn kind_token(k: ColKind) -> String {
    match k {
        ColKind::F64 => "f64".to_string(),
        ColKind::Text => "text".to_string(),
        ColKind::Vector(dim) => format!("vec{dim}"),
    }
}

fn parse_kind(tok: &str) -> Result<ColKind> {
    match tok {
        "f64" => Ok(ColKind::F64),
        "text" => Ok(ColKind::Text),
        _ => match tok.strip_prefix("vec") {
            Some(d) => d
                .parse::<u32>()
                .map(ColKind::Vector)
                .map_err(|_| StoreError::Corrupt(format!("bad vector dim in kind token {tok}"))),
            None => Err(StoreError::Corrupt(format!("bad kind token {tok}"))),
        },
    }
}

fn render_manifest(m: &Manifest) -> String {
    let mut s = String::new();
    let uses_v5 = m.snapshot_ttl_ms.is_some()
        || m.tables
            .iter()
            .any(|t| !t.generated.is_empty() || t.ttl.is_some());
    if uses_v5 {
        s.push_str("RULITE-MANIFEST 5\n");
    } else {
        s.push_str("RULITE-MANIFEST 4\n");
    }
    s.push_str(&format!("epoch {}\n", m.epoch));
    if let Some(ttl_ms) = m.snapshot_ttl_ms {
        s.push_str(&format!("snapttl {ttl_ms}\n"));
    }
    for t in &m.tables {
        s.push_str(&format!("table {} {} {}\n", t.id, t.name, t.rows));
        if let Some(ttl) = t.ttl {
            s.push_str(&format!(
                "tablettl {} {} {}\n",
                t.id, ttl.ttl_ms, ttl.expires_at_ms
            ));
        }
        for d in &t.defs {
            s.push_str(&format!("def {} {} {}\n", t.id, d.name, kind_token(d.kind)));
        }
        for g in &t.generated {
            s.push_str(&render_gen_line(t.id, g));
        }
        for fk in &t.fks {
            s.push_str(&format!(
                "fk {} {} {} {}\n",
                t.id, fk.column, fk.ref_table, fk.ref_column
            ));
        }
        for (ai, a) in t.aggs.iter().enumerate() {
            match a.spec {
                AggSpec::CountSum { value_col } => s.push_str(&format!(
                    "agg {} {} {} cs {}\n",
                    t.id, ai, a.name, value_col
                )),
                AggSpec::GroupBy { key_col, value_col } => s.push_str(&format!(
                    "agg {} {} {} gb {} {}\n",
                    t.id, ai, a.name, key_col, value_col
                )),
                AggSpec::ApproxDistinct { col } => {
                    s.push_str(&format!("agg {} {} {} hll {}\n", t.id, ai, a.name, col))
                }
            }
        }
        for (ci, c) in t.cols.iter().enumerate() {
            s.push_str(&format!(
                "col {} {} {} {} {} {} {} {}\n",
                t.id,
                ci,
                kind_token(c.kind),
                c.file,
                c.dict_file.as_deref().unwrap_or("-"),
                c.rows,
                c.checksum,
                c.enc
            ));
        }
        for (ai, a) in t.aggs.iter().enumerate() {
            s.push_str(&format!(
                "aggstate {} {} {} {}\n",
                t.id, ai, a.file, a.checksum
            ));
        }
    }
    s.push_str("end\n");
    s
}

fn parse_manifest(text: &str) -> Result<Manifest> {
    let mut lines = text.lines();
    // v1 manifests (pre-F1) have no per-column enc token; they parse
    // with enc = 0 (raw). v2 appends the enc flag to each col line.
    // v3 (F3) adds per-table `agg` registration lines and
    // `aggstate` state-file lines; v1/v2 manifests have neither.
    // v4 (F2) adds vector columns: kind tokens `vec<dim>` in `def`
    // and `col` lines (older manifests contain no such tokens).
    // v5 (F-small #13) adds `gen` (generated column specs), `tablettl`,
    // and `snapttl` lines; v1–v4 manifests remain accepted unchanged.
    let version = match lines.next() {
        Some("RULITE-MANIFEST 1") => 1,
        Some("RULITE-MANIFEST 2") => 2,
        Some("RULITE-MANIFEST 3") => 3,
        Some("RULITE-MANIFEST 4") => 4,
        Some("RULITE-MANIFEST 5") => 5,
        _ => return Err(StoreError::Corrupt("bad manifest header".into())),
    };
    let mut epoch = None;
    let mut snapshot_ttl_ms = None;
    let mut saw_end = false;
    let mut tables: BTreeMap<u64, TableMeta> = BTreeMap::new();
    for line in lines {
        let p: Vec<&str> = line.split_whitespace().collect();
        match p.as_slice() {
            ["epoch", e] => {
                epoch = Some(
                    e.parse()
                        .map_err(|_| StoreError::Corrupt("bad epoch".into()))?,
                )
            }
            ["snapttl", ttl] if version >= 5 => {
                snapshot_ttl_ms = Some(
                    ttl.parse()
                        .map_err(|_| StoreError::Corrupt("bad snapttl".into()))?,
                );
            }
            ["table", id, name, rows] => {
                let id: u64 = id
                    .parse()
                    .map_err(|_| StoreError::Corrupt("bad table id".into()))?;
                if tables.contains_key(&id) {
                    return Err(StoreError::Corrupt("duplicate table id".into()));
                }
                tables.insert(
                    id,
                    TableMeta {
                        id,
                        name: name.to_string(),
                        rows: rows
                            .parse()
                            .map_err(|_| StoreError::Corrupt("bad rows".into()))?,
                        defs: vec![],
                        fks: vec![],
                        cols: vec![],
                        aggs: vec![],
                        generated: vec![],
                        ttl: None,
                    },
                );
            }
            ["tablettl", id, ttl_ms, expires_at_ms] if version >= 5 => {
                let id: u64 = id
                    .parse()
                    .map_err(|_| StoreError::Corrupt("bad tablettl id".into()))?;
                let t = tables
                    .get_mut(&id)
                    .ok_or_else(|| StoreError::Corrupt("tablettl before table".into()))?;
                t.ttl = Some(TableTtl {
                    ttl_ms: ttl_ms
                        .parse()
                        .map_err(|_| StoreError::Corrupt("bad tablettl ms".into()))?,
                    expires_at_ms: expires_at_ms
                        .parse()
                        .map_err(|_| StoreError::Corrupt("bad tablettl expires".into()))?,
                });
            }
            ["gen", rest @ ..] if version >= 5 => {
                let (id, g) = parse_gen_tokens(rest)?;
                let t = tables
                    .get_mut(&id)
                    .ok_or_else(|| StoreError::Corrupt("gen before table".into()))?;
                if g.col_index >= t.defs.len() || t.defs[g.col_index].name != g.name {
                    return Err(StoreError::Corrupt(
                        "gen column does not match table def".into(),
                    ));
                }
                validate_generated_expr(&g.expr, &t.defs, g.col_index)
                    .map_err(|e| StoreError::Corrupt(e.to_string()))?;
                t.generated.push(g);
            }
            ["def", id, name, kind] => {
                let id: u64 = id
                    .parse()
                    .map_err(|_| StoreError::Corrupt("bad def id".into()))?;
                let t = tables
                    .get_mut(&id)
                    .ok_or_else(|| StoreError::Corrupt("def before table".into()))?;
                t.defs.push(ColumnDef {
                    name: name.to_string(),
                    kind: parse_kind(kind)?,
                });
            }
            ["fk", id, col, rt, rc] => {
                let id: u64 = id
                    .parse()
                    .map_err(|_| StoreError::Corrupt("bad fk id".into()))?;
                let t = tables
                    .get_mut(&id)
                    .ok_or_else(|| StoreError::Corrupt("fk before table".into()))?;
                t.fks.push(ForeignKey {
                    column: col
                        .parse()
                        .map_err(|_| StoreError::Corrupt("bad fk".into()))?,
                    ref_table: rt
                        .parse()
                        .map_err(|_| StoreError::Corrupt("bad fk".into()))?,
                    ref_column: rc
                        .parse()
                        .map_err(|_| StoreError::Corrupt("bad fk".into()))?,
                });
            }
            ["col", id, ci, kind, file, dict, rows, sum] if version == 1 => {
                let id: u64 = id
                    .parse()
                    .map_err(|_| StoreError::Corrupt("bad col id".into()))?;
                let t = tables
                    .get_mut(&id)
                    .ok_or_else(|| StoreError::Corrupt("col before table".into()))?;
                if ci.parse::<usize>().ok() != Some(t.cols.len()) {
                    return Err(StoreError::Corrupt("out-of-order column index".into()));
                }
                t.cols.push(ColMeta {
                    kind: parse_kind(kind)?,
                    file: file.to_string(),
                    dict_file: if *dict == "-" {
                        None
                    } else {
                        Some(dict.to_string())
                    },
                    rows: rows
                        .parse()
                        .map_err(|_| StoreError::Corrupt("bad col rows".into()))?,
                    checksum: sum
                        .parse()
                        .map_err(|_| StoreError::Corrupt("bad checksum".into()))?,
                    enc: 0,
                });
            }
            ["col", id, ci, kind, file, dict, rows, sum, enc] if version >= 2 => {
                let id: u64 = id
                    .parse()
                    .map_err(|_| StoreError::Corrupt("bad col id".into()))?;
                let t = tables
                    .get_mut(&id)
                    .ok_or_else(|| StoreError::Corrupt("col before table".into()))?;
                if ci.parse::<usize>().ok() != Some(t.cols.len()) {
                    return Err(StoreError::Corrupt("out-of-order column index".into()));
                }
                t.cols.push(ColMeta {
                    kind: parse_kind(kind)?,
                    file: file.to_string(),
                    dict_file: if *dict == "-" {
                        None
                    } else {
                        Some(dict.to_string())
                    },
                    rows: rows
                        .parse()
                        .map_err(|_| StoreError::Corrupt("bad col rows".into()))?,
                    checksum: sum
                        .parse()
                        .map_err(|_| StoreError::Corrupt("bad checksum".into()))?,
                    enc: enc
                        .parse()
                        .map_err(|_| StoreError::Corrupt("bad col enc".into()))?,
                });
            }
            ["agg", id, _ai, name, "cs", vcol] if version >= 3 => {
                let id: u64 = id
                    .parse()
                    .map_err(|_| StoreError::Corrupt("bad agg id".into()))?;
                let t = tables
                    .get_mut(&id)
                    .ok_or_else(|| StoreError::Corrupt("agg before table".into()))?;
                t.aggs.push(AggMeta {
                    name: name.to_string(),
                    spec: AggSpec::CountSum {
                        value_col: vcol
                            .parse()
                            .map_err(|_| StoreError::Corrupt("bad agg col".into()))?,
                    },
                    file: String::new(),
                    checksum: 0,
                });
            }
            ["agg", id, _ai, name, "gb", kcol, vcol] if version >= 3 => {
                let id: u64 = id
                    .parse()
                    .map_err(|_| StoreError::Corrupt("bad agg id".into()))?;
                let t = tables
                    .get_mut(&id)
                    .ok_or_else(|| StoreError::Corrupt("agg before table".into()))?;
                t.aggs.push(AggMeta {
                    name: name.to_string(),
                    spec: AggSpec::GroupBy {
                        key_col: kcol
                            .parse()
                            .map_err(|_| StoreError::Corrupt("bad agg col".into()))?,
                        value_col: vcol
                            .parse()
                            .map_err(|_| StoreError::Corrupt("bad agg col".into()))?,
                    },
                    file: String::new(),
                    checksum: 0,
                });
            }
            ["agg", id, _ai, name, "hll", col] if version >= 3 => {
                let id: u64 = id
                    .parse()
                    .map_err(|_| StoreError::Corrupt("bad agg id".into()))?;
                let t = tables
                    .get_mut(&id)
                    .ok_or_else(|| StoreError::Corrupt("agg before table".into()))?;
                t.aggs.push(AggMeta {
                    name: name.to_string(),
                    spec: AggSpec::ApproxDistinct {
                        col: col
                            .parse()
                            .map_err(|_| StoreError::Corrupt("bad agg col".into()))?,
                    },
                    file: String::new(),
                    checksum: 0,
                });
            }
            ["aggstate", id, ai, file, sum] if version >= 3 => {
                let id: u64 = id
                    .parse()
                    .map_err(|_| StoreError::Corrupt("bad aggstate id".into()))?;
                let ai: usize = ai
                    .parse()
                    .map_err(|_| StoreError::Corrupt("bad aggstate idx".into()))?;
                let t = tables
                    .get_mut(&id)
                    .ok_or_else(|| StoreError::Corrupt("aggstate before table".into()))?;
                let a = t
                    .aggs
                    .get_mut(ai)
                    .ok_or_else(|| StoreError::Corrupt("aggstate before agg".into()))?;
                if !a.file.is_empty() {
                    return Err(StoreError::Corrupt("duplicate aggstate entry".into()));
                }
                a.file = file.to_string();
                a.checksum = sum
                    .parse()
                    .map_err(|_| StoreError::Corrupt("bad aggstate checksum".into()))?;
            }
            ["end"] => {
                saw_end = true;
                break;
            }
            _ => return Err(StoreError::Corrupt(format!("bad manifest line: {line}"))),
        }
    }
    if !saw_end {
        return Err(StoreError::Corrupt("missing manifest end".into()));
    }
    for t in tables.values() {
        if t.defs.len() != t.cols.len() {
            return Err(StoreError::Corrupt(format!(
                "table {} column count mismatch",
                t.id
            )));
        }
        for (ci, cm) in t.cols.iter().enumerate() {
            if cm.kind != t.defs[ci].kind {
                return Err(StoreError::Corrupt(format!(
                    "table {} col {ci}: kind mismatch",
                    t.id
                )));
            }
            if cm.rows != t.rows {
                return Err(StoreError::Corrupt(format!(
                    "table {} col {ci}: row count mismatch",
                    t.id
                )));
            }
            if matches!(cm.kind, ColKind::Vector(0)) {
                return Err(StoreError::Corrupt("vector dim must be >= 1".into()));
            }
            if !is_safe_store_filename(&cm.file) {
                return Err(StoreError::Corrupt("unsafe column file path".into()));
            }
            if let Some(df) = &cm.dict_file {
                if !is_safe_store_filename(df) {
                    return Err(StoreError::Corrupt("unsafe dict file path".into()));
                }
            }
        }
        let mut seen_gen = HashSet::new();
        for g in &t.generated {
            let Some(def) = t.defs.get(g.col_index) else {
                return Err(StoreError::Corrupt("gen column index out of range".into()));
            };
            if def.name != g.name || def.kind != ColKind::F64 {
                return Err(StoreError::Corrupt(
                    "gen column must target an f64 column with matching name".into(),
                ));
            }
            if !seen_gen.insert(g.col_index) {
                return Err(StoreError::Corrupt("duplicate gen column index".into()));
            }
        }
        for a in &t.aggs {
            if !is_safe_store_filename(&a.file) {
                return Err(StoreError::Corrupt(
                    "missing or unsafe aggstate file path".into(),
                ));
            }
            let check_f64 = |ci: usize| match t.defs.get(ci) {
                Some(d) if d.kind == ColKind::F64 => Ok(()),
                _ => Err(StoreError::Corrupt("agg value column invalid".into())),
            };
            let check_non_vec = |ci: usize| match t.defs.get(ci) {
                Some(d) if !matches!(d.kind, ColKind::Vector(_)) => Ok(()),
                _ => Err(StoreError::Corrupt("agg column invalid".into())),
            };
            match a.spec {
                AggSpec::CountSum { value_col } => check_f64(value_col)?,
                AggSpec::GroupBy { key_col, value_col } => {
                    check_non_vec(key_col)?;
                    check_f64(value_col)?;
                }
                AggSpec::ApproxDistinct { col } => check_non_vec(col)?,
            }
        }
        for fk in &t.fks {
            match t.defs.get(fk.column) {
                Some(d) if d.kind == ColKind::F64 => {}
                _ => return Err(StoreError::Corrupt("invalid fk column".into())),
            }
            let Some(ref_t) = tables.get(&fk.ref_table) else {
                return Err(StoreError::Corrupt("invalid fk ref_table".into()));
            };
            match ref_t.defs.get(fk.ref_column) {
                Some(d) if d.kind == ColKind::F64 => {}
                _ => return Err(StoreError::Corrupt("invalid fk ref_column".into())),
            }
        }
    }
    Ok(Manifest {
        epoch: epoch.ok_or_else(|| StoreError::Corrupt("no epoch".into()))?,
        snapshot_ttl_ms,
        tables: tables.into_values().collect(),
    })
}

#[test]
fn quality_dictionary_integrity() {
    let mut d = Dictionary::new();
    d.intern("Việt");
    d.intern("");
    let mut bytes = dict_bytes(&d);
    assert_eq!(read_dict(&bytes).unwrap().values(), d.values());
    bytes.push(0);
    assert!(read_dict(&bytes).is_err());
    let mut duplicate = 2u32.to_le_bytes().to_vec();
    duplicate.extend_from_slice(&[0; 8]);
    assert!(read_dict(&duplicate).is_err());
}
#[test]
fn quality_snapshot_integrity() {
    let mut bytes = ccol_bytes(&[1., 2., 3.]);
    bytes.push(0);
    assert!(read_ccol(&bytes).is_err());
    bytes.truncate(26);
    bytes[22..26].copy_from_slice(&0u32.to_le_bytes());
    assert!(read_ccol(&bytes).is_err());
}

#[cfg(all(test, unix))]
mod crash_gate;
