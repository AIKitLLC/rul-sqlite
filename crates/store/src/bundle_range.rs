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
    build_bundle_bytes, decode_index, sha256_bytes, BundleEntry, BundleEntryKind, BundleError,
    BUNDLE_MAGIC, BUNDLE_TRAILER_LEN,
};

/// Canonical entry name for SHA-256-verified sub-row-group pruning metadata inside `RULB1`.
pub const PRUNE_INDEX_ENTRY: &str = "__prune_meta.bin";
/// 8-byte magic header for the binary pruning metadata payload.
pub const PRUNE_INDEX_MAGIC: &[u8; 8] = b"RULP1\0\0\0";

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
    let mut out = Vec::new();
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
        let row_start = u64::from_le_bytes(bytes[pos..pos + 8].try_into().unwrap());
        pos += 8;
        let row_count = u64::from_le_bytes(bytes[pos..pos + 8].try_into().unwrap());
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
        let bloom_len = u32::from_le_bytes(bytes[pos..pos + 4].try_into().unwrap()) as usize;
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
    let len = u32::from_le_bytes(bytes[*pos..*pos + 4].try_into().unwrap()) as usize;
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
    prune_entries: Option<Vec<SubGroupPruneEntry>>,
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
            prune_entries: None,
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

    /// Fetches and SHA-256-verifies [`PRUNE_INDEX_ENTRY`] (1 Range request) and caches it.
    pub fn load_prune_index(&mut self) -> Result<&[SubGroupPruneEntry], BundleError> {
        if self.prune_entries.is_none() {
            let raw = self.read_verified_entry(PRUNE_INDEX_ENTRY)?;
            let parsed = decode_prune_index(&raw)?;
            self.prune_entries = Some(parsed);
        }
        Ok(self.prune_entries.as_deref().unwrap_or(&[]))
    }

    /// Returns surviving sub-row-group entries matching `column_name` and exact `key`
    /// using prefix bounds + Bloom filter (zero payload Range reads).
    pub fn prune_entries_for_key(
        &mut self,
        column_name: &str,
        key: &[u8],
    ) -> Result<Vec<String>, BundleError> {
        let records = self.load_prune_index()?;
        let mut out = Vec::new();
        for rec in records {
            if rec.column_name == column_name && rec.may_contain_key(key) {
                out.push(rec.entry_name.clone());
            }
        }
        Ok(out)
    }

    /// Returns surviving sub-row-group entries matching `column_name` and `prefix`
    /// using 8-byte prefix bounds (zero payload Range reads).
    pub fn prune_entries_for_prefix(
        &mut self,
        column_name: &str,
        prefix: &[u8],
    ) -> Result<Vec<String>, BundleError> {
        let records = self.load_prune_index()?;
        let mut out = Vec::new();
        for rec in records {
            if rec.column_name == column_name && rec.may_contain_prefix(prefix) {
                out.push(rec.entry_name.clone());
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
}
