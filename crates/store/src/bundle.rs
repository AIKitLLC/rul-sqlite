//! Proof-carrying single-file partition bundle with trailing footer index and
//! tamper-evident FIPS 180-4 SHA-256 verification (issue #364).
//!
//! Zero new crates, zero `unsafe`, WASM-safe (optional native zstd entry
//! compression reuses `rulite_columns::codec`):
//! - Packs `MANIFEST`, `.ccol` / `.col`, `.dict`, and `.vec` (or arbitrary named
//!   partition entries) sequentially into one immutable file.
//! - Appends a canonical footer index recording every entry's logical name,
//!   byte `offset`, `len`, and `sha256` digest, followed by a 48-byte trailer:
//!   `magic ("RULB1\0\0\0", 8 B) || index_len (u64 LE) || index_sha256 (32 B)`.
//! - Any 1-bit flip in the footer trailer, footer index, manifest, `.dict`, or
//!   `.ccol` payload fails closed with [`BundleError`] before serving reads.
//! - Selective reads (`read_verified_entry`) verify **only** the requested entry's
//!   digest against the already-verified footer index, enabling single-request
//!   edge / HTTP Range distribution (complementing `#229`).

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io::{BufWriter, Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use rulite_columns::codec::CompressionConfig;

/// 8-byte trailer magic identifying a `rulite-store` partition bundle.
pub const BUNDLE_MAGIC: &[u8; 8] = b"RULB1\0\0\0";
/// Trailer size: `magic (8 B) + index_len (8 B) + index_sha256 (32 B)`.
pub const BUNDLE_TRAILER_LEN: usize = 8 + 8 + 32;
/// Default upper bound for one decompressed zstd bundle entry (256 MiB, zip-bomb guard).
pub const MAX_DECOMPRESSED_ENTRY_BYTES: usize = 256 * 1024 * 1024;

/// Entry category stored in the bundle footer index.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum BundleEntryKind {
    Manifest = 1,
    ColumnData = 2,
    Dictionary = 3,
    VectorData = 4,
    DictionaryZstd = 5,
    ColumnDataZstd = 6,
    VectorDataZstd = 7,
    DictionaryZstdChunked = 8,
    ColumnDataZstdChunked = 9,
    VectorDataZstdChunked = 10,
    Other = 255,
}

impl BundleEntryKind {
    fn from_u8(v: u8) -> Result<Self, BundleError> {
        match v {
            1 => Ok(Self::Manifest),
            2 => Ok(Self::ColumnData),
            3 => Ok(Self::Dictionary),
            4 => Ok(Self::VectorData),
            5 => Ok(Self::DictionaryZstd),
            6 => Ok(Self::ColumnDataZstd),
            7 => Ok(Self::VectorDataZstd),
            8 => Ok(Self::DictionaryZstdChunked),
            9 => Ok(Self::ColumnDataZstdChunked),
            10 => Ok(Self::VectorDataZstdChunked),
            255 => Ok(Self::Other),
            other => Err(BundleError::CorruptIndex(format!(
                "unknown entry kind {other}"
            ))),
        }
    }

    /// Returns `true` when the stored entry payload is compressed with zstd
    /// (single-frame `raw_len || zstd_frame` or chunked `RULZ`).
    pub fn is_zstd(self) -> bool {
        matches!(
            self,
            Self::DictionaryZstd
                | Self::ColumnDataZstd
                | Self::VectorDataZstd
                | Self::DictionaryZstdChunked
                | Self::ColumnDataZstdChunked
                | Self::VectorDataZstdChunked
        )
    }

    /// Returns `true` when the stored entry payload is a `RULZ` chunked parallel zstd stream.
    pub fn is_zstd_chunked(self) -> bool {
        matches!(
            self,
            Self::DictionaryZstdChunked | Self::ColumnDataZstdChunked | Self::VectorDataZstdChunked
        )
    }

    /// Returns the base uncompressed entry kind corresponding to `self`.
    pub fn uncompressed_kind(self) -> Self {
        match self {
            Self::DictionaryZstd | Self::DictionaryZstdChunked => Self::Dictionary,
            Self::ColumnDataZstd | Self::ColumnDataZstdChunked => Self::ColumnData,
            Self::VectorDataZstd | Self::VectorDataZstdChunked => Self::VectorData,
            other => other,
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn to_zstd(self) -> Option<Self> {
        match self {
            Self::Dictionary => Some(Self::DictionaryZstd),
            Self::ColumnData => Some(Self::ColumnDataZstd),
            Self::VectorData => Some(Self::VectorDataZstd),
            _ => None,
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn to_zstd_chunked(self) -> Option<Self> {
        match self {
            Self::Dictionary => Some(Self::DictionaryZstdChunked),
            Self::ColumnData => Some(Self::ColumnDataZstdChunked),
            Self::VectorData => Some(Self::VectorDataZstdChunked),
            _ => None,
        }
    }

    pub fn from_file_name(name: &str) -> Self {
        if name == "MANIFEST" || name.ends_with("/MANIFEST") || name == "manifest.json" {
            Self::Manifest
        } else if name.ends_with(".ccol") || name.ends_with(".col") {
            Self::ColumnData
        } else if name.ends_with(".dict") {
            Self::Dictionary
        } else if name.ends_with(".vec") {
            Self::VectorData
        } else {
            Self::Other
        }
    }
}

/// Metadata for one entry inside the bundle footer index.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BundleEntry {
    pub name: String,
    pub kind: BundleEntryKind,
    pub offset: u64,
    pub len: u64,
    pub sha256: [u8; 32],
}

/// Fail-closed integrity or format error returned by bundle operations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BundleError {
    BadMagic,
    Truncated,
    DuplicateEntry(String),
    CorruptIndex(String),
    IndexDigestMismatch,
    EntryNotFound(String),
    EntryDigestMismatch {
        name: String,
    },
    OutOfBounds {
        name: String,
    },
    UnsupportedCompression {
        name: String,
    },
    DecompressedSizeLimit {
        name: String,
        raw_len: u64,
        limit: usize,
    },
    DecompressFailed {
        name: String,
        reason: String,
    },
    InvalidConfig(String),
    Io(String),
}

impl fmt::Display for BundleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadMagic => f.write_str("invalid partition bundle magic"),
            Self::Truncated => f.write_str("partition bundle is truncated"),
            Self::DuplicateEntry(n) => write!(f, "duplicate bundle entry {n:?}"),
            Self::CorruptIndex(m) => write!(f, "corrupt bundle footer index: {m}"),
            Self::IndexDigestMismatch => f.write_str("bundle footer index SHA-256 mismatch"),
            Self::EntryNotFound(n) => write!(f, "bundle entry {n:?} not found"),
            Self::EntryDigestMismatch { name } => {
                write!(
                    f,
                    "bundle entry {name:?} SHA-256 mismatch (tamper detected)"
                )
            }
            Self::OutOfBounds { name } => {
                write!(f, "bundle entry {name:?} range exceeds payload region")
            }
            Self::UnsupportedCompression { name } => {
                write!(
                    f,
                    "bundle entry {name:?} uses zstd compression unsupported on this target"
                )
            }
            Self::DecompressedSizeLimit {
                name,
                raw_len,
                limit,
            } => {
                write!(
                    f,
                    "bundle entry {name:?} declares {raw_len} uncompressed bytes exceeding limit {limit}"
                )
            }
            Self::DecompressFailed { name, reason } => {
                write!(f, "bundle entry {name:?} decompression failed: {reason}")
            }
            Self::InvalidConfig(m) => write!(f, "invalid compression config: {m}"),
            Self::Io(m) => write!(f, "bundle io error: {m}"),
        }
    }
}

/// Summary statistics returned by [`pack_store_dir_to_bundle_with_config`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BundlePackStats {
    pub entries_total: usize,
    pub entries_compressed: usize,
    pub entries_raw: usize,
    pub entries_streamed: usize,
    pub raw_payload_bytes: u64,
    pub wire_payload_bytes: u64,
    pub bundle_total_bytes: u64,
    pub decoder_window_bytes: usize,
}

impl BundlePackStats {
    /// Raw payload bytes divided by stored wire payload bytes (`1.0` when empty).
    pub fn compression_ratio(&self) -> f64 {
        if self.wire_payload_bytes == 0 {
            1.0
        } else {
            self.raw_payload_bytes as f64 / self.wire_payload_bytes as f64
        }
    }

    /// Percentage reduction from raw payload bytes to wire payload bytes.
    pub fn savings_pct(&self) -> f64 {
        if self.raw_payload_bytes == 0 {
            0.0
        } else {
            (1.0 - (self.wire_payload_bytes as f64 / self.raw_payload_bytes as f64)) * 100.0
        }
    }
}

fn validate_bundle_config(cfg: &CompressionConfig) -> Result<(), BundleError> {
    cfg.validate()
        .map_err(|m| BundleError::InvalidConfig(m.to_string()))
}

impl std::error::Error for BundleError {}

// ---------------------------------------------------------------------------
// Pure-Rust FIPS 180-4 SHA-256 (0 external crates, 0 unsafe)
// ---------------------------------------------------------------------------

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

/// Streaming pure-Rust FIPS 180-4 SHA-256 hasher (0 external crates, 0 unsafe).
struct Sha256 {
    h: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_len: u64,
}

impl Sha256 {
    #[inline]
    fn new() -> Self {
        Self {
            h: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            buf: [0u8; 64],
            buf_len: 0,
            total_len: 0,
        }
    }

    fn compress_block(h: &mut [u32; 8], block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for (i, chunk) in block.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*chunk);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = *h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(SHA256_K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_len = self.total_len.wrapping_add(data.len() as u64);
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                Self::compress_block(&mut self.h, &self.buf);
                self.buf_len = 0;
            }
        }
        let (full, tail) = data.as_chunks::<64>();
        for blk in full {
            Self::compress_block(&mut self.h, blk);
        }
        if !tail.is_empty() {
            self.buf[..tail.len()].copy_from_slice(tail);
            self.buf_len = tail.len();
        }
    }

    fn finalize(mut self) -> [u8; 32] {
        let bit_len = self.total_len.wrapping_mul(8);
        self.buf[self.buf_len] = 0x80;
        self.buf[self.buf_len + 1..].fill(0);
        if self.buf_len >= 56 {
            Self::compress_block(&mut self.h, &self.buf);
            self.buf.fill(0);
        }
        self.buf[56..64].copy_from_slice(&bit_len.to_be_bytes());
        Self::compress_block(&mut self.h, &self.buf);

        let mut digest = [0u8; 32];
        for (i, word) in self.h.iter().enumerate() {
            digest[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        digest
    }
}

/// Computes the exact FIPS 180-4 SHA-256 digest of `data`.
pub fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hasher.finalize()
}

/// Formats a SHA-256 digest as lowercase 64-character hex.
pub fn digest_to_hex(digest: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(64);
    for &b in digest {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0F) as usize] as char);
    }
    s
}

// ---------------------------------------------------------------------------
// Pure-Rust Castagnoli CRC32C (polynomial 0x82F6_3B78, 0 external crates, 0 unsafe)
// ---------------------------------------------------------------------------

/// Reflected Castagnoli polynomial used by RFC 3720 / iSCSI / Parquet / LevelDB.
const CRC32C_POLY: u32 = 0x82F6_3B78;

/// Compile-time slice-by-8 lookup tables (8 KiB `.rodata`, zero runtime init).
const CRC32C_TABLES: [[u32; 256]; 8] = {
    let mut t = [[0u32; 256]; 8];
    let mut i = 0;
    while i < 256 {
        let mut crc = i as u32;
        let mut j = 0;
        while j < 8 {
            crc = if (crc & 1) != 0 {
                (crc >> 1) ^ CRC32C_POLY
            } else {
                crc >> 1
            };
            j += 1;
        }
        t[0][i] = crc;
        i += 1;
    }
    let mut k = 1;
    while k < 8 {
        let mut i = 0;
        while i < 256 {
            let prev = t[k - 1][i];
            t[k][i] = (prev >> 8) ^ t[0][(prev & 0xff) as usize];
            i += 1;
        }
        k += 1;
    }
    t
};

/// Advances raw (un-inverted) CRC32C by one zero byte.
const fn crc32c_step_zero_byte(mut crc: u32) -> u32 {
    let mut i = 0;
    while i < 8 {
        crc = if (crc & 1) != 0 {
            (crc >> 1) ^ CRC32C_POLY
        } else {
            crc >> 1
        };
        i += 1;
    }
    crc
}

/// Branchless GF(2) 32×32 matrix-vector multiply.
#[inline(always)]
const fn gf2_mat_vec(mat: &[u32; 32], mut v: u32) -> u32 {
    let mut sum = 0u32;
    let mut i = 0;
    while i < 32 {
        sum ^= mat[i] & 0u32.wrapping_sub(v & 1);
        v >>= 1;
        i += 1;
    }
    sum
}

const fn gf2_mat_square(mat: &[u32; 32]) -> [u32; 32] {
    let mut out = [0u32; 32];
    let mut i = 0;
    while i < 32 {
        out[i] = gf2_mat_vec(mat, mat[i]);
        i += 1;
    }
    out
}

/// `CRC32C_SHIFT_POW2[k]` advances raw CRC32C by `1 << k` zero bytes (4 KiB `.rodata`).
const CRC32C_SHIFT_POW2: [[u32; 32]; 32] = {
    let mut mats = [[0u32; 32]; 32];
    let mut i = 0;
    while i < 32 {
        mats[0][i] = crc32c_step_zero_byte(1u32 << i);
        i += 1;
    }
    let mut k = 1;
    while k < 32 {
        mats[k] = gf2_mat_square(&mats[k - 1]);
        k += 1;
    }
    mats
};

/// Byte-sliced table advancing raw CRC32C by exactly 64 zero bytes (4 KiB `.rodata`).
const CRC32C_SHIFT_64: [[u32; 256]; 4] = {
    let m64 = &CRC32C_SHIFT_POW2[6];
    let mut t = [[0u32; 256]; 4];
    let mut lane = 0;
    while lane < 4 {
        let mut b = 0;
        while b < 256 {
            t[lane][b] = gf2_mat_vec(m64, (b as u32) << (lane * 8));
            b += 1;
        }
        lane += 1;
    }
    t
};

#[inline(always)]
fn crc32c_step8(crc: u32, chunk: &[u8; 8]) -> u32 {
    let w = u64::from_le_bytes(*chunk);
    let lo = (w as u32) ^ crc;
    let hi = (w >> 32) as u32;
    CRC32C_TABLES[7][(lo & 0xff) as usize]
        ^ CRC32C_TABLES[6][((lo >> 8) & 0xff) as usize]
        ^ CRC32C_TABLES[5][((lo >> 16) & 0xff) as usize]
        ^ CRC32C_TABLES[4][((lo >> 24) & 0xff) as usize]
        ^ CRC32C_TABLES[3][(hi & 0xff) as usize]
        ^ CRC32C_TABLES[2][((hi >> 8) & 0xff) as usize]
        ^ CRC32C_TABLES[1][((hi >> 16) & 0xff) as usize]
        ^ CRC32C_TABLES[0][((hi >> 24) & 0xff) as usize]
}

#[inline(always)]
fn crc32c_shift_64(crc: u32) -> u32 {
    CRC32C_SHIFT_64[0][(crc & 0xff) as usize]
        ^ CRC32C_SHIFT_64[1][((crc >> 8) & 0xff) as usize]
        ^ CRC32C_SHIFT_64[2][((crc >> 16) & 0xff) as usize]
        ^ CRC32C_SHIFT_64[3][((crc >> 24) & 0xff) as usize]
}

/// Incrementally updates a Castagnoli CRC32C checksum (polynomial `0x82F6_3B78`).
///
/// Uses 4-way parallel slice-by-8 streams with compile-time GF(2) power-of-2
/// folding for slices `>= 256` bytes (zero `unsafe`, WASM-safe).
/// Pass `0` as the initial `crc`. Intended for fast **local** tile/entry integrity
/// checks only; remote `RULB1` verification keeps FIPS 180-4 [`sha256_bytes`] mandatory.
#[inline]
pub fn crc32c_update(mut crc: u32, mut data: &[u8]) -> u32 {
    crc = !crc;
    while data.len() >= 256 {
        let tz = (data.len() / 4).ilog2().min(31) as usize;
        let stripe_bytes = 1usize << tz;
        let (s0, rest) = data.split_at(stripe_bytes);
        let (s1, rest) = rest.split_at(stripe_bytes);
        let (s2, rest) = rest.split_at(stripe_bytes);
        let (s3, tail) = rest.split_at(stripe_bytes);
        let (c0_chunks, _) = s0.as_chunks::<8>();
        let (c1_chunks, _) = s1.as_chunks::<8>();
        let (c2_chunks, _) = s2.as_chunks::<8>();
        let (c3_chunks, _) = s3.as_chunks::<8>();
        let mut c0 = crc;
        let mut c1 = 0u32;
        let mut c2 = 0u32;
        let mut c3 = 0u32;
        for (((b0, b1), b2), b3) in c0_chunks
            .iter()
            .zip(c1_chunks)
            .zip(c2_chunks)
            .zip(c3_chunks)
        {
            c0 = crc32c_step8(c0, b0);
            c1 = crc32c_step8(c1, b1);
            c2 = crc32c_step8(c2, b2);
            c3 = crc32c_step8(c3, b3);
        }
        if tz == 6 {
            crc = crc32c_shift_64(crc32c_shift_64(crc32c_shift_64(c0) ^ c1) ^ c2) ^ c3;
        } else {
            let mat = &CRC32C_SHIFT_POW2[tz];
            let mut acc = gf2_mat_vec(mat, c0) ^ c1;
            acc = gf2_mat_vec(mat, acc) ^ c2;
            crc = gf2_mat_vec(mat, acc) ^ c3;
        }
        data = tail;
    }
    let (chunks, tail) = data.as_chunks::<8>();
    for chunk in chunks {
        crc = crc32c_step8(crc, chunk);
    }
    for &b in tail {
        crc = (crc >> 8) ^ CRC32C_TABLES[0][((crc ^ u32::from(b)) & 0xff) as usize];
    }
    !crc
}

/// Computes the Castagnoli CRC32C checksum (polynomial `0x82F6_3B78`) of `data`.
///
/// Pure Rust, zero external crates, zero `unsafe`, WASM-safe.
/// Intended for fast **local** tile/entry integrity checks only; remote `RULB1`
/// verification keeps FIPS 180-4 [`sha256_bytes`] mandatory.
#[inline]
pub fn crc32c_bytes(data: &[u8]) -> u32 {
    crc32c_update(0, data)
}

// ---------------------------------------------------------------------------
// Bundle builder (canonical sorted entry order -> deterministic output bytes)
// ---------------------------------------------------------------------------

/// Encodes `(name, kind, payload)` entries deterministically into one
/// tamper-evident partition bundle.
pub fn build_bundle_bytes(
    mut entries: Vec<(String, BundleEntryKind, Vec<u8>)>,
) -> Result<Vec<u8>, BundleError> {
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    let mut total_payload = 0usize;
    let mut index_entries = Vec::with_capacity(entries.len());

    let mut prev_name: Option<&str> = None;
    for (name, kind, data) in &entries {
        if prev_name == Some(name.as_str()) {
            return Err(BundleError::DuplicateEntry(name.clone()));
        }
        prev_name = Some(name.as_str());
        let offset = total_payload as u64;
        let len = data.len() as u64;
        total_payload = total_payload
            .checked_add(data.len())
            .ok_or_else(|| BundleError::CorruptIndex("bundle payload size overflow".into()))?;
        let sha256 = sha256_bytes(data);
        index_entries.push(BundleEntry {
            name: name.clone(),
            kind: *kind,
            offset,
            len,
            sha256,
        });
    }

    let index_bytes = encode_index(&index_entries)?;
    let index_sha256 = sha256_bytes(&index_bytes);
    let total_len = total_payload
        .checked_add(index_bytes.len())
        .and_then(|n| n.checked_add(BUNDLE_TRAILER_LEN))
        .ok_or_else(|| BundleError::CorruptIndex("bundle total size overflow".into()))?;

    // Single output allocation: avoid buffering all payloads twice in RAM.
    let mut bundle = Vec::with_capacity(total_len);
    for (_, _, data) in &entries {
        bundle.extend_from_slice(data);
    }
    bundle.extend_from_slice(&index_bytes);
    bundle.extend_from_slice(&index_sha256);
    bundle.extend_from_slice(&(index_bytes.len() as u64).to_le_bytes());
    bundle.extend_from_slice(BUNDLE_MAGIC);
    Ok(bundle)
}

/// Size-gated zstd compression for `Dictionary`, `ColumnData`, and `VectorData`
/// entries using [`CompressionConfig`]. Uses `RULZ` chunked parallel zstd when
/// `cfg.parallel_chunk_bytes > 0 && data.len() >= 2 * cfg.parallel_chunk_bytes`;
/// otherwise uses a single standard zstd frame. Keeps raw bytes whenever
/// compression is disabled or fails to beat `cfg.min_savings_bytes`.
pub(crate) fn maybe_compress_entry_with_config(
    kind: BundleEntryKind,
    data: Vec<u8>,
    cfg: &CompressionConfig,
) -> Result<(BundleEntryKind, Vec<u8>, bool), BundleError> {
    validate_bundle_config(cfg)?;
    if !cfg.is_enabled() {
        return Ok((kind, data, false));
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        if cfg.parallel_chunk_bytes > 0 && data.len() >= cfg.parallel_chunk_bytes.saturating_mul(2)
        {
            if let Some(ckind) = kind.to_zstd_chunked() {
                let compressed = rulite_columns::codec::zstd_compress_chunked_parallel(&data, cfg)
                    .map_err(|e| BundleError::InvalidConfig(e.to_string()))?;
                if compressed.len().saturating_add(cfg.min_savings_bytes) < data.len() {
                    return Ok((ckind, compressed, true));
                }
                return Ok((kind, data, false));
            }
        }
        if let Some(zkind) = kind.to_zstd() {
            let compressed = rulite_columns::codec::zstd_compress_bytes_with_config(&data, cfg)
                .map_err(|e| BundleError::InvalidConfig(e.to_string()))?;
            if 8usize
                .saturating_add(compressed.len())
                .saturating_add(cfg.min_savings_bytes)
                < data.len()
            {
                let mut framed = Vec::with_capacity(8 + compressed.len());
                framed.extend_from_slice(&(data.len() as u64).to_le_bytes());
                framed.extend_from_slice(&compressed);
                return Ok((zkind, framed, true));
            }
        }
    }
    Ok((kind, data, false))
}

/// Decodes a bundle entry payload that has **already passed SHA-256 verification**
/// against `entry.sha256`, using `cfg` for multi-threaded `RULZ` decode and
/// rejecting oversized uncompressed declarations (`max_bytes`) fail-closed.
pub(crate) fn decode_entry_payload_with_config(
    entry: &BundleEntry,
    verified_raw: &[u8],
    max_bytes: usize,
    cfg: &CompressionConfig,
) -> Result<Vec<u8>, BundleError> {
    if !entry.kind.is_zstd() {
        return Ok(verified_raw.to_vec());
    }
    if entry.kind.is_zstd_chunked() {
        let (_, _, raw_len) = rulite_columns::codec::parse_chunked_zstd_header(verified_raw)
            .map_err(|e| BundleError::DecompressFailed {
                name: entry.name.clone(),
                reason: e.to_string(),
            })?;
        if raw_len > max_bytes as u64 {
            return Err(BundleError::DecompressedSizeLimit {
                name: entry.name.clone(),
                raw_len,
                limit: max_bytes,
            });
        }
        #[cfg(target_arch = "wasm32")]
        {
            let _ = cfg;
            return Err(BundleError::UnsupportedCompression {
                name: entry.name.clone(),
            });
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            return rulite_columns::codec::zstd_decompress_chunked_parallel(
                verified_raw,
                max_bytes,
                cfg,
            )
            .map_err(|e| BundleError::DecompressFailed {
                name: entry.name.clone(),
                reason: e.to_string(),
            });
        }
    }
    if verified_raw.len() < 8 {
        return Err(BundleError::DecompressFailed {
            name: entry.name.clone(),
            reason: "truncated zstd length header".into(),
        });
    }
    let raw_len = u64::from_le_bytes(verified_raw[..8].try_into().map_err(|_| {
        BundleError::DecompressFailed {
            name: entry.name.clone(),
            reason: "invalid zstd length header".into(),
        }
    })?);
    if raw_len > max_bytes as u64 {
        return Err(BundleError::DecompressedSizeLimit {
            name: entry.name.clone(),
            raw_len,
            limit: max_bytes,
        });
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = raw_len;
        Err(BundleError::UnsupportedCompression {
            name: entry.name.clone(),
        })
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let expected =
            usize::try_from(raw_len).map_err(|_| BundleError::DecompressedSizeLimit {
                name: entry.name.clone(),
                raw_len,
                limit: max_bytes,
            })?;
        let mut out = vec![0u8; expected];
        match rulite_columns::codec::zstd_decompress_into(&verified_raw[8..], &mut out) {
            Some(n) if n == expected => Ok(out),
            Some(n) => Err(BundleError::DecompressFailed {
                name: entry.name.clone(),
                reason: format!("expected {expected} bytes, got {n}"),
            }),
            None => Err(BundleError::DecompressFailed {
                name: entry.name.clone(),
                reason: "invalid or corrupted zstd frame".into(),
            }),
        }
    }
}

/// Decodes a bundle entry payload that has **already passed SHA-256 verification**
/// against `entry.sha256` using [`CompressionConfig::balanced`].
#[allow(dead_code)]
pub(crate) fn decode_entry_payload(
    entry: &BundleEntry,
    verified_raw: &[u8],
    max_bytes: usize,
) -> Result<Vec<u8>, BundleError> {
    decode_entry_payload_with_config(
        entry,
        verified_raw,
        max_bytes,
        &CompressionConfig::balanced(),
    )
}

/// Encodes entries deterministically into a `RULB1` bundle using an explicit
/// [`CompressionConfig`]. Each entry's SHA-256 digest covers the **stored**
/// (possibly compressed) bytes, so tamper verification runs before decompression.
pub fn build_bundle_bytes_with_config(
    entries: Vec<(String, BundleEntryKind, Vec<u8>)>,
    cfg: &CompressionConfig,
) -> Result<Vec<u8>, BundleError> {
    validate_bundle_config(cfg)?;
    if !cfg.is_enabled() {
        return build_bundle_bytes(entries);
    }
    let mut compressed = Vec::with_capacity(entries.len());
    for (name, kind, data) in entries {
        let (out_kind, out_data, _) = maybe_compress_entry_with_config(kind, data, cfg)?;
        compressed.push((name, out_kind, out_data));
    }
    build_bundle_bytes(compressed)
}

/// Encodes entries deterministically into a `RULB1` bundle, applying size-gated
/// zstd compression to `Dictionary`, `ColumnData`, and `VectorData` entries.
/// Each entry's SHA-256 digest covers the **stored** (possibly compressed) bytes,
/// so tamper verification runs before decompression.
pub fn build_bundle_bytes_zstd(
    entries: Vec<(String, BundleEntryKind, Vec<u8>)>,
) -> Result<Vec<u8>, BundleError> {
    build_bundle_bytes_with_config(entries, &CompressionConfig::balanced())
}

/// Packs `MANIFEST`, `.ccol`, `.col`, `.dict`, and `.vec` files from `store_dir`
/// into a single deterministic `RULB1` bundle using an explicit [`CompressionConfig`].
/// Entries larger than `cfg.max_entry_buffer_bytes` stream through a bounded-buffer
/// temporary file so peak RAM stays `O(max_entry_buffer_bytes)` while producing
/// tamper-evident SHA-256 digests and returning [`BundlePackStats`].
pub fn pack_store_dir_to_bundle_with_config(
    store_dir: &Path,
    out_path: &Path,
    cfg: &CompressionConfig,
) -> Result<(Vec<BundleEntry>, BundlePackStats), BundleError> {
    validate_bundle_config(cfg)?;
    pack_store_dir_inner(store_dir, out_path, cfg)
}

/// Packs `MANIFEST`, `.ccol`, `.col`, `.dict`, and `.vec` files from `store_dir`
/// into a single deterministic bundle file at `out_path` with size-gated zstd
/// compression on data/dictionary/vector entries.
pub fn pack_store_dir_to_bundle_zstd(
    store_dir: &Path,
    out_path: &Path,
) -> Result<Vec<BundleEntry>, BundleError> {
    let (entries, _) = pack_store_dir_inner(store_dir, out_path, &CompressionConfig::balanced())?;
    Ok(entries)
}

/// Packs `MANIFEST`, `.ccol`, `.col`, `.dict`, and `.vec` files from `store_dir`
/// into a single deterministic bundle file at `out_path`.
pub fn pack_store_dir_to_bundle(
    store_dir: &Path,
    out_path: &Path,
) -> Result<Vec<BundleEntry>, BundleError> {
    let (entries, _) = pack_store_dir_inner(store_dir, out_path, &CompressionConfig::none())?;
    Ok(entries)
}

struct TempFileGuard<'a> {
    path: &'a Path,
    active: bool,
}

impl Drop for TempFileGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            let _ = fs::remove_file(self.path);
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
struct HashingWriter<W> {
    inner: W,
    hasher: Sha256,
    written: u64,
}

#[cfg(not(target_arch = "wasm32"))]
impl<W: Write> HashingWriter<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            hasher: Sha256::new(),
            written: 0,
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl<W: Write> Write for HashingWriter<W> {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        let n = self.inner.write(data)?;
        self.hasher.update(&data[..n]);
        self.written = self.written.checked_add(n as u64).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "bundle entry size overflow",
            )
        })?;
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

fn stream_file_hashed(
    path: &Path,
    writer: &mut impl Write,
    buf: &mut [u8],
) -> Result<(u64, [u8; 32]), BundleError> {
    let mut file = fs::File::open(path).map_err(|e| BundleError::Io(e.to_string()))?;
    let mut hasher = Sha256::new();
    let mut len = 0u64;
    loop {
        let n = file.read(buf).map_err(|e| BundleError::Io(e.to_string()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        writer
            .write_all(&buf[..n])
            .map_err(|e| BundleError::Io(e.to_string()))?;
        len = len
            .checked_add(n as u64)
            .ok_or_else(|| BundleError::CorruptIndex("bundle entry size overflow".into()))?;
    }
    Ok((len, hasher.finalize()))
}

#[cfg(not(target_arch = "wasm32"))]
fn stream_file_copy(
    path: &Path,
    writer: &mut impl Write,
    buf: &mut [u8],
) -> Result<u64, BundleError> {
    let mut file = fs::File::open(path).map_err(|e| BundleError::Io(e.to_string()))?;
    let mut len = 0u64;
    loop {
        let n = file.read(buf).map_err(|e| BundleError::Io(e.to_string()))?;
        if n == 0 {
            break;
        }
        writer
            .write_all(&buf[..n])
            .map_err(|e| BundleError::Io(e.to_string()))?;
        len = len
            .checked_add(n as u64)
            .ok_or_else(|| BundleError::CorruptIndex("bundle entry size overflow".into()))?;
    }
    Ok(len)
}

fn pack_store_dir_inner(
    store_dir: &Path,
    out_path: &Path,
    cfg: &CompressionConfig,
) -> Result<(Vec<BundleEntry>, BundlePackStats), BundleError> {
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

    // Pass 1: collect metadata only (zero file bytes held in RAM).
    let mut sources = Vec::new();
    let dir_entries = fs::read_dir(store_dir).map_err(|e| BundleError::Io(e.to_string()))?;
    for entry in dir_entries {
        let entry = entry.map_err(|e| BundleError::Io(e.to_string()))?;
        let name = entry.file_name().to_string_lossy().to_string();
        let path = entry.path();
        if name.contains(".tmp-") || !path.is_file() {
            continue;
        }
        let kind = BundleEntryKind::from_file_name(&name);
        if kind == BundleEntryKind::Other {
            continue;
        }
        let raw_len = entry
            .metadata()
            .map_err(|e| BundleError::Io(e.to_string()))?
            .len();
        sources.push((name, kind, path, raw_len));
    }
    sources.sort_by(|a, b| a.0.cmp(&b.0));
    let mut prev_name: Option<&str> = None;
    for (name, _, _, _) in &sources {
        if prev_name == Some(name.as_str()) {
            return Err(BundleError::DuplicateEntry(name.clone()));
        }
        prev_name = Some(name.as_str());
    }

    let file_name = out_path
        .file_name()
        .ok_or_else(|| BundleError::Io("invalid bundle output path".into()))?
        .to_string_lossy();
    let parent = match out_path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!("{file_name}.tmp-{}-{seq}", std::process::id()));
    let tmp_file = fs::File::create(&tmp_path).map_err(|e| BundleError::Io(e.to_string()))?;
    let mut guard = TempFileGuard {
        path: &tmp_path,
        active: true,
    };
    let mut writer = BufWriter::with_capacity(64 * 1024, tmp_file);

    // Pass 2: stream entries one at a time in canonical sorted order.
    let mut offset = 0u64;
    let mut index_entries = Vec::with_capacity(sources.len());
    let mut stats = BundlePackStats {
        entries_total: sources.len(),
        decoder_window_bytes: cfg.estimated_decoder_window_bytes(),
        ..BundlePackStats::default()
    };
    let mut buf = vec![0u8; 64 * 1024];

    for (name, kind, path, raw_len) in sources {
        stats.raw_payload_bytes = stats
            .raw_payload_bytes
            .checked_add(raw_len)
            .ok_or_else(|| BundleError::CorruptIndex("bundle raw payload overflow".into()))?;
        #[cfg(not(target_arch = "wasm32"))]
        let zkind_opt = if cfg.is_enabled() {
            kind.to_zstd()
        } else {
            None
        };
        #[cfg(target_arch = "wasm32")]
        let zkind_opt: Option<BundleEntryKind> = None;

        let (out_kind, len, sha256) = if let Some(zkind) = zkind_opt {
            #[cfg(not(target_arch = "wasm32"))]
            {
                let use_chunked = cfg.parallel_chunk_bytes > 0
                    && raw_len >= (cfg.parallel_chunk_bytes as u64).saturating_mul(2)
                    && kind.to_zstd_chunked().is_some();
                if raw_len > cfg.max_entry_buffer_bytes as u64 && use_chunked {
                    // Streaming bounded-RAM chunked parallel `RULZ` encode
                    // (byte-identical to `zstd_compress_chunked_parallel`).
                    stats.entries_streamed += 1;
                    let ckind = kind.to_zstd_chunked().unwrap();
                    let chunk_size = cfg.parallel_chunk_bytes;
                    let chunk_cfg = cfg.with_window_log(rulite_columns::codec::chunked_window_log(
                        chunk_size,
                        cfg.window_log,
                    ));
                    let encode_threads = cfg.effective_encode_threads();
                    let batch_chunks = (cfg.max_entry_buffer_bytes / chunk_size)
                        .max(1)
                        .min(encode_threads);
                    let cseq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
                    let body_tmp_path = parent.join(format!(
                        "{file_name}.tmp-rulz-{}-{cseq}",
                        std::process::id()
                    ));
                    let body_tmp_file = fs::File::create(&body_tmp_path)
                        .map_err(|e| BundleError::Io(e.to_string()))?;
                    let body_guard = TempFileGuard {
                        path: &body_tmp_path,
                        active: true,
                    };
                    let mut body_writer = BufWriter::with_capacity(64 * 1024, body_tmp_file);
                    let mut src_file =
                        fs::File::open(&path).map_err(|e| BundleError::Io(e.to_string()))?;
                    let mut comp_lens: Vec<u32> = Vec::new();
                    let mut body_len = 0u64;
                    let mut total_read = 0u64;
                    let mut eof = false;

                    while !eof {
                        let mut batch: Vec<Vec<u8>> = Vec::with_capacity(batch_chunks);
                        for _ in 0..batch_chunks {
                            let mut chunk_buf = Vec::with_capacity(chunk_size);
                            let mut take = (&mut src_file).take(chunk_size as u64);
                            let n = take
                                .read_to_end(&mut chunk_buf)
                                .map_err(|e| BundleError::Io(e.to_string()))?;
                            if n == 0 {
                                eof = true;
                                break;
                            }
                            total_read = total_read.checked_add(n as u64).ok_or_else(|| {
                                BundleError::CorruptIndex("bundle entry size overflow".into())
                            })?;
                            batch.push(chunk_buf);
                            if n < chunk_size {
                                eof = true;
                                break;
                            }
                        }
                        if batch.is_empty() {
                            break;
                        }
                        let frames: Vec<Vec<u8>> = if batch.len() == 1 || encode_threads <= 1 {
                            let mut out = Vec::with_capacity(batch.len());
                            for b in &batch {
                                out.push(
                                    rulite_columns::codec::zstd_compress_bytes_with_config(
                                        b, &chunk_cfg,
                                    )
                                    .map_err(|e| BundleError::Io(e.to_string()))?,
                                );
                            }
                            out
                        } else {
                            let res: Vec<std::io::Result<Vec<u8>>> = std::thread::scope(|s| {
                                let handles: Vec<_> = batch
                                    .iter()
                                    .map(|b| {
                                        s.spawn(move || {
                                            rulite_columns::codec::zstd_compress_bytes_with_config(
                                                b, &chunk_cfg,
                                            )
                                        })
                                    })
                                    .collect();
                                handles.into_iter().map(|h| h.join().unwrap()).collect()
                            });
                            let mut out = Vec::with_capacity(res.len());
                            for r in res {
                                out.push(r.map_err(|e| BundleError::Io(e.to_string()))?);
                            }
                            out
                        };
                        for f in frames {
                            let flen = u32::try_from(f.len()).map_err(|_| {
                                BundleError::CorruptIndex("compressed chunk exceeds u32".into())
                            })?;
                            comp_lens.push(flen);
                            body_writer
                                .write_all(&f)
                                .map_err(|e| BundleError::Io(e.to_string()))?;
                            body_len = body_len.checked_add(f.len() as u64).ok_or_else(|| {
                                BundleError::CorruptIndex("RULZ body overflow".into())
                            })?;
                        }
                    }
                    if total_read != raw_len {
                        return Err(BundleError::Io(format!(
                            "entry {name:?} changed size during chunked streaming pack ({total_read} != {raw_len})"
                        )));
                    }
                    body_writer
                        .flush()
                        .map_err(|e| BundleError::Io(e.to_string()))?;
                    drop(body_writer);

                    let header_len = 20u64.saturating_add((comp_lens.len() as u64) * 4);
                    let comp_total_len = header_len.saturating_add(body_len);
                    let result =
                        if comp_total_len.saturating_add(cfg.min_savings_bytes as u64) < raw_len {
                            let mut hw = HashingWriter::new(&mut writer);
                            hw.write_all(rulite_columns::codec::CHUNKED_ZSTD_MAGIC)
                                .map_err(|e| BundleError::Io(e.to_string()))?;
                            hw.write_all(&(chunk_size as u32).to_le_bytes())
                                .map_err(|e| BundleError::Io(e.to_string()))?;
                            hw.write_all(&(comp_lens.len() as u32).to_le_bytes())
                                .map_err(|e| BundleError::Io(e.to_string()))?;
                            hw.write_all(&raw_len.to_le_bytes())
                                .map_err(|e| BundleError::Io(e.to_string()))?;
                            for cl in &comp_lens {
                                hw.write_all(&cl.to_le_bytes())
                                    .map_err(|e| BundleError::Io(e.to_string()))?;
                            }
                            let copied = stream_file_copy(&body_tmp_path, &mut hw, &mut buf)?;
                            debug_assert_eq!(copied, body_len);
                            let HashingWriter {
                                hasher, written, ..
                            } = hw;
                            debug_assert_eq!(written, comp_total_len);
                            stats.entries_compressed += 1;
                            (ckind, written, hasher.finalize())
                        } else {
                            let (rlen, rsha) = stream_file_hashed(&path, &mut writer, &mut buf)?;
                            stats.entries_raw += 1;
                            (kind, rlen, rsha)
                        };
                    drop(body_guard);
                    result
                } else if raw_len > cfg.max_entry_buffer_bytes as u64 {
                    stats.entries_streamed += 1;
                    let cseq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
                    let comp_tmp_path = parent.join(format!(
                        "{file_name}.tmp-zstd-{}-{cseq}",
                        std::process::id()
                    ));
                    let comp_tmp_file = fs::File::create(&comp_tmp_path)
                        .map_err(|e| BundleError::Io(e.to_string()))?;
                    let comp_guard = TempFileGuard {
                        path: &comp_tmp_path,
                        active: true,
                    };
                    let mut hw =
                        HashingWriter::new(BufWriter::with_capacity(64 * 1024, comp_tmp_file));
                    hw.write_all(&raw_len.to_le_bytes())
                        .map_err(|e| BundleError::Io(e.to_string()))?;
                    let mut src_file =
                        fs::File::open(&path).map_err(|e| BundleError::Io(e.to_string()))?;
                    let read_len = rulite_columns::codec::zstd_compress_reader_to_writer_with_size(
                        &mut src_file,
                        &mut hw,
                        cfg,
                        Some(raw_len),
                    )
                    .map_err(|e| BundleError::Io(e.to_string()))?;
                    if read_len != raw_len {
                        return Err(BundleError::Io(format!(
                            "entry {name:?} changed size during streaming pack ({read_len} != {raw_len})"
                        )));
                    }
                    hw.flush().map_err(|e| BundleError::Io(e.to_string()))?;
                    let HashingWriter {
                        inner,
                        hasher,
                        written: comp_len,
                    } = hw;
                    drop(inner);
                    let comp_sha = hasher.finalize();

                    let result = if comp_len.saturating_add(cfg.min_savings_bytes as u64) < raw_len
                    {
                        let copied = stream_file_copy(&comp_tmp_path, &mut writer, &mut buf)?;
                        debug_assert_eq!(copied, comp_len);
                        stats.entries_compressed += 1;
                        (zkind, comp_len, comp_sha)
                    } else {
                        let (rlen, rsha) = stream_file_hashed(&path, &mut writer, &mut buf)?;
                        stats.entries_raw += 1;
                        (kind, rlen, rsha)
                    };
                    drop(comp_guard);
                    result
                } else {
                    let data = fs::read(&path).map_err(|e| BundleError::Io(e.to_string()))?;
                    let (out_kind, out_data, was_comp) =
                        maybe_compress_entry_with_config(kind, data, cfg)?;
                    let sha256 = sha256_bytes(&out_data);
                    writer
                        .write_all(&out_data)
                        .map_err(|e| BundleError::Io(e.to_string()))?;
                    if was_comp {
                        stats.entries_compressed += 1;
                    } else {
                        stats.entries_raw += 1;
                    }
                    (out_kind, out_data.len() as u64, sha256)
                }
            }
            #[cfg(target_arch = "wasm32")]
            {
                let _ = zkind;
                let (len, sha256) = stream_file_hashed(&path, &mut writer, &mut buf)?;
                stats.entries_raw += 1;
                (kind, len, sha256)
            }
        } else {
            let (len, sha256) = stream_file_hashed(&path, &mut writer, &mut buf)?;
            stats.entries_raw += 1;
            (kind, len, sha256)
        };

        let next_offset = offset
            .checked_add(len)
            .ok_or_else(|| BundleError::CorruptIndex("bundle payload size overflow".into()))?;
        index_entries.push(BundleEntry {
            name,
            kind: out_kind,
            offset,
            len,
            sha256,
        });
        offset = next_offset;
    }

    let index_bytes = encode_index(&index_entries)?;
    let index_sha256 = sha256_bytes(&index_bytes);
    writer
        .write_all(&index_bytes)
        .map_err(|e| BundleError::Io(e.to_string()))?;
    writer
        .write_all(&index_sha256)
        .map_err(|e| BundleError::Io(e.to_string()))?;
    writer
        .write_all(&(index_bytes.len() as u64).to_le_bytes())
        .map_err(|e| BundleError::Io(e.to_string()))?;
    writer
        .write_all(BUNDLE_MAGIC)
        .map_err(|e| BundleError::Io(e.to_string()))?;
    writer.flush().map_err(|e| BundleError::Io(e.to_string()))?;
    let file = writer
        .into_inner()
        .map_err(|e| BundleError::Io(e.to_string()))?;
    drop(file);
    fs::rename(&tmp_path, out_path).map_err(|e| BundleError::Io(e.to_string()))?;
    guard.active = false;
    stats.wire_payload_bytes = offset;
    stats.bundle_total_bytes = offset
        .checked_add(index_bytes.len() as u64)
        .and_then(|n| n.checked_add(BUNDLE_TRAILER_LEN as u64))
        .ok_or_else(|| BundleError::CorruptIndex("bundle total size overflow".into()))?;
    Ok((index_entries, stats))
}

fn encode_index(entries: &[BundleEntry]) -> Result<Vec<u8>, BundleError> {
    let count = u32::try_from(entries.len())
        .map_err(|_| BundleError::CorruptIndex("entry count exceeds u32".into()))?;
    let cap = entries
        .iter()
        .try_fold(4usize, |acc, e| {
            acc.checked_add(4 + 1 + 8 + 8 + 32)
                .and_then(|n| n.checked_add(e.name.len()))
        })
        .ok_or_else(|| BundleError::CorruptIndex("bundle index size overflow".into()))?;
    let mut out = Vec::with_capacity(cap);
    out.extend_from_slice(&count.to_le_bytes());
    for e in entries {
        let name_len = u32::try_from(e.name.len())
            .map_err(|_| BundleError::CorruptIndex("entry name too long".into()))?;
        out.extend_from_slice(&name_len.to_le_bytes());
        out.extend_from_slice(e.name.as_bytes());
        out.push(e.kind as u8);
        out.extend_from_slice(&e.offset.to_le_bytes());
        out.extend_from_slice(&e.len.to_le_bytes());
        out.extend_from_slice(&e.sha256);
    }
    Ok(out)
}

pub(crate) fn decode_index(
    index_bytes: &[u8],
    payload_len: usize,
) -> Result<BTreeMap<String, BundleEntry>, BundleError> {
    if index_bytes.len() < 4 {
        return Err(BundleError::CorruptIndex("missing entry count".into()));
    }
    let count = u32::from_le_bytes(
        index_bytes[..4]
            .try_into()
            .map_err(|_| BundleError::CorruptIndex("truncated count".into()))?,
    ) as usize;
    let mut pos = 4usize;
    let mut map = BTreeMap::new();
    for _ in 0..count {
        if index_bytes.len().saturating_sub(pos) < 4 {
            return Err(BundleError::CorruptIndex("truncated name length".into()));
        }
        let name_len = u32::from_le_bytes(
            index_bytes[pos..pos + 4]
                .try_into()
                .map_err(|_| BundleError::CorruptIndex("bad name length".into()))?,
        ) as usize;
        pos += 4;
        let name_end = pos
            .checked_add(name_len)
            .ok_or_else(|| BundleError::CorruptIndex("name length overflow".into()))?;
        let rest_end = name_end
            .checked_add(1 + 8 + 8 + 32)
            .ok_or_else(|| BundleError::CorruptIndex("entry metadata overflow".into()))?;
        if rest_end > index_bytes.len() {
            return Err(BundleError::CorruptIndex("truncated entry record".into()));
        }
        let name = std::str::from_utf8(&index_bytes[pos..name_end])
            .map_err(|_| BundleError::CorruptIndex("entry name is not UTF-8".into()))?
            .to_string();
        let kind = BundleEntryKind::from_u8(index_bytes[name_end])?;
        let offset = u64::from_le_bytes(
            index_bytes[name_end + 1..name_end + 9]
                .try_into()
                .map_err(|_| BundleError::CorruptIndex("bad offset".into()))?,
        );
        let len = u64::from_le_bytes(
            index_bytes[name_end + 9..name_end + 17]
                .try_into()
                .map_err(|_| BundleError::CorruptIndex("bad len".into()))?,
        );
        let mut sha256 = [0u8; 32];
        sha256.copy_from_slice(&index_bytes[name_end + 17..rest_end]);
        pos = rest_end;

        let end = offset
            .checked_add(len)
            .ok_or_else(|| BundleError::OutOfBounds { name: name.clone() })?;
        if end > payload_len as u64 {
            return Err(BundleError::OutOfBounds { name });
        }
        if map.contains_key(&name) {
            return Err(BundleError::DuplicateEntry(name));
        }
        map.insert(
            name.clone(),
            BundleEntry {
                name,
                kind,
                offset,
                len,
                sha256,
            },
        );
    }
    if pos != index_bytes.len() {
        return Err(BundleError::CorruptIndex(
            "trailing unparsed index bytes".into(),
        ));
    }
    Ok(map)
}

// ---------------------------------------------------------------------------
// Tamper-evident reader with selective slice verification
// ---------------------------------------------------------------------------

/// Verified view over an in-memory or mmapped partition bundle buffer.
#[derive(Clone, Debug)]
pub struct BundleView<'a> {
    payload: &'a [u8],
    entries: BTreeMap<String, BundleEntry>,
    index_sha256: [u8; 32],
}

impl<'a> BundleView<'a> {
    /// Opens a bundle and verifies the trailer magic and footer index SHA-256
    /// before exposing any entry metadata.
    pub fn open(bytes: &'a [u8]) -> Result<Self, BundleError> {
        if bytes.len() < BUNDLE_TRAILER_LEN {
            return Err(BundleError::Truncated);
        }
        let trailer_start = bytes.len() - BUNDLE_TRAILER_LEN;
        let trailer = &bytes[trailer_start..];
        if &trailer[40..48] != BUNDLE_MAGIC {
            return Err(BundleError::BadMagic);
        }
        let index_len_u64 = u64::from_le_bytes(
            trailer[32..40]
                .try_into()
                .map_err(|_| BundleError::CorruptIndex("bad index length".into()))?,
        );
        if index_len_u64 > trailer_start as u64 {
            return Err(BundleError::Truncated);
        }
        let index_len = usize::try_from(index_len_u64).map_err(|_| BundleError::Truncated)?;
        let index_start = trailer_start - index_len;
        let mut index_sha256 = [0u8; 32];
        index_sha256.copy_from_slice(&trailer[..32]);
        let index_bytes = &bytes[index_start..trailer_start];
        if sha256_bytes(index_bytes) != index_sha256 {
            return Err(BundleError::IndexDigestMismatch);
        }
        let entries = decode_index(index_bytes, index_start)?;
        Ok(Self {
            payload: &bytes[..index_start],
            entries,
            index_sha256,
        })
    }

    pub fn index_sha256(&self) -> [u8; 32] {
        self.index_sha256
    }

    pub fn entry_count(&self) -> usize {
        self.entries.len()
    }

    pub fn entries(&self) -> impl Iterator<Item = &BundleEntry> {
        self.entries.values()
    }

    pub fn entry(&self, name: &str) -> Option<&BundleEntry> {
        self.entries.get(name)
    }

    /// Reads and SHA-256 verifies **only** the requested entry (selective slice check).
    pub fn read_verified_entry(&self, name: &str) -> Result<&'a [u8], BundleError> {
        let entry = self
            .entries
            .get(name)
            .ok_or_else(|| BundleError::EntryNotFound(name.to_string()))?;
        let start = usize::try_from(entry.offset).map_err(|_| BundleError::OutOfBounds {
            name: entry.name.clone(),
        })?;
        let len = usize::try_from(entry.len).map_err(|_| BundleError::OutOfBounds {
            name: entry.name.clone(),
        })?;
        let end = start
            .checked_add(len)
            .ok_or_else(|| BundleError::OutOfBounds {
                name: entry.name.clone(),
            })?;
        let slice = self
            .payload
            .get(start..end)
            .ok_or_else(|| BundleError::OutOfBounds {
                name: entry.name.clone(),
            })?;
        if sha256_bytes(slice) != entry.sha256 {
            return Err(BundleError::EntryDigestMismatch {
                name: entry.name.clone(),
            });
        }
        Ok(slice)
    }

    /// Reads, SHA-256 verifies **before** decompressing, and decodes the requested entry
    /// using [`MAX_DECOMPRESSED_ENTRY_BYTES`] as the zip-bomb cap.
    pub fn read_verified_decoded_entry(&self, name: &str) -> Result<Vec<u8>, BundleError> {
        self.read_verified_decoded_entry_with_limit(name, MAX_DECOMPRESSED_ENTRY_BYTES)
    }

    /// Reads, SHA-256 verifies **before** decompressing, and decodes the requested entry
    /// using `cfg.max_decompressed_entry_bytes` as the zip-bomb cap and `cfg` for
    /// multi-threaded `RULZ` decode.
    pub fn read_verified_decoded_entry_with_config(
        &self,
        name: &str,
        cfg: &CompressionConfig,
    ) -> Result<Vec<u8>, BundleError> {
        validate_bundle_config(cfg)?;
        let entry = self
            .entries
            .get(name)
            .ok_or_else(|| BundleError::EntryNotFound(name.to_string()))?;
        let verified_raw = self.read_verified_entry(name)?;
        decode_entry_payload_with_config(entry, verified_raw, cfg.max_decompressed_entry_bytes, cfg)
    }

    /// Reads, SHA-256 verifies **before** decompressing, and decodes the requested entry
    /// with an explicit uncompressed byte limit.
    pub fn read_verified_decoded_entry_with_limit(
        &self,
        name: &str,
        max_bytes: usize,
    ) -> Result<Vec<u8>, BundleError> {
        let entry = self
            .entries
            .get(name)
            .ok_or_else(|| BundleError::EntryNotFound(name.to_string()))?;
        let verified_raw = self.read_verified_entry(name)?;
        decode_entry_payload_with_config(
            entry,
            verified_raw,
            max_bytes,
            &CompressionConfig::balanced(),
        )
    }

    /// Verifies every entry in the bundle against its footer SHA-256 digest.
    pub fn verify_all(&self) -> Result<(), BundleError> {
        for name in self.entries.keys() {
            let _ = self.read_verified_entry(name)?;
        }
        Ok(())
    }

    /// Verifies every entry's SHA-256 digest concurrently across `cfg.effective_decode_threads()`.
    pub fn verify_all_parallel(&self, cfg: &CompressionConfig) -> Result<(), BundleError> {
        validate_bundle_config(cfg)?;
        #[cfg(target_arch = "wasm32")]
        {
            self.verify_all()
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let names: Vec<&str> = self.entries.keys().map(String::as_str).collect();
            let threads = cfg.effective_decode_threads().min(names.len().max(1));
            if threads <= 1 || names.len() <= 1 {
                return self.verify_all();
            }
            let per_worker = names.len().div_ceil(threads);
            let results: Vec<Result<(), BundleError>> = std::thread::scope(|s| {
                let handles: Vec<_> = names
                    .chunks(per_worker)
                    .map(|group| {
                        s.spawn(move || -> Result<(), BundleError> {
                            for name in group {
                                let _ = self.read_verified_entry(name)?;
                            }
                            Ok(())
                        })
                    })
                    .collect();
                handles.into_iter().map(|h| h.join().unwrap()).collect()
            });
            for r in results {
                r?;
            }
            Ok(())
        }
    }

    /// Reads, SHA-256 verifies before decoding, and decodes `names` concurrently in
    /// deterministic input order. Automatically clamps inner `RULZ` chunk threads to
    /// prevent oversubscribing `cfg.effective_decode_threads()` or `max_decode_memory_bytes`.
    pub fn read_verified_decoded_entries_parallel(
        &self,
        names: &[&str],
        cfg: &CompressionConfig,
    ) -> Result<Vec<(String, Vec<u8>)>, BundleError> {
        validate_bundle_config(cfg)?;
        if names.is_empty() {
            return Ok(Vec::new());
        }
        #[cfg(target_arch = "wasm32")]
        {
            let mut out = Vec::with_capacity(names.len());
            for &name in names {
                let data = self.read_verified_decoded_entry_with_config(name, cfg)?;
                out.push((name.to_string(), data));
            }
            Ok(out)
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let total_threads = cfg.effective_decode_threads();
            let outer_threads = total_threads.min(names.len());
            if outer_threads <= 1 || names.len() <= 1 {
                let mut out = Vec::with_capacity(names.len());
                for &name in names {
                    let data = self.read_verified_decoded_entry_with_config(name, cfg)?;
                    out.push((name.to_string(), data));
                }
                return Ok(out);
            }
            let inner_cfg = cfg.with_decode_threads((total_threads / outer_threads).max(1));
            let per_worker = names.len().div_ceil(outer_threads);
            type DecodedBatch = Vec<(String, Vec<u8>)>;
            let groups: Vec<Result<DecodedBatch, BundleError>> = std::thread::scope(|s| {
                let handles: Vec<_> = names
                    .chunks(per_worker)
                    .map(|group| {
                        s.spawn(move || -> Result<DecodedBatch, BundleError> {
                            let mut local = Vec::with_capacity(group.len());
                            for &name in group {
                                let data =
                                    self.read_verified_decoded_entry_with_config(name, &inner_cfg)?;
                                local.push((name.to_string(), data));
                            }
                            Ok(local)
                        })
                    })
                    .collect();
                handles.into_iter().map(|h| h.join().unwrap()).collect()
            });
            let mut out = Vec::with_capacity(names.len());
            for g in groups {
                out.extend(g?);
            }
            Ok(out)
        }
    }

    /// Atomically verifies, decodes, and unpacks every bundle entry into `out_dir`
    /// concurrently across `cfg.effective_decode_threads()`. Fails closed on any
    /// unsafe entry name (empty, `.`, `..`, `/`, `\`, `\0`) before creating files.
    pub fn unpack_to_dir_parallel(
        &self,
        out_dir: &Path,
        cfg: &CompressionConfig,
    ) -> Result<usize, BundleError> {
        validate_bundle_config(cfg)?;
        for name in self.entries.keys() {
            validate_unpack_entry_name(name)?;
        }
        fs::create_dir_all(out_dir).map_err(|e| BundleError::Io(e.to_string()))?;
        let names: Vec<&str> = self.entries.keys().map(String::as_str).collect();
        if names.is_empty() {
            return Ok(0);
        }
        let write_one = |name: &str, inner_cfg: &CompressionConfig| -> Result<(), BundleError> {
            static UNPACK_SEQ: AtomicU64 = AtomicU64::new(0);
            let data = self.read_verified_decoded_entry_with_config(name, inner_cfg)?;
            let seq = UNPACK_SEQ.fetch_add(1, Ordering::Relaxed);
            let target = out_dir.join(name);
            let tmp = out_dir.join(format!("{name}.tmp-{}-{seq}", std::process::id()));
            let mut guard = TempFileGuard {
                path: &tmp,
                active: true,
            };
            fs::write(&tmp, &data).map_err(|e| BundleError::Io(e.to_string()))?;
            fs::rename(&tmp, &target).map_err(|e| BundleError::Io(e.to_string()))?;
            guard.active = false;
            Ok(())
        };
        #[cfg(target_arch = "wasm32")]
        {
            for &name in &names {
                write_one(name, cfg)?;
            }
            Ok(names.len())
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let total_threads = cfg.effective_decode_threads();
            let outer_threads = total_threads.min(names.len());
            if outer_threads <= 1 || names.len() <= 1 {
                for &name in &names {
                    write_one(name, cfg)?;
                }
                return Ok(names.len());
            }
            let inner_cfg = cfg.with_decode_threads((total_threads / outer_threads).max(1));
            let per_worker = names.len().div_ceil(outer_threads);
            let results: Vec<Result<(), BundleError>> = std::thread::scope(|s| {
                let handles: Vec<_> = names
                    .chunks(per_worker)
                    .map(|group| {
                        s.spawn(move || -> Result<(), BundleError> {
                            for &name in group {
                                write_one(name, &inner_cfg)?;
                            }
                            Ok(())
                        })
                    })
                    .collect();
                handles.into_iter().map(|h| h.join().unwrap()).collect()
            });
            for r in results {
                r?;
            }
            Ok(names.len())
        }
    }
}

fn validate_unpack_entry_name(name: &str) -> Result<(), BundleError> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
    {
        return Err(BundleError::CorruptIndex(format!(
            "unsafe bundle entry name for unpack: {name:?}"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_matches_nist_test_vectors() {
        assert_eq!(
            digest_to_hex(&sha256_bytes(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            digest_to_hex(&sha256_bytes(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let long_msg = b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq";
        assert_eq!(
            digest_to_hex(&sha256_bytes(long_msg)),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    fn crc32c_bitwise_ref(data: &[u8]) -> u32 {
        let mut crc = !0u32;
        for &b in data {
            crc ^= u32::from(b);
            for _ in 0..8 {
                crc = if (crc & 1) != 0 {
                    (crc >> 1) ^ CRC32C_POLY
                } else {
                    crc >> 1
                };
            }
        }
        !crc
    }

    #[test]
    fn crc32c_matches_rfc3720_vectors_incremental_and_unaligned() {
        assert_eq!(crc32c_bytes(b""), 0x0000_0000);
        assert_eq!(crc32c_bytes(b"123456789"), 0xe306_9283);

        // RFC 3720 Appendix B.4 test vectors.
        assert_eq!(crc32c_bytes(&[0x00u8; 32]), 0x8a91_36aa);
        assert_eq!(crc32c_bytes(&[0xffu8; 32]), 0x62a8_ab43);
        let asc: Vec<u8> = (0u8..32).collect();
        assert_eq!(crc32c_bytes(&asc), 0x46dd_794e);
        let desc: Vec<u8> = (0u8..32).rev().collect();
        assert_eq!(crc32c_bytes(&desc), 0x113f_db5c);
        let iscsi: [u8; 48] = [
            0x01, 0xc0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x14, 0x00, 0x00, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x00, 0x14,
            0x00, 0x00, 0x00, 0x18, 0x28, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        ];
        assert_eq!(crc32c_bytes(&iscsi), 0xd996_3a56);

        // Aligned & unaligned offsets across lengths 0..130 match bit-by-bit reference.
        let data: Vec<u8> = (0u8..160)
            .map(|i| i.wrapping_mul(37).wrapping_add(13))
            .collect();
        for offset in 0..8 {
            for len in 0..130 {
                let slice = &data[offset..offset + len];
                assert_eq!(
                    crc32c_bytes(slice),
                    crc32c_bitwise_ref(slice),
                    "mismatch at offset={offset} len={len}"
                );
            }
        }

        // Incremental crc32c_update matches one-shot across every split point.
        let full = crc32c_bytes(&data[..129]);
        for split in 0..=129 {
            let inc = crc32c_update(crc32c_update(0, &data[..split]), &data[split..129]);
            assert_eq!(inc, full, "incremental mismatch at split={split}");
        }
        // Multi-chunk streaming (1, 3, 7, 8, 9, 17-byte chunks).
        for step in [1usize, 3, 7, 8, 9, 17] {
            let mut crc = 0u32;
            for chunk in data[..129].chunks(step) {
                crc = crc32c_update(crc, chunk);
            }
            assert_eq!(crc, full, "chunked mismatch at step={step}");
        }

        // Large / parallel-stripe boundary lengths & unaligned offsets match bitwise ref.
        let big: Vec<u8> = (0..1041usize)
            .map(|i| (i.wrapping_mul(131).wrapping_add(17)) as u8)
            .collect();
        for len in [255usize, 256, 257, 300, 511, 512, 513, 1023, 1024, 1025] {
            for offset in 0..16 {
                let slice = &big[offset..offset + len];
                assert_eq!(
                    crc32c_bytes(slice),
                    crc32c_bitwise_ref(slice),
                    "parallel mismatch at offset={offset} len={len}"
                );
            }
        }
        let big_full = crc32c_bytes(&big[..1025]);
        for split in [0usize, 1, 63, 64, 65, 255, 256, 257, 512, 768, 1024, 1025] {
            let inc = crc32c_update(crc32c_update(0, &big[..split]), &big[split..1025]);
            assert_eq!(inc, big_full, "big incremental mismatch at split={split}");
        }
    }

    #[test]
    fn streaming_sha256_matches_oneshot_across_chunk_boundaries() {
        let msg: Vec<u8> = (0..300usize)
            .map(|i| (i.wrapping_mul(73).wrapping_add(5)) as u8)
            .collect();
        let expected = sha256_bytes(&msg);
        for chunk_size in [1usize, 2, 3, 7, 55, 56, 57, 63, 64, 65, 127, 128, 129] {
            let mut h = Sha256::new();
            for chunk in msg.chunks(chunk_size) {
                h.update(chunk);
            }
            assert_eq!(
                h.finalize(),
                expected,
                "streaming SHA-256 mismatch for chunk_size={chunk_size}"
            );
        }
    }

    #[test]
    fn streaming_pack_store_dir_matches_in_memory_bundle_byte_for_byte() {
        let dir = std::env::temp_dir().join(format!("rulite_stream_pack_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let manifest = b"RULITE-MANIFEST 4\nepoch 3\nend\n".to_vec();
        let dict = b"0xdeadbeef0123456789abcdef\n".repeat(300);
        let col: Vec<u8> = (0..1024usize).map(|i| (i.wrapping_mul(29)) as u8).collect();
        let ignored = b"ignore me".to_vec();
        let tmp_ignored = b"ignore tmp".to_vec();

        fs::write(dir.join("MANIFEST"), &manifest).unwrap();
        fs::write(dir.join("t1_c1_e1.dict"), &dict).unwrap();
        fs::write(dir.join("t1_c0_e1.ccol"), &col).unwrap();
        fs::write(dir.join("README.txt"), &ignored).unwrap();
        fs::write(dir.join("t1_c0_e2.ccol.tmp-123"), &tmp_ignored).unwrap();

        let entries = vec![
            (
                "MANIFEST".into(),
                BundleEntryKind::Manifest,
                manifest.clone(),
            ),
            (
                "t1_c1_e1.dict".into(),
                BundleEntryKind::Dictionary,
                dict.clone(),
            ),
            (
                "t1_c0_e1.ccol".into(),
                BundleEntryKind::ColumnData,
                col.clone(),
            ),
        ];

        let raw_out = dir.join("raw.rulb");
        let raw_entries = pack_store_dir_to_bundle(&dir, &raw_out).unwrap();
        let raw_file = fs::read(&raw_out).unwrap();
        let raw_mem = build_bundle_bytes(entries.clone()).unwrap();
        assert_eq!(raw_file, raw_mem);
        let raw_view = BundleView::open(&raw_file).unwrap();
        assert_eq!(raw_entries, raw_view.entries().cloned().collect::<Vec<_>>());

        let zstd_out = dir.join("zstd.rulb");
        let zstd_entries = pack_store_dir_to_bundle_zstd(&dir, &zstd_out).unwrap();
        let zstd_file = fs::read(&zstd_out).unwrap();
        let zstd_mem = build_bundle_bytes_zstd(entries).unwrap();
        assert_eq!(zstd_file, zstd_mem);
        let zstd_view = BundleView::open(&zstd_file).unwrap();
        assert_eq!(
            zstd_entries,
            zstd_view.entries().cloned().collect::<Vec<_>>()
        );
        assert_eq!(
            zstd_view
                .read_verified_decoded_entry("t1_c1_e1.dict")
                .unwrap(),
            dict
        );

        // No leftover temp files produced by packing.
        let leftover_tmp = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                let n = e.file_name().to_string_lossy().to_string();
                n.starts_with("raw.rulb.tmp-") || n.starts_with("zstd.rulb.tmp-")
            })
            .count();
        assert_eq!(leftover_tmp, 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn bundle_roundtrip_is_deterministic_and_supports_selective_verification() {
        let e1 = vec![
            (
                "2026-11/t1_c0.ccol".into(),
                BundleEntryKind::ColumnData,
                b"col-11".to_vec(),
            ),
            (
                "MANIFEST".into(),
                BundleEntryKind::Manifest,
                b"epoch 1\n".to_vec(),
            ),
            (
                "2026-10/t1_c1.dict".into(),
                BundleEntryKind::Dictionary,
                b"dict-10".to_vec(),
            ),
        ];
        let mut e2 = e1.clone();
        e2.reverse();
        let b1 = build_bundle_bytes(e1).unwrap();
        let b2 = build_bundle_bytes(e2).unwrap();
        assert_eq!(b1, b2, "bundle bytes must be independent of input ordering");

        let view = BundleView::open(&b1).unwrap();
        assert_eq!(view.entry_count(), 3);
        assert_eq!(view.read_verified_entry("MANIFEST").unwrap(), b"epoch 1\n");
        assert_eq!(
            view.read_verified_entry("2026-10/t1_c1.dict").unwrap(),
            b"dict-10"
        );
        assert_eq!(
            view.read_verified_entry("2026-11/t1_c0.ccol").unwrap(),
            b"col-11"
        );
        view.verify_all().unwrap();
    }

    #[test]
    fn bundle_rejects_one_bit_tamper_in_payload_dict_manifest_and_footer() {
        let bundle = build_bundle_bytes(vec![
            (
                "2026-10/t1_c1.dict".into(),
                BundleEntryKind::Dictionary,
                b"dict-bytes".to_vec(),
            ),
            (
                "2026-11/t1_c0.ccol".into(),
                BundleEntryKind::ColumnData,
                b"col-bytes-11".to_vec(),
            ),
            (
                "MANIFEST".into(),
                BundleEntryKind::Manifest,
                b"manifest-v4".to_vec(),
            ),
        ])
        .unwrap();

        let base_view = BundleView::open(&bundle).unwrap();
        let col_off = base_view.entry("2026-11/t1_c0.ccol").unwrap().offset as usize;
        let dict_off = base_view.entry("2026-10/t1_c1.dict").unwrap().offset as usize;
        let man_off = base_view.entry("MANIFEST").unwrap().offset as usize;

        // Flip 1 bit in .ccol payload: selective read of untouched .dict still passes!
        let mut tamper_col = bundle.clone();
        tamper_col[col_off] ^= 0x01;
        let v = BundleView::open(&tamper_col).unwrap();
        assert!(v.read_verified_entry("2026-10/t1_c1.dict").is_ok());
        assert_eq!(
            v.read_verified_entry("2026-11/t1_c0.ccol"),
            Err(BundleError::EntryDigestMismatch {
                name: "2026-11/t1_c0.ccol".into()
            })
        );
        assert!(v.verify_all().is_err());

        // Flip 1 bit in .dict.
        let mut tamper_dict = bundle.clone();
        tamper_dict[dict_off] ^= 0x02;
        assert_eq!(
            BundleView::open(&tamper_dict)
                .unwrap()
                .read_verified_entry("2026-10/t1_c1.dict"),
            Err(BundleError::EntryDigestMismatch {
                name: "2026-10/t1_c1.dict".into()
            })
        );

        // Flip 1 bit in MANIFEST.
        let mut tamper_man = bundle.clone();
        tamper_man[man_off] ^= 0x80;
        assert_eq!(
            BundleView::open(&tamper_man)
                .unwrap()
                .read_verified_entry("MANIFEST"),
            Err(BundleError::EntryDigestMismatch {
                name: "MANIFEST".into()
            })
        );

        // Flip 1 bit in footer index body.
        let mut tamper_idx = bundle.clone();
        let idx_byte = bundle.len() - BUNDLE_TRAILER_LEN - 1;
        tamper_idx[idx_byte] ^= 0x01;
        assert_eq!(
            BundleView::open(&tamper_idx).unwrap_err(),
            BundleError::IndexDigestMismatch
        );

        // Flip 1 bit in trailer magic.
        let mut tamper_magic = bundle;
        let last = tamper_magic.len() - 1;
        tamper_magic[last] ^= 0x01;
        assert_eq!(
            BundleView::open(&tamper_magic).unwrap_err(),
            BundleError::BadMagic
        );
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn zstd_bundle_roundtrip_tamper_and_size_limit_guards() {
        let repeated_dict = b"0xdeadbeef0123456789abcdef0123456789abcdef\n".repeat(200);
        // Pseudo-random incompressible bytes (SplitMix64): must stay uncompressed.
        let mut x = 0x1234_5678_9abc_def0u64;
        let mut random_bytes = vec![0u8; 4096];
        for chunk in random_bytes.chunks_mut(8) {
            x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = x;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^= z >> 31;
            chunk.copy_from_slice(&z.to_le_bytes());
        }

        let bundle = build_bundle_bytes_zstd(vec![
            (
                "2026-10/t1_c1.dict".into(),
                BundleEntryKind::Dictionary,
                repeated_dict.clone(),
            ),
            (
                "2026-10/tx_hash.fsb32".into(),
                BundleEntryKind::ColumnData,
                random_bytes.clone(),
            ),
            (
                "MANIFEST".into(),
                BundleEntryKind::Manifest,
                b"epoch 7\n".to_vec(),
            ),
        ])
        .unwrap();

        let view = BundleView::open(&bundle).unwrap();
        let dict_entry = view.entry("2026-10/t1_c1.dict").unwrap();
        assert_eq!(dict_entry.kind, BundleEntryKind::DictionaryZstd);
        assert_eq!(
            dict_entry.kind.uncompressed_kind(),
            BundleEntryKind::Dictionary
        );
        assert!(dict_entry.len < repeated_dict.len() as u64);
        assert_eq!(
            view.read_verified_decoded_entry("2026-10/t1_c1.dict")
                .unwrap(),
            repeated_dict
        );

        let rand_entry = view.entry("2026-10/tx_hash.fsb32").unwrap();
        assert_eq!(rand_entry.kind, BundleEntryKind::ColumnData);
        assert_eq!(
            view.read_verified_decoded_entry("2026-10/tx_hash.fsb32")
                .unwrap(),
            random_bytes
        );
        assert_eq!(
            view.read_verified_decoded_entry("MANIFEST").unwrap(),
            b"epoch 7\n"
        );

        // 1-bit flip inside compressed bytes MUST fail SHA-256 before zstd decode.
        let mut tampered = bundle.clone();
        tampered[dict_entry.offset as usize + 8] ^= 0x04;
        assert_eq!(
            BundleView::open(&tampered)
                .unwrap()
                .read_verified_decoded_entry("2026-10/t1_c1.dict"),
            Err(BundleError::EntryDigestMismatch {
                name: "2026-10/t1_c1.dict".into()
            })
        );

        // Enforced uncompressed byte limit (zip-bomb guard).
        assert!(matches!(
            view.read_verified_decoded_entry_with_limit("2026-10/t1_c1.dict", 128),
            Err(BundleError::DecompressedSizeLimit { .. })
        ));

        // Valid SHA-256 over corrupted zstd frame fails with DecompressFailed.
        let mut bad_frame = vec![0u8; 8 + 16];
        bad_frame[..8].copy_from_slice(&(64u64).to_le_bytes());
        bad_frame[8..].fill(0xff);
        let corrupt = build_bundle_bytes(vec![(
            "bad.dict".into(),
            BundleEntryKind::DictionaryZstd,
            bad_frame,
        )])
        .unwrap();
        assert!(matches!(
            BundleView::open(&corrupt)
                .unwrap()
                .read_verified_decoded_entry("bad.dict"),
            Err(BundleError::DecompressFailed { .. })
        ));

        // Valid SHA-256 over truncated zstd header fails with DecompressFailed.
        let short = build_bundle_bytes(vec![(
            "short.dict".into(),
            BundleEntryKind::DictionaryZstd,
            vec![1, 2, 3],
        )])
        .unwrap();
        assert!(matches!(
            BundleView::open(&short)
                .unwrap()
                .read_verified_decoded_entry("short.dict"),
            Err(BundleError::DecompressFailed { .. })
        ));

        // Valid SHA-256 over zstd frame whose raw_len header lies (mismatch) fails cleanly.
        let z = rulite_columns::codec::zstd_compress_bytes(b"hello world hello world");
        let mut wrong_len = Vec::with_capacity(8 + z.len());
        wrong_len.extend_from_slice(&(999u64).to_le_bytes());
        wrong_len.extend_from_slice(&z);
        let mismatch = build_bundle_bytes(vec![(
            "mismatch.dict".into(),
            BundleEntryKind::DictionaryZstd,
            wrong_len,
        )])
        .unwrap();
        assert!(matches!(
            BundleView::open(&mismatch)
                .unwrap()
                .read_verified_decoded_entry("mismatch.dict"),
            Err(BundleError::DecompressFailed { .. })
        ));
    }
}
