//! Sub-row-group pruning metadata (Bloom filter + 8-byte prefix bounds) and
//! HTTP Range-compatible reader for `RULB1` single-file partition bundles (#364).
//!
//! Design:
//! - Preserves 100% wire compatibility with [`crate::bundle::BundleView`] (`RULB1`).
//! - Packs sub-row-group / per-partition pruning records into a dedicated
//!   SHA-256-verified entry ([`PRUNE_INDEX_ENTRY`]) inside the bundle, so any
//!   1-bit tamper in the pruning metadata is rejected fail-closed before reads.
//! - [`RangeBundleClient`] reads ONLY the 48-byte trailer, the footer index,
//!   optional `__prune_meta.bin`, and ONLY surviving entry byte ranges —
//!   verifying per-entry SHA-256 on every fetched slice in `O(N)` streaming time
//!   with zero external crates and zero `unsafe`.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::bundle::{
    build_bundle_bytes, build_bundle_bytes_zstd, decode_entry_payload, decode_index, sha256_bytes,
    BundleEntry, BundleEntryKind, BundleError, BUNDLE_MAGIC, BUNDLE_TRAILER_LEN,
    MAX_DECOMPRESSED_ENTRY_BYTES,
};

/// Canonical entry name for SHA-256-verified sub-row-group pruning metadata inside `RULB1`.
pub const PRUNE_INDEX_ENTRY: &str = "__prune_meta.bin";
/// 8-byte magic header for the legacy v1 binary pruning metadata payload (`BundleBloom`).
pub const PRUNE_INDEX_MAGIC: &[u8; 8] = b"RULP1\0\0\0";
/// 8-byte magic header for the additive v2 binary pruning metadata payload (`SplitBlockBloom`, FNV-1a+SplitMix64).
pub const PRUNE_INDEX_V2_MAGIC: &[u8; 8] = b"RULP2\0\0\0";
/// 8-byte magic header for the additive v3 binary pruning metadata payload (`SplitBlockBloom`, word-mixing `mum_xor`).
pub const PRUNE_INDEX_V3_MAGIC: &[u8; 8] = b"RULP3\0\0\0";
/// Bytes per Parquet-compatible Split-Block Bloom Filter block (256 bits = 8 × `u32`).
pub const SBBF_BLOCK_BYTES: usize = 32;
/// Standard Apache Parquet Split-Block Bloom Filter `SALT` constants.
pub const SBBF_SALT: [u32; 8] = [
    0x47b6_137b,
    0x4497_4d91,
    0x8824_ad5b,
    0xa2b7_289d,
    0x7054_95c7,
    0x2df1_424b,
    0x9efc_4947,
    0x5c6b_fb31,
];

/// Hard upper bound on blocks in a single `SplitBlockBloom` (1M blocks = 32 MiB)
/// to reject malformed `block_count` declarations fail-closed on 32-bit/64-bit targets.
const MAX_SBBF_BLOCKS: usize = 1 << 20;

/// Default Bloom probe count (`k = 7`).
const DEFAULT_BLOOM_K: u8 = 7;

// ---------------------------------------------------------------------------
// Deterministic Bloom filter (FNV-1a 64 + SplitMix64 double hashing, 0 unsafe)
// ---------------------------------------------------------------------------

/// Compact per-chunk / per-partition Bloom filter for zero-false-negative point pruning.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BundleBloom {
    bits: Vec<u8>,
    k: u8,
}

impl BundleBloom {
    /// Allocates a Bloom filter sized for `expected_items` (~10 bits/item, minimum 64 bytes).
    pub fn for_items(expected_items: usize) -> Self {
        let target_bytes = (expected_items.saturating_mul(10) / 8).max(64);
        let byte_len = target_bytes.next_power_of_two().min(65_536);
        Self {
            bits: vec![0u8; byte_len],
            k: DEFAULT_BLOOM_K,
        }
    }

    pub fn from_raw(bits: Vec<u8>, k: u8) -> Result<Self, BundleError> {
        if bits.is_empty() || k == 0 {
            return Err(BundleError::CorruptIndex(
                "invalid Bloom filter parameters".into(),
            ));
        }
        Ok(Self { bits, k })
    }

    pub fn byte_len(&self) -> usize {
        self.bits.len()
    }

    pub fn k(&self) -> u8 {
        self.k
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.bits
    }

    /// Inserts `key` in `O(k)` time.
    pub fn insert(&mut self, key: &[u8]) {
        let (h1, h2) = bloom_hashes(key);
        let bit_count = (self.bits.len() as u64) * 8;
        for i in 0..u64::from(self.k) {
            let idx = (h1.wrapping_add(i.wrapping_mul(h2)) % bit_count) as usize;
            self.bits[idx >> 3] |= 1u8 << (idx & 7);
        }
    }

    /// Returns `false` iff `key` is provably absent from this chunk (zero false negatives).
    pub fn may_contain(&self, key: &[u8]) -> bool {
        let (h1, h2) = bloom_hashes(key);
        let bit_count = (self.bits.len() as u64) * 8;
        for i in 0..u64::from(self.k) {
            let idx = (h1.wrapping_add(i.wrapping_mul(h2)) % bit_count) as usize;
            if (self.bits[idx >> 3] & (1u8 << (idx & 7))) == 0 {
                return false;
            }
        }
        true
    }
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

fn bloom_hashes(key: &[u8]) -> (u64, u64) {
    let h1 = splitmix64(fnv1a_64(key));
    let h2 = splitmix64(h1 ^ (key.len() as u64).wrapping_mul(0x517c_c1b7_2722_0a95)) | 1;
    (h1, h2)
}

const SBBF_H0: u64 = 0xa076_1d64_78bd_642f;
const SBBF_H1: u64 = 0xe703_7ed1_a0b4_28db;
const SBBF_H2: u64 = 0x8ebc_6af0_9c88_c6e3;
const SBBF_H3: u64 = 0x5899_65cc_7537_4cc3;

#[inline(always)]
fn read_u32_le(bytes: &[u8]) -> u32 {
    u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

#[inline(always)]
fn read_u64_le(bytes: &[u8]) -> u64 {
    u64::from_le_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ])
}

#[inline(always)]
fn mum_xor(a: u64, b: u64) -> u64 {
    let p = u128::from(a).wrapping_mul(u128::from(b));
    (p as u64) ^ ((p >> 64) as u64)
}

/// Fast pure-Rust 64-bit word-mixing hash with 128-bit multiply-XOR avalanche
/// (zero `unsafe`, zero external crates, endian-independent).
#[inline]
fn sbbf_hash_bytes(key: &[u8]) -> u64 {
    let len = key.len();
    let len_u64 = len as u64;
    let (a, b) = if len <= 16 {
        if len >= 8 {
            (read_u64_le(&key[..8]), read_u64_le(&key[len - 8..]))
        } else if len >= 4 {
            (
                u64::from(read_u32_le(&key[..4])),
                u64::from(read_u32_le(&key[len - 4..])),
            )
        } else if len > 0 {
            let v = (u64::from(key[0]) << 16)
                | (u64::from(key[len >> 1]) << 8)
                | u64::from(key[len - 1]);
            (v, 0)
        } else {
            (0, 0)
        }
    } else if len <= 32 {
        let head = &key[..16];
        let tail = &key[len - 16..];
        let r0 = mum_xor(
            read_u64_le(&head[..8]) ^ SBBF_H0,
            read_u64_le(&head[8..16]) ^ SBBF_H1,
        );
        let r1 = mum_xor(
            read_u64_le(&tail[..8]) ^ SBBF_H2,
            read_u64_le(&tail[8..16]) ^ SBBF_H3,
        );
        return mum_xor(r0 ^ len_u64, r1 ^ SBBF_H0);
    } else {
        let mut s0 = SBBF_H0 ^ len_u64;
        let mut s1 = SBBF_H1;
        let (chunks, _) = key.as_chunks::<32>();
        for c in chunks {
            s0 = mum_xor(read_u64_le(&c[..8]) ^ s0, read_u64_le(&c[8..16]) ^ SBBF_H2);
            s1 = mum_xor(
                read_u64_le(&c[16..24]) ^ s1,
                read_u64_le(&c[24..32]) ^ SBBF_H3,
            );
        }
        let tail = &key[len - 32..];
        let r0 = mum_xor(
            read_u64_le(&tail[..8]) ^ s0,
            read_u64_le(&tail[8..16]) ^ SBBF_H1,
        );
        let r1 = mum_xor(
            read_u64_le(&tail[16..24]) ^ s1,
            read_u64_le(&tail[24..32]) ^ SBBF_H2,
        );
        return mum_xor(r0 ^ SBBF_H0, r1 ^ len_u64);
    };
    mum_xor(a ^ SBBF_H0 ^ len_u64, b ^ SBBF_H1)
}

#[inline(always)]
fn sbbf_block_index(hash: u64, num_blocks: usize) -> usize {
    // Parquet SBBF block selection: ((uint64_t)(uint32_t)(hash >> 32) * num_blocks) >> 32
    ((hash >> 32).wrapping_mul(num_blocks as u64) >> 32) as usize
}

// ---------------------------------------------------------------------------
// Parquet-compatible 256-bit Split-Block Bloom Filter (0 deps, 0 unsafe, WASM-safe)
// ---------------------------------------------------------------------------

/// Parquet-compatible 256-bit (8 × `u32` LE) Split-Block Bloom Filter.
///
/// Each key touches exactly one 32-byte block (fitting inside a single 64-byte
/// CPU cache line) and sets/checks 1 bit per 32-bit lane using [`SBBF_SALT`],
/// matching the Apache Parquet Split-Block Bloom Filter specification.
/// Callers with precomputed XXH64 hashes may use [`Self::insert_hash`] and
/// [`Self::may_contain_hash`] directly for wire compatibility with Parquet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SplitBlockBloom {
    bytes: Vec<u8>,
}

impl SplitBlockBloom {
    /// Deterministic sizing targeting ~10 bits/item with a power-of-2 block count `>= 1`.
    pub fn for_items(expected_items: usize) -> Self {
        let target_bits = expected_items.saturating_mul(10);
        let min_blocks = target_bits.div_ceil(256).max(1);
        let blocks = min_blocks
            .checked_next_power_of_two()
            .unwrap_or(MAX_SBBF_BLOCKS)
            .min(MAX_SBBF_BLOCKS);
        Self {
            bytes: vec![0u8; blocks * SBBF_BLOCK_BYTES],
        }
    }

    /// Wraps raw little-endian 256-bit block bytes, enforcing non-empty,
    /// 32-byte-multiple, power-of-2 block count `<= MAX_SBBF_BLOCKS`.
    pub fn from_raw(bytes: Vec<u8>) -> Result<Self, BundleError> {
        if bytes.is_empty() || !bytes.len().is_multiple_of(SBBF_BLOCK_BYTES) {
            return Err(BundleError::CorruptIndex(
                "invalid SBBF byte length (must be non-empty multiple of 32)".into(),
            ));
        }
        let blocks = bytes.len() / SBBF_BLOCK_BYTES;
        if !blocks.is_power_of_two() || blocks > MAX_SBBF_BLOCKS {
            return Err(BundleError::CorruptIndex(format!(
                "invalid SBBF block count {blocks} (must be power of 2 in 1..={MAX_SBBF_BLOCKS})"
            )));
        }
        Ok(Self { bytes })
    }

    /// Number of 256-bit (32-byte) blocks in this filter.
    #[inline]
    pub fn block_count(&self) -> usize {
        self.bytes.len() / SBBF_BLOCK_BYTES
    }

    /// Total serialized byte length (`block_count() * 32`).
    #[inline]
    pub fn byte_len(&self) -> usize {
        self.bytes.len()
    }

    /// Raw little-endian 256-bit block bytes (Parquet wire layout).
    #[inline]
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Inserts a precomputed 64-bit hash into the single selected 256-bit block.
    #[inline]
    pub fn insert_hash(&mut self, hash: u64) {
        let (blocks, _) = self.bytes.as_chunks_mut::<SBBF_BLOCK_BYTES>();
        let idx = sbbf_block_index(hash, blocks.len());
        let Some(block) = blocks.get_mut(idx) else {
            return;
        };
        let key = hash as u32;
        let (words, _) = block.as_chunks_mut::<4>();
        let [w0, w1, w2, w3, w4, w5, w6, w7] = words else {
            return;
        };
        *w0 = (u32::from_le_bytes(*w0) | (1u32 << (key.wrapping_mul(SBBF_SALT[0]) >> 27)))
            .to_le_bytes();
        *w1 = (u32::from_le_bytes(*w1) | (1u32 << (key.wrapping_mul(SBBF_SALT[1]) >> 27)))
            .to_le_bytes();
        *w2 = (u32::from_le_bytes(*w2) | (1u32 << (key.wrapping_mul(SBBF_SALT[2]) >> 27)))
            .to_le_bytes();
        *w3 = (u32::from_le_bytes(*w3) | (1u32 << (key.wrapping_mul(SBBF_SALT[3]) >> 27)))
            .to_le_bytes();
        *w4 = (u32::from_le_bytes(*w4) | (1u32 << (key.wrapping_mul(SBBF_SALT[4]) >> 27)))
            .to_le_bytes();
        *w5 = (u32::from_le_bytes(*w5) | (1u32 << (key.wrapping_mul(SBBF_SALT[5]) >> 27)))
            .to_le_bytes();
        *w6 = (u32::from_le_bytes(*w6) | (1u32 << (key.wrapping_mul(SBBF_SALT[6]) >> 27)))
            .to_le_bytes();
        *w7 = (u32::from_le_bytes(*w7) | (1u32 << (key.wrapping_mul(SBBF_SALT[7]) >> 27)))
            .to_le_bytes();
    }

    /// Returns `false` iff `hash` is provably absent from this filter (zero false negatives).
    ///
    /// Branchless single-pass check across all 8 lanes in the selected 32-byte block
    /// to avoid data-dependent branch mispredictions on negative probes.
    #[inline]
    pub fn may_contain_hash(&self, hash: u64) -> bool {
        let (blocks, _) = self.bytes.as_chunks::<SBBF_BLOCK_BYTES>();
        let idx = sbbf_block_index(hash, blocks.len());
        let Some(block) = blocks.get(idx) else {
            return false;
        };
        let key = hash as u32;
        let (words, _) = block.as_chunks::<4>();
        let [w0, w1, w2, w3, w4, w5, w6, w7] = words else {
            return false;
        };
        let b0 = key.wrapping_mul(SBBF_SALT[0]) >> 27;
        let b1 = key.wrapping_mul(SBBF_SALT[1]) >> 27;
        let b2 = key.wrapping_mul(SBBF_SALT[2]) >> 27;
        let b3 = key.wrapping_mul(SBBF_SALT[3]) >> 27;
        let b4 = key.wrapping_mul(SBBF_SALT[4]) >> 27;
        let b5 = key.wrapping_mul(SBBF_SALT[5]) >> 27;
        let b6 = key.wrapping_mul(SBBF_SALT[6]) >> 27;
        let b7 = key.wrapping_mul(SBBF_SALT[7]) >> 27;
        let hit = (u32::from_le_bytes(*w0) >> b0)
            & (u32::from_le_bytes(*w1) >> b1)
            & (u32::from_le_bytes(*w2) >> b2)
            & (u32::from_le_bytes(*w3) >> b3)
            & (u32::from_le_bytes(*w4) >> b4)
            & (u32::from_le_bytes(*w5) >> b5)
            & (u32::from_le_bytes(*w6) >> b6)
            & (u32::from_le_bytes(*w7) >> b7);
        (hit & 1) != 0
    }

    /// Computes the legacy `RULP2` (`v0.5.0`) 64-bit hash used by [`Self::insert_bytes`]
    /// and [`Self::may_contain_bytes`] (FNV-1a 64 mixed with SplitMix64 for full avalanche).
    #[inline]
    pub fn hash_bytes(key: &[u8]) -> u64 {
        splitmix64(fnv1a_64(key))
    }

    /// Computes the fast `RULP3` pure-Rust 64-bit hash used by [`Self::insert_bytes_v3`]
    /// and [`Self::may_contain_bytes_v3`] (word-at-a-time 128-bit multiply-XOR mixing).
    #[inline]
    pub fn hash_bytes_v3(key: &[u8]) -> u64 {
        sbbf_hash_bytes(key)
    }

    /// Inserts `key` in `O(1)` time using the legacy `RULP2` (`v0.5.0`) hash.
    #[inline]
    pub fn insert_bytes(&mut self, key: &[u8]) {
        self.insert_hash(Self::hash_bytes(key));
    }

    /// Returns `false` iff `key` is provably absent using the legacy `RULP2` (`v0.5.0`) hash.
    #[inline]
    pub fn may_contain_bytes(&self, key: &[u8]) -> bool {
        self.may_contain_hash(Self::hash_bytes(key))
    }

    /// Inserts `key` in `O(1)` time using the fast `RULP3` word-mixing hash.
    #[inline]
    pub fn insert_bytes_v3(&mut self, key: &[u8]) {
        self.insert_hash(Self::hash_bytes_v3(key));
    }

    /// Returns `false` iff `key` is provably absent using the fast `RULP3` word-mixing hash.
    #[inline]
    pub fn may_contain_bytes_v3(&self, key: &[u8]) -> bool {
        self.may_contain_hash(Self::hash_bytes_v3(key))
    }
}

// ---------------------------------------------------------------------------
// 8-byte lexicographical prefix bounds (zero false negatives on prefix/point)
// ---------------------------------------------------------------------------

/// Fixed 8-byte lexicographical min/max prefix summary for a chunk or partition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PrefixBounds {
    pub min_prefix: [u8; 8],
    pub max_prefix: [u8; 8],
    pub empty: bool,
}

impl Default for PrefixBounds {
    fn default() -> Self {
        Self::new()
    }
}

impl PrefixBounds {
    pub const fn new() -> Self {
        Self {
            min_prefix: [0xff; 8],
            max_prefix: [0x00; 8],
            empty: true,
        }
    }

    pub fn observe(&mut self, key: &[u8]) {
        let p = key_to_prefix8(key);
        if self.empty {
            self.min_prefix = p;
            self.max_prefix = p;
            self.empty = false;
        } else {
            if p < self.min_prefix {
                self.min_prefix = p;
            }
            if p > self.max_prefix {
                self.max_prefix = p;
            }
        }
    }

    /// Returns `false` iff no key in this chunk can equal `key`.
    pub fn may_contain_key(&self, key: &[u8]) -> bool {
        if self.empty {
            return false;
        }
        let p = key_to_prefix8(key);
        p >= self.min_prefix && p <= self.max_prefix
    }

    /// Returns `false` iff no key in this chunk can start with `prefix`.
    pub fn may_contain_prefix(&self, prefix: &[u8]) -> bool {
        if self.empty {
            return false;
        }
        let n = prefix.len().min(8);
        let mut lo = [0x00u8; 8];
        let mut hi = [0xffu8; 8];
        lo[..n].copy_from_slice(&prefix[..n]);
        hi[..n].copy_from_slice(&prefix[..n]);
        !(hi < self.min_prefix || lo > self.max_prefix)
    }
}

fn key_to_prefix8(key: &[u8]) -> [u8; 8] {
    let mut out = [0u8; 8];
    let n = key.len().min(8);
    out[..n].copy_from_slice(&key[..n]);
    out
}

// ---------------------------------------------------------------------------
// Sub-row-group pruning record & binary codec
// ---------------------------------------------------------------------------

/// Sub-row-group / per-entry pruning record packed inside [`PRUNE_INDEX_ENTRY`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubGroupPruneEntry {
    pub entry_name: String,
    pub column_name: String,
    pub row_start: u64,
    pub row_count: u64,
    pub prefix_bounds: PrefixBounds,
    pub bloom: BundleBloom,
}

impl SubGroupPruneEntry {
    /// Builds a pruning record in a single `O(N)` pass over `keys`.
    pub fn build<'a>(
        entry_name: impl Into<String>,
        column_name: impl Into<String>,
        row_start: u64,
        keys: impl IntoIterator<Item = &'a [u8]>,
        expected_items: usize,
    ) -> Self {
        let mut prefix_bounds = PrefixBounds::new();
        let mut bloom = BundleBloom::for_items(expected_items);
        let mut count = 0u64;
        for key in keys {
            prefix_bounds.observe(key);
            bloom.insert(key);
            count += 1;
        }
        Self {
            entry_name: entry_name.into(),
            column_name: column_name.into(),
            row_start,
            row_count: count,
            prefix_bounds,
            bloom,
        }
    }

    pub fn may_contain_key(&self, key: &[u8]) -> bool {
        self.prefix_bounds.may_contain_key(key) && self.bloom.may_contain(key)
    }

    pub fn may_contain_prefix(&self, prefix: &[u8]) -> bool {
        self.prefix_bounds.may_contain_prefix(prefix)
    }
}

/// Encodes pruning records into canonical binary bytes (`RULP1\0\0\0` magic).
pub fn encode_prune_index(entries: &[SubGroupPruneEntry]) -> Vec<u8> {
    let cap = entries.iter().fold(12usize, |acc, e| {
        acc.saturating_add(4 + 4 + 8 + 8 + 1 + 8 + 8 + 1 + 4)
            .saturating_add(e.entry_name.len())
            .saturating_add(e.column_name.len())
            .saturating_add(e.bloom.byte_len())
    });
    let mut out = Vec::with_capacity(cap);
    out.extend_from_slice(PRUNE_INDEX_MAGIC);
    out.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    for e in entries {
        let en = e.entry_name.as_bytes();
        let cn = e.column_name.as_bytes();
        out.extend_from_slice(&(en.len() as u32).to_le_bytes());
        out.extend_from_slice(en);
        out.extend_from_slice(&(cn.len() as u32).to_le_bytes());
        out.extend_from_slice(cn);
        out.extend_from_slice(&e.row_start.to_le_bytes());
        out.extend_from_slice(&e.row_count.to_le_bytes());
        out.push(u8::from(e.prefix_bounds.empty));
        out.extend_from_slice(&e.prefix_bounds.min_prefix);
        out.extend_from_slice(&e.prefix_bounds.max_prefix);
        out.push(e.bloom.k());
        out.extend_from_slice(&(e.bloom.byte_len() as u32).to_le_bytes());
        out.extend_from_slice(e.bloom.as_bytes());
    }
    out
}

/// Decodes pruning records from canonical binary bytes (`RULP1\0\0\0`), fail-closed.
pub fn decode_prune_index(bytes: &[u8]) -> Result<Vec<SubGroupPruneEntry>, BundleError> {
    if bytes.len() < 12 || &bytes[..8] != PRUNE_INDEX_MAGIC {
        return Err(BundleError::CorruptIndex("bad prune index magic".into()));
    }
    let count = u32::from_le_bytes(
        bytes[8..12]
            .try_into()
            .map_err(|_| BundleError::CorruptIndex("bad prune count".into()))?,
    ) as usize;
    let mut pos = 12usize;
    let mut out = Vec::with_capacity(count.min(4096));
    for _ in 0..count {
        let entry_name = read_len_prefixed_str(bytes, &mut pos, "entry_name")?;
        let column_name = read_len_prefixed_str(bytes, &mut pos, "column_name")?;
        if bytes.len().saturating_sub(pos) < 8 + 8 + 1 + 8 + 8 + 1 + 4 {
            return Err(BundleError::CorruptIndex("truncated prune record".into()));
        }
        let row_start = u64::from_le_bytes(
            bytes[pos..pos + 8]
                .try_into()
                .map_err(|_| BundleError::CorruptIndex("bad row_start".into()))?,
        );
        pos += 8;
        let row_count = u64::from_le_bytes(
            bytes[pos..pos + 8]
                .try_into()
                .map_err(|_| BundleError::CorruptIndex("bad row_count".into()))?,
        );
        pos += 8;
        let empty = match bytes[pos] {
            0 => false,
            1 => true,
            other => {
                return Err(BundleError::CorruptIndex(format!(
                    "invalid prefix empty flag {other}"
                )));
            }
        };
        pos += 1;
        let mut min_prefix = [0u8; 8];
        min_prefix.copy_from_slice(&bytes[pos..pos + 8]);
        pos += 8;
        let mut max_prefix = [0u8; 8];
        max_prefix.copy_from_slice(&bytes[pos..pos + 8]);
        pos += 8;
        let k = bytes[pos];
        pos += 1;
        let bloom_len = u32::from_le_bytes(
            bytes[pos..pos + 4]
                .try_into()
                .map_err(|_| BundleError::CorruptIndex("bad bloom length".into()))?,
        ) as usize;
        pos += 4;
        let bloom_end = pos
            .checked_add(bloom_len)
            .ok_or_else(|| BundleError::CorruptIndex("bloom length overflow".into()))?;
        if bloom_end > bytes.len() {
            return Err(BundleError::CorruptIndex("truncated bloom bytes".into()));
        }
        let bloom = BundleBloom::from_raw(bytes[pos..bloom_end].to_vec(), k)?;
        pos = bloom_end;
        out.push(SubGroupPruneEntry {
            entry_name,
            column_name,
            row_start,
            row_count,
            prefix_bounds: PrefixBounds {
                min_prefix,
                max_prefix,
                empty,
            },
            bloom,
        });
    }
    if pos != bytes.len() {
        return Err(BundleError::CorruptIndex(
            "trailing unparsed prune index bytes".into(),
        ));
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Sub-row-group pruning record V2 (RULP2\0\0\0, SplitBlockBloom)
// ---------------------------------------------------------------------------

/// V2 sub-row-group / per-entry pruning record backed by [`SplitBlockBloom`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubGroupPruneEntryV2 {
    pub entry_name: String,
    pub column_name: String,
    pub row_start: u64,
    pub row_count: u64,
    pub prefix_bounds: PrefixBounds,
    pub bloom: SplitBlockBloom,
}

impl SubGroupPruneEntryV2 {
    /// Builds a V2 pruning record in a single `O(N)` pass over `keys`.
    pub fn build<'a>(
        entry_name: impl Into<String>,
        column_name: impl Into<String>,
        row_start: u64,
        keys: impl IntoIterator<Item = &'a [u8]>,
        expected_items: usize,
    ) -> Self {
        let mut prefix_bounds = PrefixBounds::new();
        let mut bloom = SplitBlockBloom::for_items(expected_items);
        let mut count = 0u64;
        for key in keys {
            prefix_bounds.observe(key);
            bloom.insert_bytes(key);
            count += 1;
        }
        Self {
            entry_name: entry_name.into(),
            column_name: column_name.into(),
            row_start,
            row_count: count,
            prefix_bounds,
            bloom,
        }
    }

    pub fn may_contain_key(&self, key: &[u8]) -> bool {
        self.prefix_bounds.may_contain_key(key) && self.bloom.may_contain_bytes(key)
    }

    pub fn may_contain_prefix(&self, prefix: &[u8]) -> bool {
        self.prefix_bounds.may_contain_prefix(prefix)
    }
}

/// V3 sub-row-group / per-entry pruning record backed by [`SplitBlockBloom`]
/// with the fast word-mixing `RULP3` hash ([`SplitBlockBloom::hash_bytes_v3`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubGroupPruneEntryV3 {
    pub entry_name: String,
    pub column_name: String,
    pub row_start: u64,
    pub row_count: u64,
    pub prefix_bounds: PrefixBounds,
    pub bloom: SplitBlockBloom,
}

impl SubGroupPruneEntryV3 {
    /// Builds a V3 (`RULP3`) pruning record in a single `O(N)` pass over `keys`.
    pub fn build<'a>(
        entry_name: impl Into<String>,
        column_name: impl Into<String>,
        row_start: u64,
        keys: impl IntoIterator<Item = &'a [u8]>,
        expected_items: usize,
    ) -> Self {
        let mut prefix_bounds = PrefixBounds::new();
        let mut bloom = SplitBlockBloom::for_items(expected_items);
        let mut count = 0u64;
        for key in keys {
            prefix_bounds.observe(key);
            bloom.insert_bytes_v3(key);
            count += 1;
        }
        Self {
            entry_name: entry_name.into(),
            column_name: column_name.into(),
            row_start,
            row_count: count,
            prefix_bounds,
            bloom,
        }
    }

    pub fn may_contain_key(&self, key: &[u8]) -> bool {
        self.prefix_bounds.may_contain_key(key) && self.bloom.may_contain_bytes_v3(key)
    }

    pub fn may_contain_prefix(&self, prefix: &[u8]) -> bool {
        self.prefix_bounds.may_contain_prefix(prefix)
    }
}

/// Decoded pruning index supporting legacy `RULP1\0\0\0`, legacy `RULP2\0\0\0`,
/// and additive fast-hash `RULP3\0\0\0`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PruneIndex {
    V1(Vec<SubGroupPruneEntry>),
    V2(Vec<SubGroupPruneEntryV2>),
    V3(Vec<SubGroupPruneEntryV3>),
}

fn encode_prune_index_sbbf(
    magic: &[u8; 8],
    entries: &[(&str, &str, u64, u64, PrefixBounds, &SplitBlockBloom)],
) -> Vec<u8> {
    let cap = entries.iter().fold(12usize, |acc, e| {
        acc.saturating_add(4 + 4 + 8 + 8 + 1 + 8 + 8 + 4)
            .saturating_add(e.0.len())
            .saturating_add(e.1.len())
            .saturating_add(e.5.byte_len())
    });
    let mut out = Vec::with_capacity(cap);
    out.extend_from_slice(magic);
    out.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    for (entry_name, column_name, row_start, row_count, prefix_bounds, bloom) in entries {
        let en = entry_name.as_bytes();
        let cn = column_name.as_bytes();
        out.extend_from_slice(&(en.len() as u32).to_le_bytes());
        out.extend_from_slice(en);
        out.extend_from_slice(&(cn.len() as u32).to_le_bytes());
        out.extend_from_slice(cn);
        out.extend_from_slice(&row_start.to_le_bytes());
        out.extend_from_slice(&row_count.to_le_bytes());
        out.push(u8::from(prefix_bounds.empty));
        out.extend_from_slice(&prefix_bounds.min_prefix);
        out.extend_from_slice(&prefix_bounds.max_prefix);
        out.extend_from_slice(&(bloom.block_count() as u32).to_le_bytes());
        out.extend_from_slice(bloom.as_bytes());
    }
    out
}

/// Encodes V2 pruning records into canonical binary bytes (`RULP2\0\0\0` magic).
pub fn encode_prune_index_v2(entries: &[SubGroupPruneEntryV2]) -> Vec<u8> {
    let refs: Vec<_> = entries
        .iter()
        .map(|e| {
            (
                e.entry_name.as_str(),
                e.column_name.as_str(),
                e.row_start,
                e.row_count,
                e.prefix_bounds,
                &e.bloom,
            )
        })
        .collect();
    encode_prune_index_sbbf(PRUNE_INDEX_V2_MAGIC, &refs)
}

/// Encodes V3 pruning records into canonical binary bytes (`RULP3\0\0\0` magic).
pub fn encode_prune_index_v3(entries: &[SubGroupPruneEntryV3]) -> Vec<u8> {
    let refs: Vec<_> = entries
        .iter()
        .map(|e| {
            (
                e.entry_name.as_str(),
                e.column_name.as_str(),
                e.row_start,
                e.row_count,
                e.prefix_bounds,
                &e.bloom,
            )
        })
        .collect();
    encode_prune_index_sbbf(PRUNE_INDEX_V3_MAGIC, &refs)
}

type RawSbbfRecord = (String, String, u64, u64, PrefixBounds, SplitBlockBloom);

fn decode_prune_index_sbbf(
    bytes: &[u8],
    expected_magic: &[u8; 8],
    label: &str,
) -> Result<Vec<RawSbbfRecord>, BundleError> {
    if bytes.len() < 12 || &bytes[..8] != expected_magic {
        return Err(BundleError::CorruptIndex(format!(
            "bad prune index {label} magic"
        )));
    }
    let count = u32::from_le_bytes(
        bytes[8..12]
            .try_into()
            .map_err(|_| BundleError::CorruptIndex(format!("bad prune {label} count")))?,
    ) as usize;
    let mut pos = 12usize;
    let mut out = Vec::with_capacity(count.min(4096));
    for _ in 0..count {
        let entry_name = read_len_prefixed_str(bytes, &mut pos, "entry_name")?;
        let column_name = read_len_prefixed_str(bytes, &mut pos, "column_name")?;
        if bytes.len().saturating_sub(pos) < 8 + 8 + 1 + 8 + 8 + 4 {
            return Err(BundleError::CorruptIndex(format!(
                "truncated prune {label} record"
            )));
        }
        let row_start = u64::from_le_bytes(
            bytes[pos..pos + 8]
                .try_into()
                .map_err(|_| BundleError::CorruptIndex("bad row_start".into()))?,
        );
        pos += 8;
        let row_count = u64::from_le_bytes(
            bytes[pos..pos + 8]
                .try_into()
                .map_err(|_| BundleError::CorruptIndex("bad row_count".into()))?,
        );
        pos += 8;
        let empty = match bytes[pos] {
            0 => false,
            1 => true,
            other => {
                return Err(BundleError::CorruptIndex(format!(
                    "invalid prefix empty flag {other}"
                )));
            }
        };
        pos += 1;
        let mut min_prefix = [0u8; 8];
        min_prefix.copy_from_slice(&bytes[pos..pos + 8]);
        pos += 8;
        let mut max_prefix = [0u8; 8];
        max_prefix.copy_from_slice(&bytes[pos..pos + 8]);
        pos += 8;
        let block_count = u32::from_le_bytes(
            bytes[pos..pos + 4]
                .try_into()
                .map_err(|_| BundleError::CorruptIndex("bad sbbf block_count".into()))?,
        ) as usize;
        pos += 4;
        if block_count == 0 || !block_count.is_power_of_two() || block_count > MAX_SBBF_BLOCKS {
            return Err(BundleError::CorruptIndex(format!(
                "invalid SBBF block count {block_count}"
            )));
        }
        let bloom_len = block_count
            .checked_mul(SBBF_BLOCK_BYTES)
            .ok_or_else(|| BundleError::CorruptIndex("sbbf length overflow".into()))?;
        let bloom_end = pos
            .checked_add(bloom_len)
            .ok_or_else(|| BundleError::CorruptIndex("sbbf end overflow".into()))?;
        if bloom_end > bytes.len() {
            return Err(BundleError::CorruptIndex("truncated sbbf bytes".into()));
        }
        let bloom = SplitBlockBloom::from_raw(bytes[pos..bloom_end].to_vec())?;
        pos = bloom_end;
        out.push((
            entry_name,
            column_name,
            row_start,
            row_count,
            PrefixBounds {
                min_prefix,
                max_prefix,
                empty,
            },
            bloom,
        ));
    }
    if pos != bytes.len() {
        return Err(BundleError::CorruptIndex(format!(
            "trailing unparsed prune index {label} bytes"
        )));
    }
    Ok(out)
}

/// Decodes legacy V2 pruning records from canonical binary bytes (`RULP2\0\0\0`), fail-closed.
pub fn decode_prune_index_v2(bytes: &[u8]) -> Result<Vec<SubGroupPruneEntryV2>, BundleError> {
    decode_prune_index_sbbf(bytes, PRUNE_INDEX_V2_MAGIC, "v2").map(|rows| {
        rows.into_iter()
            .map(
                |(entry_name, column_name, row_start, row_count, prefix_bounds, bloom)| {
                    SubGroupPruneEntryV2 {
                        entry_name,
                        column_name,
                        row_start,
                        row_count,
                        prefix_bounds,
                        bloom,
                    }
                },
            )
            .collect()
    })
}

/// Decodes V3 pruning records from canonical binary bytes (`RULP3\0\0\0`), fail-closed.
pub fn decode_prune_index_v3(bytes: &[u8]) -> Result<Vec<SubGroupPruneEntryV3>, BundleError> {
    decode_prune_index_sbbf(bytes, PRUNE_INDEX_V3_MAGIC, "v3").map(|rows| {
        rows.into_iter()
            .map(
                |(entry_name, column_name, row_start, row_count, prefix_bounds, bloom)| {
                    SubGroupPruneEntryV3 {
                        entry_name,
                        column_name,
                        row_start,
                        row_count,
                        prefix_bounds,
                        bloom,
                    }
                },
            )
            .collect()
    })
}

/// Decodes a `RULP1\0\0\0`, `RULP2\0\0\0`, or `RULP3\0\0\0` pruning index, rejecting unknown magics.
pub fn decode_prune_index_any(bytes: &[u8]) -> Result<PruneIndex, BundleError> {
    if bytes.len() < 8 {
        return Err(BundleError::CorruptIndex("truncated prune index".into()));
    }
    match &bytes[..8] {
        m if m == PRUNE_INDEX_MAGIC => decode_prune_index(bytes).map(PruneIndex::V1),
        m if m == PRUNE_INDEX_V2_MAGIC => decode_prune_index_v2(bytes).map(PruneIndex::V2),
        m if m == PRUNE_INDEX_V3_MAGIC => decode_prune_index_v3(bytes).map(PruneIndex::V3),
        _ => Err(BundleError::CorruptIndex("bad prune index magic".into())),
    }
}

fn read_len_prefixed_str(
    bytes: &[u8],
    pos: &mut usize,
    field: &str,
) -> Result<String, BundleError> {
    if bytes.len().saturating_sub(*pos) < 4 {
        return Err(BundleError::CorruptIndex(format!(
            "truncated {field} length"
        )));
    }
    let len = u32::from_le_bytes(
        bytes[*pos..*pos + 4]
            .try_into()
            .map_err(|_| BundleError::CorruptIndex(format!("bad {field} length")))?,
    ) as usize;
    *pos += 4;
    let end = pos
        .checked_add(len)
        .ok_or_else(|| BundleError::CorruptIndex(format!("{field} length overflow")))?;
    if end > bytes.len() {
        return Err(BundleError::CorruptIndex(format!(
            "truncated {field} bytes"
        )));
    }
    let s = std::str::from_utf8(&bytes[*pos..end])
        .map_err(|_| BundleError::CorruptIndex(format!("{field} is not UTF-8")))?
        .to_string();
    *pos = end;
    Ok(s)
}

/// Builds a `RULB1` single-file bundle containing `entries` (with size-gated zstd
/// compression on data/dictionary/vector entries) plus the uncompressed,
/// SHA-256-verified sub-row-group pruning index ([`PRUNE_INDEX_ENTRY`]) using an
/// explicit [`rulite_columns::codec::CompressionConfig`].
pub fn build_bundle_with_prune_meta_with_config(
    mut entries: Vec<(String, BundleEntryKind, Vec<u8>)>,
    prune_entries: &[SubGroupPruneEntry],
    cfg: &rulite_columns::codec::CompressionConfig,
) -> Result<Vec<u8>, BundleError> {
    if !prune_entries.is_empty() {
        entries.push((
            PRUNE_INDEX_ENTRY.to_string(),
            BundleEntryKind::Other,
            encode_prune_index(prune_entries),
        ));
    }
    crate::bundle::build_bundle_bytes_with_config(entries, cfg)
}

/// SHA-256-verified sub-row-group pruning index ([`PRUNE_INDEX_ENTRY`]).
pub fn build_bundle_with_prune_meta_zstd(
    mut entries: Vec<(String, BundleEntryKind, Vec<u8>)>,
    prune_entries: &[SubGroupPruneEntry],
) -> Result<Vec<u8>, BundleError> {
    if !prune_entries.is_empty() {
        entries.push((
            PRUNE_INDEX_ENTRY.to_string(),
            BundleEntryKind::Other,
            encode_prune_index(prune_entries),
        ));
    }
    build_bundle_bytes_zstd(entries)
}

/// Builds a `RULB1` single-file bundle containing `entries` plus the SHA-256-verified
/// sub-row-group pruning index ([`PRUNE_INDEX_ENTRY`]).
pub fn build_bundle_with_prune_meta(
    mut entries: Vec<(String, BundleEntryKind, Vec<u8>)>,
    prune_entries: &[SubGroupPruneEntry],
) -> Result<Vec<u8>, BundleError> {
    if !prune_entries.is_empty() {
        entries.push((
            PRUNE_INDEX_ENTRY.to_string(),
            BundleEntryKind::Other,
            encode_prune_index(prune_entries),
        ));
    }
    build_bundle_bytes(entries)
}

/// Builds a `RULB1` single-file bundle containing `entries` (compressed with `cfg`)
/// plus the uncompressed, SHA-256-verified `RULP2` ([`SplitBlockBloom`]) pruning index.
pub fn build_bundle_with_prune_meta_v2_with_config(
    mut entries: Vec<(String, BundleEntryKind, Vec<u8>)>,
    prune_entries: &[SubGroupPruneEntryV2],
    cfg: &rulite_columns::codec::CompressionConfig,
) -> Result<Vec<u8>, BundleError> {
    if !prune_entries.is_empty() {
        entries.push((
            PRUNE_INDEX_ENTRY.to_string(),
            BundleEntryKind::Other,
            encode_prune_index_v2(prune_entries),
        ));
    }
    crate::bundle::build_bundle_bytes_with_config(entries, cfg)
}

/// Builds a `RULB1` single-file bundle containing `entries` (with size-gated zstd
/// compression on data/dictionary/vector entries) plus the uncompressed,
/// SHA-256-verified `RULP2` ([`SplitBlockBloom`]) pruning index.
pub fn build_bundle_with_prune_meta_v2_zstd(
    mut entries: Vec<(String, BundleEntryKind, Vec<u8>)>,
    prune_entries: &[SubGroupPruneEntryV2],
) -> Result<Vec<u8>, BundleError> {
    if !prune_entries.is_empty() {
        entries.push((
            PRUNE_INDEX_ENTRY.to_string(),
            BundleEntryKind::Other,
            encode_prune_index_v2(prune_entries),
        ));
    }
    build_bundle_bytes_zstd(entries)
}

/// Builds a `RULB1` single-file bundle containing `entries` plus the SHA-256-verified
/// `RULP2` ([`SplitBlockBloom`]) pruning index.
pub fn build_bundle_with_prune_meta_v2(
    mut entries: Vec<(String, BundleEntryKind, Vec<u8>)>,
    prune_entries: &[SubGroupPruneEntryV2],
) -> Result<Vec<u8>, BundleError> {
    if !prune_entries.is_empty() {
        entries.push((
            PRUNE_INDEX_ENTRY.to_string(),
            BundleEntryKind::Other,
            encode_prune_index_v2(prune_entries),
        ));
    }
    build_bundle_bytes(entries)
}

/// Builds a `RULB1` single-file bundle containing `entries` (compressed with `cfg`)
/// plus the uncompressed, SHA-256-verified `RULP3` ([`SplitBlockBloom`]) pruning index.
pub fn build_bundle_with_prune_meta_v3_with_config(
    mut entries: Vec<(String, BundleEntryKind, Vec<u8>)>,
    prune_entries: &[SubGroupPruneEntryV3],
    cfg: &rulite_columns::codec::CompressionConfig,
) -> Result<Vec<u8>, BundleError> {
    if !prune_entries.is_empty() {
        entries.push((
            PRUNE_INDEX_ENTRY.to_string(),
            BundleEntryKind::Other,
            encode_prune_index_v3(prune_entries),
        ));
    }
    crate::bundle::build_bundle_bytes_with_config(entries, cfg)
}

/// Builds a `RULB1` single-file bundle containing `entries` (with size-gated zstd
/// compression on data/dictionary/vector entries) plus the uncompressed,
/// SHA-256-verified `RULP3` ([`SplitBlockBloom`], fast word-mixing hash) pruning index.
pub fn build_bundle_with_prune_meta_v3_zstd(
    mut entries: Vec<(String, BundleEntryKind, Vec<u8>)>,
    prune_entries: &[SubGroupPruneEntryV3],
) -> Result<Vec<u8>, BundleError> {
    if !prune_entries.is_empty() {
        entries.push((
            PRUNE_INDEX_ENTRY.to_string(),
            BundleEntryKind::Other,
            encode_prune_index_v3(prune_entries),
        ));
    }
    build_bundle_bytes_zstd(entries)
}

/// Builds a `RULB1` single-file bundle containing `entries` plus the SHA-256-verified
/// `RULP3` ([`SplitBlockBloom`], fast word-mixing hash) pruning index.
pub fn build_bundle_with_prune_meta_v3(
    mut entries: Vec<(String, BundleEntryKind, Vec<u8>)>,
    prune_entries: &[SubGroupPruneEntryV3],
) -> Result<Vec<u8>, BundleError> {
    if !prune_entries.is_empty() {
        entries.push((
            PRUNE_INDEX_ENTRY.to_string(),
            BundleEntryKind::Other,
            encode_prune_index_v3(prune_entries),
        ));
    }
    build_bundle_bytes(entries)
}

// ---------------------------------------------------------------------------
// HTTP Range-compatible bundle client
// ---------------------------------------------------------------------------

/// Byte-range reader abstraction for `RULB1` bundles (HTTP Range / R2 / S3 / local slice).
pub trait BundleRangeSource {
    fn byte_len(&self) -> u64;
    fn read_range(&self, offset: u64, len: usize) -> Result<Vec<u8>, BundleError>;
}

/// Observed Range request counters for [`SliceBundleRangeSource`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RangeReadMetrics {
    pub requests: u64,
    pub bytes_read: u64,
}

/// In-memory counting [`BundleRangeSource`] for deterministic tests & benchmarks.
#[derive(Debug)]
pub struct SliceBundleRangeSource<'a> {
    bytes: &'a [u8],
    requests: AtomicU64,
    bytes_read: AtomicU64,
}

impl<'a> SliceBundleRangeSource<'a> {
    pub fn new(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            requests: AtomicU64::new(0),
            bytes_read: AtomicU64::new(0),
        }
    }

    pub fn metrics(&self) -> RangeReadMetrics {
        RangeReadMetrics {
            requests: self.requests.load(Ordering::Relaxed),
            bytes_read: self.bytes_read.load(Ordering::Relaxed),
        }
    }
}

impl BundleRangeSource for SliceBundleRangeSource<'_> {
    fn byte_len(&self) -> u64 {
        self.bytes.len() as u64
    }

    fn read_range(&self, offset: u64, len: usize) -> Result<Vec<u8>, BundleError> {
        let start = usize::try_from(offset).map_err(|_| BundleError::Truncated)?;
        let end = start.checked_add(len).ok_or(BundleError::Truncated)?;
        let slice = self.bytes.get(start..end).ok_or(BundleError::Truncated)?;
        self.requests.fetch_add(1, Ordering::Relaxed);
        self.bytes_read
            .fetch_add(slice.len() as u64, Ordering::Relaxed);
        Ok(slice.to_vec())
    }
}

/// Footer-first, Range-compatible, SHA-256-verifying client for `RULB1` bundles.
#[derive(Debug)]
pub struct RangeBundleClient<S: BundleRangeSource> {
    source: S,
    entries: BTreeMap<String, BundleEntry>,
    index_sha256: [u8; 32],
    prune_index: Option<PruneIndex>,
}

impl<S: BundleRangeSource> RangeBundleClient<S> {
    /// Opens a remote/Range bundle in exactly **2 Range requests**:
    /// 1. 48-byte trailer (`magic || index_len || index_sha256`)
    /// 2. Footer index bytes (verified against `index_sha256` before returning)
    pub fn open(source: S) -> Result<Self, BundleError> {
        let total = source.byte_len();
        if total < BUNDLE_TRAILER_LEN as u64 {
            return Err(BundleError::Truncated);
        }
        let trailer_start = total - BUNDLE_TRAILER_LEN as u64;
        let trailer = source.read_range(trailer_start, BUNDLE_TRAILER_LEN)?;
        if trailer.len() != BUNDLE_TRAILER_LEN {
            return Err(BundleError::Truncated);
        }
        if &trailer[40..48] != BUNDLE_MAGIC {
            return Err(BundleError::BadMagic);
        }
        let index_len_u64 = u64::from_le_bytes(
            trailer[32..40]
                .try_into()
                .map_err(|_| BundleError::CorruptIndex("bad index length".into()))?,
        );
        if index_len_u64 > trailer_start {
            return Err(BundleError::Truncated);
        }
        let index_len = usize::try_from(index_len_u64).map_err(|_| BundleError::Truncated)?;
        let index_start = trailer_start - index_len_u64;
        let mut index_sha256 = [0u8; 32];
        index_sha256.copy_from_slice(&trailer[..32]);

        let index_bytes = source.read_range(index_start, index_len)?;
        if index_bytes.len() != index_len {
            return Err(BundleError::Truncated);
        }
        if sha256_bytes(&index_bytes) != index_sha256 {
            return Err(BundleError::IndexDigestMismatch);
        }
        let payload_len = usize::try_from(index_start).map_err(|_| BundleError::Truncated)?;
        let entries = decode_index(&index_bytes, payload_len)?;
        Ok(Self {
            source,
            entries,
            index_sha256,
            prune_index: None,
        })
    }

    pub fn source(&self) -> &S {
        &self.source
    }

    pub fn index_sha256(&self) -> [u8; 32] {
        self.index_sha256
    }

    pub fn entry(&self, name: &str) -> Option<&BundleEntry> {
        self.entries.get(name)
    }

    pub fn entries(&self) -> impl Iterator<Item = &BundleEntry> {
        self.entries.values()
    }

    /// Fetches and SHA-256-verifies ONLY the requested entry's byte range (1 Range request).
    pub fn read_verified_entry(&self, name: &str) -> Result<Vec<u8>, BundleError> {
        let entry = self
            .entries
            .get(name)
            .ok_or_else(|| BundleError::EntryNotFound(name.to_string()))?;
        let len = usize::try_from(entry.len).map_err(|_| BundleError::OutOfBounds {
            name: entry.name.clone(),
        })?;
        let buf = self.source.read_range(entry.offset, len)?;
        if buf.len() != len {
            return Err(BundleError::Truncated);
        }
        if sha256_bytes(&buf) != entry.sha256 {
            return Err(BundleError::EntryDigestMismatch {
                name: entry.name.clone(),
            });
        }
        Ok(buf)
    }

    /// Fetches, SHA-256-verifies **before** decompressing, and decodes ONLY the
    /// requested entry's byte range (1 Range request), capped at
    /// [`MAX_DECOMPRESSED_ENTRY_BYTES`].
    pub fn read_verified_decoded_entry(&self, name: &str) -> Result<Vec<u8>, BundleError> {
        self.read_verified_decoded_entry_with_limit(name, MAX_DECOMPRESSED_ENTRY_BYTES)
    }

    /// Fetches, SHA-256-verifies **before** decompressing, and decodes ONLY the
    /// requested entry's byte range using `cfg.max_decompressed_entry_bytes` and
    /// `cfg` for multi-threaded `RULZ` decode.
    pub fn read_verified_decoded_entry_with_config(
        &self,
        name: &str,
        cfg: &rulite_columns::codec::CompressionConfig,
    ) -> Result<Vec<u8>, BundleError> {
        cfg.validate()
            .map_err(|m| BundleError::InvalidConfig(m.to_string()))?;
        let entry = self
            .entries
            .get(name)
            .ok_or_else(|| BundleError::EntryNotFound(name.to_string()))?;
        let raw = self.read_verified_entry(name)?;
        crate::bundle::decode_entry_payload_with_config(
            entry,
            &raw,
            cfg.max_decompressed_entry_bytes,
            cfg,
        )
    }

    /// Fetches, SHA-256-verifies **before** decompressing, and decodes ONLY the
    /// requested entry's byte range with an explicit uncompressed byte limit.
    pub fn read_verified_decoded_entry_with_limit(
        &self,
        name: &str,
        max_bytes: usize,
    ) -> Result<Vec<u8>, BundleError> {
        let entry = self
            .entries
            .get(name)
            .ok_or_else(|| BundleError::EntryNotFound(name.to_string()))?;
        let raw = self.read_verified_entry(name)?;
        decode_entry_payload(entry, &raw, max_bytes)
    }

    /// Fetches and SHA-256-verifies [`PRUNE_INDEX_ENTRY`] (1 Range request),
    /// accepting either `RULP1\0\0\0` or `RULP2\0\0\0`, and caches it.
    pub fn load_prune_index_any(&mut self) -> Result<&PruneIndex, BundleError> {
        if self.prune_index.is_none() {
            let raw = self.read_verified_entry(PRUNE_INDEX_ENTRY)?;
            let parsed = decode_prune_index_any(&raw)?;
            self.prune_index = Some(parsed);
        }
        self.prune_index
            .as_ref()
            .ok_or_else(|| BundleError::EntryNotFound(PRUNE_INDEX_ENTRY.into()))
    }

    /// Fetches and SHA-256-verifies a `RULP1` [`PRUNE_INDEX_ENTRY`] (1 Range request) and caches it.
    pub fn load_prune_index(&mut self) -> Result<&[SubGroupPruneEntry], BundleError> {
        match self.load_prune_index_any()? {
            PruneIndex::V1(entries) => Ok(entries.as_slice()),
            PruneIndex::V2(_) => Err(BundleError::CorruptIndex(
                "bad prune index magic: expected RULP1, found RULP2".into(),
            )),
            PruneIndex::V3(_) => Err(BundleError::CorruptIndex(
                "bad prune index magic: expected RULP1, found RULP3".into(),
            )),
        }
    }

    /// Fetches and SHA-256-verifies a legacy `RULP2` (`SplitBlockBloom`, FNV-1a+SplitMix64)
    /// [`PRUNE_INDEX_ENTRY`] (1 Range request) and caches it.
    pub fn load_prune_index_v2(&mut self) -> Result<&[SubGroupPruneEntryV2], BundleError> {
        match self.load_prune_index_any()? {
            PruneIndex::V2(entries) => Ok(entries.as_slice()),
            PruneIndex::V1(_) => Err(BundleError::CorruptIndex(
                "bad prune index v2 magic: expected RULP2, found RULP1".into(),
            )),
            PruneIndex::V3(_) => Err(BundleError::CorruptIndex(
                "bad prune index v2 magic: expected RULP2, found RULP3".into(),
            )),
        }
    }

    /// Fetches and SHA-256-verifies a `RULP3` (`SplitBlockBloom`, fast word-mixing hash)
    /// [`PRUNE_INDEX_ENTRY`] (1 Range request) and caches it.
    pub fn load_prune_index_v3(&mut self) -> Result<&[SubGroupPruneEntryV3], BundleError> {
        match self.load_prune_index_any()? {
            PruneIndex::V3(entries) => Ok(entries.as_slice()),
            PruneIndex::V1(_) => Err(BundleError::CorruptIndex(
                "bad prune index v3 magic: expected RULP3, found RULP1".into(),
            )),
            PruneIndex::V2(_) => Err(BundleError::CorruptIndex(
                "bad prune index v3 magic: expected RULP3, found RULP2".into(),
            )),
        }
    }

    /// Returns surviving sub-row-group entries matching `column_name` and exact `key`
    /// using prefix bounds + Bloom filter (zero payload Range reads).
    /// Supports `RULP1`, legacy `RULP2`, and fast-hash `RULP3` pruning indexes.
    pub fn prune_entries_for_key(
        &mut self,
        column_name: &str,
        key: &[u8],
    ) -> Result<Vec<String>, BundleError> {
        let index = self.load_prune_index_any()?;
        let mut out = Vec::new();
        match index {
            PruneIndex::V1(records) => {
                for rec in records {
                    if rec.column_name == column_name && rec.may_contain_key(key) {
                        out.push(rec.entry_name.clone());
                    }
                }
            }
            PruneIndex::V2(records) => {
                for rec in records {
                    if rec.column_name == column_name && rec.may_contain_key(key) {
                        out.push(rec.entry_name.clone());
                    }
                }
            }
            PruneIndex::V3(records) => {
                for rec in records {
                    if rec.column_name == column_name && rec.may_contain_key(key) {
                        out.push(rec.entry_name.clone());
                    }
                }
            }
        }
        Ok(out)
    }

    /// Returns surviving sub-row-group entries matching `column_name` and `prefix`
    /// using 8-byte prefix bounds (zero payload Range reads).
    /// Supports `RULP1`, legacy `RULP2`, and fast-hash `RULP3` pruning indexes.
    pub fn prune_entries_for_prefix(
        &mut self,
        column_name: &str,
        prefix: &[u8],
    ) -> Result<Vec<String>, BundleError> {
        let index = self.load_prune_index_any()?;
        let mut out = Vec::new();
        match index {
            PruneIndex::V1(records) => {
                for rec in records {
                    if rec.column_name == column_name && rec.may_contain_prefix(prefix) {
                        out.push(rec.entry_name.clone());
                    }
                }
            }
            PruneIndex::V2(records) => {
                for rec in records {
                    if rec.column_name == column_name && rec.may_contain_prefix(prefix) {
                        out.push(rec.entry_name.clone());
                    }
                }
            }
            PruneIndex::V3(records) => {
                for rec in records {
                    if rec.column_name == column_name && rec.may_contain_prefix(prefix) {
                        out.push(rec.entry_name.clone());
                    }
                }
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;

    struct LoopbackHttpRangeSource {
        addr: SocketAddr,
        len: u64,
    }

    impl BundleRangeSource for LoopbackHttpRangeSource {
        fn byte_len(&self) -> u64 {
            self.len
        }

        fn read_range(&self, offset: u64, len: usize) -> Result<Vec<u8>, BundleError> {
            if len == 0 {
                return Ok(Vec::new());
            }
            let end_incl = offset + (len as u64) - 1;
            let mut stream = TcpStream::connect(self.addr)
                .map_err(|e| BundleError::Io(format!("connect: {e}")))?;
            let req = format!(
                "GET /bundle.rulb HTTP/1.1\r\nHost: localhost\r\nRange: bytes={offset}-{end_incl}\r\nConnection: close\r\n\r\n"
            );
            stream
                .write_all(req.as_bytes())
                .map_err(|e| BundleError::Io(format!("write: {e}")))?;
            let mut resp = Vec::new();
            stream
                .read_to_end(&mut resp)
                .map_err(|e| BundleError::Io(format!("read: {e}")))?;
            let split = resp
                .windows(4)
                .position(|w| w == b"\r\n\r\n")
                .ok_or_else(|| BundleError::Io("malformed http response".into()))?;
            let header = std::str::from_utf8(&resp[..split])
                .map_err(|_| BundleError::Io("non-utf8 http header".into()))?;
            if !header.starts_with("HTTP/1.1 206") {
                return Err(BundleError::Io(format!("expected 206, got {header}")));
            }
            Ok(resp[split + 4..].to_vec())
        }
    }

    fn spawn_bundle_http_server(
        data: Vec<u8>,
    ) -> (
        SocketAddr,
        Arc<AtomicU64>,
        Arc<AtomicU64>,
        Arc<AtomicBool>,
        std::thread::JoinHandle<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let reqs = Arc::new(AtomicU64::new(0));
        let bytes = Arc::new(AtomicU64::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let (r_c, b_c, s_c) = (Arc::clone(&reqs), Arc::clone(&bytes), Arc::clone(&stop));
        let handle = std::thread::spawn(move || {
            for stream in listener.incoming() {
                if s_c.load(Ordering::Relaxed) {
                    break;
                }
                let Ok(mut stream) = stream else { break };
                let mut buf = [0u8; 1024];
                let Ok(n) = stream.read(&mut buf) else {
                    continue;
                };
                let req = std::str::from_utf8(&buf[..n]).unwrap_or("");
                if let Some(line) = req.lines().find(|l| l.starts_with("Range: bytes=")) {
                    let spec = line.trim_start_matches("Range: bytes=").trim();
                    let (s, e) = spec.split_once('-').unwrap();
                    let start: usize = s.parse().unwrap();
                    let end_incl: usize = e.parse().unwrap();
                    let slice = &data[start..=end_incl];
                    r_c.fetch_add(1, Ordering::Relaxed);
                    b_c.fetch_add(slice.len() as u64, Ordering::Relaxed);
                    let hdr = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        slice.len()
                    );
                    let _ = stream.write_all(hdr.as_bytes());
                    let _ = stream.write_all(slice);
                }
            }
        });
        (addr, reqs, bytes, stop, handle)
    }

    #[test]
    fn bloom_and_prefix_have_zero_false_negatives_and_prune_disjoint_partitions() {
        let keys_oct: Vec<Vec<u8>> = (0..500u32)
            .map(|i| format!("2026-10-tx-{i:06}").into_bytes())
            .collect();
        let keys_nov: Vec<Vec<u8>> = (0..500u32)
            .map(|i| format!("2026-11-tx-{i:06}").into_bytes())
            .collect();
        let keys_dec: Vec<Vec<u8>> = (0..500u32)
            .map(|i| format!("2026-12-tx-{i:06}").into_bytes())
            .collect();

        let p_oct = SubGroupPruneEntry::build(
            "2026-10/tx_hash.bin",
            "tx_hash",
            0,
            keys_oct.iter().map(Vec::as_slice),
            keys_oct.len(),
        );
        let p_nov = SubGroupPruneEntry::build(
            "2026-11/tx_hash.bin",
            "tx_hash",
            500,
            keys_nov.iter().map(Vec::as_slice),
            keys_nov.len(),
        );
        let p_dec = SubGroupPruneEntry::build(
            "2026-12/tx_hash.bin",
            "tx_hash",
            1000,
            keys_dec.iter().map(Vec::as_slice),
            keys_dec.len(),
        );

        // Zero false negatives across all 1,500 inserted keys.
        for k in &keys_oct {
            assert!(p_oct.may_contain_key(k));
        }
        for k in &keys_nov {
            assert!(p_nov.may_contain_key(k));
        }
        for k in &keys_dec {
            assert!(p_dec.may_contain_key(k));
        }

        // Prefix pruning isolates exact partition.
        assert!(!p_oct.may_contain_prefix(b"2026-11"));
        assert!(p_nov.may_contain_prefix(b"2026-11"));
        assert!(!p_dec.may_contain_prefix(b"2026-11"));

        // Binary roundtrip is exact.
        let raw = encode_prune_index(&[p_oct.clone(), p_nov.clone(), p_dec.clone()]);
        let decoded = decode_prune_index(&raw).unwrap();
        assert_eq!(decoded, vec![p_oct, p_nov, p_dec]);
    }

    #[test]
    fn http_range_bundle_prunes_partitions_and_rejects_one_bit_tamper() {
        let oct_payload = vec![0xAAu8; 32_768];
        let nov_payload = vec![0xBBu8; 32_768];
        let dec_payload = vec![0xCCu8; 32_768];

        let p_oct = SubGroupPruneEntry::build(
            "2026-10/t1_c0.bin",
            "tx_hash",
            0,
            [b"2026-10-0001".as_slice(), b"2026-10-0002".as_slice()],
            64,
        );
        let p_nov = SubGroupPruneEntry::build(
            "2026-11/t1_c0.bin",
            "tx_hash",
            100,
            [b"2026-11-0042".as_slice(), b"2026-11-0099".as_slice()],
            64,
        );
        let p_dec = SubGroupPruneEntry::build(
            "2026-12/t1_c0.bin",
            "tx_hash",
            200,
            [b"2026-12-0007".as_slice()],
            64,
        );

        let bundle = build_bundle_with_prune_meta(
            vec![
                (
                    "2026-10/t1_c0.bin".into(),
                    BundleEntryKind::ColumnData,
                    oct_payload.clone(),
                ),
                (
                    "2026-11/t1_c0.bin".into(),
                    BundleEntryKind::ColumnData,
                    nov_payload.clone(),
                ),
                (
                    "2026-12/t1_c0.bin".into(),
                    BundleEntryKind::ColumnData,
                    dec_payload.clone(),
                ),
            ],
            &[p_oct, p_nov, p_dec],
        )
        .unwrap();

        // 1. Live loopback HTTP/1.1 206 Range server:
        let (addr, reqs, bytes_sent, stop, handle) = spawn_bundle_http_server(bundle.clone());
        let http = LoopbackHttpRangeSource {
            addr,
            len: bundle.len() as u64,
        };
        let mut client = RangeBundleClient::open(http).unwrap();
        assert_eq!(reqs.load(Ordering::Relaxed), 2); // trailer + footer

        // Missing key: 3 Range requests total (trailer + footer + prune_meta), 0 payload bytes!
        let miss = client
            .prune_entries_for_key("tx_hash", b"2027-01-9999")
            .unwrap();
        assert!(miss.is_empty());
        assert_eq!(reqs.load(Ordering::Relaxed), 3);
        let meta_only_bytes = bytes_sent.load(Ordering::Relaxed);
        assert!(
            meta_only_bytes < 4_096,
            "metadata-only negative lookup should stay tiny, read {meta_only_bytes} B"
        );

        // Present key in 2026-11: prunes 2026-10 & 2026-12, fetches ONLY 2026-11 (4 reqs total).
        let hits = client
            .prune_entries_for_key("tx_hash", b"2026-11-0042")
            .unwrap();
        assert_eq!(hits, vec!["2026-11/t1_c0.bin".to_string()]);
        let got = client.read_verified_entry(&hits[0]).unwrap();
        assert_eq!(got, nov_payload);
        assert_eq!(reqs.load(Ordering::Relaxed), 4);
        assert!(
            bytes_sent.load(Ordering::Relaxed) < (bundle.len() as u64) / 2,
            "Range prune should skip >50% of 3-partition bundle"
        );

        stop.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect(addr);
        handle.join().unwrap();

        // 2. 1-bit tamper in 2026-11 payload MUST be rejected over Range read while 2026-10 passes.
        let mut tampered_payload = bundle.clone();
        let nov_off = client.entry("2026-11/t1_c0.bin").unwrap().offset as usize;
        tampered_payload[nov_off + 17] ^= 0x04;
        let c2 = RangeBundleClient::open(SliceBundleRangeSource::new(&tampered_payload)).unwrap();
        assert_eq!(
            c2.read_verified_entry("2026-10/t1_c0.bin").unwrap(),
            oct_payload
        );
        assert_eq!(
            c2.read_verified_entry("2026-11/t1_c0.bin"),
            Err(BundleError::EntryDigestMismatch {
                name: "2026-11/t1_c0.bin".into()
            })
        );

        // 3. 1-bit tamper in __prune_meta.bin MUST be rejected fail-closed.
        let mut tampered_prune = bundle;
        let prune_off = c2.entry(PRUNE_INDEX_ENTRY).unwrap().offset as usize;
        tampered_prune[prune_off + 2] ^= 0x01;
        let mut c3 = RangeBundleClient::open(SliceBundleRangeSource::new(&tampered_prune)).unwrap();
        assert_eq!(
            c3.load_prune_index(),
            Err(BundleError::EntryDigestMismatch {
                name: PRUNE_INDEX_ENTRY.into()
            })
        );
    }

    #[test]
    fn prune_index_truncation_corruption_and_prefix_edge_sweep() {
        let p_empty =
            SubGroupPruneEntry::build("empty/c.bin", "k", 0, std::iter::empty::<&[u8]>(), 16);
        assert!(p_empty.prefix_bounds.empty);
        assert!(!p_empty.may_contain_key(b""));
        assert!(!p_empty.may_contain_key(b"abc"));
        assert!(!p_empty.may_contain_prefix(b""));
        assert!(!p_empty.may_contain_prefix(b"a"));

        let p_edges = SubGroupPruneEntry::build(
            "edges/c.bin",
            "k",
            10,
            [
                b"".as_slice(),
                b"ab".as_slice(),
                b"ab\0".as_slice(),
                b"1234567".as_slice(),
                b"12345678".as_slice(),
                b"123456789_tail_a".as_slice(),
                b"123456789_tail_b".as_slice(),
                &[0xFFu8; 12][..],
            ],
            32,
        );
        // Zero false negatives across all edge lengths & prefixes.
        for k in [
            b"".as_slice(),
            b"ab".as_slice(),
            b"ab\0".as_slice(),
            b"1234567".as_slice(),
            b"12345678".as_slice(),
            b"123456789_tail_a".as_slice(),
            b"123456789_tail_b".as_slice(),
            &[0xFFu8; 12][..],
        ] {
            assert!(p_edges.may_contain_key(k), "false negative on {k:?}");
        }
        assert!(p_edges.may_contain_prefix(b""));
        assert!(p_edges.may_contain_prefix(b"12345678"));
        assert!(p_edges.may_contain_prefix(b"123456789_other"));
        assert!(p_edges.may_contain_prefix(&[0xFF; 4]));

        let raw = encode_prune_index(&[p_empty.clone(), p_edges.clone()]);
        assert_eq!(decode_prune_index(&raw).unwrap(), vec![p_empty, p_edges]);

        // Truncation at EVERY byte offset 0..raw.len() must fail closed without panicking.
        for cut in 0..raw.len() {
            assert!(
                matches!(
                    decode_prune_index(&raw[..cut]),
                    Err(BundleError::CorruptIndex(_))
                ),
                "expected CorruptIndex at truncation {cut}/{}",
                raw.len()
            );
        }

        // Trailing unparsed byte rejected.
        let mut with_tail = raw.clone();
        with_tail.push(0x00);
        assert!(matches!(
            decode_prune_index(&with_tail),
            Err(BundleError::CorruptIndex(_))
        ));

        // Bad magic, invalid empty flag, k=0, bloom_len=0, bloom_len=u32::MAX, invalid UTF-8 name.
        let mut bad_magic = raw.clone();
        bad_magic[0] ^= 0x01;
        assert!(matches!(
            decode_prune_index(&bad_magic),
            Err(BundleError::CorruptIndex(_))
        ));

        // Construct malformed single record with empty=2.
        let mut bad_empty = Vec::new();
        bad_empty.extend_from_slice(PRUNE_INDEX_MAGIC);
        bad_empty.extend_from_slice(&1u32.to_le_bytes());
        bad_empty.extend_from_slice(&1u32.to_le_bytes());
        bad_empty.extend_from_slice(b"a");
        bad_empty.extend_from_slice(&1u32.to_le_bytes());
        bad_empty.extend_from_slice(b"c");
        bad_empty.extend_from_slice(&0u64.to_le_bytes());
        bad_empty.extend_from_slice(&0u64.to_le_bytes());
        bad_empty.push(2u8); // invalid
        bad_empty.extend_from_slice(&[0u8; 16]);
        bad_empty.push(7u8);
        bad_empty.extend_from_slice(&64u32.to_le_bytes());
        bad_empty.extend_from_slice(&[0u8; 64]);
        assert!(matches!(
            decode_prune_index(&bad_empty),
            Err(BundleError::CorruptIndex(_))
        ));

        // k = 0 and bloom_len = 0 and bloom_len = u32::MAX all fail closed.
        let mut bad_k = bad_empty.clone();
        let len_pos = bad_k.len() - 64 - 4;
        bad_k[len_pos - 1 - 16 - 1] = 0; // empty = 0
        bad_k[len_pos - 1] = 0; // k = 0
        assert!(matches!(
            decode_prune_index(&bad_k),
            Err(BundleError::CorruptIndex(_))
        ));

        let mut bad_blen = bad_k.clone();
        bad_blen[len_pos - 1] = 7;
        bad_blen[len_pos..len_pos + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(matches!(
            decode_prune_index(&bad_blen),
            Err(BundleError::CorruptIndex(_))
        ));

        let mut bad_utf8 = bad_k;
        bad_utf8[16] = 0xFF; // entry_name byte
        assert!(matches!(
            decode_prune_index(&bad_utf8),
            Err(BundleError::CorruptIndex(_))
        ));
    }

    #[test]
    fn bloom_10k_zero_false_negatives_and_bounded_fpr() {
        let mut state = 0xDEAD_BEEF_CAFE_0364u64;
        let mut next = || {
            state = splitmix64(state);
            state
        };
        let mut present = Vec::with_capacity(10_000);
        for i in 0..10_000u32 {
            let mut k = [0u8; 16];
            k[..4].copy_from_slice(&i.to_le_bytes());
            k[4..12].copy_from_slice(&next().to_le_bytes());
            k[12..16].copy_from_slice(&0xA5A5_5A5Au32.to_le_bytes());
            present.push(k);
        }
        let mut bloom = BundleBloom::for_items(present.len());
        for k in &present {
            bloom.insert(k);
        }
        for k in &present {
            assert!(bloom.may_contain(k), "Bloom false negative!");
        }
        // Check empirical FPR on 10,000 disjoint keys (~10 bits/item, k=7 => theoretical ~0.8%).
        let mut fps = 0usize;
        for i in 0..10_000u32 {
            let mut k = [0u8; 16];
            k[..4].copy_from_slice(&(100_000 + i).to_le_bytes());
            k[4..12].copy_from_slice(&next().to_le_bytes());
            k[12..16].copy_from_slice(&0x5A5A_A5A5u32.to_le_bytes());
            if bloom.may_contain(&k) {
                fps += 1;
            }
        }
        assert!(
            fps < 300,
            "Bloom FPR unexpectedly high: {fps}/10000 ({:.2}%)",
            fps as f64 / 100.0
        );
    }

    #[test]
    fn range_client_hostile_source_tamper_matrix_caching_and_wire_compat() {
        #[derive(Debug)]
        struct HostileSource<'a> {
            inner: &'a [u8],
            mode: &'static str, // "short" | "over"
        }
        impl BundleRangeSource for HostileSource<'_> {
            fn byte_len(&self) -> u64 {
                self.inner.len() as u64
            }
            fn read_range(&self, offset: u64, len: usize) -> Result<Vec<u8>, BundleError> {
                let s = offset as usize;
                let mut v = self.inner[s..s + len].to_vec();
                match self.mode {
                    "short" => {
                        v.pop();
                    }
                    "over" => v.push(0x99),
                    _ => {}
                }
                Ok(v)
            }
        }

        let p_a = SubGroupPruneEntry::build(
            "p1/a.bin",
            "tx_hash",
            0,
            [b"alpha-001".as_slice(), b"alpha-002".as_slice()],
            32,
        );
        let p_other_col =
            SubGroupPruneEntry::build("p1/b.bin", "other_col", 0, [b"alpha-001".as_slice()], 32);
        let bundle = build_bundle_with_prune_meta(
            vec![
                (
                    "p1/a.bin".into(),
                    BundleEntryKind::ColumnData,
                    vec![0x11u8; 4096],
                ),
                (
                    "p1/b.bin".into(),
                    BundleEntryKind::ColumnData,
                    vec![0x22u8; 4096],
                ),
            ],
            &[p_a, p_other_col],
        )
        .unwrap();

        // 1. Wire compatibility with `BundleView`.
        let view = crate::bundle::BundleView::open(&bundle).unwrap();
        view.verify_all().unwrap();
        assert_eq!(
            view.read_verified_entry("p1/a.bin").unwrap(),
            vec![0x11u8; 4096].as_slice()
        );
        assert!(view.entry(PRUNE_INDEX_ENTRY).is_some());

        // 2. Hostile short-read / over-read must fail closed.
        assert_eq!(
            RangeBundleClient::open(HostileSource {
                inner: &bundle,
                mode: "short",
            })
            .unwrap_err(),
            BundleError::Truncated
        );
        assert_eq!(
            RangeBundleClient::open(HostileSource {
                inner: &bundle,
                mode: "over",
            })
            .unwrap_err(),
            BundleError::Truncated
        );

        // 3. Caching + column scoping: 5 repeated queries execute __prune_meta.bin read only ONCE (3 reqs total).
        let mut client = RangeBundleClient::open(SliceBundleRangeSource::new(&bundle)).unwrap();
        for _ in 0..5 {
            let hits = client
                .prune_entries_for_key("tx_hash", b"alpha-001")
                .unwrap();
            assert_eq!(hits, vec!["p1/a.bin".to_string()]);
            let pfx = client.prune_entries_for_prefix("tx_hash", b"alp").unwrap();
            assert_eq!(pfx, vec!["p1/a.bin".to_string()]);
        }
        assert_eq!(client.source().metrics().requests, 3);

        // 4. Every byte in the 48-byte trailer flipped must be rejected by `RangeBundleClient::open`.
        let trailer_start = bundle.len() - BUNDLE_TRAILER_LEN;
        for i in 0..BUNDLE_TRAILER_LEN {
            let mut bad = bundle.clone();
            bad[trailer_start + i] ^= 0x01;
            assert!(
                RangeBundleClient::open(SliceBundleRangeSource::new(&bad)).is_err(),
                "trailer flip at byte {i} was accepted!"
            );
        }

        // 5. Bundle without prune_entries fails cleanly with EntryNotFound on load_prune_index.
        let bare = build_bundle_with_prune_meta(
            vec![(
                "only.bin".into(),
                BundleEntryKind::ColumnData,
                vec![1, 2, 3],
            )],
            &[],
        )
        .unwrap();
        let mut bare_client = RangeBundleClient::open(SliceBundleRangeSource::new(&bare)).unwrap();
        assert_eq!(
            bare_client.load_prune_index(),
            Err(BundleError::EntryNotFound(PRUNE_INDEX_ENTRY.into()))
        );
    }

    #[test]
    fn sbbf_sizing_parquet_salt_zero_fn_and_bounded_fpr() {
        // Deterministic sizing: power-of-2 blocks >= 1, ~10+ bits/item.
        assert_eq!(SplitBlockBloom::for_items(0).block_count(), 1);
        assert_eq!(SplitBlockBloom::for_items(1).block_count(), 1);
        assert_eq!(SplitBlockBloom::for_items(25).block_count(), 1);
        assert_eq!(SplitBlockBloom::for_items(100).block_count(), 4);
        assert_eq!(SplitBlockBloom::for_items(10_000).block_count(), 512);
        assert_eq!(SplitBlockBloom::for_items(100_000).block_count(), 4_096);
        for n in [0usize, 1, 10, 100, 1_000, 10_000, 100_000] {
            let f = SplitBlockBloom::for_items(n);
            assert!(f.block_count() >= 1 && f.block_count().is_power_of_two());
            assert_eq!(f.byte_len(), f.block_count() * SBBF_BLOCK_BYTES);
            assert_eq!(f.as_bytes().len(), f.byte_len());
        }

        // Exact Parquet SBBF SALT constants.
        assert_eq!(
            SBBF_SALT,
            [
                0x47b6_137b,
                0x4497_4d91,
                0x8824_ad5b,
                0xa2b7_289d,
                0x7054_95c7,
                0x2df1_424b,
                0x9efc_4947,
                0x5c6b_fb31,
            ]
        );

        // from_raw rejects invalid sizes fail-closed.
        assert!(SplitBlockBloom::from_raw(vec![]).is_err());
        assert!(SplitBlockBloom::from_raw(vec![0u8; 31]).is_err());
        assert!(SplitBlockBloom::from_raw(vec![0u8; 33]).is_err());
        assert!(SplitBlockBloom::from_raw(vec![0u8; 3 * SBBF_BLOCK_BYTES]).is_err());

        // Single-hash wire layout matches Parquet spec: 1 bit set per 32-bit lane in 1 block.
        let mut single = SplitBlockBloom::for_items(100);
        let h = 0x0123_4567_89ab_cdefu64;
        single.insert_hash(h);
        let block_idx = ((h >> 32).wrapping_mul(single.block_count() as u64) >> 32) as usize;
        let raw = single.as_bytes();
        for b in 0..single.block_count() {
            let slice = &raw[b * 32..(b + 1) * 32];
            if b == block_idx {
                for (i, &salt) in SBBF_SALT.iter().enumerate() {
                    let word = u32::from_le_bytes(slice[i * 4..i * 4 + 4].try_into().unwrap());
                    let expected = 1u32 << ((h as u32).wrapping_mul(salt) >> 27);
                    assert_eq!(word, expected);
                }
            } else {
                assert!(slice.iter().all(|&x| x == 0));
            }
        }
        assert!(single.may_contain_hash(h));
        let roundtrip = SplitBlockBloom::from_raw(raw.to_vec()).unwrap();
        assert_eq!(roundtrip, single);
        assert!(roundtrip.may_contain_hash(h));

        // 10k+ keys: zero false negatives & bounded FPR (<2% at ~13.1 bits/item).
        let mut state = 0xC0FF_EE42_0418_0001u64;
        let mut next = || {
            state = splitmix64(state);
            state
        };
        let n = 10_000usize;
        let mut present = Vec::with_capacity(n);
        for i in 0..n as u32 {
            let mut k = [0u8; 16];
            k[..4].copy_from_slice(&i.to_le_bytes());
            k[4..12].copy_from_slice(&next().to_le_bytes());
            k[12..16].copy_from_slice(&0x1357_2468u32.to_le_bytes());
            present.push(k);
        }
        let mut sbbf = SplitBlockBloom::for_items(present.len());
        for k in &present {
            sbbf.insert_bytes(k);
        }
        for k in &present {
            assert!(sbbf.may_contain_bytes(k), "SBBF false negative!");
        }
        let mut fps = 0usize;
        for i in 0..n as u32 {
            let mut k = [0u8; 16];
            k[..4].copy_from_slice(&(200_000 + i).to_le_bytes());
            k[4..12].copy_from_slice(&next().to_le_bytes());
            k[12..16].copy_from_slice(&0x2468_1357u32.to_le_bytes());
            if sbbf.may_contain_bytes(&k) {
                fps += 1;
            }
        }
        assert!(
            fps < 200,
            "SBBF FPR unexpectedly high: {fps}/{n} ({:.2}%)",
            fps as f64 * 100.0 / n as f64
        );
    }

    #[test]
    fn rulp1_and_rulp2_coexist_roundtrip_and_reject_corruption() {
        let keys_a = [b"2026-10-aa".as_slice(), b"2026-10-bb".as_slice()];
        let keys_b = [b"2026-11-cc".as_slice(), b"2026-11-dd".as_slice()];

        let v1_entries = vec![
            SubGroupPruneEntry::build("2026-10/tx.fsb32", "tx_hash", 0, keys_a, 64),
            SubGroupPruneEntry::build("2026-11/tx.fsb32", "tx_hash", 2, keys_b, 64),
        ];
        let v2_entries = vec![
            SubGroupPruneEntryV2::build("2026-10/tx.fsb32", "tx_hash", 0, keys_a, 64),
            SubGroupPruneEntryV2::build("2026-11/tx.fsb32", "tx_hash", 2, keys_b, 64),
        ];

        // RULP1 stays byte-identical to its canonical magic + decoder.
        let v1_bytes = encode_prune_index(&v1_entries);
        assert_eq!(&v1_bytes[..8], b"RULP1\0\0\0");
        assert_eq!(decode_prune_index(&v1_bytes).unwrap(), v1_entries);
        assert_eq!(
            decode_prune_index_any(&v1_bytes).unwrap(),
            PruneIndex::V1(v1_entries.clone())
        );
        assert!(decode_prune_index_v2(&v1_bytes).is_err());

        // RULP2 roundtrips cleanly and is rejected by strict RULP1 decoder.
        let v2_bytes = encode_prune_index_v2(&v2_entries);
        assert_eq!(&v2_bytes[..8], b"RULP2\0\0\0");
        assert_eq!(decode_prune_index_v2(&v2_bytes).unwrap(), v2_entries);
        assert_eq!(
            decode_prune_index_any(&v2_bytes).unwrap(),
            PruneIndex::V2(v2_entries.clone())
        );
        assert!(decode_prune_index(&v2_bytes).is_err());

        // Truncation at EVERY byte offset fails closed without panicking.
        for cut in 0..v2_bytes.len() {
            assert!(
                matches!(
                    decode_prune_index_v2(&v2_bytes[..cut]),
                    Err(BundleError::CorruptIndex(_))
                ),
                "expected CorruptIndex at v2 truncation {cut}/{}",
                v2_bytes.len()
            );
        }

        // Trailing byte rejected.
        let mut with_tail = v2_bytes.clone();
        with_tail.push(0);
        assert!(decode_prune_index_v2(&with_tail).is_err());

        // Bad magic, invalid empty flag, block_count = 0, non-power-of-2, overflow.
        let mut bad_magic = v2_bytes.clone();
        bad_magic[4] = b'9';
        assert!(decode_prune_index_v2(&bad_magic).is_err());
        assert!(decode_prune_index_v3(&bad_magic).is_err());
        assert!(decode_prune_index_any(&bad_magic).is_err());

        let mut bad_record = Vec::new();
        bad_record.extend_from_slice(PRUNE_INDEX_V2_MAGIC);
        bad_record.extend_from_slice(&1u32.to_le_bytes());
        bad_record.extend_from_slice(&1u32.to_le_bytes());
        bad_record.extend_from_slice(b"a");
        bad_record.extend_from_slice(&1u32.to_le_bytes());
        bad_record.extend_from_slice(b"c");
        bad_record.extend_from_slice(&0u64.to_le_bytes());
        bad_record.extend_from_slice(&0u64.to_le_bytes());
        let empty_pos = bad_record.len();
        bad_record.push(2u8); // invalid empty flag
        bad_record.extend_from_slice(&[0u8; 16]);
        let bc_pos = bad_record.len();
        bad_record.extend_from_slice(&1u32.to_le_bytes());
        bad_record.extend_from_slice(&[0u8; SBBF_BLOCK_BYTES]);
        assert!(decode_prune_index_v2(&bad_record).is_err());

        bad_record[empty_pos] = 0;
        bad_record[bc_pos..bc_pos + 4].copy_from_slice(&0u32.to_le_bytes());
        assert!(decode_prune_index_v2(&bad_record).is_err());

        bad_record[bc_pos..bc_pos + 4].copy_from_slice(&3u32.to_le_bytes());
        assert!(decode_prune_index_v2(&bad_record).is_err());

        bad_record[bc_pos..bc_pos + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(decode_prune_index_v2(&bad_record).is_err());

        // RangeBundleClient seamlessly serves RULP1 and RULP2 bundles and rejects cross-version calls + tamper.
        let payload_a = vec![0x11u8; 2048];
        let payload_b = vec![0x22u8; 2048];
        let bundle_v2 = build_bundle_with_prune_meta_v2(
            vec![
                (
                    "2026-10/tx.fsb32".into(),
                    BundleEntryKind::ColumnData,
                    payload_a.clone(),
                ),
                (
                    "2026-11/tx.fsb32".into(),
                    BundleEntryKind::ColumnData,
                    payload_b.clone(),
                ),
            ],
            &v2_entries,
        )
        .unwrap();

        let mut c2 = RangeBundleClient::open(SliceBundleRangeSource::new(&bundle_v2)).unwrap();
        assert_eq!(c2.load_prune_index_v2().unwrap(), v2_entries.as_slice());
        assert!(c2.load_prune_index().is_err());
        assert_eq!(
            c2.prune_entries_for_key("tx_hash", b"2026-11-cc").unwrap(),
            vec!["2026-11/tx.fsb32".to_string()]
        );
        assert_eq!(
            c2.prune_entries_for_prefix("tx_hash", b"2026-10").unwrap(),
            vec!["2026-10/tx.fsb32".to_string()]
        );
        assert_eq!(
            c2.read_verified_entry("2026-11/tx.fsb32").unwrap(),
            payload_b
        );

        // 1-bit tamper in RULP2 __prune_meta.bin MUST fail SHA-256 verification before decode.
        let off = c2.entry(PRUNE_INDEX_ENTRY).unwrap().offset as usize;
        let mut tampered_v2 = bundle_v2;
        tampered_v2[off + 9] ^= 0x01;
        let mut c2_bad =
            RangeBundleClient::open(SliceBundleRangeSource::new(&tampered_v2)).unwrap();
        assert_eq!(
            c2_bad.load_prune_index_v2(),
            Err(BundleError::EntryDigestMismatch {
                name: PRUNE_INDEX_ENTRY.into()
            })
        );

        // RULP1 bundle still works on RangeBundleClient and rejects load_prune_index_v2.
        let bundle_v1 = build_bundle_with_prune_meta(
            vec![(
                "2026-10/tx.fsb32".into(),
                BundleEntryKind::ColumnData,
                payload_a,
            )],
            &v1_entries[..1],
        )
        .unwrap();
        let mut c1 = RangeBundleClient::open(SliceBundleRangeSource::new(&bundle_v1)).unwrap();
        assert_eq!(c1.load_prune_index().unwrap(), &v1_entries[..1]);
        assert!(c1.load_prune_index_v2().is_err());
        assert!(c1.load_prune_index_v3().is_err());
    }

    #[test]
    fn rulp2_legacy_hash_preserved_and_rulp3_fast_hash_roundtrips_without_cross_confusion() {
        let keys_a = [b"2026-10-aa".as_slice(), b"2026-10-bb".as_slice()];
        let keys_b = [b"2026-11-cc".as_slice(), b"2026-11-dd".as_slice()];

        // RULP2 keeps exact v0.5.0 splitmix64(fnv1a_64) hash bytes.
        for k in keys_a.iter().chain(keys_b.iter()) {
            assert_eq!(
                SplitBlockBloom::hash_bytes(k),
                splitmix64(fnv1a_64(k)),
                "RULP2 hash_bytes drifted from v0.5.0"
            );
        }

        let v2_entries = vec![SubGroupPruneEntryV2::build(
            "2026-10/tx.fsb32",
            "tx_hash",
            0,
            keys_a,
            64,
        )];
        let v3_entries = vec![
            SubGroupPruneEntryV3::build("2026-10/tx.fsb32", "tx_hash", 0, keys_a, 64),
            SubGroupPruneEntryV3::build("2026-11/tx.fsb32", "tx_hash", 2, keys_b, 64),
        ];

        // Distinct magics and strict cross-version decoder rejection.
        let v2_bytes = encode_prune_index_v2(&v2_entries);
        let v3_bytes = encode_prune_index_v3(&v3_entries);
        assert_eq!(&v2_bytes[..8], b"RULP2\0\0\0");
        assert_eq!(&v3_bytes[..8], b"RULP3\0\0\0");
        assert_eq!(decode_prune_index_v3(&v3_bytes).unwrap(), v3_entries);
        assert_eq!(
            decode_prune_index_any(&v3_bytes).unwrap(),
            PruneIndex::V3(v3_entries.clone())
        );
        assert!(decode_prune_index(&v3_bytes).is_err());
        assert!(decode_prune_index_v2(&v3_bytes).is_err());
        assert!(decode_prune_index_v3(&v2_bytes).is_err());

        // RangeBundleClient enforces strict loader matching and zero false negatives on both.
        let bundle_v3 = build_bundle_with_prune_meta_v3(
            vec![
                (
                    "2026-10/tx.fsb32".into(),
                    BundleEntryKind::ColumnData,
                    vec![0x11u8; 512],
                ),
                (
                    "2026-11/tx.fsb32".into(),
                    BundleEntryKind::ColumnData,
                    vec![0x22u8; 512],
                ),
            ],
            &v3_entries,
        )
        .unwrap();
        let mut c3 = RangeBundleClient::open(SliceBundleRangeSource::new(&bundle_v3)).unwrap();
        assert_eq!(c3.load_prune_index_v3().unwrap(), v3_entries.as_slice());
        assert!(c3.load_prune_index().is_err());
        assert!(c3.load_prune_index_v2().is_err());
        for k in keys_a {
            assert_eq!(
                c3.prune_entries_for_key("tx_hash", k).unwrap(),
                vec!["2026-10/tx.fsb32".to_string()]
            );
        }
        for k in keys_b {
            assert_eq!(
                c3.prune_entries_for_key("tx_hash", k).unwrap(),
                vec!["2026-11/tx.fsb32".to_string()]
            );
        }

        // Legacy RULP2 bundle built directly with splitmix64(fnv1a_64) stays readable with zero FN.
        let mut legacy_bloom = SplitBlockBloom::for_items(64);
        for k in keys_a {
            legacy_bloom.insert_hash(splitmix64(fnv1a_64(k)));
        }
        assert_eq!(legacy_bloom, v2_entries[0].bloom);
        let bundle_v2 = build_bundle_with_prune_meta_v2(
            vec![(
                "2026-10/tx.fsb32".into(),
                BundleEntryKind::ColumnData,
                vec![0x33u8; 512],
            )],
            &v2_entries,
        )
        .unwrap();
        let mut c2 = RangeBundleClient::open(SliceBundleRangeSource::new(&bundle_v2)).unwrap();
        assert!(c2.load_prune_index_v3().is_err());
        for k in keys_a {
            assert_eq!(
                c2.prune_entries_for_key("tx_hash", k).unwrap(),
                vec!["2026-10/tx.fsb32".to_string()]
            );
        }

        // 1-bit tamper in RULP3 __prune_meta.bin fails SHA-256 before decode.
        let off = c3.entry(PRUNE_INDEX_ENTRY).unwrap().offset as usize;
        let mut bad = bundle_v3;
        bad[off + 9] ^= 0x01;
        let mut c3_bad = RangeBundleClient::open(SliceBundleRangeSource::new(&bad)).unwrap();
        assert_eq!(
            c3_bad.load_prune_index_v3(),
            Err(BundleError::EntryDigestMismatch {
                name: PRUNE_INDEX_ENTRY.into()
            })
        );
    }
}
