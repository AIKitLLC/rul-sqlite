//! F1 — per-tile column compression codecs (roadmap F1, issue #5).
//!
//! A column is split into tiles of [`TILE`] rows. At compression time
//! every candidate codec is tried on each tile and the smallest
//! encoding wins; `Raw` is always a candidate, so an incompressible
//! tile never grows beyond its raw bytes plus a small per-tile header
//! (5 bytes in the sidecar format, see `rulite-store`).
//!
//! Codecs:
//! - `Raw` (0): f64 little-endian bit patterns, verbatim.
//! - `Delta` (1): integer-valued columns only. Frame-of-reference
//!   fixed-width lanes: first value as i64, minimum delta as i64,
//!   one lane-size byte (0/1/2/4/8), then each `(delta − min_delta)`
//!   as an unsigned little-endian lane of that size (lane 0 = all
//!   deltas equal, no body — a sequential-id tile is 17 bytes).
//!   Design history, all measured on this dataset: zigzag varint
//!   decode ran 4.5× slower than a plain sum; bit-packed deltas
//!   2.5×; byte-aligned fixed-width lanes decode at load speed and
//!   cost ≤6% more storage than bit-packing here. Eligibility:
//!   every value finite, `v == v.trunc()`, `|v| < 2^53`, and no
//!   `-0.0` (its i64 form would decode to `+0.0`, changing the
//!   bits — such tiles fall through to Gorilla/Raw, which are
//!   bit-exact for every f64).
//! - `DoubleDelta` (2): same eligibility and lanes, applied to
//!   second differences (header: first value, first delta, minimum
//!   second difference, lane size). Earns its keep when the delta
//!   RANGE is wide but second differences are near-constant
//!   (accelerating/quadratic series); on constant-step series plain
//!   Delta already collapses to lane 0 — measured, see unit tests.
//! - `Gorilla` (3): classic Gorilla XOR encoding over the raw f64 bit
//!   patterns (bit stream: 0 = same value; 10 = reuse previous
//!   leading/trailing-zero window; 11 = new window). Bit-exact for
//!   ALL f64 values including NaN payloads and ±0.0, because it works
//!   purely on bits.
//! - `Lz4` (4): `lz4_flex` block compression of the tile's raw LE
//!   bytes. General fallback; bit-exact (it compresses bytes).
//! - `Zstd` (5): `zstd` frame compression of the tile's raw LE bytes,
//!   dictionary-free at fixed level [`ZSTD_LEVEL`] (non-`wasm32`
//!   targets only; `wasm32` keeps the append-only id but omits the C
//!   dependency). Offered only when the current best candidate is not
//!   `Delta`/`DoubleDelta` so fused integer scan paths stay intact
//!   (on `category`, pure size-based selection traded a 2.7% size win
//!   for a ~6.8× Q2 ratio; see issue #37). General fallback; bit-exact
//!   (it compresses bytes).
//!
//! Canonicalisation rule: there is none. Every codec that can be
//! selected for a tile reproduces the tile's f64 bit patterns exactly;
//! Delta/DoubleDelta are simply never selected when they could not
//! (non-integer values, out-of-range magnitudes, `-0.0`).
//!
//! Scan path: [`CompressedColumn::for_each_tile`] decodes ONE tile at
//! a time into a caller-owned reusable buffer — aggregates and
//! filters run inside that tile loop, so the whole decompressed
//! column is never materialised by the scan helpers in this module
//! ([`CompressedColumn::count_sum`], [`filter_count_sum`]).

pub const TILE: usize = 1024;
/// Fixed dictionary-free ZSTD compression level (issue #37).
pub const ZSTD_LEVEL: i32 = 3;
/// Minimum valid zstd compression level.
pub const ZSTD_MIN_LEVEL: i32 = 1;
/// Maximum valid zstd compression level.
pub const ZSTD_MAX_LEVEL: i32 = 22;
/// Minimum configurable zstd `WindowLog` (`1 KiB`).
pub const ZSTD_MIN_WINDOW_LOG: u8 = 10;
/// Maximum configurable zstd `WindowLog` (`128 MiB`).
pub const ZSTD_MAX_WINDOW_LOG: u8 = 27;
/// Default max single-entry in-memory buffer before bundle packing streams via temp file (`8 MiB`).
pub const DEFAULT_MAX_ENTRY_BUFFER_BYTES: usize = 8 * 1024 * 1024;
/// Default max decompressed entry size guard (`256 MiB`, zip-bomb protection).
pub const DEFAULT_MAX_DECOMPRESSED_ENTRY_BYTES: usize = 256 * 1024 * 1024;
/// Default 2025 parallel decode memory budget (`64 MiB`).
pub const DEFAULT_MAX_DECODE_MEMORY_BYTES: usize = 64 * 1024 * 1024;
/// Default 2025 upper bound on implicit auto-detected worker threads.
pub const DEFAULT_MAX_THREADS_2025: usize = 8;
/// Default chunk size (`2 MiB`) for chunked parallel zstd frames (`RULZ`).
pub const DEFAULT_PARALLEL_CHUNK_BYTES: usize = 2 * 1024 * 1024;
/// Minimum allowed chunk size (`64 KiB`) for `RULZ` chunked parallel zstd.
pub const MIN_PARALLEL_CHUNK_BYTES: usize = 64 * 1024;
/// Maximum allowed chunk size (`64 MiB`) for `RULZ` chunked parallel zstd.
pub const MAX_PARALLEL_CHUNK_BYTES: usize = 64 * 1024 * 1024;
/// 4-byte magic prefix for independent chunked parallel zstd frames.
pub const CHUNKED_ZSTD_MAGIC: &[u8; 4] = b"RULZ";

/// Named compression profile balancing wire size, CPU speed, and memory vitals.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CompressionProfile {
    /// Disable compression (`Raw` tiles / uncompressed bundle entries).
    None,
    /// Lowest latency preset (`zstd` level 1, `1 MiB` window).
    Fast,
    /// Default balanced preset matching historical `ZSTD_LEVEL = 3` (`2 MiB` window).
    Balanced,
    /// High-ratio WAN / object-store transfer preset (`zstd` level 19, `4 MiB` window, `2 MiB` parallel chunks).
    MaxTransfer,
    /// Maximum transfer compression preset (`zstd` level 22, `8 MiB` window, `4 MiB` parallel chunks).
    Ultra,
}

/// Composable, memory-bounded compression configuration shared across
/// `rulite-columns`, `rulite-store`, and `rulite-interchange`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CompressionConfig {
    /// Preset label (`None` disables compression).
    pub profile: CompressionProfile,
    /// Zstd compression level (`0` for `None`, `1..=22` when enabled).
    pub zstd_level: i32,
    /// Base-2 logarithm of the zstd sliding window (`10..=27`, bounding decoder RAM).
    pub window_log: u8,
    /// When `true`, allows `Zstd` to beat `Delta`/`DoubleDelta` on tile size.
    /// Leave `false` for `Fast`/`Balanced` to preserve fused integer scan paths (#37).
    pub allow_zstd_over_delta: bool,
    /// Minimum additional byte savings required to choose `Zstd` over a simpler encoding.
    pub min_savings_bytes: usize,
    /// Single-entry byte threshold above which `pack_store_dir_to_bundle_with_config`
    /// streams through a bounded-buffer temp file instead of buffering the whole entry in RAM.
    pub max_entry_buffer_bytes: usize,
    /// Maximum allowed uncompressed entry size during decode (zip-bomb guard).
    pub max_decompressed_entry_bytes: usize,
    /// Emit zstd frame content checksums.
    pub include_checksum: bool,
    /// Worker threads for parallel decode/encode (`0` = implicit 2025 auto-detect
    /// clamped by CPU count and `max_decode_memory_bytes`; `>= 1` = explicit pin).
    pub decode_threads: usize,
    /// Total RAM budget across concurrent decoder sliding windows (default `64 MiB`).
    pub max_decode_memory_bytes: usize,
    /// Independent chunk size for parallel zstd (`RULZ`); `0` emits a single standard
    /// zstd frame for full backward compatibility with legacy single-frame readers.
    pub parallel_chunk_bytes: usize,
}

impl Default for CompressionConfig {
    fn default() -> Self {
        Self::balanced()
    }
}

impl CompressionConfig {
    /// Uncompressed preset (`Raw` tiles / raw bundle entries).
    pub const fn none() -> Self {
        Self {
            profile: CompressionProfile::None,
            zstd_level: 0,
            window_log: ZSTD_MIN_WINDOW_LOG,
            allow_zstd_over_delta: false,
            min_savings_bytes: 0,
            max_entry_buffer_bytes: DEFAULT_MAX_ENTRY_BUFFER_BYTES,
            max_decompressed_entry_bytes: DEFAULT_MAX_DECOMPRESSED_ENTRY_BYTES,
            include_checksum: true,
            decode_threads: 0,
            max_decode_memory_bytes: DEFAULT_MAX_DECODE_MEMORY_BYTES,
            parallel_chunk_bytes: 0,
        }
    }

    /// Low-CPU preset (`zstd` level 1, `1 MiB` window, single frame).
    pub const fn fast() -> Self {
        Self {
            profile: CompressionProfile::Fast,
            zstd_level: 1,
            window_log: 20,
            allow_zstd_over_delta: false,
            min_savings_bytes: 64,
            max_entry_buffer_bytes: DEFAULT_MAX_ENTRY_BUFFER_BYTES,
            max_decompressed_entry_bytes: DEFAULT_MAX_DECOMPRESSED_ENTRY_BYTES,
            include_checksum: true,
            decode_threads: 0,
            max_decode_memory_bytes: DEFAULT_MAX_DECODE_MEMORY_BYTES,
            parallel_chunk_bytes: 0,
        }
    }

    /// Default balanced preset (`zstd` level 3, `2 MiB` window, single frame).
    pub const fn balanced() -> Self {
        Self {
            profile: CompressionProfile::Balanced,
            zstd_level: ZSTD_LEVEL,
            window_log: 21,
            allow_zstd_over_delta: false,
            min_savings_bytes: 0,
            max_entry_buffer_bytes: DEFAULT_MAX_ENTRY_BUFFER_BYTES,
            max_decompressed_entry_bytes: DEFAULT_MAX_DECOMPRESSED_ENTRY_BYTES,
            include_checksum: true,
            decode_threads: 0,
            max_decode_memory_bytes: DEFAULT_MAX_DECODE_MEMORY_BYTES,
            parallel_chunk_bytes: 0,
        }
    }

    /// Network-transfer preset (`zstd` level 19, `4 MiB` window, `2 MiB` parallel chunks).
    pub const fn max_transfer() -> Self {
        Self {
            profile: CompressionProfile::MaxTransfer,
            zstd_level: 19,
            window_log: 22,
            allow_zstd_over_delta: true,
            min_savings_bytes: 32,
            max_entry_buffer_bytes: DEFAULT_MAX_ENTRY_BUFFER_BYTES,
            max_decompressed_entry_bytes: DEFAULT_MAX_DECOMPRESSED_ENTRY_BYTES,
            include_checksum: true,
            decode_threads: 0,
            max_decode_memory_bytes: DEFAULT_MAX_DECODE_MEMORY_BYTES,
            parallel_chunk_bytes: DEFAULT_PARALLEL_CHUNK_BYTES,
        }
    }

    /// Maximum-ratio preset (`zstd` level 22, `8 MiB` window, `4 MiB` parallel chunks).
    pub const fn ultra() -> Self {
        Self {
            profile: CompressionProfile::Ultra,
            zstd_level: 22,
            window_log: 23,
            allow_zstd_over_delta: true,
            min_savings_bytes: 0,
            max_entry_buffer_bytes: DEFAULT_MAX_ENTRY_BUFFER_BYTES,
            max_decompressed_entry_bytes: DEFAULT_MAX_DECOMPRESSED_ENTRY_BYTES,
            include_checksum: true,
            decode_threads: 0,
            max_decode_memory_bytes: DEFAULT_MAX_DECODE_MEMORY_BYTES,
            parallel_chunk_bytes: 4 * 1024 * 1024,
        }
    }

    /// Implicitly select a balanced profile from observed link throughput (Mbps).
    pub fn for_link_mbps(mbps: f64) -> Self {
        if !mbps.is_finite() || mbps <= 0.0 {
            Self::balanced()
        } else if mbps < 25.0 {
            Self::max_transfer()
        } else if mbps < 150.0 {
            Self::balanced()
                .with_level(6)
                .with_parallel_chunk_bytes(DEFAULT_PARALLEL_CHUNK_BYTES)
        } else if mbps < 1_000.0 {
            Self::fast().with_parallel_chunk_bytes(DEFAULT_PARALLEL_CHUNK_BYTES)
        } else if mbps < 4_000.0 {
            Self::fast()
        } else {
            Self::none()
        }
    }

    pub const fn with_level(mut self, level: i32) -> Self {
        self.zstd_level = level;
        self
    }

    pub const fn with_window_log(mut self, window_log: u8) -> Self {
        self.window_log = window_log;
        self
    }

    pub const fn with_allow_zstd_over_delta(mut self, allow: bool) -> Self {
        self.allow_zstd_over_delta = allow;
        self
    }

    pub const fn with_min_savings_bytes(mut self, min_savings_bytes: usize) -> Self {
        self.min_savings_bytes = min_savings_bytes;
        self
    }

    pub const fn with_max_entry_buffer_bytes(mut self, max_entry_buffer_bytes: usize) -> Self {
        self.max_entry_buffer_bytes = max_entry_buffer_bytes;
        self
    }

    pub const fn with_max_decompressed_entry_bytes(
        mut self,
        max_decompressed_entry_bytes: usize,
    ) -> Self {
        self.max_decompressed_entry_bytes = max_decompressed_entry_bytes;
        self
    }

    pub const fn with_include_checksum(mut self, include_checksum: bool) -> Self {
        self.include_checksum = include_checksum;
        self
    }

    pub const fn with_decode_threads(mut self, decode_threads: usize) -> Self {
        self.decode_threads = decode_threads;
        self
    }

    pub const fn with_max_decode_memory_bytes(mut self, max_decode_memory_bytes: usize) -> Self {
        self.max_decode_memory_bytes = max_decode_memory_bytes;
        self
    }

    pub const fn with_parallel_chunk_bytes(mut self, parallel_chunk_bytes: usize) -> Self {
        self.parallel_chunk_bytes = parallel_chunk_bytes;
        self
    }

    /// Returns `true` when compression is enabled (`profile != None && zstd_level > 0`).
    pub const fn is_enabled(&self) -> bool {
        !matches!(self.profile, CompressionProfile::None) && self.zstd_level > 0
    }

    /// Upper bound on decoder sliding-window memory in bytes (`1 << window_log`).
    pub const fn estimated_decoder_window_bytes(&self) -> usize {
        if !self.is_enabled() {
            0
        } else {
            let log = if self.window_log > ZSTD_MAX_WINDOW_LOG {
                ZSTD_MAX_WINDOW_LOG
            } else {
                self.window_log
            };
            1usize << log
        }
    }

    /// Effective per-worker window bound, clamped by `parallel_chunk_bytes` when chunked.
    pub const fn effective_chunk_window_bytes(&self) -> usize {
        let win = self.estimated_decoder_window_bytes();
        if self.parallel_chunk_bytes > 0 && self.parallel_chunk_bytes < win {
            self.parallel_chunk_bytes
        } else {
            win
        }
    }

    /// Implicitly resolved worker thread count for parallel decode, clamped by
    /// host CPU cores (`<= 8` when auto) and `max_decode_memory_bytes`.
    pub fn effective_decode_threads(&self) -> usize {
        decode_threads_for_window(self, self.effective_chunk_window_bytes())
    }

    /// Implicitly resolved worker thread count for parallel chunk encoding.
    pub fn effective_encode_threads(&self) -> usize {
        self.effective_decode_threads()
    }

    /// Estimated upper bound on RAM occupied by concurrent decoder windows.
    pub fn estimated_parallel_decode_memory_bytes(&self) -> usize {
        self.effective_decode_threads()
            .saturating_mul(self.effective_chunk_window_bytes())
    }

    /// Validates all parameter bounds fail-closed.
    pub const fn validate(&self) -> Result<(), &'static str> {
        if matches!(self.profile, CompressionProfile::None) {
            if self.zstd_level != 0 {
                return Err("CompressionProfile::None requires zstd_level == 0");
            }
        } else if self.zstd_level < ZSTD_MIN_LEVEL || self.zstd_level > ZSTD_MAX_LEVEL {
            return Err("zstd_level must be in 1..=22 when compression is enabled");
        }
        if self.window_log < ZSTD_MIN_WINDOW_LOG || self.window_log > ZSTD_MAX_WINDOW_LOG {
            return Err("window_log must be in 10..=27");
        }
        if self.max_decompressed_entry_bytes == 0 {
            return Err("max_decompressed_entry_bytes must be > 0");
        }
        if self.max_decode_memory_bytes == 0 {
            return Err("max_decode_memory_bytes must be > 0");
        }
        if self.parallel_chunk_bytes != 0
            && (self.parallel_chunk_bytes < MIN_PARALLEL_CHUNK_BYTES
                || self.parallel_chunk_bytes > MAX_PARALLEL_CHUNK_BYTES)
        {
            return Err("parallel_chunk_bytes must be 0 or in 64 KiB..=64 MiB");
        }
        Ok(())
    }
}

fn decode_threads_for_window(cfg: &CompressionConfig, window_bytes: usize) -> usize {
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (cfg, window_bytes);
        1
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let cpu = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
            .clamp(1, DEFAULT_MAX_THREADS_2025);
        let requested = if cfg.decode_threads == 0 {
            cpu
        } else {
            cfg.decode_threads
        };
        let win = window_bytes.max(64 * 1024);
        let mem_cap = (cfg.max_decode_memory_bytes / win).max(1);
        requested.min(mem_cap).max(1)
    }
}

/// Implicit, non-interactive link-speed tracker that tunes [`CompressionConfig`]
/// from real transfer observations using an EWMA throughput estimator.
#[derive(Clone, Debug)]
pub struct AdaptiveTransferPolicy {
    alpha: f64,
    observed_mbps: Option<f64>,
    samples: u64,
    max_decode_memory_bytes: usize,
    decode_threads: usize,
    max_entry_buffer_bytes: usize,
    allow_chunked: bool,
}

impl Default for AdaptiveTransferPolicy {
    fn default() -> Self {
        Self::new()
    }
}

impl AdaptiveTransferPolicy {
    pub const fn new() -> Self {
        Self {
            alpha: 0.3,
            observed_mbps: None,
            samples: 0,
            max_decode_memory_bytes: DEFAULT_MAX_DECODE_MEMORY_BYTES,
            decode_threads: 0,
            max_entry_buffer_bytes: DEFAULT_MAX_ENTRY_BUFFER_BYTES,
            allow_chunked: true,
        }
    }

    pub const fn with_memory_budget(mut self, max_decode_memory_bytes: usize) -> Self {
        self.max_decode_memory_bytes = max_decode_memory_bytes;
        self
    }

    pub const fn with_decode_threads(mut self, decode_threads: usize) -> Self {
        self.decode_threads = decode_threads;
        self
    }

    pub const fn with_max_entry_buffer_bytes(mut self, max_entry_buffer_bytes: usize) -> Self {
        self.max_entry_buffer_bytes = max_entry_buffer_bytes;
        self
    }

    pub const fn with_allow_chunked(mut self, allow_chunked: bool) -> Self {
        self.allow_chunked = allow_chunked;
        self
    }

    /// Record one completed network transfer observation (ignores zero-byte or zero-duration inputs).
    pub fn observe_transfer(&mut self, bytes: u64, elapsed: std::time::Duration) {
        let secs = elapsed.as_secs_f64();
        if bytes == 0 || !secs.is_finite() || secs <= 0.0 {
            return;
        }
        let sample_mbps = (bytes as f64 * 8.0) / (secs * 1_000_000.0);
        if !sample_mbps.is_finite() || sample_mbps <= 0.0 {
            return;
        }
        self.observed_mbps = Some(match self.observed_mbps {
            Some(prev) => prev * (1.0 - self.alpha) + sample_mbps * self.alpha,
            None => sample_mbps,
        });
        self.samples = self.samples.saturating_add(1);
    }

    pub fn observed_mbps(&self) -> Option<f64> {
        self.observed_mbps
    }

    pub fn samples(&self) -> u64 {
        self.samples
    }

    /// Return the implicitly tuned [`CompressionConfig`] honoring caller clamps.
    pub fn recommend_config(&self) -> CompressionConfig {
        let mut cfg = match self.observed_mbps {
            Some(mbps) => CompressionConfig::for_link_mbps(mbps),
            None => CompressionConfig::balanced(),
        };
        cfg.max_decode_memory_bytes = self.max_decode_memory_bytes;
        cfg.decode_threads = self.decode_threads;
        cfg.max_entry_buffer_bytes = self.max_entry_buffer_bytes;
        if !self.allow_chunked {
            cfg.parallel_chunk_bytes = 0;
        }
        cfg
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum CodecId {
    Raw = 0,
    Delta = 1,
    DoubleDelta = 2,
    Gorilla = 3,
    Lz4 = 4,
    Zstd = 5,
}

impl CodecId {
    pub fn from_u8(v: u8) -> Option<CodecId> {
        Some(match v {
            0 => CodecId::Raw,
            1 => CodecId::Delta,
            2 => CodecId::DoubleDelta,
            3 => CodecId::Gorilla,
            4 => CodecId::Lz4,
            5 => CodecId::Zstd,
            _ => return None,
        })
    }
    pub fn name(self) -> &'static str {
        match self {
            CodecId::Raw => "raw",
            CodecId::Delta => "delta",
            CodecId::DoubleDelta => "double-delta",
            CodecId::Gorilla => "gorilla",
            CodecId::Lz4 => "lz4",
            CodecId::Zstd => "zstd",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Tile {
    pub codec: CodecId,
    /// Encoded payload (without any framing; framing lives in the
    /// store sidecar format or is implicit for in-RAM use).
    pub data: Vec<u8>,
    pub len: usize,
}

#[derive(Clone, Debug, Default)]
pub struct CompressedColumn {
    pub tiles: Vec<Tile>,
    pub len: usize,
}

impl CompressedColumn {
    /// Compress a column, choosing the smallest codec per tile.
    pub fn compress(col: &[f64]) -> CompressedColumn {
        let mut tiles = Vec::with_capacity(col.len().div_ceil(TILE));
        for chunk in col.chunks(TILE) {
            tiles.push(compress_tile(chunk));
        }
        CompressedColumn {
            tiles,
            len: col.len(),
        }
    }

    /// Compress a column using an explicit [`CompressionConfig`].
    pub fn compress_with_config(col: &[f64], cfg: &CompressionConfig) -> CompressedColumn {
        let mut tiles = Vec::with_capacity(col.len().div_ceil(TILE));
        for chunk in col.chunks(TILE) {
            tiles.push(compress_tile_with_config(chunk, cfg));
        }
        CompressedColumn {
            tiles,
            len: col.len(),
        }
    }

    /// Total encoded payload bytes (sum of tile payloads; excludes
    /// per-tile framing, which the store sidecar accounts separately).
    pub fn payload_bytes(&self) -> usize {
        self.tiles.iter().map(|t| t.data.len()).sum()
    }

    /// Encoded bytes including the store sidecar framing:
    /// 21-byte file header + 5 bytes per tile (codec u8 + len u32).
    pub fn framed_bytes(&self) -> usize {
        21 + self.tiles.iter().map(|t| 5 + t.data.len()).sum::<usize>()
    }

    pub fn decode_tile(&self, idx: usize, out: &mut Vec<f64>) {
        let t = &self.tiles[idx];
        decode_tile(t.codec, &t.data, t.len, out);
    }

    /// Full materialisation (tests, store write path, interchange).
    /// Scan paths should prefer [`Self::for_each_tile`].
    pub fn decode_all(&self) -> Vec<f64> {
        let mut out = Vec::with_capacity(self.len);
        let mut buf = Vec::new();
        for t in &self.tiles {
            decode_tile(t.codec, &t.data, t.len, &mut buf);
            out.extend_from_slice(&buf);
        }
        out
    }

    /// Multi-threaded full materialisation of a compressed column (`0 unsafe`),
    /// honoring `cfg.effective_decode_threads()` and falling back to serial
    /// [`Self::decode_all`] on small columns or `wasm32`.
    pub fn decode_all_parallel(&self, cfg: &CompressionConfig) -> Vec<f64> {
        #[cfg(target_arch = "wasm32")]
        {
            let _ = cfg;
            self.decode_all()
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let threads = cfg.effective_decode_threads();
            let all_cheap = self.tiles.iter().all(|t| {
                matches!(
                    t.codec,
                    CodecId::Raw | CodecId::Delta | CodecId::DoubleDelta
                )
            });
            if threads <= 1
                || self.tiles.len() < 16
                || self.len < 16 * TILE
                || (all_cheap && self.len < 64 * TILE)
            {
                return self.decode_all();
            }
            let workers = threads.min(self.tiles.len());
            let tiles_per_worker = self.tiles.len().div_ceil(workers);
            let mut out = vec![0.0f64; self.len];
            let mut rest = out.as_mut_slice();
            let mut work: Vec<(&[Tile], &mut [f64])> = Vec::with_capacity(workers);
            for tile_group in self.tiles.chunks(tiles_per_worker) {
                let rows: usize = tile_group.iter().map(|t| t.len).sum();
                let (head, tail) = rest.split_at_mut(rows);
                rest = tail;
                work.push((tile_group, head));
            }
            debug_assert!(rest.is_empty());
            std::thread::scope(|s| {
                for (tile_group, dst) in work {
                    s.spawn(move || {
                        let mut scratch = Vec::with_capacity(TILE);
                        let mut off = 0usize;
                        for t in tile_group {
                            decode_tile(t.codec, &t.data, t.len, &mut scratch);
                            dst[off..off + t.len].copy_from_slice(&scratch);
                            off += t.len;
                        }
                    });
                }
            });
            out
        }
    }

    /// Decode tile-by-tile into a reusable buffer and call `f` on
    /// each tile slice. Never materialises the whole column.
    pub fn for_each_tile<R>(&self, mut f: impl FnMut(&[f64]) -> R) -> Vec<R> {
        let mut buf = Vec::with_capacity(TILE);
        let mut rs = Vec::with_capacity(self.tiles.len());
        for t in &self.tiles {
            decode_tile(t.codec, &t.data, t.len, &mut buf);
            rs.push(f(&buf));
        }
        rs
    }

    /// COUNT + SUM over the compressed column, tile-at-a-time.
    /// Delta/DoubleDelta tiles take an integer fast path (values are
    /// integers < 2^53 by codec eligibility, so the i128 sum converts
    /// back to f64 exactly for any sum below 2^53 — the dataset
    /// premise of this whole project); other tiles decode into a
    /// reusable buffer. The whole column is never materialised.
    pub fn count_sum(&self) -> (i64, f64) {
        let mut buf = Vec::with_capacity(TILE);
        let mut sum = 0.0f64;
        for t in &self.tiles {
            match t.codec {
                CodecId::Delta | CodecId::DoubleDelta => {
                    sum += delta_tile_sum(&t.data, t.len, t.codec == CodecId::DoubleDelta) as f64;
                }
                _ => {
                    decode_tile(t.codec, &t.data, t.len, &mut buf);
                    for &v in &buf {
                        sum += v;
                    }
                }
            }
        }
        (self.len as i64, sum)
    }

    pub fn codec_histogram(&self) -> Vec<(CodecId, usize)> {
        let mut h: Vec<(CodecId, usize)> = Vec::new();
        for t in &self.tiles {
            match h.iter_mut().find(|(c, _)| *c == t.codec) {
                Some(e) => e.1 += 1,
                None => h.push((t.codec, 1)),
            }
        }
        h
    }
}

/// Fill `out` with the per-row deltas of a Delta payload (row 0's
/// entry is the first value itself). Returns false for non-Delta
/// payloads or malformed headers.
fn delta_series(data: &[u8], len: usize, out: &mut Vec<i64>) -> bool {
    out.clear();
    if len == 0 {
        return true;
    }
    if data.len() < 17 {
        return false;
    }
    let first = i64::from_le_bytes(data[0..8].try_into().unwrap());
    out.push(first);
    if len == 1 {
        return true;
    }
    let min = i64::from_le_bytes(data[8..16].try_into().unwrap());
    let lane = data[16];
    let body = &data[17..];
    let count = len - 1;
    match lane {
        1 => {
            for w in body.as_chunks::<8>().0 {
                let word = u64::from_le_bytes(*w);
                for j in 0..8 {
                    if out.len() > count {
                        break;
                    }
                    out.push(min.wrapping_add(((word >> (8 * j)) & 0xFF) as i64));
                }
            }
            for &b in &body[(count / 8) * 8..count] {
                out.push(min.wrapping_add(b as i64));
            }
        }
        2 => {
            for w in body.as_chunks::<8>().0 {
                let word = u64::from_le_bytes(*w);
                for j in 0..4 {
                    if out.len() > count {
                        break;
                    }
                    out.push(min.wrapping_add(((word >> (16 * j)) & 0xFFFF) as i64));
                }
            }
            for c in body[(count / 4) * 8..]
                .as_chunks::<2>()
                .0
                .iter()
                .take(count % 4)
            {
                out.push(min.wrapping_add(u16::from_le_bytes(*c) as i64));
            }
        }
        0 => {
            out.resize(len, min);
            out[0] = first;
        }
        4 => {
            for c in body.as_chunks::<4>().0.iter().take(count) {
                out.push(min.wrapping_add(u32::from_le_bytes(*c) as i64));
            }
        }
        _ => {
            for c in body.as_chunks::<8>().0.iter().take(count) {
                out.push(min.wrapping_add(u64::from_le_bytes(*c) as i64));
            }
        }
    }
    out.len() == len
}

/// COUNT + SUM of `values` over rows where `filter` == `threshold`,
/// decoding both compressed columns tile-by-tile in lockstep (the
/// Q2 shape). Neither column is ever fully materialised. When both
/// tiles are Delta-encoded the scan is FUSED: deltas are extracted
/// into reusable scratch arrays and both reconstructions run in the
/// filter loop itself — no decoded column buffer is written at all.
pub fn filter_count_sum(
    filter: &CompressedColumn,
    values: &CompressedColumn,
    threshold: f64,
) -> (i64, f64) {
    assert_eq!(
        filter.len, values.len,
        "filter/value column length mismatch"
    );
    let mut fb = Vec::with_capacity(TILE);
    let mut vb = Vec::with_capacity(TILE);
    let mut fd: Vec<i64> = Vec::with_capacity(TILE);
    let mut vd: Vec<i64> = Vec::with_capacity(TILE);
    let (mut cnt, mut sum) = (0i64, 0.0f64);
    for (ft, vt) in filter.tiles.iter().zip(&values.tiles) {
        assert_eq!(ft.len, vt.len, "filter/value tile length mismatch");
        // Integer-domain comparison: exact whenever the threshold
        // is integer-valued (filter values are integers < 2^53 by
        // codec eligibility, so i64 equality == f64 equality).
        let thr_i: Option<i64> =
            if threshold == threshold.trunc() && threshold.abs() < 9_007_199_254_740_992.0 {
                Some(threshold as i64)
            } else {
                None
            };
        if ft.codec == CodecId::Delta
            && vt.codec == CodecId::Delta
            && ft.len > 0
            && ft.data.len() >= 17
            && vt.data.len() >= 17
        {
            if let Some(thr_i) = thr_i {
                // Fused fast path for byte-aligned lane pairs: direct
                // indexing, both reconstructions interleaved in one loop.
                {
                    let (ff, fm, fl) = (
                        i64::from_le_bytes(ft.data[0..8].try_into().unwrap()),
                        i64::from_le_bytes(ft.data[8..16].try_into().unwrap()),
                        ft.data[16],
                    );
                    let (vf, vm, vl) = (
                        i64::from_le_bytes(vt.data[0..8].try_into().unwrap()),
                        i64::from_le_bytes(vt.data[8..16].try_into().unwrap()),
                        vt.data[16],
                    );
                    let (fb2, vb2) = (&ft.data[17..], &vt.data[17..]);
                    let n = ft.len;
                    // Bounds pre-validated once per tile; the fused loops
                    // below then use unchecked indexing (the getters are
                    // only instantiated for lanes 0/1/2).
                    if (fl > 2 || vl > 2)
                        || Some(fb2.len()) != (n - 1).checked_mul(fl as usize)
                        || Some(vb2.len()) != (n - 1).checked_mul(vl as usize)
                    {
                        decode_tile(ft.codec, &ft.data, ft.len, &mut fb);
                        decode_tile(vt.codec, &vt.data, vt.len, &mut vb);
                        for i in 0..fb.len() {
                            if fb[i] == threshold {
                                cnt += 1;
                                sum += vb[i];
                            }
                        }
                        continue;
                    }
                    macro_rules! fused {
                        ($i:ident, $getf:expr, $getv:expr) => {{
                            let (mut cf, mut cv) = (ff, vf);
                            if cf == thr_i {
                                cnt += 1;
                                sum += cv as f64;
                            }
                            for $i in 0..n - 1 {
                                cf = cf.wrapping_add($getf);
                                cv = cv.wrapping_add($getv);
                                if cf == thr_i {
                                    cnt += 1;
                                    sum += cv as f64;
                                }
                            }
                        }};
                    }
                    match (fl, vl) {
                        (1, 1) => fused!(
                            i,
                            fm.wrapping_add(unsafe { *fb2.get_unchecked(i) } as i64),
                            vm.wrapping_add(unsafe { *vb2.get_unchecked(i) } as i64)
                        ),
                        (1, 2) => fused!(
                            i,
                            fm.wrapping_add(unsafe { *fb2.get_unchecked(i) } as i64),
                            vm.wrapping_add(u16::from_le_bytes(unsafe {
                                [*vb2.get_unchecked(2 * i), *vb2.get_unchecked(2 * i + 1)]
                            }) as i64)
                        ),
                        (2, 1) => fused!(
                            i,
                            fm.wrapping_add(u16::from_le_bytes(unsafe {
                                [*fb2.get_unchecked(2 * i), *fb2.get_unchecked(2 * i + 1)]
                            }) as i64),
                            vm.wrapping_add(unsafe { *vb2.get_unchecked(i) } as i64)
                        ),
                        (2, 2) => fused!(
                            i,
                            fm.wrapping_add(u16::from_le_bytes(unsafe {
                                [*fb2.get_unchecked(2 * i), *fb2.get_unchecked(2 * i + 1)]
                            }) as i64),
                            vm.wrapping_add(u16::from_le_bytes(unsafe {
                                [*vb2.get_unchecked(2 * i), *vb2.get_unchecked(2 * i + 1)]
                            }) as i64)
                        ),
                        (0, 1) => fused!(
                            i,
                            fm,
                            vm.wrapping_add(unsafe { *vb2.get_unchecked(i) } as i64)
                        ),
                        (0, 2) => fused!(
                            i,
                            fm,
                            vm.wrapping_add(u16::from_le_bytes(unsafe {
                                [*vb2.get_unchecked(2 * i), *vb2.get_unchecked(2 * i + 1)]
                            }) as i64)
                        ),
                        (1, 0) => fused!(
                            i,
                            fm.wrapping_add(unsafe { *fb2.get_unchecked(i) } as i64),
                            vm
                        ),
                        (2, 0) => fused!(
                            i,
                            fm.wrapping_add(u16::from_le_bytes(unsafe {
                                [*fb2.get_unchecked(2 * i), *fb2.get_unchecked(2 * i + 1)]
                            }) as i64),
                            vm
                        ),
                        (0, 0) => fused!(_i, fm, vm),
                        _ => {
                            // Generic: materialise the delta series first.
                            if !(delta_series(&ft.data, ft.len, &mut fd)
                                && delta_series(&vt.data, vt.len, &mut vd))
                            {
                                decode_tile(ft.codec, &ft.data, ft.len, &mut fb);
                                decode_tile(vt.codec, &vt.data, vt.len, &mut vb);
                                for i in 0..fb.len() {
                                    if fb[i] == threshold {
                                        cnt += 1;
                                        sum += vb[i];
                                    }
                                }
                                continue;
                            }
                            let (mut cf, mut cv) = (fd[0], vd[0]);
                            if cf == thr_i {
                                cnt += 1;
                                sum += cv as f64;
                            }
                            for i in 1..fd.len() {
                                cf = cf.wrapping_add(fd[i]);
                                cv = cv.wrapping_add(vd[i]);
                                if cf == thr_i {
                                    cnt += 1;
                                    sum += cv as f64;
                                }
                            }
                        }
                    }
                    let _ = (ff, vf);
                    continue;
                }
            }
        }
        decode_tile(ft.codec, &ft.data, ft.len, &mut fb);
        decode_tile(vt.codec, &vt.data, vt.len, &mut vb);
        for i in 0..fb.len() {
            if fb[i] == threshold {
                cnt += 1;
                sum += vb[i];
            }
        }
    }
    (cnt, sum)
}

// ---------------------------------------------------------------------------
// Tile encode/decode dispatch
// ---------------------------------------------------------------------------

/// Compress a single tile of up to [`TILE`] values, picking the smallest codec.
///
/// `Zstd` is only evaluated when the best candidate so far is not `Delta` or
/// `DoubleDelta`, keeping fused integer scan paths intact (issue #37).
pub fn compress_tile(chunk: &[f64]) -> Tile {
    let mut best = Tile {
        codec: CodecId::Raw,
        data: encode_raw(chunk),
        len: chunk.len(),
    };
    let mut consider = |codec: CodecId, data: Vec<u8>| {
        if data.len() < best.data.len() {
            best = Tile {
                codec,
                data,
                len: chunk.len(),
            };
        }
    };
    if let Some(d) = encode_delta(chunk) {
        consider(CodecId::Delta, d);
    }
    if let Some(d) = encode_double_delta(chunk) {
        consider(CodecId::DoubleDelta, d);
    }
    consider(CodecId::Gorilla, encode_gorilla(chunk));
    consider(CodecId::Lz4, encode_lz4(chunk));
    #[cfg(not(target_arch = "wasm32"))]
    if !matches!(best.codec, CodecId::Delta | CodecId::DoubleDelta) {
        let data = encode_zstd(chunk);
        if data.len() < best.data.len() {
            best = Tile {
                codec: CodecId::Zstd,
                data,
                len: chunk.len(),
            };
        }
    }
    best
}

/// Compress a single tile of up to [`TILE`] values according to `cfg`.
///
/// - `CompressionProfile::None` emits `CodecId::Raw` directly.
/// - `Zstd` only overrides `Delta`/`DoubleDelta` when `cfg.allow_zstd_over_delta`
///   is `true`, preserving fused integer scan paths on `Fast`/`Balanced` (#37).
/// - Requires `data.len() + cfg.min_savings_bytes < best.data.len()` to pick `Zstd`.
pub fn compress_tile_with_config(chunk: &[f64], cfg: &CompressionConfig) -> Tile {
    if matches!(cfg.profile, CompressionProfile::None) {
        return Tile {
            codec: CodecId::Raw,
            data: encode_raw(chunk),
            len: chunk.len(),
        };
    }
    let mut best = Tile {
        codec: CodecId::Raw,
        data: encode_raw(chunk),
        len: chunk.len(),
    };
    let mut consider = |codec: CodecId, data: Vec<u8>| {
        if data.len() < best.data.len() {
            best = Tile {
                codec,
                data,
                len: chunk.len(),
            };
        }
    };
    if let Some(d) = encode_delta(chunk) {
        consider(CodecId::Delta, d);
    }
    if let Some(d) = encode_double_delta(chunk) {
        consider(CodecId::DoubleDelta, d);
    }
    consider(CodecId::Gorilla, encode_gorilla(chunk));
    consider(CodecId::Lz4, encode_lz4(chunk));
    #[cfg(not(target_arch = "wasm32"))]
    if cfg.is_enabled()
        && cfg.validate().is_ok()
        && (cfg.allow_zstd_over_delta
            || !matches!(best.codec, CodecId::Delta | CodecId::DoubleDelta))
    {
        if let Ok(data) = encode_zstd_with_config(chunk, cfg) {
            if data.len().saturating_add(cfg.min_savings_bytes) < best.data.len() {
                best = Tile {
                    codec: CodecId::Zstd,
                    data,
                    len: chunk.len(),
                };
            }
        }
    }
    best
}

/// Force one codec for a tile (tests / measurement).
pub fn encode_with(codec: CodecId, chunk: &[f64]) -> Option<Vec<u8>> {
    match codec {
        CodecId::Raw => Some(encode_raw(chunk)),
        CodecId::Delta => encode_delta(chunk),
        CodecId::DoubleDelta => encode_double_delta(chunk),
        CodecId::Gorilla => Some(encode_gorilla(chunk)),
        CodecId::Lz4 => Some(encode_lz4(chunk)),
        #[cfg(not(target_arch = "wasm32"))]
        CodecId::Zstd => Some(encode_zstd(chunk)),
        #[cfg(target_arch = "wasm32")]
        CodecId::Zstd => None,
    }
}

pub fn decode_tile(codec: CodecId, data: &[u8], len: usize, out: &mut Vec<f64>) {
    try_decode_tile(codec, data, len, out).expect("invalid internal tile");
}

/// Decode a delta-encoded tile and prefix-sum its values into `u32` posting
/// row ids starting from `*acc`, avoiding any intermediate `Vec<f64>` allocation.
/// Updates `*acc` to the last emitted row id. Falls back to `decode_tile` for
/// non-Delta codecs.
pub fn decode_delta_prefix_u32(
    codec: CodecId,
    data: &[u8],
    len: usize,
    acc: &mut i64,
    out: &mut Vec<u32>,
) {
    if len == 0 {
        return;
    }
    if codec == CodecId::Delta || codec == CodecId::DoubleDelta {
        let mut ibuf = Vec::with_capacity(len);
        decode_delta_i64s(data, len, codec == CodecId::DoubleDelta, &mut ibuf);
        let mut cur = *acc;
        for d in ibuf {
            cur += d;
            out.push(cur as u32);
        }
        *acc = cur;
    } else {
        let mut fbuf = Vec::with_capacity(len);
        decode_tile(codec, data, len, &mut fbuf);
        let mut cur = *acc;
        for d in fbuf {
            cur += d as i64;
            out.push(cur as u32);
        }
        *acc = cur;
    }
}

/// Same as [`decode_delta_prefix_u32`] using caller-owned scratch buffers so
/// repeated per-tile seeks in FTS intersection perform zero heap allocations.
/// Fuses plain `Delta` lane extraction directly into the `u32` prefix sum.
pub fn decode_delta_prefix_u32_scratch(
    codec: CodecId,
    data: &[u8],
    len: usize,
    mut acc: i64,
    ibuf: &mut Vec<i64>,
    fbuf: &mut Vec<f64>,
    out: &mut Vec<u32>,
) -> i64 {
    out.clear();
    if len == 0 {
        return acc;
    }
    if codec == CodecId::Delta {
        out.reserve(len);
        let first = i64::from_le_bytes(data[0..8].try_into().unwrap());
        acc = acc.wrapping_add(first);
        out.push(acc as u32);
        if len == 1 {
            return acc;
        }
        let min = i64::from_le_bytes(data[8..16].try_into().unwrap());
        let lane = data[16];
        let body = &data[17..];
        let count = len - 1;
        let mut prev = first;
        if lane == 1 {
            let mut i = 0;
            for w in body.as_chunks::<8>().0 {
                let word = u64::from_le_bytes(*w);
                for j in 0..8 {
                    if i + j >= count {
                        break;
                    }
                    prev = prev.wrapping_add(min.wrapping_add(((word >> (8 * j)) & 0xFF) as i64));
                    acc = acc.wrapping_add(prev);
                    out.push(acc as u32);
                }
                i += 8;
            }
            for &b in &body[(count / 8) * 8..count] {
                prev = prev.wrapping_add(min.wrapping_add(b as i64));
                acc = acc.wrapping_add(prev);
                out.push(acc as u32);
            }
        } else if lane == 2 {
            let mut i = 0;
            for w in body.as_chunks::<8>().0 {
                let word = u64::from_le_bytes(*w);
                for j in 0..4 {
                    if i + j >= count {
                        break;
                    }
                    prev =
                        prev.wrapping_add(min.wrapping_add(((word >> (16 * j)) & 0xFFFF) as i64));
                    acc = acc.wrapping_add(prev);
                    out.push(acc as u32);
                }
                i += 4;
            }
            for c in body[(count / 4) * 8..]
                .as_chunks::<2>()
                .0
                .iter()
                .take(count % 4)
            {
                prev = prev.wrapping_add(min.wrapping_add(u16::from_le_bytes(*c) as i64));
                acc = acc.wrapping_add(prev);
                out.push(acc as u32);
            }
        } else {
            match lane {
                0 => {
                    for _ in 0..count {
                        prev = prev.wrapping_add(min);
                        acc = acc.wrapping_add(prev);
                        out.push(acc as u32);
                    }
                }
                4 => {
                    for c in body.as_chunks::<4>().0.iter().take(count) {
                        let u = u32::from_le_bytes(*c) as u64;
                        prev = prev.wrapping_add(min.wrapping_add(u as i64));
                        acc = acc.wrapping_add(prev);
                        out.push(acc as u32);
                    }
                }
                _ => {
                    for c in body.as_chunks::<8>().0.iter().take(count) {
                        let u = u64::from_le_bytes(*c);
                        prev = prev.wrapping_add(min.wrapping_add(u as i64));
                        acc = acc.wrapping_add(prev);
                        out.push(acc as u32);
                    }
                }
            }
        }
        return acc;
    }
    if codec == CodecId::DoubleDelta {
        decode_delta_i64s(data, len, true, ibuf);
        for &d in ibuf.iter() {
            acc += d;
            out.push(acc as u32);
        }
    } else {
        decode_tile(codec, data, len, fbuf);
        for &d in fbuf.iter() {
            acc += d as i64;
            out.push(acc as u32);
        }
    }
    acc
}

/// Decode a serialized tile, checking framing before reading fixed-width lanes.
/// Discard the scratch buffer on failure. The caller bounds the row count.
pub fn try_decode_tile(codec: CodecId, data: &[u8], len: usize, out: &mut Vec<f64>) -> Option<()> {
    let result = try_decode_tile_inner(codec, data, len, out);
    if result.is_none() {
        out.clear();
    }
    result
}

fn try_decode_tile_inner(
    codec: CodecId,
    data: &[u8],
    len: usize,
    out: &mut Vec<f64>,
) -> Option<()> {
    out.clear();
    match codec {
        CodecId::Raw => decode_raw_le_bytes(data, len, out)?,
        CodecId::Delta | CodecId::DoubleDelta => {
            if len == 0 {
                return data.is_empty().then_some(());
            }
            let double = codec == CodecId::DoubleDelta;
            let (header, initial) = if double { (25, 2) } else { (17, 1) };
            let width = *data.get(header - 1)? as usize;
            if !matches!(width, 0 | 1 | 2 | 4 | 8)
                || data.len()
                    != len
                        .checked_sub(initial)?
                        .checked_mul(width)?
                        .checked_add(header)?
            {
                return None;
            }
            decode_delta(data, len, out, double);
        }
        CodecId::Gorilla => decode_gorilla(data, len, out)?,
        CodecId::Lz4 => {
            let expected = len.checked_mul(8)?;
            #[cfg(target_endian = "little")]
            {
                use zerocopy::IntoBytes;
                out.resize(len, 0.0);
                match lz4_flex::block::decompress_into(data, out.as_mut_bytes()) {
                    Ok(n) if n == expected => {}
                    _ => return None,
                }
            }
            #[cfg(target_endian = "big")]
            {
                let raw = lz4_flex::block::decompress(data, expected).ok()?;
                decode_raw_le_bytes(&raw, len, out)?;
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        CodecId::Zstd => decode_zstd(data, len, out)?,
        #[cfg(target_arch = "wasm32")]
        CodecId::Zstd => return None,
    }
    (out.len() == len).then_some(())
}

#[test]
fn quality_checked_tiles() {
    let values = [1., 1., 3., 4., 9., 1.];
    let mut out = vec![];
    for codec in [
        CodecId::Raw,
        CodecId::Delta,
        CodecId::DoubleDelta,
        CodecId::Gorilla,
        CodecId::Lz4,
        #[cfg(not(target_arch = "wasm32"))]
        CodecId::Zstd,
    ] {
        let data = encode_with(codec, &values).unwrap();
        try_decode_tile(codec, &data, values.len(), &mut out).unwrap();
        assert_eq!(out, values);
        for n in 0..data.len() {
            assert!(
                try_decode_tile(codec, &data[..n], values.len(), &mut out).is_none(),
                "{codec:?} prefix {n}"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Raw / LZ4
// ---------------------------------------------------------------------------

fn raw_bytes(chunk: &[f64]) -> Vec<u8> {
    let mut b = Vec::with_capacity(chunk.len() * 8);
    for v in chunk {
        b.extend_from_slice(&v.to_le_bytes());
    }
    b
}

fn decode_raw_le_bytes(data: &[u8], len: usize, out: &mut Vec<f64>) -> Option<()> {
    if data.len() != len.checked_mul(8)? {
        return None;
    }
    out.clear();
    out.extend(
        data.as_chunks::<8>()
            .0
            .iter()
            .copied()
            .map(f64::from_le_bytes),
    );
    Some(())
}

fn encode_raw(chunk: &[f64]) -> Vec<u8> {
    raw_bytes(chunk)
}

fn encode_lz4(chunk: &[f64]) -> Vec<u8> {
    lz4_flex::block::compress(&raw_bytes(chunk))
}

#[cfg(not(target_arch = "wasm32"))]
mod zstd_codec {
    use super::{CompressionConfig, ZSTD_LEVEL};
    use std::cell::RefCell;
    use std::io;

    type ConfigKey = (i32, u8, bool);

    thread_local! {
        static COMP: RefCell<zstd::bulk::Compressor<'static>> = RefCell::new({
            let mut c = zstd::bulk::Compressor::new(ZSTD_LEVEL).expect("init zstd compressor");
            c.include_checksum(true).expect("enable zstd frame checksum");
            c
        });
        static CONFIG_COMP: RefCell<(Option<ConfigKey>, zstd::bulk::Compressor<'static>)> =
            RefCell::new((
                None,
                zstd::bulk::Compressor::new(ZSTD_LEVEL).expect("init configurable zstd compressor"),
            ));
        static DECOMP: RefCell<(Option<u32>, zstd::bulk::Decompressor<'static>)> = RefCell::new((
            None,
            zstd::bulk::Decompressor::new().expect("init zstd decompressor"),
        ));
    }

    pub(super) fn encode(src: &[u8]) -> Vec<u8> {
        COMP.with(|c| {
            let mut guard = c.borrow_mut();
            zstd::bulk::Compressor::compress(&mut guard, src).expect("zstd tile compression failed")
        })
    }

    pub(super) fn encode_with_config(src: &[u8], cfg: &CompressionConfig) -> io::Result<Vec<u8>> {
        let key = (cfg.zstd_level, cfg.window_log, cfg.include_checksum);
        CONFIG_COMP.with(|cell| {
            let mut guard = cell.borrow_mut();
            let (cached_key, comp) = &mut *guard;
            if *cached_key != Some(key) {
                comp.set_compression_level(cfg.zstd_level)?;
                comp.set_parameter(zstd::zstd_safe::CParameter::WindowLog(
                    cfg.window_log as u32,
                ))?;
                comp.include_checksum(cfg.include_checksum)?;
                *cached_key = Some(key);
            }
            comp.compress(src)
        })
    }

    pub(super) fn encode_stream<R: io::Read, W: io::Write>(
        reader: &mut R,
        writer: &mut W,
        cfg: &CompressionConfig,
        pledged_src_size: Option<u64>,
    ) -> io::Result<u64> {
        let mut encoder = zstd::stream::write::Encoder::new(writer, cfg.zstd_level)?;
        encoder.set_parameter(zstd::zstd_safe::CParameter::WindowLog(
            cfg.window_log as u32,
        ))?;
        encoder.include_checksum(cfg.include_checksum)?;
        if let Some(size) = pledged_src_size {
            encoder.set_pledged_src_size(Some(size))?;
        }
        let mut buf = vec![0u8; 64 * 1024];
        let mut total = 0u64;
        loop {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            io::Write::write_all(&mut encoder, &buf[..n])?;
            total = total.checked_add(n as u64).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "stream input size overflow")
            })?;
        }
        let _ = encoder.finish()?;
        Ok(total)
    }

    pub(super) fn decode_into(src: &[u8], dst: &mut [u8]) -> Option<usize> {
        decode_into_with_window_log(src, dst, None)
    }

    pub(super) fn decode_into_with_window_log(
        src: &[u8],
        dst: &mut [u8],
        window_log_max: Option<u32>,
    ) -> Option<usize> {
        DECOMP.with(|d| {
            let mut guard = d.borrow_mut();
            let (cached_log, decomp) = &mut *guard;
            if *cached_log != window_log_max {
                decomp
                    .set_parameter(zstd::zstd_safe::DParameter::WindowLogMax(
                        window_log_max.unwrap_or(0),
                    ))
                    .ok()?;
                *cached_log = window_log_max;
            }
            zstd::bulk::Decompressor::decompress_to_buffer(decomp, src, dst).ok()
        })
    }

    pub(super) fn decode_into_vec_with_window_log(
        src: &[u8],
        dst: &mut Vec<u8>,
        window_log_max: Option<u32>,
    ) -> Option<usize> {
        DECOMP.with(|d| {
            let mut guard = d.borrow_mut();
            let (cached_log, decomp) = &mut *guard;
            if *cached_log != window_log_max {
                decomp
                    .set_parameter(zstd::zstd_safe::DParameter::WindowLogMax(
                        window_log_max.unwrap_or(0),
                    ))
                    .ok()?;
                *cached_log = window_log_max;
            }
            zstd::bulk::Decompressor::decompress_to_buffer(decomp, src, dst).ok()
        })
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn encode_zstd(chunk: &[f64]) -> Vec<u8> {
    #[cfg(target_endian = "little")]
    {
        use zerocopy::IntoBytes;
        zstd_codec::encode(chunk.as_bytes())
    }
    #[cfg(target_endian = "big")]
    {
        zstd_codec::encode(&raw_bytes(chunk))
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn encode_zstd_with_config(chunk: &[f64], cfg: &CompressionConfig) -> std::io::Result<Vec<u8>> {
    #[cfg(target_endian = "little")]
    {
        use zerocopy::IntoBytes;
        zstd_compress_bytes_with_config(chunk.as_bytes(), cfg)
    }
    #[cfg(target_endian = "big")]
    {
        zstd_compress_bytes_with_config(&raw_bytes(chunk), cfg)
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn decode_zstd(data: &[u8], len: usize, out: &mut Vec<f64>) -> Option<()> {
    let expected = len.checked_mul(8)?;
    #[cfg(target_endian = "little")]
    {
        use zerocopy::IntoBytes;
        out.resize(len, 0.0);
        match zstd_codec::decode_into(data, out.as_mut_bytes()) {
            Some(n) if n == expected => Some(()),
            _ => {
                out.clear();
                None
            }
        }
    }
    #[cfg(target_endian = "big")]
    {
        let mut raw = vec![0u8; expected];
        let n = zstd_codec::decode_into(data, &mut raw)?;
        if n != expected {
            return None;
        }
        decode_raw_le_bytes(&raw, len, out)
    }
}

/// Compress arbitrary bytes with an LZ4 block (used by `rulite-store` `.cvec`
/// compressed vector columns, issue #304).
pub fn lz4_compress_bytes(src: &[u8]) -> Vec<u8> {
    lz4_flex::block::compress(src)
}

/// Decompress an LZ4 block with an exact known uncompressed byte length.
pub fn lz4_decompress_bytes(src: &[u8], uncompressed_len: usize) -> Option<Vec<u8>> {
    let out = lz4_flex::block::decompress(src, uncompressed_len).ok()?;
    (out.len() == uncompressed_len).then_some(out)
}

/// Decompress an LZ4 block directly into a caller-provided buffer whose length
/// matches the expected uncompressed size. Returns the number of bytes written.
pub fn lz4_decompress_into(src: &[u8], dst: &mut [u8]) -> Option<usize> {
    lz4_flex::block::decompress_into(src, dst).ok()
}

/// Compress arbitrary bytes as a checksummed zstd frame using the crate's
/// thread-local compressor (native only; `zstd` is excluded on `wasm32`).
#[cfg(not(target_arch = "wasm32"))]
pub fn zstd_compress_bytes(src: &[u8]) -> Vec<u8> {
    zstd_codec::encode(src)
}

/// Compress arbitrary bytes using an explicit, validated [`CompressionConfig`]
/// with bounded `window_log` (native only; `zstd` is excluded on `wasm32`).
#[cfg(not(target_arch = "wasm32"))]
pub fn zstd_compress_bytes_with_config(
    src: &[u8],
    cfg: &CompressionConfig,
) -> std::io::Result<Vec<u8>> {
    cfg.validate()
        .map_err(|msg| std::io::Error::new(std::io::ErrorKind::InvalidInput, msg))?;
    if !cfg.is_enabled() {
        return Ok(src.to_vec());
    }
    zstd_codec::encode_with_config(src, cfg)
}

/// Stream `reader` through a bounded-window zstd encoder into `writer` using
/// a 64 KiB buffer, returning exact total uncompressed bytes read.
#[cfg(not(target_arch = "wasm32"))]
pub fn zstd_compress_reader_to_writer<R: std::io::Read, W: std::io::Write>(
    reader: &mut R,
    writer: &mut W,
    cfg: &CompressionConfig,
) -> std::io::Result<u64> {
    zstd_compress_reader_to_writer_with_size(reader, writer, cfg, None)
}

/// Like [`zstd_compress_reader_to_writer`], optionally setting the zstd frame's
/// pledged uncompressed content size so streamed frames match bulk frames.
#[cfg(not(target_arch = "wasm32"))]
pub fn zstd_compress_reader_to_writer_with_size<R: std::io::Read, W: std::io::Write>(
    reader: &mut R,
    writer: &mut W,
    cfg: &CompressionConfig,
    pledged_src_size: Option<u64>,
) -> std::io::Result<u64> {
    cfg.validate()
        .map_err(|msg| std::io::Error::new(std::io::ErrorKind::InvalidInput, msg))?;
    if !cfg.is_enabled() {
        return std::io::copy(reader, writer);
    }
    zstd_codec::encode_stream(reader, writer, cfg, pledged_src_size)
}

/// Clamp `window_log` to `ceil(log2(chunk_size))` so chunked encoders/decoders
/// never allocate a larger sliding window than the chunk itself.
#[inline]
pub fn chunked_window_log(chunk_size: usize, requested: u8) -> u8 {
    let min_log = if chunk_size <= 1 {
        ZSTD_MIN_WINDOW_LOG
    } else {
        (usize::BITS - (chunk_size - 1).leading_zeros()) as u8
    };
    requested.min(min_log.clamp(ZSTD_MIN_WINDOW_LOG, ZSTD_MAX_WINDOW_LOG))
}

/// Compress a slice as a deterministic `RULZ` chunked parallel zstd stream:
/// `b"RULZ" (4 B) || chunk_size (u32 LE) || chunk_count (u32 LE) || raw_len (u64 LE) || [comp_len_i: u32 LE] || [frame_0 || ...]`.
#[cfg(not(target_arch = "wasm32"))]
pub fn zstd_compress_chunked_parallel(
    src: &[u8],
    cfg: &CompressionConfig,
) -> std::io::Result<Vec<u8>> {
    cfg.validate()
        .map_err(|msg| std::io::Error::new(std::io::ErrorKind::InvalidInput, msg))?;
    if !cfg.is_enabled() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "chunked zstd requires compression to be enabled",
        ));
    }
    let chunk_size = cfg.parallel_chunk_bytes;
    if chunk_size < MIN_PARALLEL_CHUNK_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "parallel_chunk_bytes must be >= 64 KiB",
        ));
    }
    let chunk_cfg = cfg.with_window_log(chunked_window_log(chunk_size, cfg.window_log));
    let raw_len = src.len() as u64;
    let chunk_count = if src.is_empty() {
        0usize
    } else {
        src.len().div_ceil(chunk_size)
    };
    let chunk_count_u32 = u32::try_from(chunk_count).map_err(|_| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "chunk count exceeds u32")
    })?;
    let threads = cfg.effective_encode_threads().min(chunk_count.max(1));

    let frames: Vec<Vec<u8>> = if threads <= 1 || chunk_count <= 1 {
        let mut out = Vec::with_capacity(chunk_count);
        for chunk in src.chunks(chunk_size) {
            out.push(zstd_codec::encode_with_config(chunk, &chunk_cfg)?);
        }
        out
    } else {
        let slices: Vec<&[u8]> = src.chunks(chunk_size).collect();
        let per_worker = slices.len().div_ceil(threads);
        let group_results: Vec<std::io::Result<Vec<Vec<u8>>>> = std::thread::scope(|s| {
            let handles: Vec<_> = slices
                .chunks(per_worker)
                .map(|group| {
                    s.spawn(move || -> std::io::Result<Vec<Vec<u8>>> {
                        let mut local = Vec::with_capacity(group.len());
                        for ch in group {
                            local.push(zstd_codec::encode_with_config(ch, &chunk_cfg)?);
                        }
                        Ok(local)
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        let mut merged = Vec::with_capacity(chunk_count);
        for res in group_results {
            merged.extend(res?);
        }
        merged
    };

    let mut body_len = 0usize;
    for f in &frames {
        let _ = u32::try_from(f.len()).map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "compressed chunk exceeds u32",
            )
        })?;
        body_len = body_len.checked_add(f.len()).ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, "chunked body overflow")
        })?;
    }
    let header_len = 20usize
        .checked_add(chunk_count.checked_mul(4).ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, "chunk table overflow")
        })?)
        .ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, "chunk header overflow")
        })?;
    let total_len = header_len.checked_add(body_len).ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidData, "chunked total overflow")
    })?;

    let mut out = Vec::with_capacity(total_len);
    out.extend_from_slice(CHUNKED_ZSTD_MAGIC);
    out.extend_from_slice(&(chunk_size as u32).to_le_bytes());
    out.extend_from_slice(&chunk_count_u32.to_le_bytes());
    out.extend_from_slice(&raw_len.to_le_bytes());
    for f in &frames {
        out.extend_from_slice(&(f.len() as u32).to_le_bytes());
    }
    for f in &frames {
        out.extend_from_slice(f);
    }
    Ok(out)
}

/// Parse and validate a `RULZ` chunked header, returning `(chunk_size, chunk_count, raw_len)`.
pub fn parse_chunked_zstd_header(src: &[u8]) -> std::io::Result<(usize, usize, u64)> {
    if src.len() < 20 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "truncated RULZ header",
        ));
    }
    if &src[0..4] != CHUNKED_ZSTD_MAGIC {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "invalid RULZ magic",
        ));
    }
    let chunk_size = u32::from_le_bytes(src[4..8].try_into().unwrap()) as usize;
    let chunk_count = u32::from_le_bytes(src[8..12].try_into().unwrap()) as usize;
    let raw_len = u64::from_le_bytes(src[12..20].try_into().unwrap());
    if !(MIN_PARALLEL_CHUNK_BYTES..=MAX_PARALLEL_CHUNK_BYTES).contains(&chunk_size) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "RULZ chunk_size out of bounds",
        ));
    }
    let expected_chunks = if raw_len == 0 {
        0u64
    } else {
        raw_len.div_ceil(chunk_size as u64)
    };
    if expected_chunks != chunk_count as u64 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "RULZ chunk_count mismatch",
        ));
    }
    Ok((chunk_size, chunk_count, raw_len))
}

/// Validates a single Zstd frame header and exact compressed boundary before
/// allocating any output buffer. Returns the declared `windowSize`.
#[cfg(not(target_arch = "wasm32"))]
fn validate_zstd_frame(
    frame: &[u8],
    expected_len: usize,
    max_window_log: u8,
    label: &str,
) -> std::io::Result<usize> {
    if max_window_log > ZSTD_MAX_WINDOW_LOG {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{label} max_window_log {max_window_log} exceeds {ZSTD_MAX_WINDOW_LOG}"),
        ));
    }
    let max_allowed_window = 1u64 << max_window_log;
    let hdr = match zstd::zstd_safe::get_frame_header(frame) {
        Ok(zstd::zstd_safe::FrameHeaderStatus::Complete(hdr)) => hdr,
        _ => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("invalid or corrupted {label} zstd frame header"),
            ));
        }
    };
    if hdr.frameType != zstd::zstd_safe::FrameType::ZSTD_frame {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("non-data {label} zstd frame"),
        ));
    }
    if hdr.frameContentSize != zstd::zstd_safe::CONTENTSIZE_UNKNOWN
        && hdr.frameContentSize != expected_len as u64
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("{label} content size mismatch"),
        ));
    }
    if hdr.windowSize > max_allowed_window {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("{label} window exceeds bound"),
        ));
    }
    match zstd::zstd_safe::find_frame_compressed_size(frame) {
        Ok(sz) if sz == frame.len() => {}
        _ => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("invalid or trailing bytes in {label} zstd frame"),
            ));
        }
    }
    Ok(hdr.windowSize as usize)
}

/// Pre-validates a single Zstd frame header (`ZSTD_frame`, content size, window
/// bound, exact frame length) before reserving `expected_len` via
/// `try_reserve_exact`, then decompresses directly into spare capacity without
/// zero-filling (`0 unsafe`).
#[cfg(not(target_arch = "wasm32"))]
pub fn zstd_decompress_frame_checked(
    src: &[u8],
    expected_len: usize,
    max_window_log: u8,
) -> std::io::Result<Vec<u8>> {
    validate_zstd_frame(src, expected_len, max_window_log, "zstd")?;
    if expected_len == 0 {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    out.try_reserve_exact(expected_len).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::OutOfMemory,
            "zstd output allocation failed",
        )
    })?;
    match zstd_codec::decode_into_vec_with_window_log(src, &mut out, Some(max_window_log as u32)) {
        Some(n) if n == expected_len => Ok(out),
        _ => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "invalid or corrupted zstd frame",
        )),
    }
}

/// Decompress a `RULZ` chunked parallel zstd frame fail-closed (`0 unsafe`).
#[cfg(not(target_arch = "wasm32"))]
pub fn zstd_decompress_chunked_parallel(
    src: &[u8],
    max_bytes: usize,
    cfg: &CompressionConfig,
) -> std::io::Result<Vec<u8>> {
    cfg.validate()
        .map_err(|msg| std::io::Error::new(std::io::ErrorKind::InvalidInput, msg))?;
    let (chunk_size, chunk_count, raw_len) = parse_chunked_zstd_header(src)?;
    if raw_len > max_bytes as u64 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("RULZ declares {raw_len} bytes exceeding limit {max_bytes}"),
        ));
    }
    let table_bytes = chunk_count.checked_mul(4).ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidData, "RULZ table overflow")
    })?;
    let table_end = 20usize.checked_add(table_bytes).ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidData, "RULZ table end overflow")
    })?;
    if table_end > src.len() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "truncated RULZ length table",
        ));
    }

    let mut frame_slices: Vec<&[u8]> = Vec::with_capacity(chunk_count);
    let mut off = table_end;
    for i in 0..chunk_count {
        let len_off = 20 + i * 4;
        let clen = u32::from_le_bytes(src[len_off..len_off + 4].try_into().unwrap()) as usize;
        let end = off.checked_add(clen).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "RULZ frame offset overflow",
            )
        })?;
        if end > src.len() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "truncated RULZ chunk payload",
            ));
        }
        frame_slices.push(&src[off..end]);
        off = end;
    }
    if off != src.len() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "trailing bytes after RULZ payload",
        ));
    }
    if raw_len == 0 {
        return Ok(Vec::new());
    }

    let expected_total = usize::try_from(raw_len).map_err(|_| {
        std::io::Error::new(std::io::ErrorKind::InvalidData, "RULZ raw_len overflow")
    })?;

    // Pre-validate every chunk frame header before allocating `out` or spawning threads.
    // This rejects forged `raw_len` bombs, trailing/concatenated frames, skippable frames,
    // and oversized sliding-window claims with zero output allocation.
    let window_log_max = chunked_window_log(chunk_size, ZSTD_MAX_WINDOW_LOG);
    let mut max_frame_win = 0usize;
    let mut remaining = expected_total;
    for &frame in &frame_slices {
        let expected_chunk = remaining.min(chunk_size);
        remaining -= expected_chunk;
        let frame_win = validate_zstd_frame(frame, expected_chunk, window_log_max, "RULZ chunk")?;
        max_frame_win = max_frame_win.max(frame_win);
    }

    let mut out = Vec::new();
    out.try_reserve_exact(expected_total).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::OutOfMemory,
            "RULZ output allocation failed",
        )
    })?;
    let win_opt = Some(window_log_max as u32);
    if chunk_count == 1 {
        // Write directly into `Vec` spare capacity without zero-filling `expected_total`.
        return match zstd_codec::decode_into_vec_with_window_log(frame_slices[0], &mut out, win_opt)
        {
            Some(n) if n == expected_total => Ok(out),
            _ => Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "invalid or corrupted RULZ zstd chunk",
            )),
        };
    }

    out.resize(expected_total, 0);
    // Clamp worker count using the stream's actual frame window bound, not only caller config.
    let threads = decode_threads_for_window(cfg, max_frame_win).min(chunk_count);
    if threads <= 1 {
        for (frame, dst) in frame_slices.iter().zip(out.chunks_mut(chunk_size)) {
            match zstd_codec::decode_into_with_window_log(frame, dst, win_opt) {
                Some(n) if n == dst.len() => {}
                _ => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "invalid or corrupted RULZ zstd chunk",
                    ));
                }
            }
        }
        return Ok(out);
    }

    let per_worker = chunk_count.div_ceil(threads);
    let mut pairs: Vec<(&[u8], &mut [u8])> = frame_slices
        .into_iter()
        .zip(out.chunks_mut(chunk_size))
        .collect();
    let results: Vec<std::io::Result<()>> = std::thread::scope(|s| {
        let mut handles = Vec::new();
        let mut rest = pairs.as_mut_slice();
        while !rest.is_empty() {
            let take = per_worker.min(rest.len());
            let (group, tail) = rest.split_at_mut(take);
            rest = tail;
            handles.push(s.spawn(move || -> std::io::Result<()> {
                for (frame, dst) in group.iter_mut() {
                    match zstd_codec::decode_into_with_window_log(frame, dst, win_opt) {
                        Some(n) if n == dst.len() => {}
                        _ => {
                            return Err(std::io::Error::new(
                                std::io::ErrorKind::InvalidData,
                                "invalid or corrupted RULZ zstd chunk",
                            ));
                        }
                    }
                }
                Ok(())
            }));
        }
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    for r in results {
        r?;
    }
    Ok(out)
}

/// Decompress a zstd frame directly into a caller-provided buffer whose length
/// matches the expected uncompressed size. Returns the number of bytes written.
#[cfg(not(target_arch = "wasm32"))]
pub fn zstd_decompress_into(src: &[u8], dst: &mut [u8]) -> Option<usize> {
    zstd_codec::decode_into(src, dst)
}

// ---------------------------------------------------------------------------
// Delta / DoubleDelta (zigzag varint)
// ---------------------------------------------------------------------------

fn int_eligible(chunk: &[f64]) -> Option<Vec<i64>> {
    let mut out = Vec::with_capacity(chunk.len());
    for &v in chunk {
        // -0.0 excluded: (v == 0.0) but bits differ from +0.0.
        if !v.is_finite()
            || v != v.trunc()
            || v.abs() >= 9_007_199_254_740_992.0
            || v.to_bits() == (-0.0f64).to_bits()
        {
            return None;
        }
        out.push(v as i64);
    }
    Some(out)
}

/// Fixed-width lane size (bytes) for a value range.
fn lane_for(range: u64) -> u8 {
    if range == 0 {
        0 // all deltas equal: header only, no body bytes
    } else if range < 256 {
        1
    } else if range < 65_536 {
        2
    } else if range < 4_294_967_296 {
        4
    } else {
        8
    }
}

fn range_of(vals: &[i64]) -> (i64, i64) {
    let min = *vals.iter().min().unwrap();
    let max = *vals.iter().max().unwrap();
    (min, max)
}

fn encode_delta(chunk: &[f64]) -> Option<Vec<u8>> {
    let ints = int_eligible(chunk)?;
    let mut out = Vec::new();
    if ints.is_empty() {
        return Some(out);
    }
    out.extend_from_slice(&ints[0].to_le_bytes());
    if ints.len() == 1 {
        out.extend_from_slice(&0i64.to_le_bytes());
        out.push(1);
        return Some(out);
    }
    let deltas: Vec<i64> = ints.windows(2).map(|w| w[1].wrapping_sub(w[0])).collect();
    let (min, max) = range_of(&deltas);
    let lane = lane_for((max as i128 - min as i128) as u64);
    out.extend_from_slice(&min.to_le_bytes());
    out.push(lane);
    for &d in &deltas {
        let u = (d as i128 - min as i128) as u64;
        out.extend_from_slice(&u.to_le_bytes()[..lane as usize]);
    }
    Some(out)
}

fn encode_double_delta(chunk: &[f64]) -> Option<Vec<u8>> {
    let ints = int_eligible(chunk)?;
    if ints.len() < 2 {
        return None; // delta is at least as good; don't duplicate
    }
    let mut out = Vec::new();
    out.extend_from_slice(&ints[0].to_le_bytes());
    let d0 = ints[1].wrapping_sub(ints[0]);
    out.extend_from_slice(&d0.to_le_bytes());
    if ints.len() == 2 {
        out.extend_from_slice(&0i64.to_le_bytes());
        out.push(1);
        return Some(out);
    }
    let mut dds = Vec::with_capacity(ints.len() - 2);
    let mut prev = ints[1];
    let mut prev_d = d0;
    for &v in &ints[2..] {
        let d = v.wrapping_sub(prev);
        dds.push(d.wrapping_sub(prev_d));
        prev = v;
        prev_d = d;
    }
    let (min, max) = range_of(&dds);
    let lane = lane_for((max as i128 - min as i128) as u64);
    out.extend_from_slice(&min.to_le_bytes());
    out.push(lane);
    for &d in &dds {
        let u = (d as i128 - min as i128) as u64;
        out.extend_from_slice(&u.to_le_bytes()[..lane as usize]);
    }
    Some(out)
}

/// Iterate the stored (value − min) lanes of a delta payload body.
macro_rules! for_each_lane {
    ($body:expr, $lane:expr, $count:expr, $f:expr) => {
        match $lane {
            0 => {
                for _ in 0..$count {
                    $f(0u64);
                }
            }
            1 => {
                for i in 0..$count {
                    $f($body[i] as u64);
                }
            }
            2 => {
                for c in $body.chunks_exact(2).take($count) {
                    $f(u16::from_le_bytes(c.try_into().unwrap()) as u64);
                }
            }
            4 => {
                for c in $body.chunks_exact(4).take($count) {
                    $f(u32::from_le_bytes(c.try_into().unwrap()) as u64);
                }
            }
            _ => {
                for c in $body.chunks_exact(8).take($count) {
                    $f(u64::from_le_bytes(c.try_into().unwrap()));
                }
            }
        }
    };
}

/// Stream decoded Delta/DoubleDelta i64 values to `emit` with zero heap allocation.
fn decode_delta_each(data: &[u8], len: usize, double: bool, mut emit: impl FnMut(i64)) {
    if len == 0 {
        return;
    }
    let first = i64::from_le_bytes(data[0..8].try_into().unwrap());
    emit(first);
    if len == 1 {
        return;
    }
    if double {
        let d0 = i64::from_le_bytes(data[8..16].try_into().unwrap());
        let second = first.wrapping_add(d0);
        emit(second);
        if len == 2 {
            return;
        }
        let min = i64::from_le_bytes(data[16..24].try_into().unwrap());
        let lane = data[24];
        let (mut prev, mut prev_d) = (second, d0);
        for_each_lane!(&data[25..], lane, len - 2, |u| {
            let d = prev_d.wrapping_add(min.wrapping_add(u as i64));
            prev = prev.wrapping_add(d);
            prev_d = d;
            emit(prev);
        });
    } else {
        let min = i64::from_le_bytes(data[8..16].try_into().unwrap());
        let lane = data[16];
        let body = &data[17..];
        let count = len - 1;
        let mut prev = first;
        // Fast paths: u64-window extraction for the two lane sizes
        // the benchmark columns land on (1 and 2 bytes).
        if lane == 1 {
            let mut i = 0;
            for w in body.as_chunks::<8>().0 {
                let word = u64::from_le_bytes(*w);
                for j in 0..8 {
                    if i + j >= count {
                        break;
                    }
                    prev = prev.wrapping_add(min.wrapping_add(((word >> (8 * j)) & 0xFF) as i64));
                    emit(prev);
                }
                i += 8;
            }
            for &b in &body[(count / 8) * 8..count] {
                prev = prev.wrapping_add(min.wrapping_add(b as i64));
                emit(prev);
            }
        } else if lane == 2 {
            let mut i = 0;
            for w in body.as_chunks::<8>().0 {
                let word = u64::from_le_bytes(*w);
                for j in 0..4 {
                    if i + j >= count {
                        break;
                    }
                    prev =
                        prev.wrapping_add(min.wrapping_add(((word >> (16 * j)) & 0xFFFF) as i64));
                    emit(prev);
                }
                i += 4;
            }
            for c in body[(count / 4) * 8..]
                .as_chunks::<2>()
                .0
                .iter()
                .take(count % 4)
            {
                prev = prev.wrapping_add(min.wrapping_add(u16::from_le_bytes(*c) as i64));
                emit(prev);
            }
        } else {
            for_each_lane!(body, lane, count, |u| {
                prev = prev.wrapping_add(min.wrapping_add(u as i64));
                emit(prev);
            });
        }
    }
}

/// Decode a Delta/DoubleDelta payload into i64 values.
fn decode_delta_i64s(data: &[u8], len: usize, double: bool, out: &mut Vec<i64>) {
    out.clear();
    out.reserve(len);
    decode_delta_each(data, len, double, |v| out.push(v));
}

/// SUM of one Delta/DoubleDelta tile without reconstructing values:
/// for Delta, sum = n·first + Σ_k (n−k)·d_k over the stored lanes
/// (independent per-term, unrolled 4-way; i64 accumulators when the
/// per-tile bound provably fits, i128 otherwise). DoubleDelta's
/// recurrence is sequential, so it streams straight into `i128`.
fn delta_tile_sum(data: &[u8], len: usize, double: bool) -> i128 {
    if len == 0 {
        return 0;
    }
    let first = i64::from_le_bytes(data[0..8].try_into().unwrap());
    if len == 1 {
        return first as i128;
    }
    if double {
        let mut sum = 0i128;
        decode_delta_each(data, len, true, |v| sum += v as i128);
        return sum;
    }
    let min = i64::from_le_bytes(data[8..16].try_into().unwrap());
    let lane = data[16];
    let body = &data[17..];
    let count = len - 1;
    let n = len as i128;
    // Bound check for the i64 fast path: |term| <= n * (|min| + 2^(8*lane)),
    // each accumulator sums <= ceil(count/4) terms.
    let max_d = (min as i128).abs() + (1i128 << (8 * lane.min(7)));
    let fits_i64 = lane < 8 && (n * max_d * ((count / 4 + 1) as i128)) < (i64::MAX as i128) / 2;
    if fits_i64 {
        let mut acc = [0i64; 4];
        let mut idx = 0usize;
        if lane == 1 {
            for w in body.as_chunks::<8>().0 {
                let word = u64::from_le_bytes(*w);
                for j in 0..8 {
                    if idx >= count {
                        break;
                    }
                    let d = min.wrapping_add(((word >> (8 * j)) & 0xFF) as i64);
                    acc[idx & 3] += (len - 1 - idx) as i64 * d;
                    idx += 1;
                }
            }
            while idx < count {
                let d = min.wrapping_add(body[idx] as i64);
                acc[idx & 3] += (len - 1 - idx) as i64 * d;
                idx += 1;
            }
        } else if lane == 2 {
            for w in body.as_chunks::<8>().0 {
                let word = u64::from_le_bytes(*w);
                for j in 0..4 {
                    if idx >= count {
                        break;
                    }
                    let d = min.wrapping_add(((word >> (16 * j)) & 0xFFFF) as i64);
                    acc[idx & 3] += (len - 1 - idx) as i64 * d;
                    idx += 1;
                }
            }
            while idx < count {
                let d = min.wrapping_add(u16::from_le_bytes(
                    body[2 * idx..2 * idx + 2].try_into().unwrap(),
                ) as i64);
                acc[idx & 3] += (len - 1 - idx) as i64 * d;
                idx += 1;
            }
        } else {
            for_each_lane!(body, lane, count, |u| {
                let d = min.wrapping_add(u as i64);
                acc[idx & 3] += (len - 1 - idx) as i64 * d;
                idx += 1;
            });
        }
        return n * first as i128 + acc.iter().map(|&a| a as i128).sum::<i128>();
    }
    let mut acc = [0i128; 4];
    let mut idx = 0usize;
    for_each_lane!(body, lane, count, |u| {
        let d = min as i128 + u as i128;
        acc[idx % 4] += (n - 1 - idx as i128) * d;
        idx += 1;
    });
    n * first as i128 + acc.iter().sum::<i128>()
}

fn decode_delta(data: &[u8], len: usize, out: &mut Vec<f64>, double: bool) {
    out.reserve(len);
    decode_delta_each(data, len, double, |v| out.push(v as f64));
}

// ---------------------------------------------------------------------------
// Gorilla XOR (bit stream)
// ---------------------------------------------------------------------------

struct BitWriter {
    bytes: Vec<u8>,
    cur: u8,
    nbits: u32,
}
impl BitWriter {
    fn new() -> Self {
        BitWriter {
            bytes: Vec::new(),
            cur: 0,
            nbits: 0,
        }
    }
    fn bit(&mut self, b: bool) {
        self.cur = (self.cur << 1) | b as u8;
        self.nbits += 1;
        if self.nbits == 8 {
            self.bytes.push(self.cur);
            self.cur = 0;
            self.nbits = 0;
        }
    }
    fn bits(&mut self, v: u64, n: u32) {
        for i in (0..n).rev() {
            self.bit((v >> i) & 1 == 1);
        }
    }
    fn finish(mut self) -> Vec<u8> {
        if self.nbits > 0 {
            self.cur <<= 8 - self.nbits;
            self.bytes.push(self.cur);
        }
        self.bytes
    }
}

struct BitReader<'a> {
    data: &'a [u8],
    pos: usize, // bit position
}
impl<'a> BitReader<'a> {
    fn bit(&mut self) -> Option<bool> {
        let b = (*self.data.get(self.pos / 8)? >> (7 - (self.pos % 8))) & 1;
        self.pos += 1;
        Some(b == 1)
    }
    fn bits(&mut self, n: u32) -> Option<u64> {
        let mut v = 0u64;
        for _ in 0..n {
            v = (v << 1) | self.bit()? as u64;
        }
        Some(v)
    }
}

fn encode_gorilla(chunk: &[f64]) -> Vec<u8> {
    let mut w = BitWriter::new();
    if chunk.is_empty() {
        return Vec::new();
    }
    let mut prev = chunk[0].to_bits();
    w.bits(prev, 64);
    let (mut prev_lead, mut prev_trail) = (0u32, 0u32);
    let mut window_set = false;
    for &v in &chunk[1..] {
        let bits = v.to_bits();
        let xor = prev ^ bits;
        if xor == 0 {
            w.bit(false);
        } else {
            w.bit(true);
            let lead = xor.leading_zeros().min(31);
            let trail = xor.trailing_zeros();
            if window_set && lead >= prev_lead && trail >= prev_trail {
                w.bit(false);
                let meaningful = 64 - prev_lead - prev_trail;
                w.bits(xor >> prev_trail, meaningful);
            } else {
                w.bit(true);
                w.bits(lead as u64, 5);
                let meaningful = 64 - lead - trail;
                // store meaningful-1 in 6 bits (1..=64)
                w.bits((meaningful - 1) as u64, 6);
                w.bits(xor >> trail, meaningful);
                prev_lead = lead;
                prev_trail = trail;
                window_set = true;
            }
        }
        prev = bits;
    }
    w.finish()
}

fn decode_gorilla(data: &[u8], len: usize, out: &mut Vec<f64>) -> Option<()> {
    if len == 0 {
        return data.is_empty().then_some(());
    }
    let mut r = BitReader { data, pos: 0 };
    let mut prev = r.bits(64)?;
    out.push(f64::from_bits(prev));
    let (mut prev_lead, mut prev_trail) = (0u32, 0u32);
    let mut has_window = false;
    for _ in 1..len {
        if !r.bit()? {
            out.push(f64::from_bits(prev));
            continue;
        }
        let xor = if !r.bit()? {
            if !has_window {
                return None;
            }
            let meaningful = 64 - prev_lead - prev_trail;
            r.bits(meaningful)? << prev_trail
        } else {
            let lead = r.bits(5)? as u32;
            let meaningful = r.bits(6)? as u32 + 1;
            let trail = 64u32.checked_sub(lead + meaningful)?;
            has_window = true;
            prev_lead = lead;
            prev_trail = trail;
            r.bits(meaningful)? << trail
        };
        prev ^= xor;
        out.push(f64::from_bits(prev));
    }
    (r.pos.div_ceil(8) == data.len()).then_some(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SplitMix64;

    fn roundtrip(col: &[f64]) {
        let cc = CompressedColumn::compress(col);
        let back = cc.decode_all();
        assert_eq!(back.len(), col.len());
        for (a, b) in col.iter().zip(&back) {
            assert_eq!(a.to_bits(), b.to_bits(), "bit mismatch {a} vs {b}");
        }
    }

    #[test]
    fn empty_and_single() {
        roundtrip(&[]);
        roundtrip(&[42.0]);
        roundtrip(&[f64::NAN]);
        roundtrip(&[-0.0]);
    }

    #[test]
    fn constant_run() {
        roundtrip(&vec![7.5; 5000]);
        let cc = CompressedColumn::compress(&vec![7.5; 5000]);
        assert!(
            cc.payload_bytes() < 500,
            "constant run should compress hard: {}",
            cc.payload_bytes()
        );
    }

    #[test]
    fn sequential_ids_compress_tiny() {
        // Honest finding: on pure sequential ids plain Delta beats
        // DoubleDelta (DoubleDelta pays an extra 8-byte first-delta
        // header while both pack at width 0).
        // DoubleDelta earns its keep below, on large-delta series.
        let col: Vec<f64> = (0..10_000).map(|i| i as f64).collect();
        let cc = CompressedColumn::compress(&col);
        assert!(
            cc.tiles.iter().all(|t| t.codec == CodecId::Delta),
            "hist: {:?}",
            cc.codec_histogram()
        );
        assert!(
            cc.payload_bytes() < col.len() * 2,
            "ids: {} bytes vs {} raw",
            cc.payload_bytes(),
            col.len() * 8
        );
        roundtrip(&col);
    }

    #[test]
    fn double_delta_wins_on_large_smooth_deltas() {
        // Accelerating series (quadratic): deltas grow 0,1,2,... so
        // the delta RANGE is ~tile-size wide (~10 bits/value) while
        // second differences are constant 1 (width 0). This is the
        // case DoubleDelta earns its keep under FOR bit-packing;
        // constant-step series are already width-0 for plain Delta
        // because packing keys on the delta range, not magnitude.
        let mut v = 1_700_000_000i64;
        let mut step = 0i64;
        let col: Vec<f64> = (0..10_000)
            .map(|_| {
                let x = v;
                step += 1;
                v += step;
                x as f64
            })
            .collect();
        let cc = CompressedColumn::compress(&col);
        assert!(
            cc.tiles.iter().all(|t| t.codec == CodecId::DoubleDelta),
            "hist: {:?}",
            cc.codec_histogram()
        );
        roundtrip(&col);
    }

    #[test]
    fn random_f64_bit_exact() {
        let mut rng = SplitMix64(7);
        let col: Vec<f64> = (0..5000).map(|_| f64::from_bits(rng.next_u64())).collect();
        roundtrip(&col);
    }

    #[test]
    fn nan_and_signed_zero_bit_exact() {
        let col = vec![
            f64::NAN,
            f64::from_bits(0x7ff8_0000_0000_0001), // NaN payload
            -0.0,
            0.0,
            f64::INFINITY,
            f64::NEG_INFINITY,
            1.5,
            -0.0,
            2.0,
        ];
        roundtrip(&col);
        // -0.0 must never ride the delta path
        let zeros: Vec<f64> = (0..2048)
            .map(|i| if i % 2 == 0 { -0.0 } else { 0.0 })
            .collect();
        roundtrip(&zeros);
    }

    #[test]
    fn amount_like_column_compresses() {
        let mut rng = SplitMix64(9);
        let col: Vec<f64> = (0..100_000)
            .map(|_| (1 + rng.next_u64() % 10_000) as f64)
            .collect();
        let cc = CompressedColumn::compress(&col);
        assert!(
            cc.payload_bytes() * 2 <= col.len() * 8,
            "amount payload {} vs raw {}",
            cc.payload_bytes(),
            col.len() * 8
        );
        roundtrip(&col);
    }

    #[test]
    fn incompressible_never_grows_much() {
        let mut rng = SplitMix64(11);
        let col: Vec<f64> = (0..1024).map(|_| f64::from_bits(rng.next_u64())).collect();
        let cc = CompressedColumn::compress(&col);
        assert!(
            cc.payload_bytes() <= col.len() * 8,
            "raw fallback must cap growth"
        );
    }

    #[test]
    fn each_codec_forced_roundtrip() {
        let col: Vec<f64> = (0..3000)
            .map(|i| (i as f64) * 1.5 + ((i % 7) as f64))
            .collect();
        for codec in [
            CodecId::Raw,
            CodecId::Gorilla,
            CodecId::Lz4,
            #[cfg(not(target_arch = "wasm32"))]
            CodecId::Zstd,
        ] {
            let data = encode_with(codec, &col).unwrap();
            let mut out = Vec::new();
            decode_tile(codec, &data, col.len(), &mut out);
            assert!(
                col.iter()
                    .zip(&out)
                    .all(|(a, b)| a.to_bits() == b.to_bits()),
                "{codec:?}"
            );
        }
        let ints: Vec<f64> = (0..3000).map(|i| i as f64).collect();
        for codec in [CodecId::Delta, CodecId::DoubleDelta] {
            let data = encode_with(codec, &ints).unwrap();
            let mut out = Vec::new();
            decode_tile(codec, &data, ints.len(), &mut out);
            assert_eq!(ints, out, "{codec:?}");
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn zstd_forced_nan_signed_zero_and_edge_cases() {
        let specials = vec![
            f64::NAN,
            f64::from_bits(0x7ff8_0000_0000_0001),
            f64::from_bits(0x7ff0_0000_0000_0001), // signaling NaN payload
            f64::from_bits(0xfff8_0000_0000_0042), // negative quiet NaN payload
            -0.0,
            0.0,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::MIN_POSITIVE,
            f64::MAX,
        ];
        let mut rng = SplitMix64(0x57D0_3700);
        let random: Vec<f64> = (0..TILE).map(|_| f64::from_bits(rng.next_u64())).collect();
        let mut out = Vec::new();
        for case in [&[][..], &[42.0][..], &specials[..], &random[..]] {
            let data = encode_with(CodecId::Zstd, case).unwrap();
            try_decode_tile(CodecId::Zstd, &data, case.len(), &mut out).unwrap();
            assert_eq!(out.len(), case.len());
            for (a, b) in case.iter().zip(&out) {
                assert_eq!(a.to_bits(), b.to_bits(), "zstd bit mismatch {a} vs {b}");
            }
            // Wrong expected length must fail cleanly and leave `out` empty.
            if !case.is_empty() {
                assert!(try_decode_tile(CodecId::Zstd, &data, case.len() - 1, &mut out).is_none());
                assert!(out.is_empty());
                assert!(try_decode_tile(CodecId::Zstd, &data, case.len() + 1, &mut out).is_none());
                assert!(out.is_empty());
            }
        }
    }

    #[test]
    fn legacy_codec_ids_are_append_only_and_decode_identically() {
        assert_eq!(CodecId::from_u8(0), Some(CodecId::Raw));
        assert_eq!(CodecId::from_u8(1), Some(CodecId::Delta));
        assert_eq!(CodecId::from_u8(2), Some(CodecId::DoubleDelta));
        assert_eq!(CodecId::from_u8(3), Some(CodecId::Gorilla));
        assert_eq!(CodecId::from_u8(4), Some(CodecId::Lz4));
        assert_eq!(CodecId::from_u8(5), Some(CodecId::Zstd));
        assert_eq!(CodecId::from_u8(6), None);
        assert_eq!(CodecId::Raw as u8, 0);
        assert_eq!(CodecId::Delta as u8, 1);
        assert_eq!(CodecId::DoubleDelta as u8, 2);
        assert_eq!(CodecId::Gorilla as u8, 3);
        assert_eq!(CodecId::Lz4 as u8, 4);
        assert_eq!(CodecId::Zstd as u8, 5);

        let vals: [f64; 4] = [10.0, 11.0, 12.0, 13.0];
        let mut out = Vec::new();
        // Raw (id 0)
        let raw_bytes: Vec<u8> = vals.iter().flat_map(|v| v.to_le_bytes()).collect();
        try_decode_tile(
            CodecId::from_u8(0).unwrap(),
            &raw_bytes,
            vals.len(),
            &mut out,
        )
        .unwrap();
        assert_eq!(out, vals);
        // Delta (id 1): first=10i64, min=1i64, lane=0 (constant step)
        let mut delta_bytes = Vec::new();
        delta_bytes.extend_from_slice(&10i64.to_le_bytes());
        delta_bytes.extend_from_slice(&1i64.to_le_bytes());
        delta_bytes.push(0);
        try_decode_tile(
            CodecId::from_u8(1).unwrap(),
            &delta_bytes,
            vals.len(),
            &mut out,
        )
        .unwrap();
        assert_eq!(out, vals);
        // DoubleDelta (id 2): first=10i64, d0=1i64, min=0i64, lane=0
        let mut dd_bytes = Vec::new();
        dd_bytes.extend_from_slice(&10i64.to_le_bytes());
        dd_bytes.extend_from_slice(&1i64.to_le_bytes());
        dd_bytes.extend_from_slice(&0i64.to_le_bytes());
        dd_bytes.push(0);
        try_decode_tile(
            CodecId::from_u8(2).unwrap(),
            &dd_bytes,
            vals.len(),
            &mut out,
        )
        .unwrap();
        assert_eq!(out, vals);
        // Gorilla (id 3) and Lz4 (id 4)
        for id in [3u8, 4u8] {
            let codec = CodecId::from_u8(id).unwrap();
            let data = encode_with(codec, &vals).unwrap();
            try_decode_tile(codec, &data, vals.len(), &mut out).unwrap();
            assert_eq!(out, vals);
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn zstd_preserves_delta_and_competes_on_non_delta_fallback() {
        // Uniform 0..16 category-shaped tile: Zstd is slightly smaller than
        // Delta on raw bytes, yet Delta must stay selected to preserve fused
        // (Delta, Delta) scan paths (issue #37).
        let mut rng = SplitMix64(crate::SEED);
        let cat: Vec<f64> = (0..TILE).map(|_| (rng.next_u64() % 16) as f64).collect();
        let delta_len = encode_with(CodecId::Delta, &cat).unwrap().len();
        let zstd_len = encode_with(CodecId::Zstd, &cat).unwrap().len();
        assert!(
            zstd_len < delta_len,
            "expected category fixture where zstd ({zstd_len}) < delta ({delta_len})"
        );
        assert_eq!(compress_tile(&cat).codec, CodecId::Delta);

        // Clustered integer tile where non-Delta fallback already beats Delta:
        // Zstd should compete strictly by size and win cleanly.
        let clustered: Vec<f64> = (0..TILE).map(|i| (1 + i / 128) as f64).collect();
        let delta_c = encode_with(CodecId::Delta, &clustered).unwrap().len();
        let lz4_c = encode_with(CodecId::Lz4, &clustered).unwrap().len();
        let zstd_c = encode_with(CodecId::Zstd, &clustered).unwrap().len();
        assert!(lz4_c < delta_c && zstd_c < lz4_c);
        let chosen = compress_tile(&clustered);
        assert_eq!(chosen.codec, CodecId::Zstd);
        assert_eq!(chosen.data.len(), zstd_c);
    }

    #[test]
    fn scan_helpers_match_plain() {
        let mut rng = SplitMix64(13);
        let filter: Vec<f64> = (0..10_000).map(|_| (rng.next_u64() % 16) as f64).collect();
        let values: Vec<f64> = (0..10_000)
            .map(|_| (1 + rng.next_u64() % 10_000) as f64)
            .collect();
        let cf = CompressedColumn::compress(&filter);
        let cv = CompressedColumn::compress(&values);
        let (c, s) = filter_count_sum(&cf, &cv, 3.0);
        let (rc, rs) = filter
            .iter()
            .zip(&values)
            .filter(|(&f, _)| f == 3.0)
            .fold((0i64, 0.0), |(c, s), (_, &v)| (c + 1, s + v));
        assert_eq!((c, s), (rc, rs));
        assert_eq!(cv.count_sum(), (10_000, values.iter().sum()));
    }

    #[test]
    fn compression_config_presets_validate_and_reject_invalid_bounds() {
        for cfg in [
            CompressionConfig::none(),
            CompressionConfig::fast(),
            CompressionConfig::balanced(),
            CompressionConfig::max_transfer(),
            CompressionConfig::ultra(),
        ] {
            assert_eq!(cfg.validate(), Ok(()), "preset {cfg:?} must validate");
        }
        assert!(!CompressionConfig::none().is_enabled());
        assert_eq!(
            CompressionConfig::none().estimated_decoder_window_bytes(),
            0
        );
        assert_eq!(
            CompressionConfig::balanced().estimated_decoder_window_bytes(),
            2 * 1024 * 1024
        );
        assert_eq!(
            CompressionConfig::max_transfer().estimated_decoder_window_bytes(),
            4 * 1024 * 1024
        );
        assert_eq!(
            CompressionConfig::ultra().estimated_decoder_window_bytes(),
            8 * 1024 * 1024
        );
        assert!(CompressionConfig::none().with_level(3).validate().is_err());
        assert!(CompressionConfig::fast().with_level(0).validate().is_err());
        assert!(CompressionConfig::fast().with_level(23).validate().is_err());
        assert!(CompressionConfig::balanced()
            .with_window_log(9)
            .validate()
            .is_err());
        assert!(CompressionConfig::balanced()
            .with_window_log(28)
            .validate()
            .is_err());
        assert!(CompressionConfig::max_transfer()
            .with_max_decompressed_entry_bytes(0)
            .validate()
            .is_err());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn zstd_config_roundtrip_window_log_and_streaming_parity() {
        let mut payload = Vec::with_capacity(256 * 1024);
        for i in 0..8192u32 {
            payload.extend_from_slice(
                format!(
                    "org=acme;proj=alpha;agent=bot_{:02};seq={i:06};v={}\n",
                    i % 17,
                    i / 9
                )
                .as_bytes(),
            );
        }
        let mut fast_len = 0usize;
        let mut max_len = 0usize;
        for cfg in [
            CompressionConfig::fast(),
            CompressionConfig::balanced(),
            CompressionConfig::max_transfer(),
            CompressionConfig::ultra(),
        ] {
            let bulk = zstd_compress_bytes_with_config(&payload, &cfg).unwrap();
            let mut streamed = Vec::new();
            let read_n =
                zstd_compress_reader_to_writer(&mut payload.as_slice(), &mut streamed, &cfg)
                    .unwrap();
            assert_eq!(read_n, payload.len() as u64);
            for frame in [&bulk, &streamed] {
                let mut out = vec![0u8; payload.len()];
                let n = zstd_decompress_into(frame, &mut out).unwrap();
                assert_eq!(n, payload.len());
                assert_eq!(out, payload);
            }
            if cfg.profile == CompressionProfile::Fast {
                fast_len = bulk.len();
            } else if cfg.profile == CompressionProfile::MaxTransfer {
                max_len = bulk.len();
            }
        }
        assert!(
            max_len < fast_len,
            "expected MaxTransfer ({max_len}) < Fast ({fast_len})"
        );
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn compress_tile_with_config_allow_zstd_over_delta_bit_exact() {
        let mut rng = SplitMix64(crate::SEED);
        let cat: Vec<f64> = (0..TILE).map(|_| (rng.next_u64() % 16) as f64).collect();
        let raw_t = compress_tile_with_config(&cat, &CompressionConfig::none());
        assert_eq!(raw_t.codec, CodecId::Raw);

        let bal_t = compress_tile_with_config(&cat, &CompressionConfig::balanced());
        assert_eq!(bal_t.codec, CodecId::Delta);

        let max_t = compress_tile_with_config(
            &cat,
            &CompressionConfig::max_transfer().with_min_savings_bytes(0),
        );
        assert_eq!(max_t.codec, CodecId::Zstd);
        assert!(max_t.data.len() < bal_t.data.len());

        let mut out = Vec::new();
        try_decode_tile(max_t.codec, &max_t.data, max_t.len, &mut out).unwrap();
        assert_eq!(out, cat);
    }

    #[test]
    fn adaptive_transfer_policy_tracks_speed_and_respects_memory_budget() {
        // Invalid speed samples fall back safely to Balanced.
        assert_eq!(
            CompressionConfig::for_link_mbps(f64::NAN).profile,
            CompressionProfile::Balanced
        );
        assert_eq!(
            CompressionConfig::for_link_mbps(0.0).profile,
            CompressionProfile::Balanced
        );
        assert_eq!(
            CompressionConfig::for_link_mbps(-5.0).profile,
            CompressionProfile::Balanced
        );

        // Verify all 5 link-speed bands.
        assert_eq!(
            CompressionConfig::for_link_mbps(10.0).profile,
            CompressionProfile::MaxTransfer
        );
        let mid = CompressionConfig::for_link_mbps(80.0);
        assert_eq!(mid.profile, CompressionProfile::Balanced);
        assert_eq!(mid.zstd_level, 6);
        assert_eq!(mid.parallel_chunk_bytes, DEFAULT_PARALLEL_CHUNK_BYTES);

        let fast_chunked = CompressionConfig::for_link_mbps(500.0);
        assert_eq!(fast_chunked.profile, CompressionProfile::Fast);
        assert_eq!(
            fast_chunked.parallel_chunk_bytes,
            DEFAULT_PARALLEL_CHUNK_BYTES
        );

        let fast_single = CompressionConfig::for_link_mbps(2_000.0);
        assert_eq!(fast_single.profile, CompressionProfile::Fast);
        assert_eq!(fast_single.parallel_chunk_bytes, 0);

        assert_eq!(
            CompressionConfig::for_link_mbps(10_000.0).profile,
            CompressionProfile::None
        );

        // Memory-budget thread clamping: window = 4 MiB (single frame) with 4 MiB cap => 1 thread.
        let clamped = CompressionConfig::max_transfer()
            .with_parallel_chunk_bytes(0)
            .with_max_decode_memory_bytes(4 * 1024 * 1024)
            .with_decode_threads(8);
        assert_eq!(clamped.effective_decode_threads(), 1);

        // Invalid thread/chunk bounds fail closed.
        assert!(CompressionConfig::balanced()
            .with_max_decode_memory_bytes(0)
            .validate()
            .is_err());
        assert!(CompressionConfig::balanced()
            .with_parallel_chunk_bytes(1024)
            .validate()
            .is_err());

        // EWMA convergence & zero-duration ignore.
        let mut policy = AdaptiveTransferPolicy::new()
            .with_memory_budget(16 * 1024 * 1024)
            .with_allow_chunked(false);
        assert_eq!(policy.observed_mbps(), None);
        assert_eq!(
            policy.recommend_config().profile,
            CompressionProfile::Balanced
        );

        policy.observe_transfer(0, std::time::Duration::from_secs(1));
        policy.observe_transfer(1024, std::time::Duration::ZERO);
        assert_eq!(policy.samples(), 0);

        // 10 MB in 10s = 8 Mbps -> MaxTransfer.
        policy.observe_transfer(10_000_000, std::time::Duration::from_secs(10));
        assert_eq!(policy.samples(), 1);
        let rec = policy.recommend_config();
        assert_eq!(rec.profile, CompressionProfile::MaxTransfer);
        assert_eq!(rec.max_decode_memory_bytes, 16 * 1024 * 1024);
        assert_eq!(rec.parallel_chunk_bytes, 0);

        // Shift toward 10 Gbps with repeated samples -> None.
        for _ in 0..20 {
            policy.observe_transfer(10_000_000_000, std::time::Duration::from_secs(8));
        }
        assert_eq!(policy.recommend_config().profile, CompressionProfile::None);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn compressed_column_decode_all_parallel_matches_serial_bit_exact() {
        let mut rng = SplitMix64(0xCAFE_4710);
        let n = 100_000usize;
        let mut col = Vec::with_capacity(n);
        for i in 0..n {
            let v = match (i / TILE) % 5 {
                0 => i as f64,                                    // Delta
                1 => ((i * i) % 1_000_000) as f64,                // DoubleDelta
                2 => (rng.next_u64() % 16) as f64,                // Delta/Zstd
                3 => ((rng.next_u64() as f64) * 1e-12) + 0.12345, // Gorilla/Lz4/Zstd
                _ => (1 + (i % 1024) / 64) as f64,                // Zstd
            };
            col.push(v);
        }
        let cc = CompressedColumn::compress_with_config(
            &col,
            &CompressionConfig::max_transfer().with_min_savings_bytes(0),
        );
        let serial = cc.decode_all();
        assert_eq!(serial.len(), n);
        for threads in [1usize, 2, 4, 0] {
            let par = cc.decode_all_parallel(
                &CompressionConfig::max_transfer().with_decode_threads(threads),
            );
            assert_eq!(par.len(), serial.len());
            for (a, b) in serial.iter().zip(&par) {
                assert_eq!(a.to_bits(), b.to_bits());
            }
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn chunked_zstd_parallel_roundtrip_and_redteam_corrupt_headers() {
        let cfg = CompressionConfig::max_transfer()
            .with_parallel_chunk_bytes(MIN_PARALLEL_CHUNK_BYTES)
            .with_decode_threads(4);

        // 0-byte input round-trips cleanly.
        let empty = zstd_compress_chunked_parallel(&[], &cfg).unwrap();
        assert_eq!(
            zstd_decompress_chunked_parallel(&empty, 1024, &cfg).unwrap(),
            Vec::<u8>::new()
        );

        // Non-multiple-of-chunk input (> 4 chunks).
        let mut data = Vec::with_capacity(MIN_PARALLEL_CHUNK_BYTES * 4 + 137);
        for i in 0..data.capacity() {
            data.push(((i * 31 + (i / 256) * 7) % 251) as u8);
        }
        let packed = zstd_compress_chunked_parallel(&data, &cfg).unwrap();
        let unpacked = zstd_decompress_chunked_parallel(&packed, data.len(), &cfg).unwrap();
        assert_eq!(unpacked, data);

        // Single-thread decode matches multi-thread decode bit-identically.
        let unpacked_1t =
            zstd_decompress_chunked_parallel(&packed, data.len(), &cfg.with_decode_threads(1))
                .unwrap();
        assert_eq!(unpacked_1t, data);

        // Red-team: bad magic.
        let mut bad_magic = packed.clone();
        bad_magic[0] = b'X';
        assert!(zstd_decompress_chunked_parallel(&bad_magic, data.len(), &cfg).is_err());

        // Red-team: truncated header & table.
        assert!(zstd_decompress_chunked_parallel(&packed[..10], data.len(), &cfg).is_err());
        assert!(zstd_decompress_chunked_parallel(&packed[..24], data.len(), &cfg).is_err());

        // Red-team: trailing garbage byte.
        let mut extra = packed.clone();
        extra.push(0xAA);
        assert!(zstd_decompress_chunked_parallel(&extra, data.len(), &cfg).is_err());

        // Red-team: zip-bomb limit.
        assert!(zstd_decompress_chunked_parallel(&packed, data.len() - 1, &cfg).is_err());

        // Red-team: 1-bit flip inside a chunk payload.
        let mut flipped = packed.clone();
        let last = flipped.len() - 1;
        flipped[last] ^= 0x01;
        assert!(zstd_decompress_chunked_parallel(&flipped, data.len(), &cfg).is_err());

        // Red-team: forged 64 MiB raw_len bomb with 4-byte garbage chunk fails before allocation.
        let mut bomb = Vec::new();
        bomb.extend_from_slice(CHUNKED_ZSTD_MAGIC);
        bomb.extend_from_slice(&(4 * 1024 * 1024u32).to_le_bytes());
        bomb.extend_from_slice(&16u32.to_le_bytes());
        bomb.extend_from_slice(&(64 * 1024 * 1024u64).to_le_bytes());
        bomb.extend_from_slice(&4u32.to_le_bytes());
        for _ in 1..16 {
            bomb.extend_from_slice(&0u32.to_le_bytes());
        }
        bomb.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
        let err_bomb = zstd_decompress_chunked_parallel(&bomb, 64 * 1024 * 1024, &cfg).unwrap_err();
        assert_eq!(err_bomb.kind(), std::io::ErrorKind::InvalidData);

        // Red-team: valid 10-byte zstd frame declaring windowLog=27 (128 MiB) inside 64 KiB chunk.
        let hdr_block = ((65_536u32) << 3) | (1u32 << 1) | 1u32;
        let b = hdr_block.to_le_bytes();
        let win27 = [0x28, 0xB5, 0x2F, 0xFD, 0x00, 0x88, b[0], b[1], b[2], 0x00];
        let mut rulz_w27 = Vec::new();
        rulz_w27.extend_from_slice(CHUNKED_ZSTD_MAGIC);
        rulz_w27.extend_from_slice(&(MIN_PARALLEL_CHUNK_BYTES as u32).to_le_bytes());
        rulz_w27.extend_from_slice(&1u32.to_le_bytes());
        rulz_w27.extend_from_slice(&(MIN_PARALLEL_CHUNK_BYTES as u64).to_le_bytes());
        rulz_w27.extend_from_slice(&(win27.len() as u32).to_le_bytes());
        rulz_w27.extend_from_slice(&win27);
        let err_w27 = zstd_decompress_chunked_parallel(&rulz_w27, MIN_PARALLEL_CHUNK_BYTES, &cfg)
            .unwrap_err();
        assert!(err_w27.to_string().contains("window"), "got: {err_w27}");

        // Red-team: skippable frame masquerading as a RULZ data chunk.
        let skip_frame = [0x50, 0x2A, 0x4D, 0x18, 0x00, 0x00, 0x00, 0x00];
        let mut rulz_skip = Vec::new();
        rulz_skip.extend_from_slice(CHUNKED_ZSTD_MAGIC);
        rulz_skip.extend_from_slice(&(MIN_PARALLEL_CHUNK_BYTES as u32).to_le_bytes());
        rulz_skip.extend_from_slice(&1u32.to_le_bytes());
        rulz_skip.extend_from_slice(&(MIN_PARALLEL_CHUNK_BYTES as u64).to_le_bytes());
        rulz_skip.extend_from_slice(&(skip_frame.len() as u32).to_le_bytes());
        rulz_skip.extend_from_slice(&skip_frame);
        assert!(
            zstd_decompress_chunked_parallel(&rulz_skip, MIN_PARALLEL_CHUNK_BYTES, &cfg).is_err()
        );

        // Red-team: valid frame with mismatched content size (128 B inside 64 KiB RULZ claim).
        let tiny_frame = zstd_compress_bytes_with_config(&[7u8; 128], &cfg).unwrap();
        let mut rulz_mismatch = Vec::new();
        rulz_mismatch.extend_from_slice(CHUNKED_ZSTD_MAGIC);
        rulz_mismatch.extend_from_slice(&(MIN_PARALLEL_CHUNK_BYTES as u32).to_le_bytes());
        rulz_mismatch.extend_from_slice(&1u32.to_le_bytes());
        rulz_mismatch.extend_from_slice(&(MIN_PARALLEL_CHUNK_BYTES as u64).to_le_bytes());
        rulz_mismatch.extend_from_slice(&(tiny_frame.len() as u32).to_le_bytes());
        rulz_mismatch.extend_from_slice(&tiny_frame);
        let err_mm =
            zstd_decompress_chunked_parallel(&rulz_mismatch, MIN_PARALLEL_CHUNK_BYTES, &cfg)
                .unwrap_err();
        assert!(err_mm.to_string().contains("content size"), "got: {err_mm}");

        // Valid single-chunk RULZ round-trip (exercises zero-zero-fill Vec spare-capacity path).
        let single_src = vec![42u8; 10_000];
        let single_packed = zstd_compress_chunked_parallel(&single_src, &cfg).unwrap();
        assert_eq!(
            zstd_decompress_chunked_parallel(&single_packed, single_src.len(), &cfg).unwrap(),
            single_src
        );

        // Valid streaming frame without content size (CONTENTSIZE_UNKNOWN) using RULZ-clamped
        // window_log still decodes cleanly.
        let mut unknown_sz_frame = Vec::new();
        let stream_src = vec![9u8; MIN_PARALLEL_CHUNK_BYTES];
        let stream_cfg =
            cfg.with_window_log(chunked_window_log(MIN_PARALLEL_CHUNK_BYTES, cfg.window_log));
        zstd_compress_reader_to_writer(
            &mut stream_src.as_slice(),
            &mut unknown_sz_frame,
            &stream_cfg,
        )
        .unwrap();
        let mut rulz_unk = Vec::new();
        rulz_unk.extend_from_slice(CHUNKED_ZSTD_MAGIC);
        rulz_unk.extend_from_slice(&(MIN_PARALLEL_CHUNK_BYTES as u32).to_le_bytes());
        rulz_unk.extend_from_slice(&1u32.to_le_bytes());
        rulz_unk.extend_from_slice(&(stream_src.len() as u64).to_le_bytes());
        rulz_unk.extend_from_slice(&(unknown_sz_frame.len() as u32).to_le_bytes());
        rulz_unk.extend_from_slice(&unknown_sz_frame);
        assert_eq!(
            zstd_decompress_chunked_parallel(&rulz_unk, stream_src.len(), &cfg).unwrap(),
            stream_src
        );

        // Verify window_log=22 4 MiB chunks decode cleanly under Fast(win=1M) + 4 MiB cap.
        let big_cfg = CompressionConfig::fast()
            .with_window_log(22)
            .with_parallel_chunk_bytes(4 * 1024 * 1024);
        let big_raw = vec![0x5Au8; 4 * 1024 * 1024 + 123];
        let big_packed = zstd_compress_chunked_parallel(&big_raw, &big_cfg).unwrap();
        let small_reader_cfg = CompressionConfig::fast()
            .with_window_log(20)
            .with_parallel_chunk_bytes(0)
            .with_max_decode_memory_bytes(4 * 1024 * 1024)
            .with_decode_threads(8);
        assert_eq!(
            zstd_decompress_chunked_parallel(&big_packed, big_raw.len(), &small_reader_cfg)
                .unwrap(),
            big_raw
        );
    }

    #[test]
    fn direct_delta_double_delta_and_lz4_decode_edge_cases() {
        // Delta len=1 & DoubleDelta len=2/3/quadratic + count_sum parity (zero-alloc path).
        let mut out = Vec::new();
        for vals in [
            vec![42.0],
            vec![10.0, 25.0],
            vec![10.0, 12.0, 17.0],
            (0..TILE).map(|i| (i * i) as f64).collect::<Vec<f64>>(),
            (0..TILE)
                .map(|i| (i as i64 * 100_000) as f64 * if i % 2 == 0 { 1.0 } else { -1.0 })
                .collect::<Vec<f64>>(),
        ] {
            if let Some(d) = encode_with(CodecId::Delta, &vals) {
                try_decode_tile(CodecId::Delta, &d, vals.len(), &mut out).unwrap();
                assert_eq!(out, vals);
                let got = delta_tile_sum(&d, vals.len(), false);
                let expected: i128 = vals.iter().map(|&v| v as i128).sum();
                assert_eq!(got, expected);
            }
            if let Some(dd) = encode_with(CodecId::DoubleDelta, &vals) {
                try_decode_tile(CodecId::DoubleDelta, &dd, vals.len(), &mut out).unwrap();
                assert_eq!(out, vals);
                let got = delta_tile_sum(&dd, vals.len(), true);
                let expected: i128 = vals.iter().map(|&v| v as i128).sum();
                assert_eq!(got, expected);
            }
        }
        // LZ4 direct decompress_into path preserves NaN payloads and -0.0, clears `out` on error.
        let lz4_vals = vec![
            f64::from_bits(0x7ff8_0000_0000_0007),
            -0.0,
            0.0,
            f64::NEG_INFINITY,
            1.25,
            1.25,
            1.25,
        ];
        let lz4_data = encode_with(CodecId::Lz4, &lz4_vals).unwrap();
        try_decode_tile(CodecId::Lz4, &lz4_data, lz4_vals.len(), &mut out).unwrap();
        assert_eq!(out.len(), lz4_vals.len());
        for (a, b) in out.iter().zip(&lz4_vals) {
            assert_eq!(a.to_bits(), b.to_bits());
        }
        assert!(try_decode_tile(CodecId::Lz4, &lz4_data, lz4_vals.len() + 1, &mut out).is_none());
        assert!(out.is_empty());
        assert!(try_decode_tile(
            CodecId::Lz4,
            &lz4_data[..lz4_data.len() - 1],
            lz4_vals.len(),
            &mut out
        )
        .is_none());
        assert!(out.is_empty());
    }
}
