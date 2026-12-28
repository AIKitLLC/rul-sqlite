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

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::mem::size_of;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::canon_bits;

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

/// Minimum flat `AggTable` capacity (2 slots * 24 B = 48 B, holds 1 key at 75% load).
const AGG_MIN_TABLE_SLOTS: usize = 2;
/// Cap initial partition `AggTable` pre-allocation so duplicate-heavy partitions
/// under huge budgets do not eagerly allocate tens of MiB (still grows on demand).
const AGG_INIT_PART_SLOTS_CAP: usize = 65_536;
/// Minimum flat `JoinBuildTable` capacity (2 slots * 16 B = 32 B, holds 1 key at 75% load).
const JOIN_MIN_TABLE_SLOTS: usize = 2;
/// Minimum accepted join memory budget matching the public contract (64 B).
const JOIN_MIN_ENTRY_BYTES: usize = 64;
/// Cap initial partition `JoinBuildTable` pre-allocation similarly.
const JOIN_INIT_PART_SLOTS_CAP: usize = 65_536;
/// Sentinel indicating an unoccupied slot in `JoinBuildTable::slots`.
const JOIN_SLOT_EMPTY: u32 = u32::MAX;
/// Sentinel indicating an occupied slot with no overflow duplicate chain.
const JOIN_DUP_NONE: u32 = u32::MAX - 1;
/// Maximum read buffer size for chunked partition scans.
const MAX_READ_BUF_BYTES: usize = 256 * 1024;
/// Threshold above which partition files are opened on demand during flush to
/// avoid hitting low process `ulimit -n` file descriptor limits.
const MAX_CACHED_OPEN_FILES: usize = 64;
/// Base-case cutoff for in-place American Flag MSB radix sort.
const RADIX_SORT_SMALL_LEN: usize = 256;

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

/// Helper avoiding integer division on power-of-two partition counts.
#[derive(Clone, Copy)]
struct Partitioner {
    count: usize,
    mask: usize,
    is_pow2: bool,
}

impl Partitioner {
    #[inline]
    fn new(count: usize) -> Self {
        Self {
            count,
            mask: count.wrapping_sub(1),
            is_pow2: count.is_power_of_two(),
        }
    }

    #[inline]
    fn bucket(self, hash: u64) -> usize {
        if self.is_pow2 {
            (hash as usize) & self.mask
        } else {
            (hash as usize) % self.count
        }
    }
}

#[inline]
fn max_pow2_slots(budget_bytes: usize, slot_bytes: usize, min_slots: usize) -> usize {
    let raw = budget_bytes / slot_bytes;
    if raw < min_slots {
        return 0;
    }
    let shift = usize::BITS - 1 - raw.leading_zeros();
    1usize << shift
}

#[inline]
fn desired_pow2_slots(records: usize, max_slots: usize, min_slots: usize) -> usize {
    // Target <= 75% load factor: cap >= ceil(records * 4 / 3).
    let needed = records.saturating_mul(4).div_ceil(3).max(min_slots);
    if needed >= max_slots {
        max_slots
    } else {
        needed.next_power_of_two().min(max_slots)
    }
}

#[inline]
fn choose_num_partitions(max_partitions: usize, budget_bytes: usize, record_bytes: usize) -> usize {
    let max_by_budget = (budget_bytes / record_bytes).max(2);
    max_partitions.min(max_by_budget).max(2)
}

#[inline]
fn read_buf_bytes(budget_bytes: usize, record_bytes: usize) -> usize {
    (budget_bytes / 8).clamp(record_floor(record_bytes), MAX_READ_BUF_BYTES)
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

/// Flat open-addressed aggregation table (`count == 0` denotes an empty slot).
///
/// Uses a single contiguous `Vec<AggSlot>` (24 B/slot, no padding, 0 `unsafe`),
/// 75% max load factor, and depth-salted SplitMix64 hashing so depth-`d` tables
/// never correlate with depth-`(d - 1)` partition buckets.
#[derive(Clone, Copy)]
struct AggSlot {
    key: u64,
    count: i64,
    sum: f64,
}

impl AggSlot {
    const EMPTY: Self = Self {
        key: 0,
        count: 0,
        sum: 0.0,
    };
}

struct AggTable {
    slots: Vec<AggSlot>,
    len: usize,
    max_load: usize,
    depth: usize,
}

impl AggTable {
    fn new() -> Self {
        Self {
            slots: Vec::new(),
            len: 0,
            max_load: 0,
            depth: 0,
        }
    }

    fn reset(&mut self, initial_slots: usize, depth: usize) {
        self.depth = depth;
        self.len = 0;
        if self.slots.len() != initial_slots {
            self.slots.clear();
            self.slots.resize(initial_slots, AggSlot::EMPTY);
        } else {
            self.slots.fill(AggSlot::EMPTY);
        }
        self.max_load = (initial_slots * 3) / 4;
    }

    fn release(&mut self) {
        self.slots = Vec::new();
        self.len = 0;
        self.max_load = 0;
    }

    #[inline]
    fn len(&self) -> usize {
        self.len
    }

    #[inline]
    fn estimated_bytes(&self) -> usize {
        self.slots.len().saturating_mul(size_of::<AggSlot>())
    }

    fn try_grow(&mut self, budget_bytes: usize) -> bool {
        let old_cap = self.slots.len();
        let Some(next_cap) = old_cap.checked_mul(2) else {
            return false;
        };
        let Some(next_bytes) = next_cap.checked_mul(size_of::<AggSlot>()) else {
            return false;
        };
        if next_bytes > budget_bytes {
            return false;
        }
        let mut new_slots = vec![AggSlot::EMPTY; next_cap];
        let mask = next_cap - 1;
        let depth = self.depth;
        for slot in self.slots.drain(..) {
            if slot.count == 0 {
                continue;
            }
            let mut idx = (hash_key_for_depth(slot.key, depth) as usize) & mask;
            while new_slots[idx].count != 0 {
                idx = (idx + 1) & mask;
            }
            new_slots[idx] = slot;
        }
        self.slots = new_slots;
        self.max_load = (next_cap * 3) / 4;
        true
    }

    /// Inserts or merges `(key, count, sum)` (requires `count >= 1`).
    /// Returns `false` if inserting a new distinct key would exceed `budget_bytes`.
    #[inline]
    fn insert_or_add(&mut self, key: u64, count: i64, sum: f64, budget_bytes: usize) -> bool {
        let mut mask = self.slots.len() - 1;
        let mut idx = (hash_key_for_depth(key, self.depth) as usize) & mask;
        loop {
            let slot = &mut self.slots[idx];
            if slot.count == 0 {
                if self.len >= self.max_load {
                    if !self.try_grow(budget_bytes) {
                        return false;
                    }
                    // Re-probe in the grown table.
                    mask = self.slots.len() - 1;
                    idx = (hash_key_for_depth(key, self.depth) as usize) & mask;
                    while self.slots[idx].count != 0 {
                        idx = (idx + 1) & mask;
                    }
                }
                self.slots[idx] = AggSlot { key, count, sum };
                self.len += 1;
                return true;
            }
            if slot.key == key {
                slot.count += count;
                slot.sum += sum;
                return true;
            }
            idx = (idx + 1) & mask;
        }
    }

    fn drain_into_writer(
        &mut self,
        writer: &mut PartitionWriter,
        part: Partitioner,
        depth: usize,
    ) -> Result<(), SpillError> {
        for slot in self.slots.drain(..) {
            if slot.count != 0 {
                let p = part.bucket(hash_key_for_depth(slot.key, depth));
                writer.push_agg(p, slot.key, slot.count, slot.sum)?;
            }
        }
        self.len = 0;
        self.max_load = 0;
        Ok(())
    }

    fn emit_into<T>(&self, out: &mut Vec<T>, to_row: fn(u64, i64, f64) -> T) {
        for slot in &self.slots {
            if slot.count != 0 {
                out.push(to_row(slot.key, slot.count, slot.sum));
            }
        }
    }
}

/// Flat open-addressed Grace Hash Join build table with zero per-key heap
/// allocations for unique keys and contiguous 4 B/row storage for duplicates.
///
/// The first row for each distinct key lives inline in `slots` (16 B/slot,
/// 1 cache miss on lookup for unique keys). Only keys with >= 2 rows allocate
/// a contiguous `Vec<u32>` inside `dup_lists` (4 B/row, no linked-list chasing).
#[derive(Clone, Copy)]
struct JoinSlot {
    key: u64,
    row: u32,
    next: u32,
}

impl JoinSlot {
    const EMPTY: Self = Self {
        key: 0,
        row: 0,
        next: JOIN_SLOT_EMPTY,
    };
}

struct JoinBuildTable {
    slots: Vec<JoinSlot>,
    dup_lists: Vec<Vec<u32>>,
    dup_bytes: usize,
    len: usize,
    max_load: usize,
    depth: usize,
}

enum DupCap {
    Failed,
    Unchanged,
    Rehashed,
}

impl JoinBuildTable {
    fn new() -> Self {
        Self {
            slots: Vec::new(),
            dup_lists: Vec::new(),
            dup_bytes: 0,
            len: 0,
            max_load: 0,
            depth: 0,
        }
    }

    fn reset(&mut self, initial_slots: usize, depth: usize, _budget_bytes: usize) {
        self.depth = depth;
        self.len = 0;
        if self.dup_lists.capacity() > 0 {
            self.dup_lists = Vec::new();
        }
        self.dup_bytes = 0;
        if self.slots.len() != initial_slots {
            self.slots.clear();
            self.slots.resize(initial_slots, JoinSlot::EMPTY);
        } else {
            self.slots.fill(JoinSlot::EMPTY);
        }
        self.max_load = (initial_slots * 3) / 4;
    }

    fn release(&mut self) {
        self.slots = Vec::new();
        self.dup_lists = Vec::new();
        self.dup_bytes = 0;
        self.len = 0;
        self.max_load = 0;
    }

    #[inline]
    fn dup_overhead_bytes(&self) -> usize {
        self.dup_lists
            .capacity()
            .saturating_mul(size_of::<Vec<u32>>())
            .saturating_add(self.dup_bytes)
    }

    #[inline]
    fn estimated_bytes(&self) -> usize {
        self.slots
            .len()
            .saturating_mul(size_of::<JoinSlot>())
            .saturating_add(self.dup_overhead_bytes())
    }

    fn rehash_slots(&mut self, next_cap: usize) {
        let mut new_slots = vec![JoinSlot::EMPTY; next_cap];
        let mask = next_cap - 1;
        let depth = self.depth;
        for slot in self.slots.drain(..) {
            if slot.next == JOIN_SLOT_EMPTY {
                continue;
            }
            let mut idx = (hash_key_for_depth(slot.key, depth) as usize) & mask;
            while new_slots[idx].next != JOIN_SLOT_EMPTY {
                idx = (idx + 1) & mask;
            }
            new_slots[idx] = slot;
        }
        self.slots = new_slots;
        self.max_load = (next_cap * 3) / 4;
    }

    fn try_grow_slots(&mut self, budget_bytes: usize) -> bool {
        let old_cap = self.slots.len();
        let Some(next_cap) = old_cap.checked_mul(2) else {
            return false;
        };
        let dup_total = self.dup_overhead_bytes();
        let Some(next_slot_bytes) = next_cap.checked_mul(size_of::<JoinSlot>()) else {
            return false;
        };
        if next_slot_bytes.saturating_add(dup_total) > budget_bytes {
            return false;
        }
        self.rehash_slots(next_cap);
        true
    }

    /// Ensures `extra_bytes` fit within `budget_bytes`, shrinking over-provisioned
    /// empty hash slots first on duplicate-heavy partitions.
    fn ensure_dup_budget(&mut self, extra_bytes: usize, budget_bytes: usize) -> DupCap {
        if self.estimated_bytes().saturating_add(extra_bytes) <= budget_bytes {
            return DupCap::Unchanged;
        }
        let min_cap = desired_pow2_slots(self.len, self.slots.len(), JOIN_MIN_TABLE_SLOTS);
        if min_cap < self.slots.len() {
            self.rehash_slots(min_cap);
            if self.estimated_bytes().saturating_add(extra_bytes) <= budget_bytes {
                return DupCap::Rehashed;
            }
        }
        DupCap::Failed
    }

    #[inline]
    fn re_find_occupied(&self, key: u64) -> usize {
        let mask = self.slots.len() - 1;
        let mut idx = (hash_key_for_depth(key, self.depth) as usize) & mask;
        while self.slots[idx].next == JOIN_SLOT_EMPTY || self.slots[idx].key != key {
            idx = (idx + 1) & mask;
        }
        idx
    }

    #[inline]
    fn try_insert(&mut self, key: u64, row: u32, budget_bytes: usize) -> bool {
        let mut mask = self.slots.len() - 1;
        let mut idx = (hash_key_for_depth(key, self.depth) as usize) & mask;
        loop {
            let next_tag = self.slots[idx].next;
            if next_tag == JOIN_SLOT_EMPTY {
                if self.len >= self.max_load {
                    if !self.try_grow_slots(budget_bytes) {
                        return false;
                    }
                    mask = self.slots.len() - 1;
                    idx = (hash_key_for_depth(key, self.depth) as usize) & mask;
                    while self.slots[idx].next != JOIN_SLOT_EMPTY {
                        idx = (idx + 1) & mask;
                    }
                }
                self.slots[idx] = JoinSlot {
                    key,
                    row,
                    next: JOIN_DUP_NONE,
                };
                self.len += 1;
                return true;
            }
            if self.slots[idx].key == key {
                if next_tag == JOIN_DUP_NONE {
                    if self.dup_lists.len() >= JOIN_DUP_NONE as usize {
                        return false;
                    }
                    let extra_header = if self.dup_lists.len() == self.dup_lists.capacity() {
                        let old_cap = self.dup_lists.capacity();
                        let next_cap = if old_cap == 0 {
                            1
                        } else {
                            old_cap.saturating_mul(2)
                        };
                        next_cap
                            .saturating_sub(old_cap)
                            .saturating_mul(size_of::<Vec<u32>>())
                    } else {
                        0
                    };
                    let init_list_cap = 4usize;
                    let extra_bytes = extra_header.saturating_add(init_list_cap * size_of::<u32>());
                    match self.ensure_dup_budget(extra_bytes, budget_bytes) {
                        DupCap::Failed => return false,
                        DupCap::Unchanged => {}
                        DupCap::Rehashed => idx = self.re_find_occupied(key),
                    }
                    if self.dup_lists.len() == self.dup_lists.capacity() {
                        let old_cap = self.dup_lists.capacity();
                        let next_cap = if old_cap == 0 {
                            1
                        } else {
                            old_cap.saturating_mul(2)
                        };
                        self.dup_lists.reserve_exact(next_cap - old_cap);
                    }
                    let mut list = Vec::with_capacity(init_list_cap);
                    list.push(row);
                    let list_idx = self.dup_lists.len() as u32;
                    self.dup_bytes = self
                        .dup_bytes
                        .saturating_add(list.capacity().saturating_mul(size_of::<u32>()));
                    self.dup_lists.push(list);
                    self.slots[idx].next = list_idx;
                    return true;
                }

                let list_idx = next_tag as usize;
                let (len, old_cap) = {
                    let list = &self.dup_lists[list_idx];
                    (list.len(), list.capacity())
                };
                if len == old_cap {
                    let next_cap = if old_cap == 0 {
                        4
                    } else {
                        old_cap.saturating_mul(2)
                    };
                    let delta_bytes = next_cap
                        .saturating_sub(old_cap)
                        .saturating_mul(size_of::<u32>());
                    if matches!(
                        self.ensure_dup_budget(delta_bytes, budget_bytes),
                        DupCap::Failed
                    ) {
                        return false;
                    }
                    let list = &mut self.dup_lists[list_idx];
                    list.reserve_exact(next_cap - old_cap);
                    self.dup_bytes = self.dup_bytes.saturating_add(
                        list.capacity()
                            .saturating_sub(old_cap)
                            .saturating_mul(size_of::<u32>()),
                    );
                }
                self.dup_lists[list_idx].push(row);
                return true;
            }
            idx = (idx + 1) & mask;
        }
    }

    #[inline]
    fn probe_emit(&self, key: u64, probe_row: u32, build_on_left: bool, out: &mut Vec<(u32, u32)>) {
        let mask = self.slots.len() - 1;
        let mut idx = (hash_key_for_depth(key, self.depth) as usize) & mask;
        loop {
            let slot = &self.slots[idx];
            if slot.next == JOIN_SLOT_EMPTY {
                return;
            }
            if slot.key == key {
                if build_on_left {
                    out.push((slot.row, probe_row));
                } else {
                    out.push((probe_row, slot.row));
                }
                if slot.next != JOIN_DUP_NONE {
                    for &build_row in &self.dup_lists[slot.next as usize] {
                        if build_on_left {
                            out.push((build_row, probe_row));
                        } else {
                            out.push((probe_row, build_row));
                        }
                    }
                }
                return;
            }
            idx = (idx + 1) & mask;
        }
    }
}

/// Bijective mapping from IEEE 754 `f64` bits to ascending `u64` matching `f64::total_cmp`.
#[inline]
fn f64_total_cmp_key(bits: u64) -> u64 {
    let mask = ((bits as i64) >> 63) as u64 | (1u64 << 63);
    bits ^ mask
}

#[inline]
fn i64_sort_key(k: i64) -> u64 {
    (k as u64) ^ (1u64 << 63)
}

#[inline]
fn pair_sort_key(p: &(u32, u32)) -> u64 {
    ((p.0 as u64) << 32) | (p.1 as u64)
}

/// In-place American Flag MSB radix sort using a bijective `u64` sort key.
///
/// Uses only stack-allocated histogram arrays (max 8 recursion levels), zero
/// heap allocations, and zero `unsafe`, guaranteeing deterministic total order
/// in `O(N)` expected time and `O(8 * N)` worst case.
fn radix_sort_u64_inplace<T>(slice: &mut [T], key_of: fn(&T) -> u64) {
    if slice.len() <= RADIX_SORT_SMALL_LEN {
        slice.sort_unstable_by_key(key_of);
        return;
    }
    radix_sort_byte(slice, 56, key_of);
}

fn radix_sort_byte<T>(slice: &mut [T], shift: u32, key_of: fn(&T) -> u64) {
    if slice.len() <= RADIX_SORT_SMALL_LEN {
        slice.sort_unstable_by_key(key_of);
        return;
    }

    let mut counts = [0usize; 256];
    let first_b = ((key_of(&slice[0]) >> shift) & 0xFF) as usize;
    let mut all_same = true;
    for item in slice.iter() {
        let b = ((key_of(item) >> shift) & 0xFF) as usize;
        counts[b] += 1;
        all_same &= b == first_b;
    }

    if all_same {
        if shift >= 8 {
            radix_sort_byte(slice, shift - 8, key_of);
        }
        return;
    }

    let mut starts = [0usize; 256];
    let mut next = [0usize; 256];
    let mut ends = [0usize; 256];
    let mut offset = 0usize;
    for b in 0..256 {
        starts[b] = offset;
        next[b] = offset;
        offset += counts[b];
        ends[b] = offset;
    }

    for b in 0..256 {
        while next[b] < ends[b] {
            let cur = next[b];
            let target_b = ((key_of(&slice[cur]) >> shift) & 0xFF) as usize;
            if target_b == b {
                next[b] += 1;
            } else {
                let dst = next[target_b];
                slice.swap(cur, dst);
                next[target_b] += 1;
            }
        }
    }

    if shift >= 8 {
        let next_shift = shift - 8;
        for b in 0..256 {
            let s = starts[b];
            let e = ends[b];
            if e - s > 1 {
                radix_sort_byte(&mut slice[s..e], next_shift, key_of);
            }
        }
    }
}

/// Writer that routes packed fixed-size binary records across `num_partitions`
/// files while enforcing a global `buffer_budget_bytes` cap.
///
/// Stores encoded bytes directly per partition (zero intermediate `scratch` copy,
/// zero indirect encode call, zero struct padding on 12-byte join records) and
/// flushes the largest buffered partition when full to double average write size
/// and avoid tiny flushes on skewed inputs.
struct PartitionWriter {
    dir: PathBuf,
    prefix: String,
    num_partitions: usize,
    buffer_budget_bytes: usize,
    record_bytes: usize,
    buffered_bytes: usize,
    buffers: Vec<Vec<u8>>,
    files: Vec<Option<File>>,
    counts: Vec<usize>,
    cache_files: bool,
}

impl PartitionWriter {
    fn new(
        dir: &Path,
        prefix: String,
        num_partitions: usize,
        buffer_budget_bytes: usize,
        record_bytes: usize,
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
            cache_files,
        }
    }

    fn partition_path(&self, part_idx: usize) -> PathBuf {
        self.dir.join(format!("{}-p{part_idx}.bin", self.prefix))
    }

    #[inline]
    fn push_agg(
        &mut self,
        part_idx: usize,
        key: u64,
        count: i64,
        sum: f64,
    ) -> Result<(), SpillError> {
        if self.buffered_bytes.saturating_add(AGG_RECORD_BYTES) > self.buffer_budget_bytes {
            self.flush_largest()?;
        }
        let mut rec = [0u8; AGG_RECORD_BYTES];
        rec[0..8].copy_from_slice(&key.to_le_bytes());
        rec[8..16].copy_from_slice(&count.to_le_bytes());
        rec[16..24].copy_from_slice(&sum.to_le_bytes());
        self.buffers[part_idx].extend_from_slice(&rec);
        self.counts[part_idx] += 1;
        self.buffered_bytes = self.buffered_bytes.saturating_add(AGG_RECORD_BYTES);
        Ok(())
    }

    #[inline]
    fn push_join(&mut self, part_idx: usize, key: u64, row: u32) -> Result<(), SpillError> {
        if self.buffered_bytes.saturating_add(JOIN_RECORD_BYTES) > self.buffer_budget_bytes {
            self.flush_largest()?;
        }
        let mut rec = [0u8; JOIN_RECORD_BYTES];
        rec[0..8].copy_from_slice(&key.to_le_bytes());
        rec[8..12].copy_from_slice(&row.to_le_bytes());
        self.buffers[part_idx].extend_from_slice(&rec);
        self.counts[part_idx] += 1;
        self.buffered_bytes = self.buffered_bytes.saturating_add(JOIN_RECORD_BYTES);
        Ok(())
    }

    fn flush_largest(&mut self) -> Result<(), SpillError> {
        let mut best_p = 0usize;
        let mut best_len = 0usize;
        for (p, buf) in self.buffers.iter().enumerate() {
            if buf.len() > best_len {
                best_len = buf.len();
                best_p = p;
            }
        }
        if best_len > 0 {
            self.flush_partition(best_p)?;
            self.buffered_bytes = self.buffered_bytes.saturating_sub(best_len);
        }
        Ok(())
    }

    fn flush_all(&mut self) -> Result<(), SpillError> {
        for p in 0..self.num_partitions {
            if !self.buffers[p].is_empty() {
                self.flush_partition(p)?;
            }
        }
        self.buffered_bytes = 0;
        Ok(())
    }

    fn flush_partition(&mut self, p: usize) -> Result<(), SpillError> {
        let buf = &mut self.buffers[p];
        if buf.is_empty() {
            return Ok(());
        }
        if self.cache_files {
            if self.files[p].is_none() {
                let path = self.dir.join(format!("{}-p{p}.bin", self.prefix));
                let file = OpenOptions::new().create(true).append(true).open(&path)?;
                self.files[p] = Some(file);
            }
            if let Some(file) = self.files[p].as_mut() {
                file.write_all(buf)?;
            }
        } else {
            let path = self.dir.join(format!("{}-p{p}.bin", self.prefix));
            let mut file = OpenOptions::new().create(true).append(true).open(&path)?;
            file.write_all(buf)?;
        }
        buf.clear();
        // Release per-partition Vec backing allocation if budget is tight.
        if self.buffer_budget_bytes <= 64 * 1024 {
            buf.shrink_to_fit();
        }
        Ok(())
    }

    fn finish(mut self) -> Result<Vec<Option<PartitionFile>>, SpillError> {
        self.flush_all()?;
        // Explicitly flush and drop all open handles before readers open them.
        for mut file in self.files.drain(..).flatten() {
            file.flush()?;
        }
        debug_assert!(self.record_bytes > 0);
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

/// Chunked reader returning exact multiples of `record_bytes`, reusing a
/// caller-owned byte buffer across sequential partition scans.
struct PartitionReader<'a> {
    file: File,
    record_bytes: usize,
    buf: &'a mut Vec<u8>,
    pos: usize,
    filled: usize,
    eof: bool,
}

impl<'a> PartitionReader<'a> {
    fn open(
        path: &Path,
        record_bytes: usize,
        budget_bytes: usize,
        buf: &'a mut Vec<u8>,
    ) -> Result<Self, SpillError> {
        let file = File::open(path)?;
        let raw_cap = read_buf_bytes(budget_bytes, record_bytes).max(record_bytes);
        let cap = (raw_cap / record_bytes).max(1) * record_bytes;
        if buf.len() != cap {
            buf.clear();
            buf.resize(cap, 0u8);
        }
        Ok(Self {
            file,
            record_bytes,
            buf,
            pos: 0,
            filled: 0,
            eof: false,
        })
    }

    /// Reads the next contiguous batch of complete records (empty slice at EOF).
    fn next_chunk(&mut self) -> Result<&[u8], SpillError> {
        if self.eof {
            return Ok(&[]);
        }
        // Preserve any partial record tail (< record_bytes) at the front.
        let remaining = self.filled - self.pos;
        if remaining > 0 {
            self.buf.copy_within(self.pos..self.filled, 0);
        }
        self.pos = 0;
        self.filled = remaining;

        while self.filled < self.buf.len() {
            let read = self.file.read(&mut self.buf[self.filled..])?;
            if read == 0 {
                self.eof = true;
                break;
            }
            self.filled += read;
        }

        if self.filled == 0 {
            return Ok(&[]);
        }
        let usable = (self.filled / self.record_bytes) * self.record_bytes;
        if usable == 0 || (self.eof && usable != self.filled) {
            return Err(SpillError::InvalidSpillFile {
                reason: "truncated trailing record bytes",
            });
        }

        self.pos = usable;
        Ok(&self.buf[..usable])
    }
}

#[inline]
fn decode_agg_record(bytes: &[u8; AGG_RECORD_BYTES]) -> (u64, i64, f64) {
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
fn decode_join_record(bytes: &[u8; JOIN_RECORD_BYTES]) -> (u64, u32) {
    let key = u64::from_le_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ]);
    let row = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
    (key, row)
}

fn spill_group_by_bits_core<T>(
    len: usize,
    key_at: impl Fn(usize) -> u64,
    value_at: impl Fn(usize) -> f64,
    to_row: fn(u64, i64, f64) -> T,
    config: SpillConfig,
) -> Result<Vec<T>, SpillError> {
    validate_config(&config)?;
    if len == 0 {
        return Ok(Vec::new());
    }

    let max_slots = max_pow2_slots(
        config.memory_limit_bytes,
        size_of::<AggSlot>(),
        AGG_MIN_TABLE_SLOTS,
    );
    if max_slots == 0 {
        return Err(SpillError::MemoryBudgetExceeded {
            depth: 0,
            partition_bytes: AGG_MIN_TABLE_SLOTS * size_of::<AggSlot>(),
            memory_limit_bytes: config.memory_limit_bytes,
        });
    }

    let init_slots = desired_pow2_slots(len.min(64), max_slots, AGG_MIN_TABLE_SLOTS);
    let mut table = AggTable::new();
    table.reset(init_slots, 0);
    let mut spill_idx: Option<usize> = None;

    for i in 0..len {
        let bits = key_at(i);
        let v = value_at(i);
        if !table.insert_or_add(bits, 1, v, config.memory_limit_bytes) {
            spill_idx = Some(i);
            break;
        }
    }

    // Fast path: everything fit in memory with zero disk I/O.
    let Some(resume_idx) = spill_idx else {
        let mut out = Vec::with_capacity(table.len());
        table.emit_into(&mut out, to_row);
        return Ok(out);
    };

    let temp_dir = TempSpillDir::create(config.spill_dir.as_deref())?;
    let num_partitions = choose_num_partitions(
        config.max_partitions,
        config.memory_limit_bytes,
        AGG_RECORD_BYTES,
    );
    let part = Partitioner::new(num_partitions);
    let mut next_id = 0u64;

    // Drain the already-aggregated prefix while keeping combined memory bounded.
    let mut writer = PartitionWriter::new(
        temp_dir.path(),
        format!("agg-d0-s{next_id}"),
        num_partitions,
        (config.memory_limit_bytes / 4).max(AGG_RECORD_BYTES),
        AGG_RECORD_BYTES,
    );
    next_id += 1;

    table.drain_into_writer(&mut writer, part, 0)?;
    table.release();

    // With the initial AggTable released, give the writer the full budget.
    writer.buffer_budget_bytes = config.memory_limit_bytes.max(AGG_RECORD_BYTES);
    for i in resume_idx..len {
        let bits = key_at(i);
        let v = value_at(i);
        let p = part.bucket(hash_key_for_depth(bits, 0));
        writer.push_agg(p, bits, 1, v)?;
    }
    let partitions = writer.finish()?;
    let non_empty: Vec<PartitionFile> = partitions.into_iter().flatten().collect();
    let mut remaining_rows: usize = non_empty.iter().map(|p| p.records).sum();

    let mut out = Vec::new();
    let mut reader_buf = Vec::new();
    for part_file in non_empty {
        aggregate_agg_partition(
            &temp_dir,
            part_file,
            1,
            &config,
            max_slots,
            &mut next_id,
            &mut table,
            &mut reader_buf,
            &mut remaining_rows,
            to_row,
            &mut out,
        )?;
    }
    // TempSpillDir drops here on both Ok and Err, cleaning up all spill files.
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn aggregate_agg_partition<T>(
    temp_dir: &TempSpillDir,
    part: PartitionFile,
    depth: usize,
    config: &SpillConfig,
    max_slots: usize,
    next_id: &mut u64,
    table: &mut AggTable,
    reader_buf: &mut Vec<u8>,
    remaining_rows: &mut usize,
    to_row: fn(u64, i64, f64) -> T,
    out: &mut Vec<T>,
) -> Result<(), SpillError> {
    if max_slots == 0 {
        return Err(SpillError::MemoryBudgetExceeded {
            depth,
            partition_bytes: AGG_MIN_TABLE_SLOTS * size_of::<AggSlot>(),
            memory_limit_bytes: config.memory_limit_bytes,
        });
    }

    let init_cap = if config.memory_limit_bytes > 2 * 1024 * 1024 {
        max_slots.min(AGG_INIT_PART_SLOTS_CAP)
    } else {
        max_slots
    };
    let init_slots = desired_pow2_slots(part.records, init_cap, AGG_MIN_TABLE_SLOTS);
    table.reset(init_slots, depth);

    let mut reader = PartitionReader::open(
        &part.path,
        AGG_RECORD_BYTES,
        config.memory_limit_bytes,
        reader_buf,
    )?;
    let mut overflow: Option<((u64, i64, f64), Vec<u8>)> = None;

    loop {
        let chunk = reader.next_chunk()?;
        if chunk.is_empty() {
            break;
        }
        let mut offset = 0usize;
        for rec_bytes in chunk.as_chunks::<AGG_RECORD_BYTES>().0 {
            let (bits, cnt, sum) = decode_agg_record(rec_bytes);
            if !table.insert_or_add(bits, cnt, sum, config.memory_limit_bytes) {
                let tail_start = offset + AGG_RECORD_BYTES;
                overflow = Some(((bits, cnt, sum), chunk[tail_start..].to_vec()));
                break;
            }
            offset += AGG_RECORD_BYTES;
        }
        if overflow.is_some() {
            break;
        }
    }

    let Some((first_overflow, chunk_tail)) = overflow else {
        drop(reader);
        let _ = fs::remove_file(&part.path);
        *remaining_rows = remaining_rows.saturating_sub(part.records);
        let need = table.len();
        if out.capacity() - out.len() < need {
            let upper = need.saturating_add(*remaining_rows);
            let doubled = out.capacity().saturating_mul(2).saturating_sub(out.len());
            let grow_by = doubled.max(need).min(upper);
            out.reserve_exact(grow_by);
        }
        table.emit_into(out, to_row);
        return Ok(());
    };

    // Partition exceeded budget even after in-memory pre-aggregation.
    let est_partition_bytes = part
        .records
        .saturating_mul(AGG_RECORD_BYTES)
        .max(table.estimated_bytes().saturating_add(size_of::<AggSlot>()));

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
    let partitioner = Partitioner::new(num_partitions);
    let prefix = format!("agg-d{depth}-s{}", *next_id);
    *next_id += 1;
    let mut writer = PartitionWriter::new(
        temp_dir.path(),
        prefix,
        num_partitions,
        (config.memory_limit_bytes / 4).max(AGG_RECORD_BYTES),
        AGG_RECORD_BYTES,
    );

    // Emit partial aggregates gathered before overflow, release table, then stream the rest.
    table.drain_into_writer(&mut writer, partitioner, depth)?;
    table.release();
    writer.buffer_budget_bytes = config.memory_limit_bytes.max(AGG_RECORD_BYTES);

    let p = partitioner.bucket(hash_key_for_depth(first_overflow.0, depth));
    writer.push_agg(p, first_overflow.0, first_overflow.1, first_overflow.2)?;
    for rec_bytes in chunk_tail.as_chunks::<AGG_RECORD_BYTES>().0 {
        let (bits, cnt, sum) = decode_agg_record(rec_bytes);
        let p = partitioner.bucket(hash_key_for_depth(bits, depth));
        writer.push_agg(p, bits, cnt, sum)?;
    }
    loop {
        let chunk = reader.next_chunk()?;
        if chunk.is_empty() {
            break;
        }
        for rec_bytes in chunk.as_chunks::<AGG_RECORD_BYTES>().0 {
            let (bits, cnt, sum) = decode_agg_record(rec_bytes);
            let p = partitioner.bucket(hash_key_for_depth(bits, depth));
            writer.push_agg(p, bits, cnt, sum)?;
        }
    }
    drop(reader);
    let _ = fs::remove_file(&part.path);

    let sub_parts = writer.finish()?;
    let non_empty: Vec<PartitionFile> = sub_parts.into_iter().flatten().collect();
    // Since `max_slots >= 2` (`max_load >= 1`), overflow guarantees at least two
    // distinct keys. A single non-empty bucket here is therefore a depth-local
    // hash collision rather than single-key skew; recurse so `depth + 1` re-salts
    // until split or `MAX_RECURSION_DEPTH` terminates cleanly.
    for sub in non_empty {
        aggregate_agg_partition(
            temp_dir,
            sub,
            depth + 1,
            config,
            max_slots,
            next_id,
            table,
            reader_buf,
            remaining_rows,
            to_row,
            out,
        )?;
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
    let mut rows = spill_group_by_bits_core(
        keys.len(),
        |i| canon_bits(keys[i]),
        |i| values[i],
        |bits, cnt, sum| (f64::from_bits(bits), cnt, sum),
        config,
    )?;
    radix_sort_u64_inplace(&mut rows, |r| f64_total_cmp_key(r.0.to_bits()));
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
    let mut rows = spill_group_by_bits_core(
        keys.len(),
        |i| keys[i] as u64,
        |i| values[i],
        |bits, cnt, sum| (bits as i64, cnt, sum),
        config,
    )?;
    radix_sort_u64_inplace(&mut rows, |r| i64_sort_key(r.0));
    Ok(rows)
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

    if config.memory_limit_bytes < JOIN_MIN_ENTRY_BYTES {
        return Err(SpillError::MemoryBudgetExceeded {
            depth: 0,
            partition_bytes: JOIN_MIN_ENTRY_BYTES,
            memory_limit_bytes: config.memory_limit_bytes,
        });
    }
    let max_slots = max_pow2_slots(
        config.memory_limit_bytes,
        size_of::<JoinSlot>(),
        JOIN_MIN_TABLE_SLOTS,
    );

    // Fast path: try building on the smaller side entirely in memory, unless
    // even the dense duplicate array floor (4 B/row) exceeds the budget.
    let build_on_left = left_keys.len() <= right_keys.len();
    let (build_keys, probe_keys) = if build_on_left {
        (left_keys, right_keys)
    } else {
        (right_keys, left_keys)
    };

    let mut table = JoinBuildTable::new();
    let min_possible_bytes = build_keys.len().saturating_mul(size_of::<u32>());
    if min_possible_bytes <= config.memory_limit_bytes {
        let init_slots =
            desired_pow2_slots(build_keys.len().min(64), max_slots, JOIN_MIN_TABLE_SLOTS);
        table.reset(init_slots, 0, config.memory_limit_bytes);
        let mut fit_in_memory = true;
        for (row, &k) in build_keys.iter().enumerate() {
            if !table.try_insert(canon_bits(k), row as u32, config.memory_limit_bytes) {
                fit_in_memory = false;
                break;
            }
        }

        if fit_in_memory {
            let mut out = Vec::new();
            for (probe_row, &k) in probe_keys.iter().enumerate() {
                table.probe_emit(canon_bits(k), probe_row as u32, build_on_left, &mut out);
            }
            radix_sort_u64_inplace(&mut out, pair_sort_key);
            return Ok(out);
        }

        // Release partial table before allocating spill buffers.
        table.release();
    }

    let temp_dir = TempSpillDir::create(config.spill_dir.as_deref())?;
    let num_partitions = choose_num_partitions(
        config.max_partitions,
        config.memory_limit_bytes,
        JOIN_RECORD_BYTES,
    );
    let partitioner = Partitioner::new(num_partitions);
    let mut next_id = 0u64;

    let left_prefix = format!("join-l-d0-s{next_id}");
    next_id += 1;
    let mut left_writer = PartitionWriter::new(
        temp_dir.path(),
        left_prefix,
        num_partitions,
        config.memory_limit_bytes,
        JOIN_RECORD_BYTES,
    );
    for (row, &k) in left_keys.iter().enumerate() {
        let bits = canon_bits(k);
        let p = partitioner.bucket(hash_key_for_depth(bits, 0));
        left_writer.push_join(p, bits, row as u32)?;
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
    );
    for (row, &k) in right_keys.iter().enumerate() {
        let bits = canon_bits(k);
        let p = partitioner.bucket(hash_key_for_depth(bits, 0));
        right_writer.push_join(p, bits, row as u32)?;
    }
    let right_parts = right_writer.finish()?;

    let mut out = Vec::new();
    let mut reader_buf = Vec::new();
    for (lp, rp) in left_parts.into_iter().zip(right_parts) {
        match (lp, rp) {
            (Some(left_part), Some(right_part)) => {
                join_partition_pair(
                    &temp_dir,
                    left_part,
                    right_part,
                    1,
                    &config,
                    max_slots,
                    &mut next_id,
                    &mut table,
                    &mut reader_buf,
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

    radix_sort_u64_inplace(&mut out, pair_sort_key);
    // TempSpillDir drops here on both Ok and Err, cleaning up all spill files.
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn join_partition_pair(
    temp_dir: &TempSpillDir,
    left_part: PartitionFile,
    right_part: PartitionFile,
    depth: usize,
    config: &SpillConfig,
    max_slots: usize,
    next_id: &mut u64,
    table: &mut JoinBuildTable,
    reader_buf: &mut Vec<u8>,
    out: &mut Vec<(u32, u32)>,
) -> Result<(), SpillError> {
    let build_on_left = left_part.records <= right_part.records;
    let (build_part, probe_part) = if build_on_left {
        (&left_part, &right_part)
    } else {
        (&right_part, &left_part)
    };

    // Leave headroom for duplicate chains on skewed partitions instead of
    // spending the entire budget on empty hash slots upfront.
    let half_max = (max_slots / 2).max(JOIN_MIN_TABLE_SLOTS);
    let init_cap = if config.memory_limit_bytes > 2 * 1024 * 1024 {
        half_max.min(JOIN_INIT_PART_SLOTS_CAP)
    } else {
        half_max
    };
    let init_slots = desired_pow2_slots(build_part.records, init_cap, JOIN_MIN_TABLE_SLOTS);
    table.reset(init_slots, depth, config.memory_limit_bytes);

    let mut build_reader = PartitionReader::open(
        &build_part.path,
        JOIN_RECORD_BYTES,
        config.memory_limit_bytes,
        reader_buf,
    )?;
    let mut fit_in_memory = true;
    loop {
        let chunk = build_reader.next_chunk()?;
        if chunk.is_empty() {
            break;
        }
        for rec_bytes in chunk.as_chunks::<JOIN_RECORD_BYTES>().0 {
            let (bits, row) = decode_join_record(rec_bytes);
            if !table.try_insert(bits, row, config.memory_limit_bytes) {
                fit_in_memory = false;
                break;
            }
        }
        if !fit_in_memory {
            break;
        }
    }
    drop(build_reader);

    if fit_in_memory {
        let mut probe_reader = PartitionReader::open(
            &probe_part.path,
            JOIN_RECORD_BYTES,
            config.memory_limit_bytes,
            reader_buf,
        )?;
        loop {
            let chunk = probe_reader.next_chunk()?;
            if chunk.is_empty() {
                break;
            }
            for rec_bytes in chunk.as_chunks::<JOIN_RECORD_BYTES>().0 {
                let (bits, probe_row) = decode_join_record(rec_bytes);
                table.probe_emit(bits, probe_row, build_on_left, out);
            }
        }
        drop(probe_reader);
        let _ = fs::remove_file(&left_part.path);
        let _ = fs::remove_file(&right_part.path);
        return Ok(());
    }

    let est_build_bytes = table
        .estimated_bytes()
        .max(build_part.records.saturating_mul(JOIN_RECORD_BYTES));
    table.release();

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
    let partitioner = Partitioner::new(num_partitions);

    let (left_sub, left_has_multi_keys) = repartition_join_file(
        temp_dir,
        &left_part,
        "l",
        depth,
        partitioner,
        config.memory_limit_bytes,
        next_id,
        reader_buf,
    )?;
    let (right_sub, right_has_multi_keys) = repartition_join_file(
        temp_dir,
        &right_part,
        "r",
        depth,
        partitioner,
        config.memory_limit_bytes,
        next_id,
        reader_buf,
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
                join_partition_pair(
                    temp_dir,
                    l_child,
                    r_child,
                    depth + 1,
                    config,
                    max_slots,
                    next_id,
                    table,
                    reader_buf,
                    out,
                )?;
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

#[allow(clippy::too_many_arguments)]
fn repartition_join_file(
    temp_dir: &TempSpillDir,
    part: &PartitionFile,
    side_tag: &'static str,
    depth: usize,
    partitioner: Partitioner,
    budget_bytes: usize,
    next_id: &mut u64,
    reader_buf: &mut Vec<u8>,
) -> Result<(Vec<Option<PartitionFile>>, bool), SpillError> {
    let prefix = format!("join-{side_tag}-d{depth}-s{}", *next_id);
    *next_id += 1;
    let mut writer = PartitionWriter::new(
        temp_dir.path(),
        prefix,
        partitioner.count,
        budget_bytes,
        JOIN_RECORD_BYTES,
    );
    let mut reader =
        PartitionReader::open(&part.path, JOIN_RECORD_BYTES, budget_bytes, reader_buf)?;
    let mut first_key: Option<u64> = None;
    let mut has_multiple_keys = false;
    loop {
        let chunk = reader.next_chunk()?;
        if chunk.is_empty() {
            break;
        }
        for rec_bytes in chunk.as_chunks::<JOIN_RECORD_BYTES>().0 {
            let (bits, row) = decode_join_record(rec_bytes);
            match first_key {
                None => first_key = Some(bits),
                Some(first) if bits != first => has_multiple_keys = true,
                Some(_) => {}
            }
            let p = partitioner.bucket(hash_key_for_depth(bits, depth));
            writer.push_join(p, bits, row)?;
        }
    }
    Ok((writer.finish()?, has_multiple_keys))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash_join_pairs;
    use std::collections::HashMap;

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

        // 1-entry join budget (64 B contract floor) also re-salts cleanly.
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

    #[test]
    fn join_build_table_reset_releases_dup_lists_capacity() {
        let budget = 256usize;
        let mut table = JoinBuildTable::new();
        table.reset(2, 0, budget);
        // Partition 1: 3 distinct keys, each duplicated so outer dup_lists allocates.
        for k in 0..3u64 {
            assert!(table.try_insert(k, k as u32, budget));
            assert!(table.try_insert(k, (k + 10) as u32, budget));
        }
        assert!(table.dup_lists.capacity() > 0);

        // Partition 2: reset must drop dup_lists backing vec so all-unique keys
        // can use the full 256 B slot budget (16 slots * 16 B = 256 B).
        table.reset(2, 1, budget);
        assert_eq!(table.dup_overhead_bytes(), 0);
        for k in 0..12u64 {
            assert!(
                table.try_insert(k, k as u32, budget),
                "unique key {k} falsely failed budget after reset"
            );
        }
    }
}
