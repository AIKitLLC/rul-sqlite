//! External disk-spilling HashAgg and Grace Hash Join kernels with explicit
//! `memory_limit_bytes` enforcement (issue #420).
//!
//! Pure `std`-only, **0 `unsafe`**, **0 external dependencies**, gated with
//! `#[cfg(not(target_arch = "wasm32"))]`.
//!
//! ## Key & Ordering Semantics
//! - Floating-point keys use [`crate::canon_bits`]: `-0.0` and `+0.0` collapse
//!   to `+0.0` bits (`0.0f64.to_bits()`), and every other value keys by its
//!   exact IEEE 754 bit pattern.
//! - **NaN handling**: NaN values with identical bit patterns group/join
//!   together under `canon_bits` (matching [`crate::hash_join_pairs`]). Output
//!   sorting uses [`f64::total_cmp`] on the canonical key so ordering is always
//!   deterministic and never panics even when NaN is present. (Note: SQLite
//!   stores NaN as NULL, which never occurs in stored columns of `rul-sqlite`.)
//! - Sums follow [`crate::AggSet`] / [`crate::group_by_multi`] semantics:
//!   integer-valued `f64` (< 2^53) are exact regardless of accumulation order.
//! - Integer `i64` keys are supported via [`spill_group_by_i64_sum_count`] using
//!   exact bit preservation (`k as u64` / `bits as i64`) and ascending `i64`
//!   output order.
//!
//! ## Memory Accounting & Failure Mode
//! - [`SpillConfig::memory_limit_bytes`] bounds the estimated in-memory hash
//!   table and partition write-buffer footprint. The returned output `Vec` is
//!   owned by the caller and is not charged against the working memory budget.
//! - Small inputs that fit inside `memory_limit_bytes` execute completely
//!   in-memory without touching the filesystem.
//! - When estimated working memory exceeds `memory_limit_bytes`, records are
//!   partitioned to temporary binary files inside a [`TempSpillDir`] RAII
//!   guard that deletes all spill files and its directory on `Drop` (both
//!   success and error paths).
//! - Oversized partitions trigger recursive re-partitioning with a
//!   depth-salted splitmix64 hash. If a partition cannot be split further
//!   (e.g. a single heavily duplicated key exceeds `memory_limit_bytes`) or
//!   exceeds [`MAX_RECURSION_DEPTH`], the kernel fails cleanly with
//!   [`SpillError`] instead of looping or silently OOMing.

use std::collections::HashMap;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::mem::size_of;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::{canon_bits, CanonBuildHasher};

/// Default working memory budget: 64 MiB.
pub const DEFAULT_MEMORY_LIMIT_BYTES: usize = 64 * 1024 * 1024;
/// Default maximum fan-out partitions per spill level.
pub const DEFAULT_MAX_PARTITIONS: usize = 64;
/// Maximum recursive re-partitioning depth before failing cleanly.
pub const MAX_RECURSION_DEPTH: usize = 16;

/// On-disk record size for HashAgg partial aggregates:
/// `(key_bits: u64, count: i64, sum: f64)` in little-endian.
const AGG_RECORD_BYTES: usize = 24;
/// On-disk record size for Grace Hash Join tuples:
/// `(key_bits: u64, row_idx: u32)` in little-endian.
const JOIN_RECORD_BYTES: usize = 12;

/// Conservative per-entry byte estimate for `HashMap<u64, (i64, f64), CanonBuildHasher>`.
/// Covers hashbrown `(u64, (i64, f64))` = 24 B + 1 ctrl byte + ~7/8 load factor
/// + power-of-two capacity rounding.
const AGG_MAP_ENTRY_BYTES: usize = 48;
/// Conservative per-distinct-key overhead for `HashMap<u64, Vec<u32>, CanonBuildHasher>`.
/// Covers `u64` (8 B) + `Vec<u32>` header (24 B) + 1 ctrl byte + load factor/rounding.
const JOIN_MAP_KEY_BYTES: usize = 48;
/// Threshold above which partition files are opened on demand during flush to
/// avoid hitting low process `ulimit -n` file descriptor limits.
const MAX_CACHED_OPEN_FILES: usize = 64;

/// Configuration for external disk-spilling HashAgg and Grace Hash Join kernels.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpillConfig {
    /// Hard working-memory budget (bytes) for hash tables and partition write
    /// buffers.
    pub memory_limit_bytes: usize,
    /// Maximum number of partitions created at each spill level (must be >= 2).
    pub max_partitions: usize,
    /// Optional parent directory in which a unique temporary spill directory
    /// is created and deleted on drop. Defaults to [`std::env::temp_dir`].
    pub spill_dir: Option<PathBuf>,
}

impl Default for SpillConfig {
    fn default() -> Self {
        Self {
            memory_limit_bytes: DEFAULT_MEMORY_LIMIT_BYTES,
            max_partitions: DEFAULT_MAX_PARTITIONS,
            spill_dir: None,
        }
    }
}

/// Fail-closed error type for disk-spilling aggregation and join kernels.
#[derive(Debug)]
pub enum SpillError {
    /// Input key and value slices have different lengths.
    LengthMismatch {
        what: &'static str,
        expected: usize,
        got: usize,
    },
    /// Invalid [`SpillConfig`] parameter.
    InvalidConfig { reason: &'static str },
    /// Join side exceeds `u32::MAX` rows and cannot be indexed as `u32`.
    TooManyRows { side: &'static str, rows: usize },
    /// A single partition could not fit in `memory_limit_bytes` and could not
    /// be split further (for example, heavy duplicate-key skew or a budget
    /// smaller than one hash-table entry).
    MemoryBudgetExceeded {
        depth: usize,
        partition_bytes: usize,
        memory_limit_bytes: usize,
    },
    /// Recursive re-partitioning reached [`MAX_RECURSION_DEPTH`] without
    /// bringing a partition within `memory_limit_bytes`.
    MaxRecursionDepthExceeded {
        depth: usize,
        max_depth: usize,
        partition_bytes: usize,
        memory_limit_bytes: usize,
    },
    /// Temporary partition file was truncated or malformed.
    InvalidSpillFile { reason: &'static str },
    /// Underlying filesystem I/O failure.
    Io(io::Error),
}

impl fmt::Display for SpillError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LengthMismatch {
                what,
                expected,
                got,
            } => write!(
                f,
                "spill length mismatch for {what}: expected {expected}, got {got}"
            ),
            Self::InvalidConfig { reason } => write!(f, "invalid spill config: {reason}"),
            Self::TooManyRows { side, rows } => {
                write!(f, "spill join {side} row count {rows} exceeds u32::MAX")
            }
            Self::MemoryBudgetExceeded {
                depth,
                partition_bytes,
                memory_limit_bytes,
            } => write!(
                f,
                "spill memory budget exceeded at depth {depth}: partition needs ~{partition_bytes} bytes > limit {memory_limit_bytes} bytes"
            ),
            Self::MaxRecursionDepthExceeded {
                depth,
                max_depth,
                partition_bytes,
                memory_limit_bytes,
            } => write!(
                f,
                "spill max recursion depth exceeded (depth={depth}, max={max_depth}): partition needs ~{partition_bytes} bytes > limit {memory_limit_bytes} bytes"
            ),
            Self::InvalidSpillFile { reason } => write!(f, "invalid spill file: {reason}"),
            Self::Io(err) => write!(f, "spill I/O error: {err}"),
        }
    }
}

impl std::error::Error for SpillError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for SpillError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

/// RAII guard owning a unique temporary directory for spill partition files.
///
/// Deletes the directory and all files inside it automatically on [`Drop`],
/// guaranteeing cleanup on both success and error paths.
pub struct TempSpillDir {
    path: PathBuf,
}

static TEMP_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

impl TempSpillDir {
    /// Creates a unique temporary directory inside `base` (or
    /// [`std::env::temp_dir`] when `base` is `None`).
    pub fn create(base: Option<&Path>) -> Result<Self, SpillError> {
        let parent = base
            .map(Path::to_path_buf)
            .unwrap_or_else(std::env::temp_dir);
        let pid = std::process::id();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);

        for _ in 0..64 {
            let seq = TEMP_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
            let candidate = parent.join(format!("rulite-spill-{pid}-{nanos}-{seq}"));
            match fs::create_dir(&candidate) {
                Ok(()) => return Ok(Self { path: candidate }),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(SpillError::Io(err)),
            }
        }

        Err(SpillError::Io(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "failed to allocate unique temporary spill directory",
        )))
    }

    /// Path to the managed temporary spill directory.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempSpillDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[inline]
fn validate_config(config: &SpillConfig) -> Result<(), SpillError> {
    if config.memory_limit_bytes == 0 {
        return Err(SpillError::InvalidConfig {
            reason: "memory_limit_bytes must be > 0",
        });
    }
    if config.max_partitions < 2 {
        return Err(SpillError::InvalidConfig {
            reason: "max_partitions must be >= 2",
        });
    }
    Ok(())
}

/// Depth-salted splitmix64 finaliser so every recursive partitioning level
/// gets an independent, uniform bucket assignment.
#[inline]
fn hash_key_for_depth(bits: u64, depth: usize) -> u64 {
    let salt = (depth as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    let mut z = bits.wrapping_add(salt);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

#[inline]
fn estimate_agg_map_bytes(entry_count: usize) -> usize {
    entry_count.saturating_mul(AGG_MAP_ENTRY_BYTES)
}

#[inline]
fn estimate_agg_map_limit(budget_bytes: usize) -> usize {
    budget_bytes / AGG_MAP_ENTRY_BYTES
}

#[inline]
fn choose_num_partitions(max_partitions: usize, budget_bytes: usize, record_bytes: usize) -> usize {
    let max_by_budget = (budget_bytes / record_bytes).max(2);
    max_partitions.min(max_by_budget).max(2)
}

#[inline]
fn read_buf_bytes(budget_bytes: usize) -> usize {
    (budget_bytes / 8).clamp(record_floor(AGG_RECORD_BYTES), 64 * 1024)
}

#[inline]
fn record_floor(record_bytes: usize) -> usize {
    record_bytes * 16
}

/// Partition metadata for one materialized binary file.
#[derive(Clone, Debug)]
struct PartitionFile {
    path: PathBuf,
    records: usize,
}

/// Writer that routes fixed-size binary records across `num_partitions` files
/// while enforcing a global `buffer_budget_bytes` cap across all partitions.
///
/// Uses a single shared serialization scratch buffer instead of one `BufWriter`
/// per partition so hidden heap overhead stays tiny even under 4 KiB budgets.
struct PartitionWriter<R> {
    dir: PathBuf,
    prefix: String,
    num_partitions: usize,
    buffer_budget_bytes: usize,
    record_bytes: usize,
    buffered_bytes: usize,
    buffers: Vec<Vec<R>>,
    files: Vec<Option<File>>,
    counts: Vec<usize>,
    scratch: Vec<u8>,
    cache_files: bool,
    encode: fn(R, &mut Vec<u8>),
}

impl<R: Copy> PartitionWriter<R> {
    fn new(
        dir: &Path,
        prefix: String,
        num_partitions: usize,
        buffer_budget_bytes: usize,
        record_bytes: usize,
        encode: fn(R, &mut Vec<u8>),
    ) -> Self {
        let cache_files = num_partitions <= MAX_CACHED_OPEN_FILES;
        Self {
            dir: dir.to_path_buf(),
            prefix,
            num_partitions,
            buffer_budget_bytes: buffer_budget_bytes.max(record_bytes),
            record_bytes,
            buffered_bytes: 0,
            buffers: (0..num_partitions).map(|_| Vec::new()).collect(),
            files: (0..num_partitions).map(|_| None).collect(),
            counts: vec![0; num_partitions],
            scratch: Vec::new(),
            cache_files,
            encode,
        }
    }

    fn partition_path(&self, part_idx: usize) -> PathBuf {
        self.dir.join(format!("{}-p{part_idx}.bin", self.prefix))
    }

    #[inline]
    fn push(&mut self, part_idx: usize, record: R) -> Result<(), SpillError> {
        if self.buffered_bytes.saturating_add(self.record_bytes) > self.buffer_budget_bytes {
            self.flush_largest_or_all()?;
        }
        self.buffers[part_idx].push(record);
        self.buffered_bytes = self.buffered_bytes.saturating_add(self.record_bytes);
        Ok(())
    }

    fn flush_largest_or_all(&mut self) -> Result<(), SpillError> {
        // Flushing all non-empty partitions clears buffered_bytes back to 0 in
        // one pass and minimizes re-triggering under tight memory budgets.
        for p in 0..self.num_partitions {
            if !self.buffers[p].is_empty() {
                self.flush_partition(p)?;
            }
        }
        self.buffered_bytes = 0;
        Ok(())
    }

    fn flush_partition(&mut self, p: usize) -> Result<(), SpillError> {
        if self.buffers[p].is_empty() {
            return Ok(());
        }
        let path = self.partition_path(p);
        let n = self.buffers[p].len();
        self.scratch.clear();
        let needed = n.saturating_mul(self.record_bytes);
        if self.scratch.capacity() < needed {
            let extra = needed - self.scratch.capacity();
            self.scratch.reserve(extra);
        }
        for &rec in &self.buffers[p] {
            (self.encode)(rec, &mut self.scratch);
        }
        if self.cache_files {
            if self.files[p].is_none() {
                let file = OpenOptions::new().create(true).append(true).open(&path)?;
                self.files[p] = Some(file);
            }
            if let Some(file) = self.files[p].as_mut() {
                file.write_all(&self.scratch)?;
            }
        } else {
            let mut file = OpenOptions::new().create(true).append(true).open(&path)?;
            file.write_all(&self.scratch)?;
        }
        self.counts[p] += n;
        let buf = &mut self.buffers[p];
        buf.clear();
        // Release per-partition Vec backing allocation if budget is tight.
        if self.buffer_budget_bytes <= 64 * 1024 {
            buf.shrink_to_fit();
        }
        Ok(())
    }

    fn finish(mut self) -> Result<Vec<Option<PartitionFile>>, SpillError> {
        self.flush_largest_or_all()?;
        // Explicitly flush and drop all open handles before readers open them.
        for mut file in self.files.drain(..).flatten() {
            file.flush()?;
        }
        let mut out = Vec::with_capacity(self.num_partitions);
        for p in 0..self.num_partitions {
            let count = self.counts[p];
            if count > 0 {
                out.push(Some(PartitionFile {
                    path: self.partition_path(p),
                    records: count,
                }));
            } else {
                out.push(None);
            }
        }
        Ok(out)
    }
}

/// Chunked reader for fixed-size binary records from a partition file.
struct PartitionReader {
    file: File,
    record_bytes: usize,
    buf: Vec<u8>,
    pos: usize,
    filled: usize,
    eof: bool,
}

impl PartitionReader {
    fn open(path: &Path, record_bytes: usize, budget_bytes: usize) -> Result<Self, SpillError> {
        let file = File::open(path)?;
        let raw_cap = read_buf_bytes(budget_bytes).max(record_bytes);
        let cap = (raw_cap / record_bytes).max(1) * record_bytes;
        Ok(Self {
            file,
            record_bytes,
            buf: vec![0u8; cap],
            pos: 0,
            filled: 0,
            eof: false,
        })
    }

    fn next_record_bytes(&mut self) -> Result<Option<&[u8]>, SpillError> {
        if self.pos + self.record_bytes <= self.filled {
            let start = self.pos;
            self.pos += self.record_bytes;
            return Ok(Some(&self.buf[start..start + self.record_bytes]));
        }
        if self.eof {
            if self.pos == self.filled {
                return Ok(None);
            }
            return Err(SpillError::InvalidSpillFile {
                reason: "truncated trailing record bytes",
            });
        }

        // Preserve any partial record tail at the front of the buffer.
        let remaining = self.filled - self.pos;
        if remaining > 0 {
            self.buf.copy_within(self.pos..self.filled, 0);
        }
        self.pos = 0;
        self.filled = remaining;

        while self.filled < self.record_bytes {
            let read = self.file.read(&mut self.buf[self.filled..])?;
            if read == 0 {
                self.eof = true;
                break;
            }
            self.filled += read;
        }

        if self.filled == 0 {
            return Ok(None);
        }
        if self.filled < self.record_bytes {
            return Err(SpillError::InvalidSpillFile {
                reason: "truncated trailing record bytes",
            });
        }

        self.pos = self.record_bytes;
        Ok(Some(&self.buf[..self.record_bytes]))
    }
}

#[inline]
fn encode_agg_record(rec: (u64, i64, f64), out: &mut Vec<u8>) {
    out.extend_from_slice(&rec.0.to_le_bytes());
    out.extend_from_slice(&rec.1.to_le_bytes());
    out.extend_from_slice(&rec.2.to_le_bytes());
}

#[inline]
fn decode_agg_record(bytes: &[u8]) -> (u64, i64, f64) {
    let key = u64::from_le_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ]);
    let count = i64::from_le_bytes([
        bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15],
    ]);
    let sum = f64::from_le_bytes([
        bytes[16], bytes[17], bytes[18], bytes[19], bytes[20], bytes[21], bytes[22], bytes[23],
    ]);
    (key, count, sum)
}

#[inline]
fn encode_join_record(rec: (u64, u32), out: &mut Vec<u8>) {
    out.extend_from_slice(&rec.0.to_le_bytes());
    out.extend_from_slice(&rec.1.to_le_bytes());
}

#[inline]
fn decode_join_record(bytes: &[u8]) -> (u64, u32) {
    let key = u64::from_le_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ]);
    let row = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
    (key, row)
}

fn spill_group_by_bits_core(
    len: usize,
    key_at: impl Fn(usize) -> u64,
    value_at: impl Fn(usize) -> f64,
    config: SpillConfig,
) -> Result<Vec<(u64, i64, f64)>, SpillError> {
    validate_config(&config)?;
    if len == 0 {
        return Ok(Vec::new());
    }

    let max_entries = estimate_agg_map_limit(config.memory_limit_bytes);
    if max_entries == 0 {
        return Err(SpillError::MemoryBudgetExceeded {
            depth: 0,
            partition_bytes: AGG_MAP_ENTRY_BYTES,
            memory_limit_bytes: config.memory_limit_bytes,
        });
    }

    let mut map: HashMap<u64, (i64, f64), CanonBuildHasher> =
        HashMap::with_hasher(CanonBuildHasher);
    let mut spill_idx: Option<usize> = None;

    for i in 0..len {
        let bits = key_at(i);
        let v = value_at(i);
        if let Some(entry) = map.get_mut(&bits) {
            entry.0 += 1;
            entry.1 += v;
        } else {
            if map.len() >= max_entries {
                spill_idx = Some(i);
                break;
            }
            map.insert(bits, (1, v));
        }
    }

    // Fast path: everything fit in memory with zero disk I/O.
    let Some(resume_idx) = spill_idx else {
        return Ok(map.into_iter().map(|(k, (c, s))| (k, c, s)).collect());
    };

    let temp_dir = TempSpillDir::create(config.spill_dir.as_deref())?;
    let num_partitions = choose_num_partitions(
        config.max_partitions,
        config.memory_limit_bytes,
        AGG_RECORD_BYTES,
    );
    let mut next_id = 0u64;

    // Drain the already-aggregated prefix while keeping combined memory bounded.
    let mut writer = PartitionWriter::new(
        temp_dir.path(),
        format!("agg-d0-s{next_id}"),
        num_partitions,
        (config.memory_limit_bytes / 4).max(AGG_RECORD_BYTES),
        AGG_RECORD_BYTES,
        encode_agg_record,
    );
    next_id += 1;

    for (bits, (cnt, sum)) in map.drain() {
        let p = (hash_key_for_depth(bits, 0) as usize) % num_partitions;
        writer.push(p, (bits, cnt, sum))?;
    }
    drop(map);

    // With the initial HashMap dropped, give the writer the full budget.
    writer.buffer_budget_bytes = config.memory_limit_bytes.max(AGG_RECORD_BYTES);
    for i in resume_idx..len {
        let bits = key_at(i);
        let v = value_at(i);
        let p = (hash_key_for_depth(bits, 0) as usize) % num_partitions;
        writer.push(p, (bits, 1, v))?;
    }
    let partitions = writer.finish()?;

    let mut out = Vec::new();
    for part in partitions.into_iter().flatten() {
        aggregate_agg_partition(&temp_dir, part, 1, &config, &mut next_id, &mut out)?;
    }
    // TempSpillDir drops here on both Ok and Err, cleaning up all spill files.
    Ok(out)
}

fn aggregate_agg_partition(
    temp_dir: &TempSpillDir,
    part: PartitionFile,
    depth: usize,
    config: &SpillConfig,
    next_id: &mut u64,
    out: &mut Vec<(u64, i64, f64)>,
) -> Result<(), SpillError> {
    let max_entries = estimate_agg_map_limit(config.memory_limit_bytes);
    if max_entries == 0 {
        return Err(SpillError::MemoryBudgetExceeded {
            depth,
            partition_bytes: AGG_MAP_ENTRY_BYTES,
            memory_limit_bytes: config.memory_limit_bytes,
        });
    }

    let mut reader =
        PartitionReader::open(&part.path, AGG_RECORD_BYTES, config.memory_limit_bytes)?;
    let mut map: HashMap<u64, (i64, f64), CanonBuildHasher> =
        HashMap::with_hasher(CanonBuildHasher);
    let mut overflow_record: Option<(u64, i64, f64)> = None;

    while let Some(bytes) = reader.next_record_bytes()? {
        let (bits, cnt, sum) = decode_agg_record(bytes);
        if let Some(entry) = map.get_mut(&bits) {
            entry.0 += cnt;
            entry.1 += sum;
        } else {
            if map.len() >= max_entries {
                overflow_record = Some((bits, cnt, sum));
                break;
            }
            map.insert(bits, (cnt, sum));
        }
    }

    let Some(first_overflow) = overflow_record else {
        drop(reader);
        let _ = fs::remove_file(&part.path);
        out.reserve(map.len());
        for (bits, (cnt, sum)) in map {
            out.push((bits, cnt, sum));
        }
        return Ok(());
    };

    // Partition exceeded budget even after in-memory pre-aggregation.
    let est_partition_bytes = part
        .records
        .saturating_mul(AGG_RECORD_BYTES)
        .max(estimate_agg_map_bytes(map.len().saturating_add(1)));

    if depth >= MAX_RECURSION_DEPTH {
        return Err(SpillError::MaxRecursionDepthExceeded {
            depth,
            max_depth: MAX_RECURSION_DEPTH,
            partition_bytes: est_partition_bytes,
            memory_limit_bytes: config.memory_limit_bytes,
        });
    }

    let num_partitions = choose_num_partitions(
        config.max_partitions,
        config.memory_limit_bytes,
        AGG_RECORD_BYTES,
    );
    let prefix = format!("agg-d{depth}-s{}", *next_id);
    *next_id += 1;
    let mut writer = PartitionWriter::new(
        temp_dir.path(),
        prefix,
        num_partitions,
        (config.memory_limit_bytes / 4).max(AGG_RECORD_BYTES),
        AGG_RECORD_BYTES,
        encode_agg_record,
    );

    // Emit partial aggregates gathered before overflow, then stream the rest.
    for (bits, (cnt, sum)) in map.drain() {
        let p = (hash_key_for_depth(bits, depth) as usize) % num_partitions;
        writer.push(p, (bits, cnt, sum))?;
    }
    drop(map);
    writer.buffer_budget_bytes = config.memory_limit_bytes.max(AGG_RECORD_BYTES);

    let p = (hash_key_for_depth(first_overflow.0, depth) as usize) % num_partitions;
    writer.push(p, first_overflow)?;
    while let Some(bytes) = reader.next_record_bytes()? {
        let rec = decode_agg_record(bytes);
        let p = (hash_key_for_depth(rec.0, depth) as usize) % num_partitions;
        writer.push(p, rec)?;
    }
    drop(reader);
    let _ = fs::remove_file(&part.path);

    let sub_parts = writer.finish()?;
    let non_empty: Vec<PartitionFile> = sub_parts.into_iter().flatten().collect();
    // Since `max_entries >= 1`, overflow guarantees at least two distinct keys.
    // A single non-empty bucket here is therefore a depth-local hash collision
    // rather than single-key skew; recurse so `depth + 1` re-salts until split
    // or `MAX_RECURSION_DEPTH` terminates cleanly.
    for sub in non_empty {
        aggregate_agg_partition(temp_dir, sub, depth + 1, config, next_id, out)?;
    }
    Ok(())
}

/// Disk-spilling `GROUP BY key` computing `(key, count, sum)` over arbitrary
/// `f64` keys and values under an explicit `memory_limit_bytes` cap.
///
/// Matches [`crate::canon_bits`] (`-0.0` == `0.0`) and [`crate::AggSet`]
/// semantics. Output is deterministically sorted by canonical key using
/// [`f64::total_cmp`] (with `-0.0` canonicalized to `+0.0`).
///
/// **NaN handling**: NaN keys with identical IEEE bit patterns are grouped
/// together under `canon_bits`, and `f64::total_cmp` sorts them deterministically
/// without panicking.
pub fn spill_group_by_sum_count(
    keys: &[f64],
    values: &[f64],
    config: SpillConfig,
) -> Result<Vec<(f64, i64, f64)>, SpillError> {
    if keys.len() != values.len() {
        return Err(SpillError::LengthMismatch {
            what: "values",
            expected: keys.len(),
            got: values.len(),
        });
    }
    let raw = spill_group_by_bits_core(keys.len(), |i| canon_bits(keys[i]), |i| values[i], config)?;
    let mut rows: Vec<(f64, i64, f64)> = raw
        .into_iter()
        .map(|(bits, cnt, sum)| (f64::from_bits(bits), cnt, sum))
        .collect();
    rows.sort_by(|a, b| a.0.total_cmp(&b.0));
    Ok(rows)
}

/// Disk-spilling `GROUP BY key` computing `(key, count, sum)` over arbitrary
/// `i64` keys and `f64` values under an explicit `memory_limit_bytes` cap.
///
/// Output is deterministically sorted ascending by `i64` key.
pub fn spill_group_by_i64_sum_count(
    keys: &[i64],
    values: &[f64],
    config: SpillConfig,
) -> Result<Vec<(i64, i64, f64)>, SpillError> {
    if keys.len() != values.len() {
        return Err(SpillError::LengthMismatch {
            what: "values",
            expected: keys.len(),
            got: values.len(),
        });
    }
    let raw = spill_group_by_bits_core(keys.len(), |i| keys[i] as u64, |i| values[i], config)?;
    let mut rows: Vec<(i64, i64, f64)> = raw
        .into_iter()
        .map(|(bits, cnt, sum)| (bits as i64, cnt, sum))
        .collect();
    rows.sort_unstable_by_key(|r| r.0);
    Ok(rows)
}

/// Inserts `(key_bits, row_idx)` into a Grace Hash Join build table while
/// enforcing `budget_bytes`. Returns `Ok(true)` if inserted within budget, or
/// `Ok(false)` if inserting would exceed `budget_bytes`.
#[inline]
fn try_insert_join_build(
    table: &mut HashMap<u64, Vec<u32>, CanonBuildHasher>,
    estimated_bytes: &mut usize,
    key_bits: u64,
    row_idx: u32,
    budget_bytes: usize,
) -> bool {
    if let Some(rows) = table.get_mut(&key_bits) {
        let old_cap = rows.capacity();
        if rows.len() == old_cap {
            let next_cap = if old_cap == 0 {
                4
            } else {
                old_cap.saturating_mul(2)
            };
            let delta = next_cap
                .saturating_sub(old_cap)
                .saturating_mul(size_of::<u32>());
            let new_est = estimated_bytes.saturating_add(delta);
            if new_est > budget_bytes {
                return false;
            }
            rows.reserve(next_cap - old_cap);
            *estimated_bytes = estimated_bytes.saturating_add(
                rows.capacity()
                    .saturating_sub(old_cap)
                    .saturating_mul(size_of::<u32>()),
            );
        }
        rows.push(row_idx);
        true
    } else {
        let initial_vec_bytes = 4 * size_of::<u32>();
        let new_est = estimated_bytes
            .saturating_add(JOIN_MAP_KEY_BYTES)
            .saturating_add(initial_vec_bytes);
        if new_est > budget_bytes {
            return false;
        }
        let mut rows = Vec::with_capacity(4);
        rows.push(row_idx);
        table.insert(key_bits, rows);
        *estimated_bytes = estimated_bytes
            .saturating_add(JOIN_MAP_KEY_BYTES)
            .saturating_add(4 * size_of::<u32>());
        true
    }
}

/// External disk-spilling Grace Hash Join returning joined `(left_row, right_row)`
/// index pairs under an explicit `memory_limit_bytes` cap.
///
/// Matches [`crate::hash_join_pairs`] semantics bit-for-bit:
/// - Keys compare by [`crate::canon_bits`] (`-0.0` joins `0.0`).
/// - Duplicate keys on both sides produce the full Cartesian product.
/// - Rows with no match are dropped (inner equi-join).
/// - Output is deterministically sorted ascending by `(left_row, right_row)`.
/// - **NaN handling**: NaN keys with identical bit patterns join under
///   `canon_bits`, matching [`crate::hash_join_pairs`].
///
/// Note: `memory_limit_bytes` caps the working hash table and partition write
/// buffers during join execution; the returned `Vec<(u32, u32)>` is owned by
/// the caller.
pub fn spill_hash_join_pairs(
    left_keys: &[f64],
    right_keys: &[f64],
    config: SpillConfig,
) -> Result<Vec<(u32, u32)>, SpillError> {
    validate_config(&config)?;
    if left_keys.len() > u32::MAX as usize {
        return Err(SpillError::TooManyRows {
            side: "left",
            rows: left_keys.len(),
        });
    }
    if right_keys.len() > u32::MAX as usize {
        return Err(SpillError::TooManyRows {
            side: "right",
            rows: right_keys.len(),
        });
    }
    if left_keys.is_empty() || right_keys.is_empty() {
        return Ok(Vec::new());
    }

    let min_entry_bytes = JOIN_MAP_KEY_BYTES + 4 * size_of::<u32>();
    if config.memory_limit_bytes < min_entry_bytes {
        return Err(SpillError::MemoryBudgetExceeded {
            depth: 0,
            partition_bytes: min_entry_bytes,
            memory_limit_bytes: config.memory_limit_bytes,
        });
    }

    // Fast path: try building on the smaller side entirely in memory.
    let build_on_left = left_keys.len() <= right_keys.len();
    let (build_keys, probe_keys) = if build_on_left {
        (left_keys, right_keys)
    } else {
        (right_keys, left_keys)
    };

    let mut table: HashMap<u64, Vec<u32>, CanonBuildHasher> =
        HashMap::with_hasher(CanonBuildHasher);
    let mut estimated_bytes = 0usize;
    let mut fit_in_memory = true;

    for (row, &k) in build_keys.iter().enumerate() {
        if !try_insert_join_build(
            &mut table,
            &mut estimated_bytes,
            canon_bits(k),
            row as u32,
            config.memory_limit_bytes,
        ) {
            fit_in_memory = false;
            break;
        }
    }

    if fit_in_memory {
        let mut out = Vec::new();
        for (probe_row, &k) in probe_keys.iter().enumerate() {
            if let Some(build_rows) = table.get(&canon_bits(k)) {
                for &build_row in build_rows {
                    if build_on_left {
                        out.push((build_row, probe_row as u32));
                    } else {
                        out.push((probe_row as u32, build_row));
                    }
                }
            }
        }
        out.sort_unstable();
        return Ok(out);
    }

    // Release partial table before allocating spill buffers.
    drop(table);

    let temp_dir = TempSpillDir::create(config.spill_dir.as_deref())?;
    let num_partitions = choose_num_partitions(
        config.max_partitions,
        config.memory_limit_bytes,
        JOIN_RECORD_BYTES,
    );
    let mut next_id = 0u64;

    let left_prefix = format!("join-l-d0-s{next_id}");
    next_id += 1;
    let mut left_writer = PartitionWriter::new(
        temp_dir.path(),
        left_prefix,
        num_partitions,
        config.memory_limit_bytes,
        JOIN_RECORD_BYTES,
        encode_join_record,
    );
    for (row, &k) in left_keys.iter().enumerate() {
        let bits = canon_bits(k);
        let p = (hash_key_for_depth(bits, 0) as usize) % num_partitions;
        left_writer.push(p, (bits, row as u32))?;
    }
    let left_parts = left_writer.finish()?;

    let right_prefix = format!("join-r-d0-s{next_id}");
    next_id += 1;
    let mut right_writer = PartitionWriter::new(
        temp_dir.path(),
        right_prefix,
        num_partitions,
        config.memory_limit_bytes,
        JOIN_RECORD_BYTES,
        encode_join_record,
    );
    for (row, &k) in right_keys.iter().enumerate() {
        let bits = canon_bits(k);
        let p = (hash_key_for_depth(bits, 0) as usize) % num_partitions;
        right_writer.push(p, (bits, row as u32))?;
    }
    let right_parts = right_writer.finish()?;

    let mut out = Vec::new();
    for (lp, rp) in left_parts.into_iter().zip(right_parts) {
        match (lp, rp) {
            (Some(left_part), Some(right_part)) => {
                join_partition_pair(
                    &temp_dir,
                    left_part,
                    right_part,
                    1,
                    &config,
                    &mut next_id,
                    &mut out,
                )?;
            }
            (Some(left_part), None) => {
                let _ = fs::remove_file(&left_part.path);
            }
            (None, Some(right_part)) => {
                let _ = fs::remove_file(&right_part.path);
            }
            (None, None) => {}
        }
    }

    out.sort_unstable();
    // TempSpillDir drops here on both Ok and Err, cleaning up all spill files.
    Ok(out)
}

fn join_partition_pair(
    temp_dir: &TempSpillDir,
    left_part: PartitionFile,
    right_part: PartitionFile,
    depth: usize,
    config: &SpillConfig,
    next_id: &mut u64,
    out: &mut Vec<(u32, u32)>,
) -> Result<(), SpillError> {
    let build_on_left = left_part.records <= right_part.records;
    let (build_part, probe_part) = if build_on_left {
        (&left_part, &right_part)
    } else {
        (&right_part, &left_part)
    };

    let mut build_reader = PartitionReader::open(
        &build_part.path,
        JOIN_RECORD_BYTES,
        config.memory_limit_bytes,
    )?;
    let mut table: HashMap<u64, Vec<u32>, CanonBuildHasher> =
        HashMap::with_hasher(CanonBuildHasher);
    let mut estimated_bytes = 0usize;
    let mut fit_in_memory = true;

    while let Some(bytes) = build_reader.next_record_bytes()? {
        let (bits, row) = decode_join_record(bytes);
        if !try_insert_join_build(
            &mut table,
            &mut estimated_bytes,
            bits,
            row,
            config.memory_limit_bytes,
        ) {
            fit_in_memory = false;
            break;
        }
    }
    drop(build_reader);

    if fit_in_memory {
        let mut probe_reader = PartitionReader::open(
            &probe_part.path,
            JOIN_RECORD_BYTES,
            config.memory_limit_bytes,
        )?;
        while let Some(bytes) = probe_reader.next_record_bytes()? {
            let (bits, probe_row) = decode_join_record(bytes);
            if let Some(build_rows) = table.get(&bits) {
                for &build_row in build_rows {
                    if build_on_left {
                        out.push((build_row, probe_row));
                    } else {
                        out.push((probe_row, build_row));
                    }
                }
            }
        }
        drop(probe_reader);
        let _ = fs::remove_file(&left_part.path);
        let _ = fs::remove_file(&right_part.path);
        return Ok(());
    }

    drop(table);

    let est_build_bytes = estimated_bytes.max(build_part.records.saturating_mul(JOIN_RECORD_BYTES));
    if depth >= MAX_RECURSION_DEPTH {
        return Err(SpillError::MaxRecursionDepthExceeded {
            depth,
            max_depth: MAX_RECURSION_DEPTH,
            partition_bytes: est_build_bytes,
            memory_limit_bytes: config.memory_limit_bytes,
        });
    }

    let num_partitions = choose_num_partitions(
        config.max_partitions,
        config.memory_limit_bytes,
        JOIN_RECORD_BYTES,
    );

    let (left_sub, left_has_multi_keys) = repartition_join_file(
        temp_dir,
        &left_part,
        "l",
        depth,
        num_partitions,
        config.memory_limit_bytes,
        next_id,
    )?;
    let (right_sub, right_has_multi_keys) = repartition_join_file(
        temp_dir,
        &right_part,
        "r",
        depth,
        num_partitions,
        config.memory_limit_bytes,
        next_id,
    )?;

    let _ = fs::remove_file(&left_part.path);
    let _ = fs::remove_file(&right_part.path);

    let (non_empty_build, build_has_multi_keys) = if build_on_left {
        (
            left_sub.iter().filter(|p| p.is_some()).count(),
            left_has_multi_keys,
        )
    } else {
        (
            right_sub.iter().filter(|p| p.is_some()).count(),
            right_has_multi_keys,
        )
    };

    // Fail fast only when the build side contains a single repeated key.
    // If multiple distinct keys merely collided at this depth, recurse so
    // `depth + 1` re-salts them until split or `MAX_RECURSION_DEPTH`.
    if non_empty_build <= 1 && !build_has_multi_keys {
        return Err(SpillError::MemoryBudgetExceeded {
            depth,
            partition_bytes: est_build_bytes,
            memory_limit_bytes: config.memory_limit_bytes,
        });
    }

    for (lp, rp) in left_sub.into_iter().zip(right_sub) {
        match (lp, rp) {
            (Some(l_child), Some(r_child)) => {
                join_partition_pair(temp_dir, l_child, r_child, depth + 1, config, next_id, out)?;
            }
            (Some(l_child), None) => {
                let _ = fs::remove_file(&l_child.path);
            }
            (None, Some(r_child)) => {
                let _ = fs::remove_file(&r_child.path);
            }
            (None, None) => {}
        }
    }
    Ok(())
}

fn repartition_join_file(
    temp_dir: &TempSpillDir,
    part: &PartitionFile,
    side_tag: &'static str,
    depth: usize,
    num_partitions: usize,
    budget_bytes: usize,
    next_id: &mut u64,
) -> Result<(Vec<Option<PartitionFile>>, bool), SpillError> {
    let prefix = format!("join-{side_tag}-d{depth}-s{}", *next_id);
    *next_id += 1;
    let mut writer = PartitionWriter::new(
        temp_dir.path(),
        prefix,
        num_partitions,
        budget_bytes,
        JOIN_RECORD_BYTES,
        encode_join_record,
    );
    let mut reader = PartitionReader::open(&part.path, JOIN_RECORD_BYTES, budget_bytes)?;
    let mut first_key: Option<u64> = None;
    let mut has_multiple_keys = false;
    while let Some(bytes) = reader.next_record_bytes()? {
        let (bits, row) = decode_join_record(bytes);
        match first_key {
            None => first_key = Some(bits),
            Some(first) if bits != first => has_multiple_keys = true,
            Some(_) => {}
        }
        let p = (hash_key_for_depth(bits, depth) as usize) % num_partitions;
        writer.push(p, (bits, row))?;
    }
    Ok((writer.finish()?, has_multiple_keys))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash_join_pairs;

    fn ref_group_by_f64(keys: &[f64], values: &[f64]) -> Vec<(f64, i64, f64)> {
        let mut map: HashMap<u64, (i64, f64)> = HashMap::new();
        for (&k, &v) in keys.iter().zip(values.iter()) {
            let e = map.entry(canon_bits(k)).or_insert((0, 0.0));
            e.0 += 1;
            e.1 += v;
        }
        let mut out: Vec<(f64, i64, f64)> = map
            .into_iter()
            .map(|(bits, (cnt, sum))| (f64::from_bits(bits), cnt, sum))
            .collect();
        out.sort_by(|a, b| a.0.total_cmp(&b.0));
        out
    }

    fn ref_group_by_i64(keys: &[i64], values: &[f64]) -> Vec<(i64, i64, f64)> {
        let mut map: HashMap<i64, (i64, f64)> = HashMap::new();
        for (&k, &v) in keys.iter().zip(values.iter()) {
            let e = map.entry(k).or_insert((0, 0.0));
            e.0 += 1;
            e.1 += v;
        }
        let mut out: Vec<(i64, i64, f64)> = map.into_iter().map(|(k, (c, s))| (k, c, s)).collect();
        out.sort_unstable_by_key(|r| r.0);
        out
    }

    fn ref_join(left: &[f64], right: &[f64]) -> Vec<(u32, u32)> {
        let pairs = hash_join_pairs(left, right);
        let mut out: Vec<(u32, u32)> = pairs.left.into_iter().zip(pairs.right).collect();
        out.sort_unstable();
        out
    }

    fn assert_agg_bits_eq(got: &[(f64, i64, f64)], want: &[(f64, i64, f64)]) {
        assert_eq!(got.len(), want.len());
        for (i, (g, w)) in got.iter().zip(want.iter()).enumerate() {
            assert_eq!(g.0.to_bits(), w.0.to_bits(), "key mismatch at row {i}");
            assert_eq!(g.1, w.1, "count mismatch at row {i}");
            assert_eq!(g.2.to_bits(), w.2.to_bits(), "sum mismatch at row {i}");
        }
    }

    fn assert_dir_empty(path: &Path) {
        let entries: Vec<_> = fs::read_dir(path).expect("read spill parent dir").collect();
        assert!(
            entries.is_empty(),
            "expected spill parent dir to be empty after drop, found {entries:?}"
        );
    }

    #[test]
    fn group_by_empty_single_and_negative_zero() {
        let tiny = SpillConfig {
            memory_limit_bytes: 4096,
            max_partitions: 8,
            spill_dir: None,
        };
        assert_eq!(
            spill_group_by_sum_count(&[], &[], tiny.clone()).unwrap(),
            vec![]
        );
        assert_agg_bits_eq(
            &spill_group_by_sum_count(&[42.0], &[7.0], tiny.clone()).unwrap(),
            &[(42.0, 1, 7.0)],
        );
        // -0.0 and +0.0 collapse into one group keyed by +0.0 bits.
        let got =
            spill_group_by_sum_count(&[-0.0, 0.0, -0.0, 1.0], &[3.0, 5.0, 2.0, 9.0], tiny).unwrap();
        let want = ref_group_by_f64(&[-0.0, 0.0, -0.0, 1.0], &[3.0, 5.0, 2.0, 9.0]);
        assert_agg_bits_eq(&got, &want);
        assert_eq!(got[0].0.to_bits(), 0.0f64.to_bits());
        assert_eq!(got[0].1, 3);
        assert_eq!(got[0].2, 10.0);
    }

    #[test]
    fn group_by_nan_canonical_bits_deterministic() {
        let nan_a = f64::from_bits(0x7FF8_0000_0000_0001);
        let nan_b = f64::from_bits(0x7FF8_0000_0000_0002);
        let keys = vec![
            nan_a,
            1.0,
            nan_b,
            nan_a,
            -0.0,
            0.0,
            f64::NEG_INFINITY,
            f64::INFINITY,
        ];
        let vals = vec![10.0, 20.0, 30.0, 40.0, 1.0, 2.0, 3.0, 4.0];
        let want = ref_group_by_f64(&keys, &vals);

        for budget in [4 * 1024, 256, 64 * 1024] {
            let cfg = SpillConfig {
                memory_limit_bytes: budget,
                max_partitions: 4,
                spill_dir: None,
            };
            let got = spill_group_by_sum_count(&keys, &vals, cfg).unwrap();
            assert_agg_bits_eq(&got, &want);
        }
    }

    #[test]
    fn group_by_forced_multi_partition_spill_parity_and_cleanup() {
        let parent = TempSpillDir::create(None).unwrap();
        let n = 5_000usize;
        let keys: Vec<f64> = (0..n).map(|i| ((i * 37 + 13) % 1_200) as f64).collect();
        let vals: Vec<f64> = (0..n).map(|i| ((i * 19) % 1_000 + 1) as f64).collect();
        let want = ref_group_by_f64(&keys, &vals);

        for budget in [4 * 1024, 8 * 1024, 16 * 1024, 64 * 1024] {
            let cfg = SpillConfig {
                memory_limit_bytes: budget,
                max_partitions: 8,
                spill_dir: Some(parent.path().to_path_buf()),
            };
            let got = spill_group_by_sum_count(&keys, &vals, cfg).unwrap();
            assert_agg_bits_eq(&got, &want);
            assert_dir_empty(parent.path());
        }
    }

    #[test]
    fn group_by_i64_forced_spill_parity() {
        let n = 4_000usize;
        let keys: Vec<i64> = (0..n)
            .map(|i| {
                let raw = ((i * 53 + 7) % 900) as i64;
                if i % 2 == 0 {
                    raw - 450
                } else {
                    raw
                }
            })
            .collect();
        let vals: Vec<f64> = (0..n).map(|i| ((i * 11) % 500 + 1) as f64).collect();
        let want = ref_group_by_i64(&keys, &vals);

        let cfg = SpillConfig {
            memory_limit_bytes: 4 * 1024,
            max_partitions: 8,
            spill_dir: None,
        };
        let got = spill_group_by_i64_sum_count(&keys, &vals, cfg).unwrap();
        assert_eq!(got, want);
    }

    #[test]
    fn group_by_skewed_distinct_keys_trigger_recursive_partitioning() {
        let parent = TempSpillDir::create(None).unwrap();
        // 1,500 distinct keys with heavy repetition on key 0, tiny budget forces
        // recursive re-partitioning across multiple depths.
        let mut keys = Vec::with_capacity(4_000);
        let mut vals = Vec::with_capacity(4_000);
        for i in 0..2_500 {
            keys.push(0.0);
            vals.push((i % 10 + 1) as f64);
        }
        for i in 1..=1_500 {
            keys.push(i as f64);
            vals.push((i % 17 + 1) as f64);
        }
        let want = ref_group_by_f64(&keys, &vals);

        let cfg = SpillConfig {
            memory_limit_bytes: 4 * 1024,
            max_partitions: 4,
            spill_dir: Some(parent.path().to_path_buf()),
        };
        let got = spill_group_by_sum_count(&keys, &vals, cfg).unwrap();
        assert_agg_bits_eq(&got, &want);
        assert_dir_empty(parent.path());
    }

    #[test]
    fn group_by_validation_and_tiny_budget_errors() {
        let cfg = SpillConfig::default();
        assert!(matches!(
            spill_group_by_sum_count(&[1.0, 2.0], &[1.0], cfg.clone()),
            Err(SpillError::LengthMismatch { .. })
        ));
        assert!(matches!(
            spill_group_by_sum_count(
                &[1.0],
                &[1.0],
                SpillConfig {
                    memory_limit_bytes: 0,
                    ..cfg.clone()
                }
            ),
            Err(SpillError::InvalidConfig { .. })
        ));
        assert!(matches!(
            spill_group_by_sum_count(
                &[1.0],
                &[1.0],
                SpillConfig {
                    max_partitions: 1,
                    ..cfg.clone()
                }
            ),
            Err(SpillError::InvalidConfig { .. })
        ));
        // Smaller than one hash-table entry fails cleanly.
        assert!(matches!(
            spill_group_by_sum_count(
                &[1.0],
                &[1.0],
                SpillConfig {
                    memory_limit_bytes: 16,
                    ..cfg
                }
            ),
            Err(SpillError::MemoryBudgetExceeded { .. })
        ));
    }

    #[test]
    fn hash_join_empty_single_neg_zero_and_nan() {
        let cfg = SpillConfig {
            memory_limit_bytes: 4096,
            max_partitions: 8,
            spill_dir: None,
        };
        assert_eq!(
            spill_hash_join_pairs(&[], &[1.0], cfg.clone()).unwrap(),
            vec![]
        );
        assert_eq!(
            spill_hash_join_pairs(&[1.0], &[], cfg.clone()).unwrap(),
            vec![]
        );
        assert_eq!(
            spill_hash_join_pairs(&[], &[], cfg.clone()).unwrap(),
            vec![]
        );
        assert_eq!(
            spill_hash_join_pairs(&[5.0], &[5.0], cfg.clone()).unwrap(),
            vec![(0, 0)]
        );
        // -0.0 joins 0.0; identical NaN bit patterns join under canon_bits.
        let nan_a = f64::from_bits(0x7FF8_0000_0000_0001);
        let nan_b = f64::from_bits(0x7FF8_0000_0000_0002);
        let left = vec![-0.0, 1.0, nan_a, 2.0, nan_b];
        let right = vec![0.0, nan_a, 3.0, -0.0];
        assert_eq!(
            spill_hash_join_pairs(&left, &right, cfg).unwrap(),
            ref_join(&left, &right)
        );
    }

    #[test]
    fn hash_join_forced_multi_partition_spill_and_duplicates_parity() {
        let parent = TempSpillDir::create(None).unwrap();
        let left: Vec<f64> = (0..1_200).map(|i| ((i * 7 + 3) % 250) as f64).collect();
        let right: Vec<f64> = (0..900).map(|i| ((i * 11 + 5) % 260) as f64).collect();
        let want = ref_join(&left, &right);
        assert!(want.len() > left.len(), "expected duplicate fan-out");

        for budget in [4 * 1024, 8 * 1024, 16 * 1024, 64 * 1024] {
            let cfg = SpillConfig {
                memory_limit_bytes: budget,
                max_partitions: 8,
                spill_dir: Some(parent.path().to_path_buf()),
            };
            let got = spill_hash_join_pairs(&left, &right, cfg.clone()).unwrap();
            assert_eq!(got, want, "budget={budget}");
            assert_dir_empty(parent.path());

            // Also verify swapped argument order (build side flips).
            let got_swapped = spill_hash_join_pairs(&right, &left, cfg).unwrap();
            let mut want_swapped: Vec<(u32, u32)> = want.iter().map(|&(l, r)| (r, l)).collect();
            want_swapped.sort_unstable();
            assert_eq!(got_swapped, want_swapped, "swapped budget={budget}");
            assert_dir_empty(parent.path());
        }
    }

    #[test]
    fn hash_join_skewed_distinct_keys_recursive_repartition_succeeds() {
        let parent = TempSpillDir::create(None).unwrap();
        // 800 unique keys on each side, budget fits ~60 keys -> triggers spill + recursion.
        let left: Vec<f64> = (0..800).map(|i| ((i * 29) % 800) as f64).collect();
        let right: Vec<f64> = (0..800).map(|i| ((i * 31) % 800) as f64).collect();
        let want = ref_join(&left, &right);

        let cfg = SpillConfig {
            memory_limit_bytes: 4 * 1024,
            max_partitions: 3,
            spill_dir: Some(parent.path().to_path_buf()),
        };
        let got = spill_hash_join_pairs(&left, &right, cfg).unwrap();
        assert_eq!(got, want);
        assert_dir_empty(parent.path());
    }

    #[test]
    fn hash_join_unsplittable_skew_fails_cleanly_and_cleans_temp_dir() {
        let parent = TempSpillDir::create(None).unwrap();
        // All 1,000 rows share the exact same key; cannot be split further and
        // exceeds the 4 KiB budget -> must return MemoryBudgetExceeded and leave
        // no temp spill files behind.
        let left = vec![7.0; 1_000];
        let right = vec![7.0; 1_000];
        let cfg = SpillConfig {
            memory_limit_bytes: 4 * 1024,
            max_partitions: 4,
            spill_dir: Some(parent.path().to_path_buf()),
        };
        let res = spill_hash_join_pairs(&left, &right, cfg);
        assert!(
            matches!(res, Err(SpillError::MemoryBudgetExceeded { depth: 1, .. })),
            "expected MemoryBudgetExceeded at depth 1, got {res:?}"
        );
        assert_dir_empty(parent.path());
    }

    #[test]
    fn multi_depth_hash_collision_resalts_and_succeeds() {
        let parent = TempSpillDir::create(None).unwrap();
        let a = 1.0f64.to_bits();
        // Find a distinct key `b` that collides with `a` mod 2 across depths 0..=4
        // and splits cleanly at depth 5.
        let mut b = 2u64;
        loop {
            let collides_0_to_4 =
                (0..=4).all(|d| (hash_key_for_depth(a, d) & 1) == (hash_key_for_depth(b, d) & 1));
            let splits_at_5 = (hash_key_for_depth(a, 5) & 1) != (hash_key_for_depth(b, 5) & 1);
            if b != a && collides_0_to_4 && splits_at_5 {
                break;
            }
            b += 1;
        }
        let keys = vec![f64::from_bits(a), f64::from_bits(b)];
        let vals = vec![10.0, 20.0];

        // 1-entry budget (48 B) forces recursive re-salting past depths 0..=4.
        let got_agg = spill_group_by_sum_count(
            &keys,
            &vals,
            SpillConfig {
                memory_limit_bytes: 48,
                max_partitions: 2,
                spill_dir: Some(parent.path().to_path_buf()),
            },
        )
        .unwrap();
        assert_agg_bits_eq(&got_agg, &ref_group_by_f64(&keys, &vals));
        assert_dir_empty(parent.path());

        // 1-entry join budget (64 B) also re-salts past depths 0..=4 and joins cleanly.
        let got_join = spill_hash_join_pairs(
            &keys,
            &[f64::from_bits(b), f64::from_bits(a)],
            SpillConfig {
                memory_limit_bytes: 64,
                max_partitions: 2,
                spill_dir: Some(parent.path().to_path_buf()),
            },
        )
        .unwrap();
        assert_eq!(
            got_join,
            ref_join(&keys, &[f64::from_bits(b), f64::from_bits(a)])
        );
        assert_dir_empty(parent.path());
    }

    #[test]
    fn temp_spill_dir_deleted_on_drop_success_and_error() {
        let created_path = {
            let guard = TempSpillDir::create(None).unwrap();
            let p = guard.path().to_path_buf();
            assert!(p.exists());
            fs::write(p.join("part-0.bin"), b"test-data").unwrap();
            p
        };
        assert!(
            !created_path.exists(),
            "temp spill dir must be deleted on drop"
        );

        // Verify cleanup when unwinding through early error return.
        let err_path = {
            let mut saved = PathBuf::new();
            let res: Result<(), SpillError> = (|| {
                let guard = TempSpillDir::create(None)?;
                saved = guard.path().to_path_buf();
                fs::write(saved.join("part-err.bin"), b"partial").unwrap();
                Err(SpillError::InvalidConfig {
                    reason: "simulated",
                })
            })();
            assert!(res.is_err());
            saved
        };
        assert!(
            !err_path.exists(),
            "temp spill dir must be deleted on error path drop"
        );
    }
}
