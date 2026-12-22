//! Persisted binary sidecar codec (`RULH1`) for [`HnswIndex`] (issues #35, #102, #357).
//!
//! ## `RULH1` Binary Layout (128-byte cacheline-aligned header, all little-endian)
//! ```text
//! Offset  Size  Field
//!   0       8   magic: b"RULH1\0\0\0"
//!   8       1   metric: 0 = L2Squared, 1 = Cosine
//!   9       1   has_entry: 0 | 1
//!  10       2   top_layer: u16 LE
//!  12       4   dim: u32 LE
//!  16       8   n: u64 LE
//!  24       8   vec_checksum: u64 LE (binds fail-closed to exact committed .vec FNV-1a)
//!  32       4   m: u32 LE (2..=MAX_M)
//!  36       4   l0_stride: u32 LE (== 2 * m)
//!  40       4   entry: u32 LE (0 when has_entry == 0; < n when has_entry == 1)
//!  44       4   upper_node_count: u32 LE
//!  48       8   l0_links_bytes: u64 LE (n * l0_stride * 4)
//!  56       8   l0_len_bytes: u64 LE (n * 2)
//!  64       8   levels_bytes: u64 LE (n)
//!  72       8   inv_norms_bytes: u64 LE (0 for L2; n * 4 for Cosine)
//!  80       8   upper_blob_bytes: u64 LE
//!  88      24   reserved zeros (must be all 0)
//! 112       8   payload_checksum: u64 LE (FNV-1a over payload[128..])
//! 120       8   header_checksum: u64 LE (FNV-1a over header[0..120]; ALWAYS verified on open)
//!
//! Payload [128..]:
//!   l0_links   : [u32 LE; n * l0_stride]
//!   l0_len     : [u16 LE; n]
//!   levels     : [u8; n]
//!   inv_norms  : [f32 LE; 0 or n]
//!   upper_blob : upper_node_count entries of:
//!                node_id: u32 LE (strictly ascending, < n)
//!                num_layers: u8 (== levels[node_id] > 0)
//!                for each layer: deg: u16 LE (<= m), neighbors: [u32 LE; deg] (< n)
//! ```
//!
//! Zero `unsafe`, 0 external dependencies, fail-closed on every header/structural/checksum error.

use std::fmt;
use std::io::Write;

use crate::hnsw::{HnswIndex, MAX_M, NO_UPPER};
use crate::vector::Metric;

/// 8-byte magic prefix for persisted HNSW sidecars.
pub const RULH_MAGIC: &[u8; 8] = b"RULH1\0\0\0";
/// Fixed 128-byte cacheline-aligned header length.
pub const RULH_HEADER_LEN: usize = 128;

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

#[inline]
fn fnv1a_update(mut h: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(FNV_PRIME);
    }
    h
}

/// Fail-closed validation error when opening or verifying a persisted `RULH1` HNSW sidecar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HnswSidecarError {
    TruncatedHeader { got: usize },
    BadMagic,
    HeaderChecksumMismatch,
    UnsupportedMetric(u8),
    MetricMismatch { expected: Metric, got: Metric },
    BadFlag(&'static str),
    DimMismatch { expected: usize, got: usize },
    RowCountMismatch { expected: usize, got: usize },
    VecChecksumMismatch { expected: u64, got: u64 },
    InvalidGraph(&'static str),
    LengthMismatch { expected: usize, got: usize },
    PayloadChecksumMismatch,
}

impl fmt::Display for HnswSidecarError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TruncatedHeader { got } => write!(
                f,
                "HNSW sidecar truncated header: got {got} bytes, need {RULH_HEADER_LEN}"
            ),
            Self::BadMagic => write!(f, "HNSW sidecar invalid magic (expected RULH1)"),
            Self::HeaderChecksumMismatch => write!(f, "HNSW sidecar header checksum mismatch"),
            Self::UnsupportedMetric(m) => write!(f, "HNSW sidecar unsupported metric byte {m}"),
            Self::MetricMismatch { expected, got } => write!(
                f,
                "HNSW sidecar metric mismatch: expected {expected:?}, got {got:?}"
            ),
            Self::BadFlag(msg) => write!(f, "HNSW sidecar invalid flag: {msg}"),
            Self::DimMismatch { expected, got } => {
                write!(f, "HNSW sidecar dim mismatch: expected {expected}, got {got}")
            }
            Self::RowCountMismatch { expected, got } => write!(
                f,
                "HNSW sidecar row count mismatch: expected {expected}, got {got}"
            ),
            Self::VecChecksumMismatch { expected, got } => write!(
                f,
                "HNSW sidecar stale or mismatched vec checksum: expected {expected:#018x}, got {got:#018x}"
            ),
            Self::InvalidGraph(msg) => write!(f, "HNSW sidecar invalid graph structure: {msg}"),
            Self::LengthMismatch { expected, got } => write!(
                f,
                "HNSW sidecar byte length mismatch: expected {expected}, got {got}"
            ),
            Self::PayloadChecksumMismatch => {
                write!(f, "HNSW sidecar payload FNV-1a checksum mismatch")
            }
        }
    }
}

impl std::error::Error for HnswSidecarError {}

fn metric_to_byte(m: Metric) -> u8 {
    match m {
        Metric::L2Squared => 0,
        Metric::Cosine => 1,
    }
}

fn byte_to_metric(b: u8) -> Result<Metric, HnswSidecarError> {
    match b {
        0 => Ok(Metric::L2Squared),
        1 => Ok(Metric::Cosine),
        other => Err(HnswSidecarError::UnsupportedMetric(other)),
    }
}

impl HnswIndex {
    /// Serialize this HNSW graph into the 128-byte-aligned `RULH1` sidecar format,
    /// bound fail-closed to `vec_checksum`.
    pub fn write_sidecar<W: Write>(&self, w: &mut W, vec_checksum: u64) -> std::io::Result<()> {
        let n = self.len();
        let dim = self.dim();
        let m = self.m();
        let l0_stride = self.l0_stride();
        let l0_links = self.l0_links();
        let l0_len = self.l0_len();
        let levels = self.levels();
        let inv_norms = self.inv_norms();
        let upper_slot = self.upper_slot();
        let upper_nodes = self.upper_nodes();

        // Pack upper layers in strictly ascending node_id order for deterministic output.
        let mut upper_blob = Vec::new();
        let mut upper_count = 0u32;
        for (node_id, &slot) in upper_slot.iter().enumerate() {
            if slot == NO_UPPER {
                continue;
            }
            upper_count += 1;
            let node_layers = &upper_nodes[slot as usize];
            upper_blob.extend_from_slice(&(node_id as u32).to_le_bytes());
            upper_blob.push(node_layers.len() as u8);
            for layer in node_layers {
                upper_blob.extend_from_slice(&(layer.len() as u16).to_le_bytes());
                for &nb in layer {
                    upper_blob.extend_from_slice(&nb.to_le_bytes());
                }
            }
        }

        let mut payload_h = FNV_OFFSET;
        for &v in l0_links {
            payload_h = fnv1a_update(payload_h, &v.to_le_bytes());
        }
        for &v in l0_len {
            payload_h = fnv1a_update(payload_h, &v.to_le_bytes());
        }
        payload_h = fnv1a_update(payload_h, levels);
        for &v in inv_norms {
            payload_h = fnv1a_update(payload_h, &v.to_le_bytes());
        }
        payload_h = fnv1a_update(payload_h, &upper_blob);

        let l0_links_bytes = (l0_links.len() * 4) as u64;
        let l0_len_bytes = (l0_len.len() * 2) as u64;
        let levels_bytes = levels.len() as u64;
        let inv_norms_bytes = (inv_norms.len() * 4) as u64;
        let upper_blob_bytes = upper_blob.len() as u64;

        let (has_entry, entry_u32) = match self.entry() {
            Some(e) => (1u8, e),
            None => (0u8, 0u32),
        };

        let mut hdr = [0u8; RULH_HEADER_LEN];
        hdr[0..8].copy_from_slice(RULH_MAGIC);
        hdr[8] = metric_to_byte(self.metric());
        hdr[9] = has_entry;
        hdr[10..12].copy_from_slice(&(self.top_layer() as u16).to_le_bytes());
        hdr[12..16].copy_from_slice(&(dim as u32).to_le_bytes());
        hdr[16..24].copy_from_slice(&(n as u64).to_le_bytes());
        hdr[24..32].copy_from_slice(&vec_checksum.to_le_bytes());
        hdr[32..36].copy_from_slice(&(m as u32).to_le_bytes());
        hdr[36..40].copy_from_slice(&(l0_stride as u32).to_le_bytes());
        hdr[40..44].copy_from_slice(&entry_u32.to_le_bytes());
        hdr[44..48].copy_from_slice(&upper_count.to_le_bytes());
        hdr[48..56].copy_from_slice(&l0_links_bytes.to_le_bytes());
        hdr[56..64].copy_from_slice(&l0_len_bytes.to_le_bytes());
        hdr[64..72].copy_from_slice(&levels_bytes.to_le_bytes());
        hdr[72..80].copy_from_slice(&inv_norms_bytes.to_le_bytes());
        hdr[80..88].copy_from_slice(&upper_blob_bytes.to_le_bytes());
        // hdr[88..112] remain 0 (reserved).
        hdr[112..120].copy_from_slice(&payload_h.to_le_bytes());
        let hdr_h = fnv1a_update(FNV_OFFSET, &hdr[0..120]);
        hdr[120..128].copy_from_slice(&hdr_h.to_le_bytes());

        w.write_all(&hdr)?;
        let mut buf = Vec::with_capacity(65_536);
        for &v in l0_links {
            buf.extend_from_slice(&v.to_le_bytes());
            if buf.len() >= 65_536 {
                w.write_all(&buf)?;
                buf.clear();
            }
        }
        if !buf.is_empty() {
            w.write_all(&buf)?;
            buf.clear();
        }
        for &v in l0_len {
            buf.extend_from_slice(&v.to_le_bytes());
            if buf.len() >= 65_536 {
                w.write_all(&buf)?;
                buf.clear();
            }
        }
        if !buf.is_empty() {
            w.write_all(&buf)?;
            buf.clear();
        }
        w.write_all(levels)?;
        for &v in inv_norms {
            buf.extend_from_slice(&v.to_le_bytes());
            if buf.len() >= 65_536 {
                w.write_all(&buf)?;
                buf.clear();
            }
        }
        if !buf.is_empty() {
            w.write_all(&buf)?;
            buf.clear();
        }
        w.write_all(&upper_blob)?;
        Ok(())
    }

    /// Explicitly verify both header and payload FNV-1a checksums of raw `RULH1` bytes.
    pub fn verify_sidecar_bytes(bytes: &[u8]) -> Result<(), HnswSidecarError> {
        if bytes.len() < RULH_HEADER_LEN {
            return Err(HnswSidecarError::TruncatedHeader { got: bytes.len() });
        }
        if &bytes[0..8] != RULH_MAGIC {
            return Err(HnswSidecarError::BadMagic);
        }
        let stored_hdr_h = u64::from_le_bytes(bytes[120..128].try_into().unwrap());
        let computed_hdr_h = fnv1a_update(FNV_OFFSET, &bytes[0..120]);
        if stored_hdr_h != computed_hdr_h {
            return Err(HnswSidecarError::HeaderChecksumMismatch);
        }
        let stored_payload_h = u64::from_le_bytes(bytes[112..120].try_into().unwrap());
        let computed_payload_h = fnv1a_update(FNV_OFFSET, &bytes[RULH_HEADER_LEN..]);
        if stored_payload_h != computed_payload_h {
            return Err(HnswSidecarError::PayloadChecksumMismatch);
        }
        Ok(())
    }

    /// Load and fail-closed validate an [`HnswIndex`] from persisted `RULH1` bytes,
    /// bound to `(expected_n, expected_dim, expected_metric, expected_vec_checksum)`.
    pub fn from_sidecar_bytes(
        bytes: &[u8],
        expected_n: usize,
        expected_dim: usize,
        expected_metric: Metric,
        expected_vec_checksum: u64,
        verify_payload_checksum: bool,
    ) -> Result<Self, HnswSidecarError> {
        if bytes.len() < RULH_HEADER_LEN {
            return Err(HnswSidecarError::TruncatedHeader { got: bytes.len() });
        }
        if &bytes[0..8] != RULH_MAGIC {
            return Err(HnswSidecarError::BadMagic);
        }
        let stored_hdr_h = u64::from_le_bytes(bytes[120..128].try_into().unwrap());
        let computed_hdr_h = fnv1a_update(FNV_OFFSET, &bytes[0..120]);
        if stored_hdr_h != computed_hdr_h {
            return Err(HnswSidecarError::HeaderChecksumMismatch);
        }
        if bytes[88..112].iter().any(|&b| b != 0) {
            return Err(HnswSidecarError::BadFlag("reserved header bytes non-zero"));
        }

        let metric = byte_to_metric(bytes[8])?;
        if metric != expected_metric {
            return Err(HnswSidecarError::MetricMismatch {
                expected: expected_metric,
                got: metric,
            });
        }
        let has_entry = match bytes[9] {
            0 => false,
            1 => true,
            _ => return Err(HnswSidecarError::BadFlag("has_entry must be 0 or 1")),
        };
        let top_layer = u16::from_le_bytes(bytes[10..12].try_into().unwrap()) as usize;
        if top_layer > u8::MAX as usize {
            return Err(HnswSidecarError::InvalidGraph("top_layer exceeds u8::MAX"));
        }
        let dim = u32::from_le_bytes(bytes[12..16].try_into().unwrap()) as usize;
        if dim == 0 || dim != expected_dim {
            return Err(HnswSidecarError::DimMismatch {
                expected: expected_dim,
                got: dim,
            });
        }
        let n_u64 = u64::from_le_bytes(bytes[16..24].try_into().unwrap());
        let n = usize::try_from(n_u64).map_err(|_| HnswSidecarError::RowCountMismatch {
            expected: expected_n,
            got: usize::MAX,
        })?;
        if n_u64 > u64::from(u32::MAX) || n != expected_n {
            return Err(HnswSidecarError::RowCountMismatch {
                expected: expected_n,
                got: n,
            });
        }
        let vec_checksum = u64::from_le_bytes(bytes[24..32].try_into().unwrap());
        if vec_checksum != expected_vec_checksum {
            return Err(HnswSidecarError::VecChecksumMismatch {
                expected: expected_vec_checksum,
                got: vec_checksum,
            });
        }
        let m = u32::from_le_bytes(bytes[32..36].try_into().unwrap()) as usize;
        let l0_stride = u32::from_le_bytes(bytes[36..40].try_into().unwrap()) as usize;
        if !(2..=MAX_M).contains(&m) || l0_stride != 2 * m {
            return Err(HnswSidecarError::InvalidGraph(
                "m out of range or l0_stride != 2 * m",
            ));
        }
        let entry_raw = u32::from_le_bytes(bytes[40..44].try_into().unwrap());
        let entry = if has_entry {
            if n == 0 || (entry_raw as usize) >= n {
                return Err(HnswSidecarError::InvalidGraph(
                    "entry out of bounds for row count",
                ));
            }
            Some(entry_raw)
        } else {
            if n > 0 || entry_raw != 0 || top_layer != 0 {
                return Err(HnswSidecarError::InvalidGraph(
                    "missing entry on non-empty graph or non-zero empty metadata",
                ));
            }
            None
        };
        let upper_node_count = u32::from_le_bytes(bytes[44..48].try_into().unwrap()) as usize;
        if upper_node_count > n {
            return Err(HnswSidecarError::InvalidGraph("upper_node_count > n"));
        }

        let exp_l0_links_bytes = n
            .checked_mul(l0_stride)
            .and_then(|v| v.checked_mul(4))
            .ok_or(HnswSidecarError::LengthMismatch {
                expected: usize::MAX,
                got: bytes.len(),
            })?;
        let exp_l0_len_bytes = n.checked_mul(2).ok_or(HnswSidecarError::LengthMismatch {
            expected: usize::MAX,
            got: bytes.len(),
        })?;
        let exp_levels_bytes = n;
        let exp_inv_norms_bytes = match metric {
            Metric::L2Squared => 0usize,
            Metric::Cosine => n.checked_mul(4).ok_or(HnswSidecarError::LengthMismatch {
                expected: usize::MAX,
                got: bytes.len(),
            })?,
        };

        let stored_l0_links = u64::from_le_bytes(bytes[48..56].try_into().unwrap());
        let stored_l0_len = u64::from_le_bytes(bytes[56..64].try_into().unwrap());
        let stored_levels = u64::from_le_bytes(bytes[64..72].try_into().unwrap());
        let stored_inv_norms = u64::from_le_bytes(bytes[72..80].try_into().unwrap());
        let stored_upper_blob = u64::from_le_bytes(bytes[80..88].try_into().unwrap());

        if stored_l0_links != exp_l0_links_bytes as u64
            || stored_l0_len != exp_l0_len_bytes as u64
            || stored_levels != exp_levels_bytes as u64
            || stored_inv_norms != exp_inv_norms_bytes as u64
        {
            return Err(HnswSidecarError::LengthMismatch {
                expected: RULH_HEADER_LEN
                    .saturating_add(exp_l0_links_bytes)
                    .saturating_add(exp_l0_len_bytes)
                    .saturating_add(exp_levels_bytes)
                    .saturating_add(exp_inv_norms_bytes),
                got: bytes.len(),
            });
        }
        let upper_blob_bytes =
            usize::try_from(stored_upper_blob).map_err(|_| HnswSidecarError::LengthMismatch {
                expected: usize::MAX,
                got: bytes.len(),
            })?;
        let expected_total = RULH_HEADER_LEN
            .checked_add(exp_l0_links_bytes)
            .and_then(|v| v.checked_add(exp_l0_len_bytes))
            .and_then(|v| v.checked_add(exp_levels_bytes))
            .and_then(|v| v.checked_add(exp_inv_norms_bytes))
            .and_then(|v| v.checked_add(upper_blob_bytes))
            .ok_or(HnswSidecarError::LengthMismatch {
                expected: usize::MAX,
                got: bytes.len(),
            })?;
        if bytes.len() != expected_total {
            return Err(HnswSidecarError::LengthMismatch {
                expected: expected_total,
                got: bytes.len(),
            });
        }

        if verify_payload_checksum {
            let stored_payload_h = u64::from_le_bytes(bytes[112..120].try_into().unwrap());
            let computed_payload_h = fnv1a_update(FNV_OFFSET, &bytes[RULH_HEADER_LEN..]);
            if stored_payload_h != computed_payload_h {
                return Err(HnswSidecarError::PayloadChecksumMismatch);
            }
        }

        let mut pos = RULH_HEADER_LEN;
        let l0_links_raw = &bytes[pos..pos + exp_l0_links_bytes];
        pos += exp_l0_links_bytes;
        let l0_len_raw = &bytes[pos..pos + exp_l0_len_bytes];
        pos += exp_l0_len_bytes;
        let levels_raw = &bytes[pos..pos + exp_levels_bytes];
        pos += exp_levels_bytes;
        let inv_norms_raw = &bytes[pos..pos + exp_inv_norms_bytes];
        pos += exp_inv_norms_bytes;
        let upper_raw = &bytes[pos..pos + upper_blob_bytes];

        let mut l0_links = Vec::with_capacity(n * l0_stride);
        for &chunk in l0_links_raw.as_chunks::<4>().0 {
            l0_links.push(u32::from_le_bytes(chunk));
        }
        let mut l0_len = Vec::with_capacity(n);
        for (u, &chunk) in l0_len_raw.as_chunks::<2>().0.iter().enumerate() {
            let len = u16::from_le_bytes(chunk);
            if (len as usize) > l0_stride {
                return Err(HnswSidecarError::InvalidGraph("l0_len exceeds l0_stride"));
            }
            let base = u * l0_stride;
            let row_slice = &l0_links[base..base + len as usize];
            for (idx_i, &nb) in row_slice.iter().enumerate() {
                if (nb as usize) >= n {
                    return Err(HnswSidecarError::InvalidGraph(
                        "layer-0 neighbor ID out of bounds",
                    ));
                }
                if nb == u as u32 {
                    return Err(HnswSidecarError::InvalidGraph("layer-0 self-loop"));
                }
                if row_slice[..idx_i].contains(&nb) {
                    return Err(HnswSidecarError::InvalidGraph(
                        "duplicate neighbor in layer-0 adjacency",
                    ));
                }
            }
            l0_len.push(len);
        }

        let levels = levels_raw.to_vec();
        let mut expected_upper = 0usize;
        for &lv in &levels {
            if (lv as usize) > top_layer {
                return Err(HnswSidecarError::InvalidGraph(
                    "node level exceeds top_layer",
                ));
            }
            if lv > 0 {
                expected_upper += 1;
            }
        }
        if expected_upper != upper_node_count {
            return Err(HnswSidecarError::InvalidGraph(
                "upper_node_count disagrees with levels",
            ));
        }

        let mut inv_norms = Vec::with_capacity(exp_inv_norms_bytes / 4);
        for &chunk in inv_norms_raw.as_chunks::<4>().0 {
            let v = f32::from_le_bytes(chunk);
            let valid = v == 0.0 || v == -1.0 || (v.is_finite() && v > 0.0 && v <= 1e18);
            if !valid {
                return Err(HnswSidecarError::InvalidGraph(
                    "invalid or out-of-range inv_norm in sidecar",
                ));
            }
            inv_norms.push(v);
        }

        let mut upper_slot = vec![NO_UPPER; n];
        let mut upper_nodes: Vec<Vec<Vec<u32>>> = Vec::with_capacity(upper_node_count);
        let mut upos = 0usize;
        let mut prev_node: Option<u32> = None;
        for _ in 0..upper_node_count {
            if upos + 5 > upper_raw.len() {
                return Err(HnswSidecarError::InvalidGraph(
                    "truncated upper node header",
                ));
            }
            let node_id = u32::from_le_bytes(upper_raw[upos..upos + 4].try_into().unwrap());
            let num_layers = upper_raw[upos + 4] as usize;
            upos += 5;
            if (node_id as usize) >= n || prev_node.is_some_and(|p| node_id <= p) {
                return Err(HnswSidecarError::InvalidGraph(
                    "upper node_id out of bounds or not strictly ascending",
                ));
            }
            prev_node = Some(node_id);
            if num_layers == 0 || num_layers != levels[node_id as usize] as usize {
                return Err(HnswSidecarError::InvalidGraph(
                    "upper node num_layers disagrees with levels",
                ));
            }
            let mut node_layers = Vec::with_capacity(num_layers);
            for layer_idx in 0..num_layers {
                let layer_num = layer_idx + 1;
                if upos + 2 > upper_raw.len() {
                    return Err(HnswSidecarError::InvalidGraph(
                        "truncated upper layer degree",
                    ));
                }
                let deg =
                    u16::from_le_bytes(upper_raw[upos..upos + 2].try_into().unwrap()) as usize;
                upos += 2;
                if deg > m || upos + deg * 4 > upper_raw.len() {
                    return Err(HnswSidecarError::InvalidGraph(
                        "upper layer degree exceeds m or truncated neighbors",
                    ));
                }
                let mut nbs = Vec::with_capacity(deg);
                for _ in 0..deg {
                    let nb = u32::from_le_bytes(upper_raw[upos..upos + 4].try_into().unwrap());
                    upos += 4;
                    if (nb as usize) >= n {
                        return Err(HnswSidecarError::InvalidGraph(
                            "upper layer neighbor ID out of bounds",
                        ));
                    }
                    if nb == node_id {
                        return Err(HnswSidecarError::InvalidGraph("upper layer self-loop"));
                    }
                    if (levels[nb as usize] as usize) < layer_num {
                        return Err(HnswSidecarError::InvalidGraph(
                            "upper layer neighbor missing from target layer",
                        ));
                    }
                    if nbs.contains(&nb) {
                        return Err(HnswSidecarError::InvalidGraph(
                            "duplicate neighbor in upper layer adjacency",
                        ));
                    }
                    nbs.push(nb);
                }
                node_layers.push(nbs);
            }
            upper_slot[node_id as usize] = upper_nodes.len() as u32;
            upper_nodes.push(node_layers);
        }
        if upos != upper_raw.len() {
            return Err(HnswSidecarError::InvalidGraph(
                "trailing unparsed bytes in upper_blob",
            ));
        }

        if let Some(ep) = entry {
            if (levels[ep as usize] as usize) != top_layer {
                return Err(HnswSidecarError::InvalidGraph(
                    "entry node level disagrees with top_layer",
                ));
            }
        }

        Ok(HnswIndex::from_sidecar_parts(
            n,
            dim,
            metric,
            m,
            l0_stride,
            l0_links,
            l0_len,
            upper_slot,
            upper_nodes,
            levels,
            inv_norms,
            entry,
            top_layer,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hnsw::{HnswParams, HnswSearchScratch, RowFilter};
    use rulite_columns::{gen_embeddings, EMBED_SEED};

    fn to_le_bytes(col: &rulite_columns::VectorColumn) -> Vec<u8> {
        let mut out = Vec::with_capacity(col.as_slice().len() * 4);
        for &v in col.as_slice() {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out
    }

    #[test]
    fn wave_parallel_hnsw_is_bit_identical_across_thread_counts() {
        let col = gen_embeddings(3_000, 32, EMBED_SEED ^ 0x7711);
        for metric in [Metric::L2Squared, Metric::Cosine] {
            let params = HnswParams {
                m: 12,
                ef_construction: 64,
                seed: 0x4E57_5EED,
                metric,
            };
            let h1 = HnswIndex::build_with_threads(&col, params, 1).unwrap();
            let h4 = HnswIndex::build_with_threads(&col, params, 4).unwrap();
            let h8 = HnswIndex::build_with_threads(&col, params, 8).unwrap();
            assert_eq!(h1.layers(), h4.layers(), "1T vs 4T mismatch for {metric:?}");
            assert_eq!(h1.layers(), h8.layers(), "1T vs 8T mismatch for {metric:?}");
            assert_eq!(h1.entry(), h8.entry());
            assert_eq!(h1.top_layer(), h8.top_layer());
        }
    }

    #[test]
    fn rulh1_roundtrip_and_le_bytes_search_are_bit_identical_and_fail_closed() {
        let col = gen_embeddings(2_500, 65, EMBED_SEED ^ 0x9933);
        let raw = to_le_bytes(&col);
        let queries = gen_embeddings(6, 65, EMBED_SEED ^ 0x4422);
        let vec_cs = 0xfeed_face_1234_5678u64;

        for metric in [Metric::L2Squared, Metric::Cosine] {
            let params = HnswParams {
                m: 12,
                ef_construction: 64,
                seed: 0xCAFE_BEEF,
                metric,
            };
            let idx = HnswIndex::build(&col, params).unwrap();
            let mut bytes = Vec::new();
            idx.write_sidecar(&mut bytes, vec_cs).unwrap();

            HnswIndex::verify_sidecar_bytes(&bytes).unwrap();
            let loaded =
                HnswIndex::from_sidecar_bytes(&bytes, col.len(), col.dim(), metric, vec_cs, true)
                    .unwrap();
            assert_eq!(loaded.layers(), idx.layers());

            let mut sc_col = HnswSearchScratch::new(col.len());
            let mut sc_le = HnswSearchScratch::new(col.len());
            for qi in 0..6 {
                let q = queries.row(qi);
                let a = idx
                    .search_filtered_with_scratch(
                        &col,
                        q,
                        10,
                        metric,
                        48,
                        RowFilter::All,
                        &mut sc_col,
                    )
                    .unwrap();
                let b = loaded
                    .search_filtered_le_bytes_with_scratch(
                        col.len(),
                        col.dim(),
                        &raw,
                        q,
                        10,
                        metric,
                        48,
                        RowFilter::All,
                        &mut sc_le,
                    )
                    .unwrap();
                assert_eq!(a.len(), b.len());
                for (x, y) in a.iter().zip(b.iter()) {
                    assert_eq!(x.row, y.row);
                    assert_eq!(x.distance.to_bits(), y.distance.to_bits());
                }
            }

            // Fail-closed corruption checks
            let mut bad_magic = bytes.clone();
            bad_magic[0] = b'X';
            assert!(matches!(
                HnswIndex::from_sidecar_bytes(
                    &bad_magic,
                    col.len(),
                    col.dim(),
                    metric,
                    vec_cs,
                    false
                ),
                Err(HnswSidecarError::BadMagic)
            ));

            let mut bad_hdr = bytes.clone();
            bad_hdr[35] ^= 0x01;
            assert!(matches!(
                HnswIndex::from_sidecar_bytes(
                    &bad_hdr,
                    col.len(),
                    col.dim(),
                    metric,
                    vec_cs,
                    false
                ),
                Err(HnswSidecarError::HeaderChecksumMismatch)
            ));

            assert!(matches!(
                HnswIndex::from_sidecar_bytes(
                    &bytes,
                    col.len(),
                    col.dim(),
                    metric,
                    vec_cs ^ 1,
                    false
                ),
                Err(HnswSidecarError::VecChecksumMismatch { .. })
            ));

            let mut bad_payload = bytes.clone();
            bad_payload[RULH_HEADER_LEN + 8] ^= 0x80;
            assert!(matches!(
                HnswIndex::verify_sidecar_bytes(&bad_payload),
                Err(HnswSidecarError::PayloadChecksumMismatch)
            ));
            assert!(matches!(
                HnswIndex::from_sidecar_bytes(
                    &bad_payload,
                    col.len(),
                    col.dim(),
                    metric,
                    vec_cs,
                    true
                ),
                Err(HnswSidecarError::PayloadChecksumMismatch)
            ));
        }

        // Edge case: exact PARALLEL_MIN_N boundary (n=2048, m=2) 1T == 4T determinism
        let edge_col = gen_embeddings(2_048, 16, EMBED_SEED ^ 0x2048);
        let p_edge = HnswParams {
            m: 2,
            ef_construction: 32,
            seed: 0x1357,
            metric: Metric::L2Squared,
        };
        let e1 = HnswIndex::build_with_threads(&edge_col, p_edge, 1).unwrap();
        let e4 = HnswIndex::build_with_threads(&edge_col, p_edge, 4).unwrap();
        assert_eq!(e1.layers(), e4.layers());

        // Crafted structural corruption checks:
        let tiny_col = gen_embeddings(32, 16, EMBED_SEED ^ 0x32);
        let tiny_idx = HnswIndex::build(
            &tiny_col,
            HnswParams {
                m: 4,
                ef_construction: 16,
                seed: 7,
                metric: Metric::Cosine,
            },
        )
        .unwrap();
        let mut crafted = Vec::new();
        tiny_idx.write_sidecar(&mut crafted, vec_cs).unwrap();

        // 1. Layer-0 self-loop on node 0
        let mut self_loop = crafted.clone();
        self_loop[RULH_HEADER_LEN..RULH_HEADER_LEN + 4].copy_from_slice(&0u32.to_le_bytes());
        assert!(matches!(
            HnswIndex::from_sidecar_bytes(&self_loop, 32, 16, Metric::Cosine, vec_cs, false),
            Err(HnswSidecarError::InvalidGraph("layer-0 self-loop"))
        ));

        // 2. Duplicate neighbor on layer-0 node 0
        let mut dup_nb = crafted.clone();
        let first_nb = u32::from_le_bytes(
            dup_nb[RULH_HEADER_LEN..RULH_HEADER_LEN + 4]
                .try_into()
                .unwrap(),
        );
        dup_nb[RULH_HEADER_LEN + 4..RULH_HEADER_LEN + 8].copy_from_slice(&first_nb.to_le_bytes());
        assert!(matches!(
            HnswIndex::from_sidecar_bytes(&dup_nb, 32, 16, Metric::Cosine, vec_cs, false),
            Err(HnswSidecarError::InvalidGraph(
                "duplicate neighbor in layer-0 adjacency"
            ))
        ));

        // 3. top_layer > u8::MAX in header (recomputed header checksum)
        let mut bad_top = crafted.clone();
        bad_top[10..12].copy_from_slice(&300u16.to_le_bytes());
        let h = fnv1a_update(FNV_OFFSET, &bad_top[0..120]);
        bad_top[120..128].copy_from_slice(&h.to_le_bytes());
        assert!(matches!(
            HnswIndex::from_sidecar_bytes(&bad_top, 32, 16, Metric::Cosine, vec_cs, false),
            Err(HnswSidecarError::InvalidGraph("top_layer exceeds u8::MAX"))
        ));

        // 4. Out-of-range inv_norm (f32::MAX) in Cosine sidecar
        let inv_off = RULH_HEADER_LEN + 32 * 8 * 4 + 32 * 2 + 32;
        let mut bad_inv = crafted.clone();
        bad_inv[inv_off..inv_off + 4].copy_from_slice(&f32::MAX.to_le_bytes());
        assert!(matches!(
            HnswIndex::from_sidecar_bytes(&bad_inv, 32, 16, Metric::Cosine, vec_cs, false),
            Err(HnswSidecarError::InvalidGraph(
                "invalid or out-of-range inv_norm in sidecar"
            ))
        ));
    }
}
