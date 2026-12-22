//! Zero-copy persisted quantized ANN sidecar codec (`RULQ1`, issues #102 Slice 4,
//! #111, #357) and zero-allocation single-thread hot-path search (`QuantScratch`).
//!
//! ## `RULQ1` Binary Layout (128-byte cacheline-aligned header, all little-endian)
//! ```text
//! Offset  Size  Field
//!   0       8   magic: b"RULQ1\0\0\0"
//!   8       1   codec: 4 = Sq4, 8 = Sq8
//!   9       1   metric: 0 = L2Squared, 1 = Cosine
//!  10       1   has_zero_norm: 0 | 1
//!  11       1   regime: 0 = Clustered, 1 = ModeratelyStructured, 2 = UniformHighDim
//!  12       4   dim: u32 LE
//!  16       8   n: u64 LE
//!  24       8   vec_checksum: u64 LE (binds fail-closed to exact committed .vec FNV-1a)
//!  32       8   lo: f64 LE (must be finite)
//!  40       8   inv_span: f64 LE (must be finite && > 0.0)
//!  48       8   zero_norm_qdist: u64 LE
//!  56       8   shape.cluster_contrast: f64 LE (must be finite)
//!  64       8   shape.contrast_p25: f64 LE (must be finite)
//!  72       8   shape.est_lid: f64 LE (must be finite)
//!  80       8   shape.outlier_ratio: f64 LE (must be finite)
//!  88       4   shape.sample_rows: u32 LE
//!  92       4   shape.probe_queries: u32 LE
//!  96       8   codes_bytes: u64 LE (n * dim for Sq8; n * ceil(dim / 2) for Sq4)
//! 104       8   zbits_bytes: u64 LE (0 for L2; ceil(n / 64) * 8 for Cosine)
//! 112       8   payload_checksum: u64 LE (FNV-1a over codes || zbits; verified on demand)
//! 120       8   header_checksum: u64 LE (FNV-1a over header[0..120]; ALWAYS verified on open)
//!
//! Payload:
//! 128 .. 128 + codes_bytes            : codes (&[u8], 128-byte aligned for SIMD)
//! 128 + codes_bytes .. end            : zero_norm_bits (u64 LE words)
//! ```
//!
//! Zero `unsafe` in this module: `MappedSq8<B>` and `MappedSq4<B>` slice
//! `&backing.as_ref()[128..128 + codes_bytes]` directly, keeping `codes` in clean
//! reclaimable OS page cache (~0 MiB dirty heap) while executing the exact same
//! SIMD kernels as in-RAM [`Sq8Index`] / [`Sq4Index`].

use std::collections::BinaryHeap;
use std::fmt;
use std::io::Write;

use rulite_columns::{VectorColumn, VectorError};

use crate::hnsw::RowFilter;
use crate::planner::{DataRegime, DataShapeProfile};
use crate::quant::{
    bq1_row_dist, encode_bq1_query_into, materialize_rows, push_qcand, quant_level,
    rerank_exact_f64, rerank_exact_f64_le_bytes, scan_bq1_candidates_slice,
    scan_sq4_candidates_slice, scan_sq8_candidates_slice, sq4_l2_u8, sq4_row_dist, sq8_l2_u8,
    sq8_row_dist, validate_raw_le_bytes, Bq1Index, ExactCand, QCand, QuantCodec, Sq4Index,
    Sq8Index,
};
use crate::vector::{
    distance, distance_le_bytes, nearest_k, nearest_k_le_bytes, Metric, NearestK, Neighbor,
};

/// 8-byte magic prefix for persisted quantized ANN sidecars.
pub const RULQ_MAGIC: &[u8; 8] = b"RULQ1\0\0\0";
/// Fixed 128-byte cacheline-aligned header length.
pub const RULQ_HEADER_LEN: usize = 128;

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

/// Fail-closed validation error when opening or verifying a persisted `RULQ1` sidecar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QuantSidecarError {
    TruncatedHeader {
        got: usize,
    },
    BadMagic,
    HeaderChecksumMismatch,
    UnsupportedCodec(u8),
    CodecMismatch {
        expected: QuantCodec,
        got: QuantCodec,
    },
    UnsupportedMetric(u8),
    MetricMismatch {
        expected: Metric,
        got: Metric,
    },
    UnsupportedRegime(u8),
    BadFlag(&'static str),
    DimMismatch {
        expected: usize,
        got: usize,
    },
    RowCountMismatch {
        expected: usize,
        got: usize,
    },
    VecChecksumMismatch {
        expected: u64,
        got: u64,
    },
    InvalidBounds,
    InvalidShape,
    LengthMismatch {
        expected: usize,
        got: usize,
    },
    PayloadChecksumMismatch,
}

impl fmt::Display for QuantSidecarError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TruncatedHeader { got } => write!(
                f,
                "quantized sidecar truncated header: got {got} bytes, need {RULQ_HEADER_LEN}"
            ),
            Self::BadMagic => write!(f, "quantized sidecar invalid magic (expected RULQ1)"),
            Self::HeaderChecksumMismatch => write!(f, "quantized sidecar header checksum mismatch"),
            Self::UnsupportedCodec(c) => write!(f, "quantized sidecar unsupported codec byte {c}"),
            Self::CodecMismatch { expected, got } => write!(
                f,
                "quantized sidecar codec mismatch: expected {expected:?}, got {got:?}"
            ),
            Self::UnsupportedMetric(m) => write!(f, "quantized sidecar unsupported metric byte {m}"),
            Self::MetricMismatch { expected, got } => write!(
                f,
                "quantized sidecar metric mismatch: expected {expected:?}, got {got:?}"
            ),
            Self::UnsupportedRegime(r) => write!(f, "quantized sidecar unsupported regime byte {r}"),
            Self::BadFlag(msg) => write!(f, "quantized sidecar invalid flag: {msg}"),
            Self::DimMismatch { expected, got } => write!(
                f,
                "quantized sidecar dim mismatch: expected {expected}, got {got}"
            ),
            Self::RowCountMismatch { expected, got } => write!(
                f,
                "quantized sidecar row count mismatch: expected {expected}, got {got}"
            ),
            Self::VecChecksumMismatch { expected, got } => write!(
                f,
                "quantized sidecar stale or mismatched vec checksum: expected {expected:#018x}, got {got:#018x}"
            ),
            Self::InvalidBounds => write!(f, "quantized sidecar non-finite or non-positive bounds"),
            Self::InvalidShape => write!(f, "quantized sidecar non-finite DataShapeProfile field"),
            Self::LengthMismatch { expected, got } => write!(
                f,
                "quantized sidecar byte length mismatch: expected {expected}, got {got}"
            ),
            Self::PayloadChecksumMismatch => {
                write!(f, "quantized sidecar payload FNV-1a checksum mismatch")
            }
        }
    }
}

impl std::error::Error for QuantSidecarError {}

fn metric_to_byte(m: Metric) -> u8 {
    match m {
        Metric::L2Squared => 0,
        Metric::Cosine => 1,
    }
}

fn byte_to_metric(b: u8) -> Result<Metric, QuantSidecarError> {
    match b {
        0 => Ok(Metric::L2Squared),
        1 => Ok(Metric::Cosine),
        other => Err(QuantSidecarError::UnsupportedMetric(other)),
    }
}

fn regime_to_byte(r: DataRegime) -> u8 {
    match r {
        DataRegime::Clustered => 0,
        DataRegime::ModeratelyStructured => 1,
        DataRegime::UniformHighDim => 2,
    }
}

fn byte_to_regime(b: u8) -> Result<DataRegime, QuantSidecarError> {
    match b {
        0 => Ok(DataRegime::Clustered),
        1 => Ok(DataRegime::ModeratelyStructured),
        2 => Ok(DataRegime::UniformHighDim),
        other => Err(QuantSidecarError::UnsupportedRegime(other)),
    }
}

#[allow(clippy::too_many_arguments)]
fn write_rulq_stream<W: Write>(
    w: &mut W,
    codec: QuantCodec,
    n: usize,
    dim: usize,
    metric: Metric,
    lo: f64,
    inv_span: f64,
    has_zero_norm: bool,
    zero_norm_qdist: u64,
    codes: &[u8],
    zero_norm_bits: &[u64],
    vec_checksum: u64,
    shape: DataShapeProfile,
) -> std::io::Result<()> {
    let mut payload_h = fnv1a_update(FNV_OFFSET, codes);
    for &word in zero_norm_bits {
        payload_h = fnv1a_update(payload_h, &word.to_le_bytes());
    }
    let codes_bytes = codes.len() as u64;
    let zbits_bytes = (zero_norm_bits.len() * 8) as u64;

    let mut hdr = [0u8; RULQ_HEADER_LEN];
    hdr[0..8].copy_from_slice(RULQ_MAGIC);
    hdr[8] = match codec {
        QuantCodec::Bq1 => 1,
        QuantCodec::Sq4 => 4,
        QuantCodec::Sq8 => 8,
    };
    hdr[9] = metric_to_byte(metric);
    hdr[10] = u8::from(has_zero_norm);
    hdr[11] = regime_to_byte(shape.regime);
    hdr[12..16].copy_from_slice(&(dim as u32).to_le_bytes());
    hdr[16..24].copy_from_slice(&(n as u64).to_le_bytes());
    hdr[24..32].copy_from_slice(&vec_checksum.to_le_bytes());
    hdr[32..40].copy_from_slice(&lo.to_le_bytes());
    hdr[40..48].copy_from_slice(&inv_span.to_le_bytes());
    hdr[48..56].copy_from_slice(&zero_norm_qdist.to_le_bytes());
    hdr[56..64].copy_from_slice(&shape.cluster_contrast.to_le_bytes());
    hdr[64..72].copy_from_slice(&shape.contrast_p25.to_le_bytes());
    hdr[72..80].copy_from_slice(&shape.est_lid.to_le_bytes());
    hdr[80..88].copy_from_slice(&shape.outlier_ratio.to_le_bytes());
    hdr[88..92].copy_from_slice(&(shape.sample_rows as u32).to_le_bytes());
    hdr[92..96].copy_from_slice(&(shape.probe_queries as u32).to_le_bytes());
    hdr[96..104].copy_from_slice(&codes_bytes.to_le_bytes());
    hdr[104..112].copy_from_slice(&zbits_bytes.to_le_bytes());
    hdr[112..120].copy_from_slice(&payload_h.to_le_bytes());
    let hdr_h = fnv1a_update(FNV_OFFSET, &hdr[0..120]);
    hdr[120..128].copy_from_slice(&hdr_h.to_le_bytes());

    w.write_all(&hdr)?;
    w.write_all(codes)?;
    for &word in zero_norm_bits {
        w.write_all(&word.to_le_bytes())?;
    }
    Ok(())
}

struct ParsedRulqHeader {
    n: usize,
    dim: usize,
    metric: Metric,
    lo: f64,
    inv_span: f64,
    has_zero_norm: bool,
    zero_norm_qdist: u64,
    shape: DataShapeProfile,
    codes_bytes: usize,
    zbits_bytes: usize,
    payload_checksum: u64,
}

fn parse_rulq_header(
    bytes: &[u8],
    expected_codec: QuantCodec,
    expected_n: usize,
    expected_dim: usize,
    expected_metric: Metric,
    expected_vec_checksum: u64,
) -> Result<ParsedRulqHeader, QuantSidecarError> {
    if bytes.len() < RULQ_HEADER_LEN {
        return Err(QuantSidecarError::TruncatedHeader { got: bytes.len() });
    }
    if &bytes[0..8] != RULQ_MAGIC {
        return Err(QuantSidecarError::BadMagic);
    }
    let stored_hdr_h = u64::from_le_bytes(bytes[120..128].try_into().unwrap());
    let computed_hdr_h = fnv1a_update(FNV_OFFSET, &bytes[0..120]);
    if stored_hdr_h != computed_hdr_h {
        return Err(QuantSidecarError::HeaderChecksumMismatch);
    }

    let codec = match bytes[8] {
        1 => QuantCodec::Bq1,
        4 => QuantCodec::Sq4,
        8 => QuantCodec::Sq8,
        other => return Err(QuantSidecarError::UnsupportedCodec(other)),
    };
    if codec != expected_codec {
        return Err(QuantSidecarError::CodecMismatch {
            expected: expected_codec,
            got: codec,
        });
    }
    let metric = byte_to_metric(bytes[9])?;
    if metric != expected_metric {
        return Err(QuantSidecarError::MetricMismatch {
            expected: expected_metric,
            got: metric,
        });
    }
    let has_zero_norm = match bytes[10] {
        0 => false,
        1 => true,
        _ => return Err(QuantSidecarError::BadFlag("has_zero_norm must be 0 or 1")),
    };
    let regime = byte_to_regime(bytes[11])?;
    let dim = u32::from_le_bytes(bytes[12..16].try_into().unwrap()) as usize;
    if dim == 0 || dim != expected_dim {
        return Err(QuantSidecarError::DimMismatch {
            expected: expected_dim,
            got: dim,
        });
    }
    let n_u64 = u64::from_le_bytes(bytes[16..24].try_into().unwrap());
    let n = usize::try_from(n_u64).map_err(|_| QuantSidecarError::RowCountMismatch {
        expected: expected_n,
        got: usize::MAX,
    })?;
    if n_u64 > u64::from(u32::MAX) || n != expected_n {
        return Err(QuantSidecarError::RowCountMismatch {
            expected: expected_n,
            got: n,
        });
    }
    let vec_checksum = u64::from_le_bytes(bytes[24..32].try_into().unwrap());
    if vec_checksum != expected_vec_checksum {
        return Err(QuantSidecarError::VecChecksumMismatch {
            expected: expected_vec_checksum,
            got: vec_checksum,
        });
    }
    let lo = f64::from_le_bytes(bytes[32..40].try_into().unwrap());
    let inv_span = f64::from_le_bytes(bytes[40..48].try_into().unwrap());
    if !lo.is_finite() || !inv_span.is_finite() || inv_span <= 0.0 {
        return Err(QuantSidecarError::InvalidBounds);
    }
    let zero_norm_qdist = u64::from_le_bytes(bytes[48..56].try_into().unwrap());

    let cluster_contrast = f64::from_le_bytes(bytes[56..64].try_into().unwrap());
    let contrast_p25 = f64::from_le_bytes(bytes[64..72].try_into().unwrap());
    let est_lid = f64::from_le_bytes(bytes[72..80].try_into().unwrap());
    let outlier_ratio = f64::from_le_bytes(bytes[80..88].try_into().unwrap());
    if !cluster_contrast.is_finite()
        || !contrast_p25.is_finite()
        || !est_lid.is_finite()
        || !outlier_ratio.is_finite()
        || cluster_contrast < 0.0
        || contrast_p25 < 0.0
        || est_lid < 0.0
        || outlier_ratio < 0.0
    {
        return Err(QuantSidecarError::InvalidShape);
    }
    let sample_rows = u32::from_le_bytes(bytes[88..92].try_into().unwrap()) as usize;
    let probe_queries = u32::from_le_bytes(bytes[92..96].try_into().unwrap()) as usize;
    let shape = DataShapeProfile {
        sample_rows,
        probe_queries,
        cluster_contrast,
        contrast_p25,
        est_lid,
        outlier_ratio,
        regime,
    };

    let row_bytes = match codec {
        QuantCodec::Bq1 => dim.div_ceil(64).saturating_mul(8),
        QuantCodec::Sq4 => dim.div_ceil(2),
        QuantCodec::Sq8 => dim,
    };
    let expected_means_bytes = match codec {
        QuantCodec::Bq1 => dim
            .checked_mul(4)
            .ok_or(QuantSidecarError::LengthMismatch {
                expected: usize::MAX,
                got: bytes.len(),
            })?,
        QuantCodec::Sq4 | QuantCodec::Sq8 => 0usize,
    };
    let expected_codes_bytes =
        n.checked_mul(row_bytes)
            .ok_or(QuantSidecarError::LengthMismatch {
                expected: usize::MAX,
                got: bytes.len(),
            })?;
    let expected_zbits_bytes = match metric {
        Metric::L2Squared => 0usize,
        Metric::Cosine => {
            n.div_ceil(64)
                .checked_mul(8)
                .ok_or(QuantSidecarError::LengthMismatch {
                    expected: usize::MAX,
                    got: bytes.len(),
                })?
        }
    };
    let stored_codes_bytes = u64::from_le_bytes(bytes[96..104].try_into().unwrap());
    let stored_zbits_bytes = u64::from_le_bytes(bytes[104..112].try_into().unwrap());
    if stored_codes_bytes != expected_codes_bytes as u64
        || stored_zbits_bytes != expected_zbits_bytes as u64
    {
        let exp_total = RULQ_HEADER_LEN
            .saturating_add(expected_codes_bytes)
            .saturating_add(expected_zbits_bytes)
            .saturating_add(expected_means_bytes);
        return Err(QuantSidecarError::LengthMismatch {
            expected: exp_total,
            got: bytes.len(),
        });
    }
    if metric == Metric::L2Squared && has_zero_norm {
        return Err(QuantSidecarError::BadFlag(
            "L2Squared cannot set has_zero_norm",
        ));
    }
    let expected_total = RULQ_HEADER_LEN
        .checked_add(expected_codes_bytes)
        .and_then(|v| v.checked_add(expected_zbits_bytes))
        .and_then(|v| v.checked_add(expected_means_bytes))
        .ok_or(QuantSidecarError::LengthMismatch {
            expected: usize::MAX,
            got: bytes.len(),
        })?;
    if bytes.len() != expected_total {
        return Err(QuantSidecarError::LengthMismatch {
            expected: expected_total,
            got: bytes.len(),
        });
    }
    let payload_checksum = u64::from_le_bytes(bytes[112..120].try_into().unwrap());
    Ok(ParsedRulqHeader {
        n,
        dim,
        metric,
        lo,
        inv_span,
        has_zero_norm,
        zero_norm_qdist,
        shape,
        codes_bytes: expected_codes_bytes,
        zbits_bytes: expected_zbits_bytes,
        payload_checksum,
    })
}

fn read_and_validate_zbits(
    tail: &[u8],
    n: usize,
    has_zero_norm: bool,
) -> Result<Vec<u64>, QuantSidecarError> {
    if tail.is_empty() {
        if has_zero_norm {
            return Err(QuantSidecarError::BadFlag(
                "has_zero_norm set with empty zero_norm_bits",
            ));
        }
        return Ok(Vec::new());
    }
    let mut out = Vec::with_capacity(tail.len() / 8);
    let mut any_set = false;
    for &chunk in tail.as_chunks::<8>().0 {
        let w = u64::from_le_bytes(chunk);
        any_set |= w != 0;
        out.push(w);
    }
    // Padding bits >= n in the final word must be zero.
    let rem = n & 63;
    if rem != 0 {
        if let Some(&last) = out.last() {
            let pad_mask = !((1u64 << rem) - 1);
            if (last & pad_mask) != 0 {
                return Err(QuantSidecarError::BadFlag(
                    "non-zero padding bit in zero_norm_bits",
                ));
            }
        }
    }
    if any_set != has_zero_norm {
        return Err(QuantSidecarError::BadFlag(
            "has_zero_norm flag disagrees with zero_norm_bits",
        ));
    }
    Ok(out)
}

/// Fail-closed row-bounds check (zero allocations) used even when `k == 0` or `n == 0`
/// so out-of-bounds row IDs are never silently accepted.
#[inline]
fn validate_hot_row_bounds(rows: &[u32], n: usize) -> Result<(), VectorError> {
    for &r in rows {
        if (r as usize) >= n {
            return Err(VectorError::DimMismatch {
                expected: n,
                got: r as usize,
            });
        }
    }
    Ok(())
}

/// Bit-exact O(k) zero-alloc response for degenerate zero-norm Cosine queries
/// over a pre-validated, sorted, deduplicated row list.
fn fill_cosine_zero_query_rows_into(rows: &[u32], k: usize, out: &mut Vec<Neighbor>) {
    out.clear();
    for &ru in rows.iter().take(k) {
        out.push(Neighbor {
            row: ru,
            distance: 1.0,
        });
    }
}

/// Validate, filter, and deduplicate caller-supplied `rows` without allocating
/// when `rows` is already strictly ascending & in-bounds (the common case for
/// `run_filter` / `execute_mask`) or when `scratch_rows` has sufficient capacity.
/// Fails closed with `VectorError::DimMismatch` if any row index is `>= n`
/// (matching `quant::materialize_rows`).
fn prepare_hot_rows<'a>(
    rows: &'a [u32],
    n: usize,
    filter: RowFilter<'_>,
    scratch_rows: &'a mut Vec<u32>,
) -> Result<&'a [u32], VectorError> {
    if rows.is_empty() {
        return Ok(&[]);
    }
    if matches!(filter, RowFilter::All) {
        let mut strictly_sorted = true;
        let mut prev: Option<u32> = None;
        for &r in rows {
            if (r as usize) >= n {
                return Err(VectorError::DimMismatch {
                    expected: n,
                    got: r as usize,
                });
            }
            if prev.is_some_and(|p| r <= p) {
                strictly_sorted = false;
            }
            prev = Some(r);
        }
        if strictly_sorted {
            return Ok(rows);
        }
    }
    scratch_rows.clear();
    for &r in rows {
        if (r as usize) >= n {
            return Err(VectorError::DimMismatch {
                expected: n,
                got: r as usize,
            });
        }
        if filter.allows(r) {
            scratch_rows.push(r);
        }
    }
    scratch_rows.sort_unstable();
    scratch_rows.dedup();
    Ok(scratch_rows.as_slice())
}

/// Zero-alloc exact `f64` search directly over a validated, deduplicated row subset
/// (adaptive exact crossover when `active_rows.len() <= rerank_k`).
#[allow(clippy::too_many_arguments)]
fn exact_f64_le_bytes_rows_into(
    raw_bytes: &[u8],
    dim: usize,
    query: &[f32],
    metric: Metric,
    k: usize,
    rows: &[u32],
    exact: &mut Vec<ExactCand>,
    out: &mut Vec<Neighbor>,
) {
    let row_stride = dim * 4;
    exact.clear();
    for &row in rows {
        let off = (row as usize) * row_stride;
        let d = distance_le_bytes(metric, &raw_bytes[off..off + row_stride], query);
        exact.push(ExactCand { dist: d, row });
    }
    exact.sort_unstable();
    out.clear();
    for c in exact.iter().take(k) {
        out.push(Neighbor {
            row: c.row,
            distance: c.dist,
        });
    }
}

/// Zero-alloc exact `f64` search over an in-RAM [`VectorColumn`] row subset.
fn exact_f64_col_rows_into(
    col: &VectorColumn,
    query: &[f32],
    metric: Metric,
    k: usize,
    rows: &[u32],
    exact: &mut Vec<ExactCand>,
    out: &mut Vec<Neighbor>,
) {
    exact.clear();
    for &row in rows {
        let d = distance(metric, col.row(row as usize), query);
        exact.push(ExactCand { dist: d, row });
    }
    exact.sort_unstable();
    out.clear();
    for c in exact.iter().take(k) {
        out.push(Neighbor {
            row: c.row,
            distance: c.dist,
        });
    }
}

/// Bit-exact O(k) zero-alloc response for degenerate zero-norm Cosine queries
/// (Cosine distance from the zero vector is identically `1.0` for every row,
/// so the normative `(distance, row)` order is simply the first `k` allowed rows).
fn fill_cosine_zero_query_into(n: usize, k: usize, filter: RowFilter<'_>, out: &mut Vec<Neighbor>) {
    out.clear();
    for r in 0..n {
        if out.len() >= k {
            break;
        }
        let ru = r as u32;
        if filter.allows(ru) {
            out.push(Neighbor {
                row: ru,
                distance: 1.0,
            });
        }
    }
}

impl Sq4Index {
    /// Serialize this SQ4 index + its `DataShapeProfile` into the 128-byte-aligned
    /// `RULQ1` sidecar format, bound fail-closed to `vec_checksum`.
    pub fn write_sidecar<W: Write>(
        &self,
        w: &mut W,
        vec_checksum: u64,
        shape: DataShapeProfile,
    ) -> std::io::Result<()> {
        write_rulq_stream(
            w,
            QuantCodec::Sq4,
            self.len(),
            self.dim(),
            self.metric(),
            self.lo(),
            self.inv_span(),
            self.has_zero_norm(),
            self.zero_norm_qdist(),
            self.codes(),
            self.zero_norm_bits(),
            vec_checksum,
            shape,
        )
    }

    /// Zero-allocation, deterministic single-thread hot-path search over an in-RAM
    /// [`VectorColumn`] (issue #357: low-jitter trading / sliding-window regime search).
    ///
    /// When `scratch` is pre-sized via [`QuantScratch::with_capacity(dim, rerank_k.max(k))`]
    /// and `out` has capacity `>= k`, queries execute with **0 heap allocations**
    /// and **0 thread spawns**, producing bit-exact `f64` distances (including
    /// O(k) handling for zero-norm Cosine queries).
    #[allow(clippy::too_many_arguments)]
    pub fn search_hot_with_scratch(
        &self,
        col: &VectorColumn,
        query: &[f32],
        k: usize,
        metric: Metric,
        rerank_k: usize,
        filter: RowFilter<'_>,
        scratch: &mut QuantScratch,
        out: &mut Vec<Neighbor>,
    ) -> Result<(), VectorError> {
        validate_hot_col(self.len(), self.dim(), self.metric(), col, query, metric)?;
        out.clear();
        if k == 0 || self.is_empty() {
            return Ok(());
        }
        if !encode_sq4_query_into(
            self.metric(),
            self.dim(),
            self.half(),
            self.lo(),
            self.inv_span(),
            query,
            &mut scratch.q_lo,
            &mut scratch.q_hi,
        ) {
            fill_cosine_zero_query_into(self.len(), k, filter, out);
            return Ok(());
        }
        let r_k = rerank_k.max(k).min(self.len());
        scan_sq4_hot_into(
            self.len(),
            self.half(),
            self.metric() == Metric::Cosine && self.has_zero_norm(),
            self.zero_norm_qdist(),
            self.codes(),
            self.zero_norm_bits(),
            &scratch.q_lo,
            &scratch.q_hi,
            r_k,
            filter,
            &mut scratch.heap,
            &mut scratch.cands,
        );
        rerank_exact_f64_into(
            col,
            query,
            self.metric(),
            k,
            &mut scratch.cands,
            &mut scratch.exact,
            out,
        );
        Ok(())
    }

    /// Zero-allocation, deterministic single-thread hot-path search over raw
    /// little-endian `f32` bytes (e.g. mmap'd `.vec`).
    #[allow(clippy::too_many_arguments)]
    pub fn search_hot_with_scratch_le_bytes(
        &self,
        n: usize,
        dim: usize,
        raw_bytes: &[u8],
        query: &[f32],
        k: usize,
        metric: Metric,
        rerank_k: usize,
        filter: RowFilter<'_>,
        scratch: &mut QuantScratch,
        out: &mut Vec<Neighbor>,
    ) -> Result<(), VectorError> {
        validate_hot_le_bytes(
            self.len(),
            self.dim(),
            self.metric(),
            n,
            dim,
            raw_bytes,
            query,
            metric,
        )?;
        out.clear();
        if k == 0 || self.is_empty() {
            return Ok(());
        }
        if !encode_sq4_query_into(
            self.metric(),
            self.dim(),
            self.half(),
            self.lo(),
            self.inv_span(),
            query,
            &mut scratch.q_lo,
            &mut scratch.q_hi,
        ) {
            fill_cosine_zero_query_into(self.len(), k, filter, out);
            return Ok(());
        }
        let r_k = rerank_k.max(k).min(self.len());
        scan_sq4_hot_into(
            self.len(),
            self.half(),
            self.metric() == Metric::Cosine && self.has_zero_norm(),
            self.zero_norm_qdist(),
            self.codes(),
            self.zero_norm_bits(),
            &scratch.q_lo,
            &scratch.q_hi,
            r_k,
            filter,
            &mut scratch.heap,
            &mut scratch.cands,
        );
        rerank_exact_f64_le_bytes_into(
            raw_bytes,
            self.dim(),
            query,
            self.metric(),
            k,
            &mut scratch.cands,
            &mut scratch.exact,
            out,
        );
        Ok(())
    }

    /// Zero-allocation pre-filtered hot-path search over raw LE `f32` bytes.
    /// Automatically switches to direct exact `f64` when `active_rows.len() <= rerank_k`.
    #[allow(clippy::too_many_arguments)]
    pub fn search_hot_filtered_with_scratch_le_bytes(
        &self,
        n: usize,
        dim: usize,
        raw_bytes: &[u8],
        query: &[f32],
        k: usize,
        metric: Metric,
        rerank_k: usize,
        rows: &[u32],
        filter: RowFilter<'_>,
        scratch: &mut QuantScratch,
        out: &mut Vec<Neighbor>,
    ) -> Result<(), VectorError> {
        validate_hot_le_bytes(
            self.len(),
            self.dim(),
            self.metric(),
            n,
            dim,
            raw_bytes,
            query,
            metric,
        )?;
        validate_hot_row_bounds(rows, self.len())?;
        out.clear();
        if k == 0 || self.is_empty() || rows.is_empty() {
            return Ok(());
        }
        let active_rows = prepare_hot_rows(rows, self.len(), filter, &mut scratch.rows_dedup)?;
        if active_rows.is_empty() {
            return Ok(());
        }
        let r_k = rerank_k.max(k).min(active_rows.len());
        if active_rows.len() <= r_k {
            exact_f64_le_bytes_rows_into(
                raw_bytes,
                self.dim(),
                query,
                self.metric(),
                k,
                active_rows,
                &mut scratch.exact,
                out,
            );
            return Ok(());
        }
        if !encode_sq4_query_into(
            self.metric(),
            self.dim(),
            self.half(),
            self.lo(),
            self.inv_span(),
            query,
            &mut scratch.q_lo,
            &mut scratch.q_hi,
        ) {
            fill_cosine_zero_query_rows_into(active_rows, k, out);
            return Ok(());
        }
        scan_sq4_hot_rows_into(
            self.half(),
            self.metric() == Metric::Cosine && self.has_zero_norm(),
            self.zero_norm_qdist(),
            self.codes(),
            self.zero_norm_bits(),
            &scratch.q_lo,
            &scratch.q_hi,
            r_k,
            active_rows,
            &mut scratch.heap,
            &mut scratch.cands,
        );
        rerank_exact_f64_le_bytes_into(
            raw_bytes,
            self.dim(),
            query,
            self.metric(),
            k,
            &mut scratch.cands,
            &mut scratch.exact,
            out,
        );
        Ok(())
    }
}

impl Sq8Index {
    /// Serialize this SQ8 index + its `DataShapeProfile` into the 128-byte-aligned
    /// `RULQ1` sidecar format, bound fail-closed to `vec_checksum`.
    pub fn write_sidecar<W: Write>(
        &self,
        w: &mut W,
        vec_checksum: u64,
        shape: DataShapeProfile,
    ) -> std::io::Result<()> {
        write_rulq_stream(
            w,
            QuantCodec::Sq8,
            self.len(),
            self.dim(),
            self.metric(),
            self.lo(),
            self.inv_span(),
            self.has_zero_norm(),
            self.zero_norm_qdist(),
            self.codes(),
            self.zero_norm_bits(),
            vec_checksum,
            shape,
        )
    }

    /// Zero-allocation, deterministic single-thread hot-path search over an in-RAM
    /// [`VectorColumn`] (issue #357: low-jitter trading / sliding-window regime search).
    ///
    /// When `scratch` is pre-sized via [`QuantScratch::with_capacity(dim, rerank_k.max(k))`]
    /// and `out` has capacity `>= k`, queries execute with **0 heap allocations**
    /// and **0 thread spawns**, producing bit-exact `f64` distances (including
    /// O(k) handling for zero-norm Cosine queries).
    #[allow(clippy::too_many_arguments)]
    pub fn search_hot_with_scratch(
        &self,
        col: &VectorColumn,
        query: &[f32],
        k: usize,
        metric: Metric,
        rerank_k: usize,
        filter: RowFilter<'_>,
        scratch: &mut QuantScratch,
        out: &mut Vec<Neighbor>,
    ) -> Result<(), VectorError> {
        validate_hot_col(self.len(), self.dim(), self.metric(), col, query, metric)?;
        out.clear();
        if k == 0 || self.is_empty() {
            return Ok(());
        }
        if !encode_sq8_query_into(
            self.metric(),
            self.lo(),
            self.inv_span(),
            query,
            &mut scratch.q_u8,
        ) {
            fill_cosine_zero_query_into(self.len(), k, filter, out);
            return Ok(());
        }
        let r_k = rerank_k.max(k).min(self.len());
        scan_sq8_hot_into(
            self.len(),
            self.dim(),
            self.metric() == Metric::Cosine && self.has_zero_norm(),
            self.zero_norm_qdist(),
            self.codes(),
            self.zero_norm_bits(),
            &scratch.q_u8,
            r_k,
            filter,
            &mut scratch.heap,
            &mut scratch.cands,
        );
        rerank_exact_f64_into(
            col,
            query,
            self.metric(),
            k,
            &mut scratch.cands,
            &mut scratch.exact,
            out,
        );
        Ok(())
    }

    /// Zero-allocation, deterministic single-thread hot-path search over raw
    /// little-endian `f32` bytes (e.g. mmap'd `.vec`).
    #[allow(clippy::too_many_arguments)]
    pub fn search_hot_with_scratch_le_bytes(
        &self,
        n: usize,
        dim: usize,
        raw_bytes: &[u8],
        query: &[f32],
        k: usize,
        metric: Metric,
        rerank_k: usize,
        filter: RowFilter<'_>,
        scratch: &mut QuantScratch,
        out: &mut Vec<Neighbor>,
    ) -> Result<(), VectorError> {
        validate_hot_le_bytes(
            self.len(),
            self.dim(),
            self.metric(),
            n,
            dim,
            raw_bytes,
            query,
            metric,
        )?;
        out.clear();
        if k == 0 || self.is_empty() {
            return Ok(());
        }
        if !encode_sq8_query_into(
            self.metric(),
            self.lo(),
            self.inv_span(),
            query,
            &mut scratch.q_u8,
        ) {
            fill_cosine_zero_query_into(self.len(), k, filter, out);
            return Ok(());
        }
        let r_k = rerank_k.max(k).min(self.len());
        scan_sq8_hot_into(
            self.len(),
            self.dim(),
            self.metric() == Metric::Cosine && self.has_zero_norm(),
            self.zero_norm_qdist(),
            self.codes(),
            self.zero_norm_bits(),
            &scratch.q_u8,
            r_k,
            filter,
            &mut scratch.heap,
            &mut scratch.cands,
        );
        rerank_exact_f64_le_bytes_into(
            raw_bytes,
            self.dim(),
            query,
            self.metric(),
            k,
            &mut scratch.cands,
            &mut scratch.exact,
            out,
        );
        Ok(())
    }

    /// Zero-allocation pre-filtered hot-path search over an in-RAM [`VectorColumn`].
    /// Automatically switches to direct exact `f64` when `active_rows.len() <= rerank_k`.
    #[allow(clippy::too_many_arguments)]
    pub fn search_hot_filtered_with_scratch(
        &self,
        col: &VectorColumn,
        query: &[f32],
        k: usize,
        metric: Metric,
        rerank_k: usize,
        rows: &[u32],
        filter: RowFilter<'_>,
        scratch: &mut QuantScratch,
        out: &mut Vec<Neighbor>,
    ) -> Result<(), VectorError> {
        validate_hot_col(self.len(), self.dim(), self.metric(), col, query, metric)?;
        validate_hot_row_bounds(rows, self.len())?;
        out.clear();
        if k == 0 || self.is_empty() || rows.is_empty() {
            return Ok(());
        }
        let active_rows = prepare_hot_rows(rows, self.len(), filter, &mut scratch.rows_dedup)?;
        if active_rows.is_empty() {
            return Ok(());
        }
        let r_k = rerank_k.max(k).min(active_rows.len());
        if active_rows.len() <= r_k {
            exact_f64_col_rows_into(
                col,
                query,
                self.metric(),
                k,
                active_rows,
                &mut scratch.exact,
                out,
            );
            return Ok(());
        }
        if !encode_sq8_query_into(
            self.metric(),
            self.lo(),
            self.inv_span(),
            query,
            &mut scratch.q_u8,
        ) {
            fill_cosine_zero_query_rows_into(active_rows, k, out);
            return Ok(());
        }
        scan_sq8_hot_rows_into(
            self.dim(),
            self.metric() == Metric::Cosine && self.has_zero_norm(),
            self.zero_norm_qdist(),
            self.codes(),
            self.zero_norm_bits(),
            &scratch.q_u8,
            r_k,
            active_rows,
            &mut scratch.heap,
            &mut scratch.cands,
        );
        rerank_exact_f64_into(
            col,
            query,
            self.metric(),
            k,
            &mut scratch.cands,
            &mut scratch.exact,
            out,
        );
        Ok(())
    }

    /// Zero-allocation pre-filtered hot-path search over raw LE `f32` bytes.
    /// Automatically switches to direct exact `f64` when `active_rows.len() <= rerank_k`.
    #[allow(clippy::too_many_arguments)]
    pub fn search_hot_filtered_with_scratch_le_bytes(
        &self,
        n: usize,
        dim: usize,
        raw_bytes: &[u8],
        query: &[f32],
        k: usize,
        metric: Metric,
        rerank_k: usize,
        rows: &[u32],
        filter: RowFilter<'_>,
        scratch: &mut QuantScratch,
        out: &mut Vec<Neighbor>,
    ) -> Result<(), VectorError> {
        validate_hot_le_bytes(
            self.len(),
            self.dim(),
            self.metric(),
            n,
            dim,
            raw_bytes,
            query,
            metric,
        )?;
        validate_hot_row_bounds(rows, self.len())?;
        out.clear();
        if k == 0 || self.is_empty() || rows.is_empty() {
            return Ok(());
        }
        let active_rows = prepare_hot_rows(rows, self.len(), filter, &mut scratch.rows_dedup)?;
        if active_rows.is_empty() {
            return Ok(());
        }
        let r_k = rerank_k.max(k).min(active_rows.len());
        if active_rows.len() <= r_k {
            exact_f64_le_bytes_rows_into(
                raw_bytes,
                self.dim(),
                query,
                self.metric(),
                k,
                active_rows,
                &mut scratch.exact,
                out,
            );
            return Ok(());
        }
        if !encode_sq8_query_into(
            self.metric(),
            self.lo(),
            self.inv_span(),
            query,
            &mut scratch.q_u8,
        ) {
            fill_cosine_zero_query_rows_into(active_rows, k, out);
            return Ok(());
        }
        scan_sq8_hot_rows_into(
            self.dim(),
            self.metric() == Metric::Cosine && self.has_zero_norm(),
            self.zero_norm_qdist(),
            self.codes(),
            self.zero_norm_bits(),
            &scratch.q_u8,
            r_k,
            active_rows,
            &mut scratch.heap,
            &mut scratch.cands,
        );
        rerank_exact_f64_le_bytes_into(
            raw_bytes,
            self.dim(),
            query,
            self.metric(),
            k,
            &mut scratch.cands,
            &mut scratch.exact,
            out,
        );
        Ok(())
    }
}

/// Zero-copy read-only SQ4 index backed by an immutable byte buffer `B` (typically
/// `rulite_store::MmapBytes`). Shares the exact SIMD scan kernels of [`Sq4Index`]
/// while holding **0 bytes** of `codes` in dirty anonymous heap RAM.
pub struct MappedSq4<B> {
    backing: B,
    n: usize,
    dim: usize,
    half: usize,
    metric: Metric,
    lo: f64,
    inv_span: f64,
    has_zero_norm: bool,
    zero_norm_qdist: u64,
    shape: DataShapeProfile,
    codes_end: usize,
    payload_checksum: u64,
    zero_norm_bits: Vec<u64>,
}

impl<B: AsRef<[u8]> + Send + Sync> MappedSq4<B> {
    /// Validate the 128-byte `RULQ1` header and bind this zero-copy view fail-closed
    /// against `(expected_n, expected_dim, expected_metric, expected_vec_checksum)`.
    /// Does NOT fault `codes` pages on open.
    pub fn from_backing(
        backing: B,
        expected_n: usize,
        expected_dim: usize,
        expected_metric: Metric,
        expected_vec_checksum: u64,
    ) -> Result<Self, QuantSidecarError> {
        let bytes = backing.as_ref();
        let h = parse_rulq_header(
            bytes,
            QuantCodec::Sq4,
            expected_n,
            expected_dim,
            expected_metric,
            expected_vec_checksum,
        )?;
        let codes_end = RULQ_HEADER_LEN + h.codes_bytes;
        let zero_norm_bits = read_and_validate_zbits(
            &bytes[codes_end..codes_end + h.zbits_bytes],
            h.n,
            h.has_zero_norm,
        )?;
        Ok(Self {
            backing,
            n: h.n,
            dim: h.dim,
            half: h.dim.div_ceil(2),
            metric: h.metric,
            lo: h.lo,
            inv_span: h.inv_span,
            has_zero_norm: h.has_zero_norm,
            zero_norm_qdist: h.zero_norm_qdist,
            shape: h.shape,
            codes_end,
            payload_checksum: h.payload_checksum,
            zero_norm_bits,
        })
    }

    #[inline]
    fn codes(&self) -> &[u8] {
        &self.backing.as_ref()[RULQ_HEADER_LEN..self.codes_end]
    }

    pub fn len(&self) -> usize {
        self.n
    }
    pub fn is_empty(&self) -> bool {
        self.n == 0
    }
    pub fn dim(&self) -> usize {
        self.dim
    }
    pub fn metric(&self) -> Metric {
        self.metric
    }
    pub fn shape(&self) -> DataShapeProfile {
        self.shape
    }
    pub fn backing_bytes(&self) -> usize {
        self.backing.as_ref().len()
    }
    /// Dirty anonymous heap bytes owned by this mapped index (`0` for L2, `~125 KiB` for 1M Cosine).
    pub fn heap_bytes(&self) -> usize {
        self.zero_norm_bits.capacity() * std::mem::size_of::<u64>()
    }

    /// Explicitly verify the full payload FNV-1a checksum (touches all mapped pages).
    pub fn verify_checksum(&self) -> Result<(), QuantSidecarError> {
        let bytes = self.backing.as_ref();
        let computed = fnv1a_update(FNV_OFFSET, &bytes[RULQ_HEADER_LEN..]);
        if computed != self.payload_checksum {
            return Err(QuantSidecarError::PayloadChecksumMismatch);
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn search_filtered(
        &self,
        col: &VectorColumn,
        query: &[f32],
        k: usize,
        metric: Metric,
        rerank_k: usize,
        rows_opt: Option<&[u32]>,
        filter: RowFilter<'_>,
    ) -> Result<Vec<Neighbor>, VectorError> {
        validate_hot_col(self.n, self.dim, self.metric, col, query, metric)?;
        if let Some(rows) = rows_opt {
            for &r in rows {
                if (r as usize) >= self.n {
                    return Err(VectorError::DimMismatch {
                        expected: self.n,
                        got: r as usize,
                    });
                }
            }
        }
        if k == 0 || self.n == 0 {
            return Ok(Vec::new());
        }
        let mut q_lo = Vec::with_capacity(self.half);
        let mut q_hi = Vec::with_capacity(self.half);
        if !encode_sq4_query_into(
            self.metric,
            self.dim,
            self.half,
            self.lo,
            self.inv_span,
            query,
            &mut q_lo,
            &mut q_hi,
        ) {
            let sel = materialize_rows(self.n, rows_opt, filter);
            return nearest_k(
                col,
                &NearestK {
                    vector_col: 0,
                    query: query.to_vec(),
                    k,
                    metric: self.metric,
                    filter: sel,
                },
            );
        }
        let r_k = rerank_k.max(k).min(self.n);
        let cands = scan_sq4_candidates_slice(
            self.n,
            self.half,
            self.metric,
            self.has_zero_norm,
            self.zero_norm_qdist,
            self.codes(),
            &self.zero_norm_bits,
            &q_lo,
            &q_hi,
            r_k,
            rows_opt,
            filter,
        );
        Ok(rerank_exact_f64(col, query, self.metric, k, cands))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn search_filtered_le_bytes(
        &self,
        n: usize,
        dim: usize,
        raw_bytes: &[u8],
        query: &[f32],
        k: usize,
        metric: Metric,
        rerank_k: usize,
        rows_opt: Option<&[u32]>,
        filter: RowFilter<'_>,
    ) -> Result<Vec<Neighbor>, VectorError> {
        validate_hot_le_bytes(
            self.n,
            self.dim,
            self.metric,
            n,
            dim,
            raw_bytes,
            query,
            metric,
        )?;
        if let Some(rows) = rows_opt {
            for &r in rows {
                if (r as usize) >= self.n {
                    return Err(VectorError::DimMismatch {
                        expected: self.n,
                        got: r as usize,
                    });
                }
            }
        }
        if k == 0 || self.n == 0 {
            return Ok(Vec::new());
        }
        let mut q_lo = Vec::with_capacity(self.half);
        let mut q_hi = Vec::with_capacity(self.half);
        if !encode_sq4_query_into(
            self.metric,
            self.dim,
            self.half,
            self.lo,
            self.inv_span,
            query,
            &mut q_lo,
            &mut q_hi,
        ) {
            let sel = materialize_rows(self.n, rows_opt, filter);
            return nearest_k_le_bytes(
                self.n,
                self.dim,
                raw_bytes,
                &NearestK {
                    vector_col: 0,
                    query: query.to_vec(),
                    k,
                    metric: self.metric,
                    filter: sel,
                },
            );
        }
        let r_k = rerank_k.max(k).min(self.n);
        let cands = scan_sq4_candidates_slice(
            self.n,
            self.half,
            self.metric,
            self.has_zero_norm,
            self.zero_norm_qdist,
            self.codes(),
            &self.zero_norm_bits,
            &q_lo,
            &q_hi,
            r_k,
            rows_opt,
            filter,
        );
        Ok(rerank_exact_f64_le_bytes(
            raw_bytes,
            self.dim,
            query,
            self.metric,
            k,
            cands,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn search_hot_with_scratch_le_bytes(
        &self,
        n: usize,
        dim: usize,
        raw_bytes: &[u8],
        query: &[f32],
        k: usize,
        metric: Metric,
        rerank_k: usize,
        filter: RowFilter<'_>,
        scratch: &mut QuantScratch,
        out: &mut Vec<Neighbor>,
    ) -> Result<(), VectorError> {
        validate_hot_le_bytes(
            self.n,
            self.dim,
            self.metric,
            n,
            dim,
            raw_bytes,
            query,
            metric,
        )?;
        out.clear();
        if k == 0 || self.n == 0 {
            return Ok(());
        }
        if !encode_sq4_query_into(
            self.metric,
            self.dim,
            self.half,
            self.lo,
            self.inv_span,
            query,
            &mut scratch.q_lo,
            &mut scratch.q_hi,
        ) {
            fill_cosine_zero_query_into(self.n, k, filter, out);
            return Ok(());
        }
        let r_k = rerank_k.max(k).min(self.n);
        scan_sq4_hot_into(
            self.n,
            self.half,
            self.metric == Metric::Cosine && self.has_zero_norm,
            self.zero_norm_qdist,
            self.codes(),
            &self.zero_norm_bits,
            &scratch.q_lo,
            &scratch.q_hi,
            r_k,
            filter,
            &mut scratch.heap,
            &mut scratch.cands,
        );
        rerank_exact_f64_le_bytes_into(
            raw_bytes,
            self.dim,
            query,
            self.metric,
            k,
            &mut scratch.cands,
            &mut scratch.exact,
            out,
        );
        Ok(())
    }

    /// Zero-allocation pre-filtered hot-path search over zero-copy mmap SQ4 codes
    /// and raw LE `f32` bytes. Switches to direct exact `f64` when `active_rows.len() <= rerank_k`.
    #[allow(clippy::too_many_arguments)]
    pub fn search_hot_filtered_with_scratch_le_bytes(
        &self,
        n: usize,
        dim: usize,
        raw_bytes: &[u8],
        query: &[f32],
        k: usize,
        metric: Metric,
        rerank_k: usize,
        rows: &[u32],
        filter: RowFilter<'_>,
        scratch: &mut QuantScratch,
        out: &mut Vec<Neighbor>,
    ) -> Result<(), VectorError> {
        validate_hot_le_bytes(
            self.n,
            self.dim,
            self.metric,
            n,
            dim,
            raw_bytes,
            query,
            metric,
        )?;
        validate_hot_row_bounds(rows, self.n)?;
        out.clear();
        if k == 0 || self.n == 0 || rows.is_empty() {
            return Ok(());
        }
        let active_rows = prepare_hot_rows(rows, self.n, filter, &mut scratch.rows_dedup)?;
        if active_rows.is_empty() {
            return Ok(());
        }
        let r_k = rerank_k.max(k).min(active_rows.len());
        if active_rows.len() <= r_k {
            exact_f64_le_bytes_rows_into(
                raw_bytes,
                self.dim,
                query,
                self.metric,
                k,
                active_rows,
                &mut scratch.exact,
                out,
            );
            return Ok(());
        }
        if !encode_sq4_query_into(
            self.metric,
            self.dim,
            self.half,
            self.lo,
            self.inv_span,
            query,
            &mut scratch.q_lo,
            &mut scratch.q_hi,
        ) {
            fill_cosine_zero_query_rows_into(active_rows, k, out);
            return Ok(());
        }
        scan_sq4_hot_rows_into(
            self.half,
            self.metric == Metric::Cosine && self.has_zero_norm,
            self.zero_norm_qdist,
            self.codes(),
            &self.zero_norm_bits,
            &scratch.q_lo,
            &scratch.q_hi,
            r_k,
            active_rows,
            &mut scratch.heap,
            &mut scratch.cands,
        );
        rerank_exact_f64_le_bytes_into(
            raw_bytes,
            self.dim,
            query,
            self.metric,
            k,
            &mut scratch.cands,
            &mut scratch.exact,
            out,
        );
        Ok(())
    }
}

/// Zero-copy read-only SQ8 index backed by an immutable byte buffer `B` (typically
/// `rulite_store::MmapBytes`). Shares the exact SIMD scan kernels of [`Sq8Index`]
/// while holding **0 bytes** of `codes` in dirty anonymous heap RAM.
pub struct MappedSq8<B> {
    backing: B,
    n: usize,
    dim: usize,
    metric: Metric,
    lo: f64,
    inv_span: f64,
    has_zero_norm: bool,
    zero_norm_qdist: u64,
    shape: DataShapeProfile,
    codes_end: usize,
    payload_checksum: u64,
    zero_norm_bits: Vec<u64>,
}

impl<B: AsRef<[u8]> + Send + Sync> MappedSq8<B> {
    /// Validate the 128-byte `RULQ1` header and bind this zero-copy view fail-closed
    /// against `(expected_n, expected_dim, expected_metric, expected_vec_checksum)`.
    /// Does NOT fault `codes` pages on open.
    pub fn from_backing(
        backing: B,
        expected_n: usize,
        expected_dim: usize,
        expected_metric: Metric,
        expected_vec_checksum: u64,
    ) -> Result<Self, QuantSidecarError> {
        let bytes = backing.as_ref();
        let h = parse_rulq_header(
            bytes,
            QuantCodec::Sq8,
            expected_n,
            expected_dim,
            expected_metric,
            expected_vec_checksum,
        )?;
        let codes_end = RULQ_HEADER_LEN + h.codes_bytes;
        let zero_norm_bits = read_and_validate_zbits(
            &bytes[codes_end..codes_end + h.zbits_bytes],
            h.n,
            h.has_zero_norm,
        )?;
        Ok(Self {
            backing,
            n: h.n,
            dim: h.dim,
            metric: h.metric,
            lo: h.lo,
            inv_span: h.inv_span,
            has_zero_norm: h.has_zero_norm,
            zero_norm_qdist: h.zero_norm_qdist,
            shape: h.shape,
            codes_end,
            payload_checksum: h.payload_checksum,
            zero_norm_bits,
        })
    }

    #[inline]
    fn codes(&self) -> &[u8] {
        &self.backing.as_ref()[RULQ_HEADER_LEN..self.codes_end]
    }

    pub fn len(&self) -> usize {
        self.n
    }
    pub fn is_empty(&self) -> bool {
        self.n == 0
    }
    pub fn dim(&self) -> usize {
        self.dim
    }
    pub fn metric(&self) -> Metric {
        self.metric
    }
    pub fn shape(&self) -> DataShapeProfile {
        self.shape
    }
    pub fn backing_bytes(&self) -> usize {
        self.backing.as_ref().len()
    }
    /// Dirty anonymous heap bytes owned by this mapped index (`0` for L2, `~125 KiB` for 1M Cosine).
    pub fn heap_bytes(&self) -> usize {
        self.zero_norm_bits.capacity() * std::mem::size_of::<u64>()
    }

    /// Explicitly verify the full payload FNV-1a checksum (touches all mapped pages).
    pub fn verify_checksum(&self) -> Result<(), QuantSidecarError> {
        let bytes = self.backing.as_ref();
        let computed = fnv1a_update(FNV_OFFSET, &bytes[RULQ_HEADER_LEN..]);
        if computed != self.payload_checksum {
            return Err(QuantSidecarError::PayloadChecksumMismatch);
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn search_filtered(
        &self,
        col: &VectorColumn,
        query: &[f32],
        k: usize,
        metric: Metric,
        rerank_k: usize,
        rows_opt: Option<&[u32]>,
        filter: RowFilter<'_>,
    ) -> Result<Vec<Neighbor>, VectorError> {
        validate_hot_col(self.n, self.dim, self.metric, col, query, metric)?;
        if let Some(rows) = rows_opt {
            for &r in rows {
                if (r as usize) >= self.n {
                    return Err(VectorError::DimMismatch {
                        expected: self.n,
                        got: r as usize,
                    });
                }
            }
        }
        if k == 0 || self.n == 0 {
            return Ok(Vec::new());
        }
        let mut q_u8 = Vec::with_capacity(self.dim);
        if !encode_sq8_query_into(self.metric, self.lo, self.inv_span, query, &mut q_u8) {
            let sel = materialize_rows(self.n, rows_opt, filter);
            return nearest_k(
                col,
                &NearestK {
                    vector_col: 0,
                    query: query.to_vec(),
                    k,
                    metric: self.metric,
                    filter: sel,
                },
            );
        }
        let r_k = rerank_k.max(k).min(self.n);
        let cands = scan_sq8_candidates_slice(
            self.n,
            self.dim,
            self.metric,
            self.has_zero_norm,
            self.zero_norm_qdist,
            self.codes(),
            &self.zero_norm_bits,
            &q_u8,
            r_k,
            rows_opt,
            filter,
        );
        Ok(rerank_exact_f64(col, query, self.metric, k, cands))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn search_filtered_le_bytes(
        &self,
        n: usize,
        dim: usize,
        raw_bytes: &[u8],
        query: &[f32],
        k: usize,
        metric: Metric,
        rerank_k: usize,
        rows_opt: Option<&[u32]>,
        filter: RowFilter<'_>,
    ) -> Result<Vec<Neighbor>, VectorError> {
        validate_hot_le_bytes(
            self.n,
            self.dim,
            self.metric,
            n,
            dim,
            raw_bytes,
            query,
            metric,
        )?;
        if let Some(rows) = rows_opt {
            for &r in rows {
                if (r as usize) >= self.n {
                    return Err(VectorError::DimMismatch {
                        expected: self.n,
                        got: r as usize,
                    });
                }
            }
        }
        if k == 0 || self.n == 0 {
            return Ok(Vec::new());
        }
        let mut q_u8 = Vec::with_capacity(self.dim);
        if !encode_sq8_query_into(self.metric, self.lo, self.inv_span, query, &mut q_u8) {
            let sel = materialize_rows(self.n, rows_opt, filter);
            return nearest_k_le_bytes(
                self.n,
                self.dim,
                raw_bytes,
                &NearestK {
                    vector_col: 0,
                    query: query.to_vec(),
                    k,
                    metric: self.metric,
                    filter: sel,
                },
            );
        }
        let r_k = rerank_k.max(k).min(self.n);
        let cands = scan_sq8_candidates_slice(
            self.n,
            self.dim,
            self.metric,
            self.has_zero_norm,
            self.zero_norm_qdist,
            self.codes(),
            &self.zero_norm_bits,
            &q_u8,
            r_k,
            rows_opt,
            filter,
        );
        Ok(rerank_exact_f64_le_bytes(
            raw_bytes,
            self.dim,
            query,
            self.metric,
            k,
            cands,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn search_hot_with_scratch_le_bytes(
        &self,
        n: usize,
        dim: usize,
        raw_bytes: &[u8],
        query: &[f32],
        k: usize,
        metric: Metric,
        rerank_k: usize,
        filter: RowFilter<'_>,
        scratch: &mut QuantScratch,
        out: &mut Vec<Neighbor>,
    ) -> Result<(), VectorError> {
        validate_hot_le_bytes(
            self.n,
            self.dim,
            self.metric,
            n,
            dim,
            raw_bytes,
            query,
            metric,
        )?;
        out.clear();
        if k == 0 || self.n == 0 {
            return Ok(());
        }
        if !encode_sq8_query_into(
            self.metric,
            self.lo,
            self.inv_span,
            query,
            &mut scratch.q_u8,
        ) {
            fill_cosine_zero_query_into(self.n, k, filter, out);
            return Ok(());
        }
        let r_k = rerank_k.max(k).min(self.n);
        scan_sq8_hot_into(
            self.n,
            self.dim,
            self.metric == Metric::Cosine && self.has_zero_norm,
            self.zero_norm_qdist,
            self.codes(),
            &self.zero_norm_bits,
            &scratch.q_u8,
            r_k,
            filter,
            &mut scratch.heap,
            &mut scratch.cands,
        );
        rerank_exact_f64_le_bytes_into(
            raw_bytes,
            self.dim,
            query,
            self.metric,
            k,
            &mut scratch.cands,
            &mut scratch.exact,
            out,
        );
        Ok(())
    }

    /// Zero-allocation pre-filtered hot-path search over zero-copy mmap SQ8 codes
    /// and raw LE `f32` bytes. Switches to direct exact `f64` when `active_rows.len() <= rerank_k`.
    #[allow(clippy::too_many_arguments)]
    pub fn search_hot_filtered_with_scratch_le_bytes(
        &self,
        n: usize,
        dim: usize,
        raw_bytes: &[u8],
        query: &[f32],
        k: usize,
        metric: Metric,
        rerank_k: usize,
        rows: &[u32],
        filter: RowFilter<'_>,
        scratch: &mut QuantScratch,
        out: &mut Vec<Neighbor>,
    ) -> Result<(), VectorError> {
        validate_hot_le_bytes(
            self.n,
            self.dim,
            self.metric,
            n,
            dim,
            raw_bytes,
            query,
            metric,
        )?;
        validate_hot_row_bounds(rows, self.n)?;
        out.clear();
        if k == 0 || self.n == 0 || rows.is_empty() {
            return Ok(());
        }
        let active_rows = prepare_hot_rows(rows, self.n, filter, &mut scratch.rows_dedup)?;
        if active_rows.is_empty() {
            return Ok(());
        }
        let r_k = rerank_k.max(k).min(active_rows.len());
        if active_rows.len() <= r_k {
            exact_f64_le_bytes_rows_into(
                raw_bytes,
                self.dim,
                query,
                self.metric,
                k,
                active_rows,
                &mut scratch.exact,
                out,
            );
            return Ok(());
        }
        if !encode_sq8_query_into(
            self.metric,
            self.lo,
            self.inv_span,
            query,
            &mut scratch.q_u8,
        ) {
            fill_cosine_zero_query_rows_into(active_rows, k, out);
            return Ok(());
        }
        scan_sq8_hot_rows_into(
            self.dim,
            self.metric == Metric::Cosine && self.has_zero_norm,
            self.zero_norm_qdist,
            self.codes(),
            &self.zero_norm_bits,
            &scratch.q_u8,
            r_k,
            active_rows,
            &mut scratch.heap,
            &mut scratch.cands,
        );
        rerank_exact_f64_le_bytes_into(
            raw_bytes,
            self.dim,
            query,
            self.metric,
            k,
            &mut scratch.cands,
            &mut scratch.exact,
            out,
        );
        Ok(())
    }
}

/// Reusable caller-owned workspace for zero-allocation single-thread hot-path
/// quantized vector search (issue #357).
#[derive(Clone, Default)]
pub struct QuantScratch {
    q_u8: Vec<u8>,
    q_lo: Vec<u8>,
    q_hi: Vec<u8>,
    q_planes: [Vec<u64>; 4],
    heap: BinaryHeap<QCand>,
    cands: Vec<u32>,
    exact: Vec<ExactCand>,
    rows_dedup: Vec<u32>,
}

impl QuantScratch {
    /// Pre-allocate all buffers once for `(dim, max_rerank_k)` so repeated hot
    /// queries perform **0 heap allocations**.
    pub fn with_capacity(dim: usize, max_rerank_k: usize) -> Self {
        Self::with_capacity_and_rows(dim, max_rerank_k, 0)
    }

    /// Pre-allocate all buffers including `rows_dedup` for zero-alloc filtered
    /// queries even when caller-supplied row slices are unsorted or need tombstone
    /// exclusion.
    pub fn with_capacity_and_rows(dim: usize, max_rerank_k: usize, max_rows: usize) -> Self {
        let half = dim.div_ceil(2);
        let words = dim.div_ceil(64);
        Self {
            q_u8: Vec::with_capacity(dim),
            q_lo: Vec::with_capacity(half),
            q_hi: Vec::with_capacity(half),
            q_planes: [
                Vec::with_capacity(words),
                Vec::with_capacity(words),
                Vec::with_capacity(words),
                Vec::with_capacity(words),
            ],
            heap: BinaryHeap::with_capacity(max_rerank_k.saturating_add(1)),
            cands: Vec::with_capacity(max_rerank_k),
            exact: Vec::with_capacity(max_rerank_k),
            rows_dedup: Vec::with_capacity(max_rows),
        }
    }

    /// Total currently allocated buffer capacity in bytes (useful for verifying
    /// zero capacity growth across hot loops).
    pub fn capacity_bytes(&self) -> usize {
        self.q_u8.capacity()
            + self.q_lo.capacity()
            + self.q_hi.capacity()
            + self
                .q_planes
                .iter()
                .map(|p| p.capacity() * std::mem::size_of::<u64>())
                .sum::<usize>()
            + self.heap.capacity() * std::mem::size_of::<QCand>()
            + self.cands.capacity() * std::mem::size_of::<u32>()
            + self.exact.capacity() * std::mem::size_of::<ExactCand>()
            + self.rows_dedup.capacity() * std::mem::size_of::<u32>()
    }
}

// ---------------------------------------------------------------------------
// 1-bit Binary Quantization (`Bq1Index`) RULQ1 `codec = 1` persistence & mmap
// ---------------------------------------------------------------------------

/// Write a `RULQ1` `codec = 1` sidecar for `Bq1Index` (`codes || zbits || means`).
pub fn write_bq1_sidecar<W: Write>(
    w: &mut W,
    idx: &Bq1Index,
    vec_checksum: u64,
    shape: DataShapeProfile,
) -> std::io::Result<()> {
    let codes = idx.codes_le_bytes();
    let zero_norm_bits = idx.zero_norm_bits();
    let means = idx.means();
    let mut payload_h = fnv1a_update(FNV_OFFSET, codes);
    for &word in zero_norm_bits {
        payload_h = fnv1a_update(payload_h, &word.to_le_bytes());
    }
    for &m in means {
        payload_h = fnv1a_update(payload_h, &m.to_le_bytes());
    }
    let codes_bytes = codes.len() as u64;
    let zbits_bytes = (zero_norm_bits.len() * 8) as u64;

    let mut hdr = [0u8; RULQ_HEADER_LEN];
    hdr[0..8].copy_from_slice(RULQ_MAGIC);
    hdr[8] = 1;
    hdr[9] = metric_to_byte(idx.metric());
    hdr[10] = u8::from(idx.has_zero_norm());
    hdr[11] = regime_to_byte(shape.regime);
    hdr[12..16].copy_from_slice(&(idx.dim() as u32).to_le_bytes());
    hdr[16..24].copy_from_slice(&(idx.len() as u64).to_le_bytes());
    hdr[24..32].copy_from_slice(&vec_checksum.to_le_bytes());
    hdr[32..40].copy_from_slice(&0.0f64.to_le_bytes());
    hdr[40..48].copy_from_slice(&1.0f64.to_le_bytes());
    hdr[48..56].copy_from_slice(&idx.zero_norm_qdist().to_le_bytes());
    hdr[56..64].copy_from_slice(&shape.cluster_contrast.to_le_bytes());
    hdr[64..72].copy_from_slice(&shape.contrast_p25.to_le_bytes());
    hdr[72..80].copy_from_slice(&shape.est_lid.to_le_bytes());
    hdr[80..88].copy_from_slice(&shape.outlier_ratio.to_le_bytes());
    hdr[88..92].copy_from_slice(&(shape.sample_rows as u32).to_le_bytes());
    hdr[92..96].copy_from_slice(&(shape.probe_queries as u32).to_le_bytes());
    hdr[96..104].copy_from_slice(&codes_bytes.to_le_bytes());
    hdr[104..112].copy_from_slice(&zbits_bytes.to_le_bytes());
    hdr[112..120].copy_from_slice(&payload_h.to_le_bytes());
    let hdr_h = fnv1a_update(FNV_OFFSET, &hdr[0..120]);
    hdr[120..128].copy_from_slice(&hdr_h.to_le_bytes());

    w.write_all(&hdr)?;
    w.write_all(codes)?;
    for &word in zero_norm_bits {
        w.write_all(&word.to_le_bytes())?;
    }
    for &m in means {
        w.write_all(&m.to_le_bytes())?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn run_bq1_hot_le_bytes(
    n: usize,
    dim: usize,
    words_per_vec: usize,
    metric: Metric,
    has_zero_norm: bool,
    codes: &[u8],
    zero_norm_bits: &[u64],
    means: &[f32],
    raw_bytes: &[u8],
    query: &[f32],
    k: usize,
    rerank_k: usize,
    rows_opt: Option<&[u32]>,
    filter: RowFilter<'_>,
    scratch: &mut QuantScratch,
    out: &mut Vec<Neighbor>,
) {
    out.clear();
    if k == 0 || n == 0 {
        return;
    }
    if !encode_bq1_query_into(
        metric,
        dim,
        words_per_vec,
        means,
        query,
        &mut scratch.q_planes,
    ) {
        let sel = materialize_rows(n, rows_opt, filter);
        if let Ok(v) = nearest_k_le_bytes(
            n,
            dim,
            raw_bytes,
            &NearestK {
                vector_col: 0,
                query: query.to_vec(),
                k,
                metric,
                filter: sel,
            },
        ) {
            out.extend(v);
        }
        return;
    }

    let r_k = rerank_k.max(k).min(n);
    let row_bytes = words_per_vec * 8;
    let is_cos = metric == Metric::Cosine && has_zero_norm;
    let zero_qdist = (30 * dim as u64).saturating_add(1);

    scratch.heap.clear();
    let mut cutoff = u64::MAX;
    if let Some(rows) = rows_opt {
        for &r in rows {
            if !filter.allows(r) {
                continue;
            }
            let d = bq1_row_dist(
                codes,
                zero_norm_bits,
                is_cos,
                zero_qdist,
                dim,
                row_bytes,
                r as usize,
                &scratch.q_planes,
            );
            if scratch.heap.len() < r_k || d <= cutoff {
                push_qcand(&mut scratch.heap, &mut cutoff, r_k, d, r);
            }
        }
    } else if matches!(filter, RowFilter::All) {
        for r in 0..n {
            let d = bq1_row_dist(
                codes,
                zero_norm_bits,
                is_cos,
                zero_qdist,
                dim,
                row_bytes,
                r,
                &scratch.q_planes,
            );
            if scratch.heap.len() < r_k || d <= cutoff {
                push_qcand(&mut scratch.heap, &mut cutoff, r_k, d, r as u32);
            }
        }
    } else {
        for r in 0..n as u32 {
            if !filter.allows(r) {
                continue;
            }
            let d = bq1_row_dist(
                codes,
                zero_norm_bits,
                is_cos,
                zero_qdist,
                dim,
                row_bytes,
                r as usize,
                &scratch.q_planes,
            );
            if scratch.heap.len() < r_k || d <= cutoff {
                push_qcand(&mut scratch.heap, &mut cutoff, r_k, d, r);
            }
        }
    }

    scratch.cands.clear();
    while let Some(c) = scratch.heap.pop() {
        scratch.cands.push(c.row);
    }
    scratch.cands.sort_unstable();
    scratch.cands.dedup();

    let row_stride = dim * 4;
    scratch.exact.clear();
    for &row in &scratch.cands {
        let off = (row as usize) * row_stride;
        let d = distance_le_bytes(metric, &raw_bytes[off..off + row_stride], query);
        scratch.exact.push(ExactCand { dist: d, row });
    }
    let keep = k.min(scratch.exact.len());
    if keep > 0 && keep < scratch.exact.len() {
        scratch.exact.select_nth_unstable(keep - 1);
        scratch.exact.truncate(keep);
    }
    scratch.exact.sort_unstable();
    for c in &scratch.exact {
        out.push(Neighbor {
            row: c.row,
            distance: c.dist,
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn run_bq1_hot_filtered_le_bytes(
    n: usize,
    dim: usize,
    words_per_vec: usize,
    metric: Metric,
    has_zero_norm: bool,
    codes: &[u8],
    zero_norm_bits: &[u64],
    means: &[f32],
    raw_bytes: &[u8],
    query: &[f32],
    k: usize,
    rerank_k: usize,
    rows: &[u32],
    filter: RowFilter<'_>,
    scratch: &mut QuantScratch,
    out: &mut Vec<Neighbor>,
) {
    out.clear();
    if k == 0 || n == 0 || rows.is_empty() {
        return;
    }
    // Check if rows are already strictly sorted ascending and pass `filter`.
    let mut prev = 0u32;
    let mut clean = true;
    for (i, &r) in rows.iter().enumerate() {
        if !filter.allows(r) || (i > 0 && r <= prev) {
            clean = false;
            break;
        }
        prev = r;
    }
    let active_rows: &[u32] = if clean {
        rows
    } else {
        scratch.rows_dedup.clear();
        for &r in rows {
            if filter.allows(r) {
                scratch.rows_dedup.push(r);
            }
        }
        scratch.rows_dedup.sort_unstable();
        scratch.rows_dedup.dedup();
        if scratch.rows_dedup.is_empty() {
            return;
        }
        &scratch.rows_dedup
    };

    let r_k = rerank_k.max(k).min(n);
    if active_rows.len() <= r_k {
        let row_stride = dim * 4;
        scratch.exact.clear();
        for &row in active_rows {
            let off = (row as usize) * row_stride;
            let d = distance_le_bytes(metric, &raw_bytes[off..off + row_stride], query);
            scratch.exact.push(ExactCand { dist: d, row });
        }
        let keep = k.min(scratch.exact.len());
        if keep > 0 && keep < scratch.exact.len() {
            scratch.exact.select_nth_unstable(keep - 1);
            scratch.exact.truncate(keep);
        }
        scratch.exact.sort_unstable();
        for c in &scratch.exact {
            out.push(Neighbor {
                row: c.row,
                distance: c.dist,
            });
        }
        return;
    }

    if clean {
        run_bq1_hot_le_bytes(
            n,
            dim,
            words_per_vec,
            metric,
            has_zero_norm,
            codes,
            zero_norm_bits,
            means,
            raw_bytes,
            query,
            k,
            r_k,
            Some(rows),
            RowFilter::All,
            scratch,
            out,
        );
    } else {
        // Already filtered & deduplicated into `scratch.rows_dedup`.
        if !encode_bq1_query_into(
            metric,
            dim,
            words_per_vec,
            means,
            query,
            &mut scratch.q_planes,
        ) {
            let row_stride = dim * 4;
            scratch.exact.clear();
            for &row in &scratch.rows_dedup {
                let off = (row as usize) * row_stride;
                let d = distance_le_bytes(metric, &raw_bytes[off..off + row_stride], query);
                scratch.exact.push(ExactCand { dist: d, row });
            }
            let keep = k.min(scratch.exact.len());
            if keep > 0 && keep < scratch.exact.len() {
                scratch.exact.select_nth_unstable(keep - 1);
                scratch.exact.truncate(keep);
            }
            scratch.exact.sort_unstable();
            for c in &scratch.exact {
                out.push(Neighbor {
                    row: c.row,
                    distance: c.dist,
                });
            }
            return;
        }
        let row_bytes = words_per_vec * 8;
        let is_cos = metric == Metric::Cosine && has_zero_norm;
        let zero_qdist = (30 * dim as u64).saturating_add(1);
        scratch.heap.clear();
        let mut cutoff = u64::MAX;
        for &r in &scratch.rows_dedup {
            let d = bq1_row_dist(
                codes,
                zero_norm_bits,
                is_cos,
                zero_qdist,
                dim,
                row_bytes,
                r as usize,
                &scratch.q_planes,
            );
            if scratch.heap.len() < r_k || d <= cutoff {
                push_qcand(&mut scratch.heap, &mut cutoff, r_k, d, r);
            }
        }
        scratch.cands.clear();
        while let Some(c) = scratch.heap.pop() {
            scratch.cands.push(c.row);
        }
        scratch.cands.sort_unstable();
        scratch.cands.dedup();
        let row_stride = dim * 4;
        scratch.exact.clear();
        for &row in &scratch.cands {
            let off = (row as usize) * row_stride;
            let d = distance_le_bytes(metric, &raw_bytes[off..off + row_stride], query);
            scratch.exact.push(ExactCand { dist: d, row });
        }
        let keep = k.min(scratch.exact.len());
        if keep > 0 && keep < scratch.exact.len() {
            scratch.exact.select_nth_unstable(keep - 1);
            scratch.exact.truncate(keep);
        }
        scratch.exact.sort_unstable();
        for c in &scratch.exact {
            out.push(Neighbor {
                row: c.row,
                distance: c.dist,
            });
        }
    }
}

impl Bq1Index {
    /// Atomically serialize this `Bq1Index` into a `RULQ1` `codec = 1` sidecar stream.
    pub fn write_sidecar<W: Write>(
        &self,
        w: &mut W,
        vec_checksum: u64,
        shape: DataShapeProfile,
    ) -> std::io::Result<()> {
        write_bq1_sidecar(w, self, vec_checksum, shape)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn search_hot_with_scratch_le_bytes(
        &self,
        n: usize,
        dim: usize,
        raw_bytes: &[u8],
        query: &[f32],
        k: usize,
        metric: Metric,
        rerank_k: usize,
        filter: RowFilter<'_>,
        scratch: &mut QuantScratch,
        out: &mut Vec<Neighbor>,
    ) -> Result<(), VectorError> {
        validate_hot_le_bytes(
            self.len(),
            self.dim(),
            self.metric(),
            n,
            dim,
            raw_bytes,
            query,
            metric,
        )?;
        run_bq1_hot_le_bytes(
            self.len(),
            self.dim(),
            self.words_per_vec(),
            self.metric(),
            self.has_zero_norm(),
            self.codes_le_bytes(),
            self.zero_norm_bits(),
            self.means(),
            raw_bytes,
            query,
            k,
            rerank_k,
            None,
            filter,
            scratch,
            out,
        );
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn search_hot_filtered_with_scratch_le_bytes(
        &self,
        n: usize,
        dim: usize,
        raw_bytes: &[u8],
        query: &[f32],
        k: usize,
        metric: Metric,
        rerank_k: usize,
        rows: &[u32],
        filter: RowFilter<'_>,
        scratch: &mut QuantScratch,
        out: &mut Vec<Neighbor>,
    ) -> Result<(), VectorError> {
        validate_hot_le_bytes(
            self.len(),
            self.dim(),
            self.metric(),
            n,
            dim,
            raw_bytes,
            query,
            metric,
        )?;
        for &r in rows {
            if (r as usize) >= self.len() {
                return Err(VectorError::DimMismatch {
                    expected: self.len(),
                    got: r as usize,
                });
            }
        }
        run_bq1_hot_filtered_le_bytes(
            self.len(),
            self.dim(),
            self.words_per_vec(),
            self.metric(),
            self.has_zero_norm(),
            self.codes_le_bytes(),
            self.zero_norm_bits(),
            self.means(),
            raw_bytes,
            query,
            k,
            rerank_k,
            rows,
            filter,
            scratch,
            out,
        );
        Ok(())
    }
}

/// Zero-copy memory-mapped `Bq1Index` backed by any `B: AsRef<[u8]>` (`0 unsafe`).
pub struct MappedBq1<B> {
    backing: B,
    n: usize,
    dim: usize,
    words_per_vec: usize,
    metric: Metric,
    has_zero_norm: bool,
    shape: DataShapeProfile,
    codes_end: usize,
    payload_checksum: u64,
    zero_norm_bits: Vec<u64>,
    means: Vec<f32>,
}

impl<B: AsRef<[u8]> + Send + Sync> MappedBq1<B> {
    /// Validate the 128-byte `RULQ1` `codec = 1` header and `means` fail-closed.
    /// Does NOT fault `codes` pages on open.
    pub fn from_backing(
        backing: B,
        expected_n: usize,
        expected_dim: usize,
        expected_metric: Metric,
        expected_vec_checksum: u64,
    ) -> Result<Self, QuantSidecarError> {
        let bytes = backing.as_ref();
        let h = parse_rulq_header(
            bytes,
            QuantCodec::Bq1,
            expected_n,
            expected_dim,
            expected_metric,
            expected_vec_checksum,
        )?;
        let codes_end = RULQ_HEADER_LEN + h.codes_bytes;
        let zbits_end = codes_end + h.zbits_bytes;
        let zero_norm_bits =
            read_and_validate_zbits(&bytes[codes_end..zbits_end], h.n, h.has_zero_norm)?;
        let means_bytes = &bytes[zbits_end..];
        let mut means = Vec::with_capacity(h.dim);
        for &chunk in means_bytes.as_chunks::<4>().0 {
            let m = f32::from_le_bytes(chunk);
            if !m.is_finite() {
                return Err(QuantSidecarError::InvalidBounds);
            }
            means.push(m);
        }
        if means.len() != h.dim {
            return Err(QuantSidecarError::LengthMismatch {
                expected: RULQ_HEADER_LEN + h.codes_bytes + h.zbits_bytes + h.dim * 4,
                got: bytes.len(),
            });
        }
        Ok(Self {
            backing,
            n: h.n,
            dim: h.dim,
            words_per_vec: h.dim.div_ceil(64),
            metric: h.metric,
            has_zero_norm: h.has_zero_norm,
            shape: h.shape,
            codes_end,
            payload_checksum: h.payload_checksum,
            zero_norm_bits,
            means,
        })
    }

    #[inline]
    fn codes(&self) -> &[u8] {
        &self.backing.as_ref()[RULQ_HEADER_LEN..self.codes_end]
    }

    pub fn len(&self) -> usize {
        self.n
    }
    pub fn is_empty(&self) -> bool {
        self.n == 0
    }
    pub fn dim(&self) -> usize {
        self.dim
    }
    pub fn metric(&self) -> Metric {
        self.metric
    }
    pub fn shape(&self) -> DataShapeProfile {
        self.shape
    }
    pub fn backing_bytes(&self) -> usize {
        self.backing.as_ref().len()
    }
    /// Dirty anonymous heap bytes owned by this mapped index (`means` + `zero_norm_bits`).
    pub fn heap_bytes(&self) -> usize {
        self.zero_norm_bits.capacity() * std::mem::size_of::<u64>()
            + self.means.capacity() * std::mem::size_of::<f32>()
    }

    /// Explicitly verify the full payload FNV-1a checksum (`codes || zbits || means`).
    pub fn verify_checksum(&self) -> Result<(), QuantSidecarError> {
        let bytes = self.backing.as_ref();
        let computed = fnv1a_update(FNV_OFFSET, &bytes[RULQ_HEADER_LEN..]);
        if computed != self.payload_checksum {
            return Err(QuantSidecarError::PayloadChecksumMismatch);
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn search_filtered(
        &self,
        col: &VectorColumn,
        query: &[f32],
        k: usize,
        metric: Metric,
        rerank_k: usize,
        rows_opt: Option<&[u32]>,
        filter: RowFilter<'_>,
    ) -> Result<Vec<Neighbor>, VectorError> {
        validate_hot_col(self.n, self.dim, self.metric, col, query, metric)?;
        if let Some(rows) = rows_opt {
            for &r in rows {
                if (r as usize) >= self.n {
                    return Err(VectorError::DimMismatch {
                        expected: self.n,
                        got: r as usize,
                    });
                }
            }
        }
        if k == 0 || self.n == 0 {
            return Ok(Vec::new());
        }
        let mut q_planes = [
            Vec::with_capacity(self.words_per_vec),
            Vec::with_capacity(self.words_per_vec),
            Vec::with_capacity(self.words_per_vec),
            Vec::with_capacity(self.words_per_vec),
        ];
        if !encode_bq1_query_into(
            self.metric,
            self.dim,
            self.words_per_vec,
            &self.means,
            query,
            &mut q_planes,
        ) {
            let sel = materialize_rows(self.n, rows_opt, filter);
            return nearest_k(
                col,
                &NearestK {
                    vector_col: 0,
                    query: query.to_vec(),
                    k,
                    metric: self.metric,
                    filter: sel,
                },
            );
        }
        let r_k = rerank_k.max(k).min(self.n);
        let cands = scan_bq1_candidates_slice(
            self.n,
            self.dim,
            self.words_per_vec,
            self.metric,
            self.has_zero_norm,
            self.codes(),
            &self.zero_norm_bits,
            &q_planes,
            r_k,
            rows_opt,
            filter,
        );
        Ok(rerank_exact_f64(col, query, self.metric, k, cands))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn search_filtered_le_bytes(
        &self,
        n: usize,
        dim: usize,
        raw_bytes: &[u8],
        query: &[f32],
        k: usize,
        metric: Metric,
        rerank_k: usize,
        rows_opt: Option<&[u32]>,
        filter: RowFilter<'_>,
    ) -> Result<Vec<Neighbor>, VectorError> {
        validate_hot_le_bytes(
            self.n,
            self.dim,
            self.metric,
            n,
            dim,
            raw_bytes,
            query,
            metric,
        )?;
        if let Some(rows) = rows_opt {
            for &r in rows {
                if (r as usize) >= self.n {
                    return Err(VectorError::DimMismatch {
                        expected: self.n,
                        got: r as usize,
                    });
                }
            }
        }
        if k == 0 || self.n == 0 {
            return Ok(Vec::new());
        }
        let mut q_planes = [
            Vec::with_capacity(self.words_per_vec),
            Vec::with_capacity(self.words_per_vec),
            Vec::with_capacity(self.words_per_vec),
            Vec::with_capacity(self.words_per_vec),
        ];
        if !encode_bq1_query_into(
            self.metric,
            self.dim,
            self.words_per_vec,
            &self.means,
            query,
            &mut q_planes,
        ) {
            let sel = materialize_rows(self.n, rows_opt, filter);
            return nearest_k_le_bytes(
                self.n,
                self.dim,
                raw_bytes,
                &NearestK {
                    vector_col: 0,
                    query: query.to_vec(),
                    k,
                    metric: self.metric,
                    filter: sel,
                },
            );
        }
        let r_k = rerank_k.max(k).min(self.n);
        let cands = scan_bq1_candidates_slice(
            self.n,
            self.dim,
            self.words_per_vec,
            self.metric,
            self.has_zero_norm,
            self.codes(),
            &self.zero_norm_bits,
            &q_planes,
            r_k,
            rows_opt,
            filter,
        );
        Ok(rerank_exact_f64_le_bytes(
            raw_bytes,
            self.dim,
            query,
            self.metric,
            k,
            cands,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn search_hot_with_scratch_le_bytes(
        &self,
        n: usize,
        dim: usize,
        raw_bytes: &[u8],
        query: &[f32],
        k: usize,
        metric: Metric,
        rerank_k: usize,
        filter: RowFilter<'_>,
        scratch: &mut QuantScratch,
        out: &mut Vec<Neighbor>,
    ) -> Result<(), VectorError> {
        validate_hot_le_bytes(
            self.n,
            self.dim,
            self.metric,
            n,
            dim,
            raw_bytes,
            query,
            metric,
        )?;
        run_bq1_hot_le_bytes(
            self.n,
            self.dim,
            self.words_per_vec,
            self.metric,
            self.has_zero_norm,
            self.codes(),
            &self.zero_norm_bits,
            &self.means,
            raw_bytes,
            query,
            k,
            rerank_k,
            None,
            filter,
            scratch,
            out,
        );
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn search_hot_filtered_with_scratch_le_bytes(
        &self,
        n: usize,
        dim: usize,
        raw_bytes: &[u8],
        query: &[f32],
        k: usize,
        metric: Metric,
        rerank_k: usize,
        rows: &[u32],
        filter: RowFilter<'_>,
        scratch: &mut QuantScratch,
        out: &mut Vec<Neighbor>,
    ) -> Result<(), VectorError> {
        validate_hot_le_bytes(
            self.n,
            self.dim,
            self.metric,
            n,
            dim,
            raw_bytes,
            query,
            metric,
        )?;
        for &r in rows {
            if (r as usize) >= self.n {
                return Err(VectorError::DimMismatch {
                    expected: self.n,
                    got: r as usize,
                });
            }
        }
        run_bq1_hot_filtered_le_bytes(
            self.n,
            self.dim,
            self.words_per_vec,
            self.metric,
            self.has_zero_norm,
            self.codes(),
            &self.zero_norm_bits,
            &self.means,
            raw_bytes,
            query,
            k,
            rerank_k,
            rows,
            filter,
            scratch,
            out,
        );
        Ok(())
    }
}

fn validate_hot_col(
    idx_n: usize,
    idx_dim: usize,
    idx_metric: Metric,
    col: &VectorColumn,
    query: &[f32],
    metric: Metric,
) -> Result<(), VectorError> {
    if query.len() != col.dim() {
        return Err(VectorError::DimMismatch {
            expected: col.dim(),
            got: query.len(),
        });
    }
    for (i, &v) in query.iter().enumerate() {
        if !v.is_finite() {
            return Err(VectorError::NonFinite { index: i });
        }
    }
    if col.dim() != idx_dim {
        return Err(VectorError::DimMismatch {
            expected: idx_dim,
            got: col.dim(),
        });
    }
    if metric != idx_metric {
        return Err(VectorError::DimMismatch {
            expected: idx_metric as usize,
            got: metric as usize,
        });
    }
    if col.len() != idx_n {
        return Err(VectorError::DimMismatch {
            expected: idx_n,
            got: col.len(),
        });
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn validate_hot_le_bytes(
    idx_n: usize,
    idx_dim: usize,
    idx_metric: Metric,
    n: usize,
    dim: usize,
    raw_bytes: &[u8],
    query: &[f32],
    metric: Metric,
) -> Result<(), VectorError> {
    validate_raw_le_bytes(n, dim, raw_bytes)?;
    if query.len() != dim {
        return Err(VectorError::DimMismatch {
            expected: dim,
            got: query.len(),
        });
    }
    for (i, &v) in query.iter().enumerate() {
        if !v.is_finite() {
            return Err(VectorError::NonFinite { index: i });
        }
    }
    if dim != idx_dim {
        return Err(VectorError::DimMismatch {
            expected: idx_dim,
            got: dim,
        });
    }
    if metric != idx_metric {
        return Err(VectorError::DimMismatch {
            expected: idx_metric as usize,
            got: metric as usize,
        });
    }
    if n != idx_n {
        return Err(VectorError::DimMismatch {
            expected: idx_n,
            got: n,
        });
    }
    Ok(())
}

fn encode_sq8_query_into(
    metric: Metric,
    lo: f64,
    inv_span: f64,
    query: &[f32],
    out: &mut Vec<u8>,
) -> bool {
    let scale = match metric {
        Metric::L2Squared => 1.0f64,
        Metric::Cosine => {
            let mut n2 = 0.0f64;
            for &x in query {
                let xf = x as f64;
                n2 += xf * xf;
            }
            if n2 == 0.0 {
                return false;
            }
            1.0 / n2.sqrt()
        }
    };
    out.clear();
    for &x in query {
        out.push(quant_level(x as f64 * scale, lo, inv_span, 255.0));
    }
    true
}

#[allow(clippy::too_many_arguments)]
fn encode_sq4_query_into(
    metric: Metric,
    dim: usize,
    half: usize,
    lo: f64,
    inv_span: f64,
    query: &[f32],
    q_lo: &mut Vec<u8>,
    q_hi: &mut Vec<u8>,
) -> bool {
    let scale = match metric {
        Metric::L2Squared => 1.0f64,
        Metric::Cosine => {
            let mut n2 = 0.0f64;
            for &x in query {
                let xf = x as f64;
                n2 += xf * xf;
            }
            if n2 == 0.0 {
                return false;
            }
            1.0 / n2.sqrt()
        }
    };
    q_lo.clear();
    q_hi.clear();
    for i in 0..half {
        let v_lo = query[i] as f64 * scale;
        q_lo.push(quant_level(v_lo, lo, inv_span, 240.0));
        let hi_idx = i + half;
        if hi_idx < dim {
            let v_hi = query[hi_idx] as f64 * scale;
            q_hi.push(quant_level(v_hi, lo, inv_span, 240.0));
        } else {
            q_hi.push(0);
        }
    }
    true
}

#[allow(clippy::too_many_arguments)]
fn scan_sq8_hot_into(
    n: usize,
    dim: usize,
    is_cos: bool,
    zero_qdist: u64,
    codes: &[u8],
    zbits: &[u64],
    q_u8: &[u8],
    r_k: usize,
    filter: RowFilter<'_>,
    heap: &mut BinaryHeap<QCand>,
    cands: &mut Vec<u32>,
) {
    heap.clear();
    let mut cutoff = u64::MAX;
    if matches!(filter, RowFilter::All) && !is_cos {
        let mut r = 0usize;
        while r + 4 <= n {
            let off = r * dim;
            let d0 = sq8_l2_u8(&codes[off..off + dim], q_u8);
            let d1 = sq8_l2_u8(&codes[off + dim..off + 2 * dim], q_u8);
            let d2 = sq8_l2_u8(&codes[off + 2 * dim..off + 3 * dim], q_u8);
            let d3 = sq8_l2_u8(&codes[off + 3 * dim..off + 4 * dim], q_u8);
            if d0 <= cutoff {
                push_qcand(heap, &mut cutoff, r_k, d0, r as u32);
            }
            if d1 <= cutoff {
                push_qcand(heap, &mut cutoff, r_k, d1, (r + 1) as u32);
            }
            if d2 <= cutoff {
                push_qcand(heap, &mut cutoff, r_k, d2, (r + 2) as u32);
            }
            if d3 <= cutoff {
                push_qcand(heap, &mut cutoff, r_k, d3, (r + 3) as u32);
            }
            r += 4;
        }
        while r < n {
            let off = r * dim;
            let d = sq8_l2_u8(&codes[off..off + dim], q_u8);
            if d <= cutoff {
                push_qcand(heap, &mut cutoff, r_k, d, r as u32);
            }
            r += 1;
        }
    } else {
        for r in 0..n {
            if !filter.allows(r as u32) {
                continue;
            }
            let d = sq8_row_dist(codes, zbits, is_cos, zero_qdist, dim, r, q_u8);
            if d <= cutoff {
                push_qcand(heap, &mut cutoff, r_k, d, r as u32);
            }
        }
    }
    cands.clear();
    while let Some(c) = heap.pop() {
        cands.push(c.row);
    }
}

#[allow(clippy::too_many_arguments)]
fn scan_sq4_hot_into(
    n: usize,
    half: usize,
    is_cos: bool,
    zero_qdist: u64,
    codes: &[u8],
    zbits: &[u64],
    q_lo: &[u8],
    q_hi: &[u8],
    r_k: usize,
    filter: RowFilter<'_>,
    heap: &mut BinaryHeap<QCand>,
    cands: &mut Vec<u32>,
) {
    heap.clear();
    let mut cutoff = u64::MAX;
    if matches!(filter, RowFilter::All) && !is_cos {
        let mut r = 0usize;
        while r + 4 <= n {
            let off = r * half;
            let d0 = sq4_l2_u8(&codes[off..off + half], q_lo, q_hi);
            let d1 = sq4_l2_u8(&codes[off + half..off + 2 * half], q_lo, q_hi);
            let d2 = sq4_l2_u8(&codes[off + 2 * half..off + 3 * half], q_lo, q_hi);
            let d3 = sq4_l2_u8(&codes[off + 3 * half..off + 4 * half], q_lo, q_hi);
            if d0 <= cutoff {
                push_qcand(heap, &mut cutoff, r_k, d0, r as u32);
            }
            if d1 <= cutoff {
                push_qcand(heap, &mut cutoff, r_k, d1, (r + 1) as u32);
            }
            if d2 <= cutoff {
                push_qcand(heap, &mut cutoff, r_k, d2, (r + 2) as u32);
            }
            if d3 <= cutoff {
                push_qcand(heap, &mut cutoff, r_k, d3, (r + 3) as u32);
            }
            r += 4;
        }
        while r < n {
            let off = r * half;
            let d = sq4_l2_u8(&codes[off..off + half], q_lo, q_hi);
            if d <= cutoff {
                push_qcand(heap, &mut cutoff, r_k, d, r as u32);
            }
            r += 1;
        }
    } else {
        for r in 0..n {
            if !filter.allows(r as u32) {
                continue;
            }
            let d = sq4_row_dist(codes, zbits, is_cos, zero_qdist, half, r, q_lo, q_hi);
            if d <= cutoff {
                push_qcand(heap, &mut cutoff, r_k, d, r as u32);
            }
        }
    }
    cands.clear();
    while let Some(c) = heap.pop() {
        cands.push(c.row);
    }
}

#[allow(clippy::too_many_arguments)]
fn scan_sq8_hot_rows_into(
    dim: usize,
    is_cos: bool,
    zero_qdist: u64,
    codes: &[u8],
    zbits: &[u64],
    q_u8: &[u8],
    r_k: usize,
    rows: &[u32],
    heap: &mut BinaryHeap<QCand>,
    cands: &mut Vec<u32>,
) {
    heap.clear();
    let mut cutoff = u64::MAX;
    if !is_cos {
        let mut i = 0usize;
        let len = rows.len();
        while i + 4 <= len {
            let r0 = rows[i] as usize;
            let r1 = rows[i + 1] as usize;
            let r2 = rows[i + 2] as usize;
            let r3 = rows[i + 3] as usize;
            let d0 = sq8_l2_u8(&codes[r0 * dim..r0 * dim + dim], q_u8);
            let d1 = sq8_l2_u8(&codes[r1 * dim..r1 * dim + dim], q_u8);
            let d2 = sq8_l2_u8(&codes[r2 * dim..r2 * dim + dim], q_u8);
            let d3 = sq8_l2_u8(&codes[r3 * dim..r3 * dim + dim], q_u8);
            if d0 <= cutoff {
                push_qcand(heap, &mut cutoff, r_k, d0, r0 as u32);
            }
            if d1 <= cutoff {
                push_qcand(heap, &mut cutoff, r_k, d1, r1 as u32);
            }
            if d2 <= cutoff {
                push_qcand(heap, &mut cutoff, r_k, d2, r2 as u32);
            }
            if d3 <= cutoff {
                push_qcand(heap, &mut cutoff, r_k, d3, r3 as u32);
            }
            i += 4;
        }
        while i < len {
            let r = rows[i] as usize;
            let d = sq8_l2_u8(&codes[r * dim..r * dim + dim], q_u8);
            if d <= cutoff {
                push_qcand(heap, &mut cutoff, r_k, d, r as u32);
            }
            i += 1;
        }
    } else {
        for &ru in rows {
            let d = sq8_row_dist(codes, zbits, true, zero_qdist, dim, ru as usize, q_u8);
            if d <= cutoff {
                push_qcand(heap, &mut cutoff, r_k, d, ru);
            }
        }
    }
    cands.clear();
    while let Some(c) = heap.pop() {
        cands.push(c.row);
    }
}

#[allow(clippy::too_many_arguments)]
fn scan_sq4_hot_rows_into(
    half: usize,
    is_cos: bool,
    zero_qdist: u64,
    codes: &[u8],
    zbits: &[u64],
    q_lo: &[u8],
    q_hi: &[u8],
    r_k: usize,
    rows: &[u32],
    heap: &mut BinaryHeap<QCand>,
    cands: &mut Vec<u32>,
) {
    heap.clear();
    let mut cutoff = u64::MAX;
    if !is_cos {
        let mut i = 0usize;
        let len = rows.len();
        while i + 4 <= len {
            let r0 = rows[i] as usize;
            let r1 = rows[i + 1] as usize;
            let r2 = rows[i + 2] as usize;
            let r3 = rows[i + 3] as usize;
            let d0 = sq4_l2_u8(&codes[r0 * half..r0 * half + half], q_lo, q_hi);
            let d1 = sq4_l2_u8(&codes[r1 * half..r1 * half + half], q_lo, q_hi);
            let d2 = sq4_l2_u8(&codes[r2 * half..r2 * half + half], q_lo, q_hi);
            let d3 = sq4_l2_u8(&codes[r3 * half..r3 * half + half], q_lo, q_hi);
            if d0 <= cutoff {
                push_qcand(heap, &mut cutoff, r_k, d0, r0 as u32);
            }
            if d1 <= cutoff {
                push_qcand(heap, &mut cutoff, r_k, d1, r1 as u32);
            }
            if d2 <= cutoff {
                push_qcand(heap, &mut cutoff, r_k, d2, r2 as u32);
            }
            if d3 <= cutoff {
                push_qcand(heap, &mut cutoff, r_k, d3, r3 as u32);
            }
            i += 4;
        }
        while i < len {
            let r = rows[i] as usize;
            let d = sq4_l2_u8(&codes[r * half..r * half + half], q_lo, q_hi);
            if d <= cutoff {
                push_qcand(heap, &mut cutoff, r_k, d, r as u32);
            }
            i += 1;
        }
    } else {
        for &ru in rows {
            let d = sq4_row_dist(
                codes,
                zbits,
                true,
                zero_qdist,
                half,
                ru as usize,
                q_lo,
                q_hi,
            );
            if d <= cutoff {
                push_qcand(heap, &mut cutoff, r_k, d, ru);
            }
        }
    }
    cands.clear();
    while let Some(c) = heap.pop() {
        cands.push(c.row);
    }
}

fn rerank_exact_f64_into(
    col: &VectorColumn,
    query: &[f32],
    metric: Metric,
    k: usize,
    cands: &mut Vec<u32>,
    exact: &mut Vec<ExactCand>,
    out: &mut Vec<Neighbor>,
) {
    cands.sort_unstable();
    cands.dedup();
    exact.clear();
    for &row in cands.iter() {
        let d = distance(metric, col.row(row as usize), query);
        exact.push(ExactCand { dist: d, row });
    }
    exact.sort_unstable();
    out.clear();
    for c in exact.iter().take(k) {
        out.push(Neighbor {
            row: c.row,
            distance: c.dist,
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn rerank_exact_f64_le_bytes_into(
    raw_bytes: &[u8],
    dim: usize,
    query: &[f32],
    metric: Metric,
    k: usize,
    cands: &mut Vec<u32>,
    exact: &mut Vec<ExactCand>,
    out: &mut Vec<Neighbor>,
) {
    cands.sort_unstable();
    cands.dedup();
    let row_stride = dim * 4;
    exact.clear();
    for &row in cands.iter() {
        let off = (row as usize) * row_stride;
        let d = distance_le_bytes(metric, &raw_bytes[off..off + row_stride], query);
        exact.push(ExactCand { dist: d, row });
    }
    exact.sort_unstable();
    out.clear();
    for c in exact.iter().take(k) {
        out.push(Neighbor {
            row: c.row,
            distance: c.dist,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::planner::probe_data_shape;
    use rulite_columns::{gen_embeddings, EMBED_SEED};

    fn to_le_bytes(col: &VectorColumn) -> Vec<u8> {
        let mut out = Vec::with_capacity(col.as_slice().len() * 4);
        for &v in col.as_slice() {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out
    }

    #[test]
    fn rulq1_roundtrip_sq4_and_sq8_are_byte_identical_both_metrics() {
        let col = gen_embeddings(4_096, 65, EMBED_SEED ^ 0xA11C);
        let raw = to_le_bytes(&col);
        let queries = gen_embeddings(8, 65, EMBED_SEED ^ 0xBEEF);
        let vec_cs = 0x1234_5678_9abc_def0u64;

        for metric in [Metric::L2Squared, Metric::Cosine] {
            let shape = probe_data_shape(&col, metric);
            let sq4 = Sq4Index::build(&col, metric).unwrap();
            let sq8 = Sq8Index::build(&col, metric).unwrap();

            let mut b4 = Vec::new();
            sq4.write_sidecar(&mut b4, vec_cs, shape).unwrap();
            let mut b8 = Vec::new();
            sq8.write_sidecar(&mut b8, vec_cs, shape).unwrap();

            let m4 = MappedSq4::from_backing(b4, col.len(), col.dim(), metric, vec_cs).unwrap();
            let m8 = MappedSq8::from_backing(b8, col.len(), col.dim(), metric, vec_cs).unwrap();
            m4.verify_checksum().unwrap();
            m8.verify_checksum().unwrap();
            assert_eq!(m4.shape(), shape);
            assert_eq!(m8.shape(), shape);
            if metric == Metric::L2Squared {
                assert_eq!(m4.heap_bytes(), 0);
                assert_eq!(m8.heap_bytes(), 0);
            }

            let mut scratch = QuantScratch::with_capacity(col.dim(), 64);
            let cap_before = scratch.capacity_bytes();
            let mut hot4 = Vec::with_capacity(10);
            let mut hot8 = Vec::with_capacity(10);

            for qi in 0..8 {
                let q = queries.row(qi);
                let ref4 = sq4
                    .search_filtered(&col, q, 10, metric, 64, None, RowFilter::All)
                    .unwrap();
                let map4 = m4
                    .search_filtered_le_bytes(
                        col.len(),
                        col.dim(),
                        &raw,
                        q,
                        10,
                        metric,
                        64,
                        None,
                        RowFilter::All,
                    )
                    .unwrap();
                assert_eq!(ref4.len(), map4.len());
                for (a, b) in ref4.iter().zip(map4.iter()) {
                    assert_eq!(a.row, b.row);
                    assert_eq!(a.distance.to_bits(), b.distance.to_bits());
                }

                m4.search_hot_with_scratch_le_bytes(
                    col.len(),
                    col.dim(),
                    &raw,
                    q,
                    10,
                    metric,
                    64,
                    RowFilter::All,
                    &mut scratch,
                    &mut hot4,
                )
                .unwrap();
                assert_eq!(hot4.len(), ref4.len());
                for (a, b) in ref4.iter().zip(hot4.iter()) {
                    assert_eq!(a.row, b.row);
                    assert_eq!(a.distance.to_bits(), b.distance.to_bits());
                }

                let ref8 = sq8
                    .search_filtered(&col, q, 10, metric, 64, None, RowFilter::All)
                    .unwrap();
                let map8 = m8
                    .search_filtered_le_bytes(
                        col.len(),
                        col.dim(),
                        &raw,
                        q,
                        10,
                        metric,
                        64,
                        None,
                        RowFilter::All,
                    )
                    .unwrap();
                assert_eq!(ref8.len(), map8.len());
                for (a, b) in ref8.iter().zip(map8.iter()) {
                    assert_eq!(a.row, b.row);
                    assert_eq!(a.distance.to_bits(), b.distance.to_bits());
                }

                m8.search_hot_with_scratch_le_bytes(
                    col.len(),
                    col.dim(),
                    &raw,
                    q,
                    10,
                    metric,
                    64,
                    RowFilter::All,
                    &mut scratch,
                    &mut hot8,
                )
                .unwrap();
                assert_eq!(hot8.len(), ref8.len());
                for (a, b) in ref8.iter().zip(hot8.iter()) {
                    assert_eq!(a.row, b.row);
                    assert_eq!(a.distance.to_bits(), b.distance.to_bits());
                }
            }
            assert_eq!(
                scratch.capacity_bytes(),
                cap_before,
                "hot-path scratch must never grow capacity"
            );
        }
    }

    #[test]
    fn rulq1_rejects_corrupt_stale_truncated_and_mismatched_sidecars() {
        let col = gen_embeddings(256, 32, EMBED_SEED);
        let shape = probe_data_shape(&col, Metric::L2Squared);
        let sq8 = Sq8Index::build(&col, Metric::L2Squared).unwrap();
        let vec_cs = 0xfeed_face_cafe_babeu64;
        let mut good = Vec::new();
        sq8.write_sidecar(&mut good, vec_cs, shape).unwrap();

        // 1. Truncated header
        assert!(matches!(
            MappedSq8::from_backing(good[..64].to_vec(), 256, 32, Metric::L2Squared, vec_cs),
            Err(QuantSidecarError::TruncatedHeader { got: 64 })
        ));
        // 2. Bad magic
        let mut bad_magic = good.clone();
        bad_magic[0] = b'X';
        assert!(matches!(
            MappedSq8::from_backing(bad_magic, 256, 32, Metric::L2Squared, vec_cs),
            Err(QuantSidecarError::BadMagic)
        ));
        // 3. Flipped header byte -> checksum mismatch
        let mut bad_hdr = good.clone();
        bad_hdr[35] ^= 0x01;
        assert!(matches!(
            MappedSq8::from_backing(bad_hdr, 256, 32, Metric::L2Squared, vec_cs),
            Err(QuantSidecarError::HeaderChecksumMismatch)
        ));
        // 4. Stale vec checksum
        assert!(matches!(
            MappedSq8::from_backing(good.clone(), 256, 32, Metric::L2Squared, vec_cs ^ 1),
            Err(QuantSidecarError::VecChecksumMismatch { .. })
        ));
        // 5. Wrong codec (Sq8 opened as Sq4)
        assert!(matches!(
            MappedSq4::from_backing(good.clone(), 256, 32, Metric::L2Squared, vec_cs),
            Err(QuantSidecarError::CodecMismatch { .. })
        ));
        // 6. Wrong metric
        assert!(matches!(
            MappedSq8::from_backing(good.clone(), 256, 32, Metric::Cosine, vec_cs),
            Err(QuantSidecarError::MetricMismatch { .. })
        ));
        // 7. Truncated payload
        let mut trunc = good.clone();
        trunc.pop();
        assert!(matches!(
            MappedSq8::from_backing(trunc, 256, 32, Metric::L2Squared, vec_cs),
            Err(QuantSidecarError::LengthMismatch { .. })
        ));
        // 8. Trailing garbage byte
        let mut extra = good.clone();
        extra.push(0);
        assert!(matches!(
            MappedSq8::from_backing(extra, 256, 32, Metric::L2Squared, vec_cs),
            Err(QuantSidecarError::LengthMismatch { .. })
        ));
        // 9. Flipped payload byte -> caught by explicit verify_checksum()
        let mut flip_payload = good.clone();
        flip_payload[RULQ_HEADER_LEN + 10] ^= 0x80;
        let mapped =
            MappedSq8::from_backing(flip_payload, 256, 32, Metric::L2Squared, vec_cs).unwrap();
        assert!(matches!(
            mapped.verify_checksum(),
            Err(QuantSidecarError::PayloadChecksumMismatch)
        ));
    }

    #[test]
    fn filtered_hot_search_parity_zero_alloc_adaptive_crossover_and_adversarial_rows() {
        let col = gen_embeddings(4_096, 128, EMBED_SEED ^ 0xF177);
        let raw = to_le_bytes(&col);
        let queries = gen_embeddings(8, 128, EMBED_SEED ^ 0xD00D);
        let vec_cs = 0x1234_5678_9abc_def0u64;

        // 1. Large sorted subset (~12.5% = 512 rows > rerank_k=48 -> quantized scan)
        let sorted_rows: Vec<u32> = (0..col.len() as u32).filter(|r| r % 8 == 3).collect();
        // 2. Small selective subset (20 rows <= rerank_k=48 -> adaptive exact crossover)
        let tiny_rows: Vec<u32> = (0..col.len() as u32).filter(|r| r % 200 == 7).collect();
        // 3. Adversarial unsorted + duplicate rows + ExcludeBitset
        let mut messy_rows = vec![3u32, 19, 11, 19, 3, 27, 35, 43, 51, 59, 67, 75, 83];
        messy_rows.extend((100..600u32).step_by(3).rev());
        let oob_rows = vec![3u32, 9999u32];
        let mut excl = vec![0u64; col.len().div_ceil(64)];
        excl[19 >> 6] |= 1u64 << (19 & 63);
        excl[100 >> 6] |= 1u64 << (100 & 63);
        let excl_filter = RowFilter::ExcludeBitset {
            words: &excl,
            excluded_count: 2,
        };

        for metric in [Metric::L2Squared, Metric::Cosine] {
            let shape = probe_data_shape(&col, metric);
            let sq8 = Sq8Index::build(&col, metric).unwrap();
            let sq4 = Sq4Index::build(&col, metric).unwrap();
            let mut b8 = Vec::new();
            let mut b4 = Vec::new();
            sq8.write_sidecar(&mut b8, vec_cs, shape).unwrap();
            sq4.write_sidecar(&mut b4, vec_cs, shape).unwrap();
            let m8 = MappedSq8::from_backing(b8, col.len(), col.dim(), metric, vec_cs).unwrap();
            let m4 = MappedSq4::from_backing(b4, col.len(), col.dim(), metric, vec_cs).unwrap();

            let mut scratch = QuantScratch::with_capacity_and_rows(128, 48, 1024);
            let mut out = Vec::with_capacity(16);
            let cap_before = scratch.capacity_bytes();

            for qi in 0..8 {
                let q = queries.row(qi);
                // Sorted subset: bit-identical to search_filtered_le_bytes AND 0 B growth!
                let ref8 = m8
                    .search_filtered_le_bytes(
                        col.len(),
                        col.dim(),
                        &raw,
                        q,
                        10,
                        metric,
                        48,
                        Some(&sorted_rows),
                        RowFilter::All,
                    )
                    .unwrap();
                m8.search_hot_filtered_with_scratch_le_bytes(
                    col.len(),
                    col.dim(),
                    &raw,
                    q,
                    10,
                    metric,
                    48,
                    &sorted_rows,
                    RowFilter::All,
                    &mut scratch,
                    &mut out,
                )
                .unwrap();
                assert_eq!(
                    out, ref8,
                    "MappedSq8 filtered hot must equal search_filtered"
                );

                let ref4 = m4
                    .search_filtered_le_bytes(
                        col.len(),
                        col.dim(),
                        &raw,
                        q,
                        10,
                        metric,
                        48,
                        Some(&sorted_rows),
                        RowFilter::All,
                    )
                    .unwrap();
                m4.search_hot_filtered_with_scratch_le_bytes(
                    col.len(),
                    col.dim(),
                    &raw,
                    q,
                    10,
                    metric,
                    48,
                    &sorted_rows,
                    RowFilter::All,
                    &mut scratch,
                    &mut out,
                )
                .unwrap();
                assert_eq!(
                    out, ref4,
                    "MappedSq4 filtered hot must equal search_filtered"
                );

                // Adaptive exact crossover (tiny_rows.len() <= rerank_k): 100% bit-exact vs nearest_k!
                let exact_tiny = nearest_k_le_bytes(
                    col.len(),
                    col.dim(),
                    &raw,
                    &NearestK {
                        vector_col: 0,
                        query: q.to_vec(),
                        k: 10,
                        metric,
                        filter: Some(tiny_rows.clone()),
                    },
                )
                .unwrap();
                m8.search_hot_filtered_with_scratch_le_bytes(
                    col.len(),
                    col.dim(),
                    &raw,
                    q,
                    10,
                    metric,
                    48,
                    &tiny_rows,
                    RowFilter::All,
                    &mut scratch,
                    &mut out,
                )
                .unwrap();
                assert_eq!(out, exact_tiny, "tiny filtered subset must be bit-exact");

                // Adversarial unsorted/duplicate/OOB + ExcludeBitset: matches search_filtered_le_bytes!
                let ref_messy = m8
                    .search_filtered_le_bytes(
                        col.len(),
                        col.dim(),
                        &raw,
                        q,
                        10,
                        metric,
                        48,
                        Some(&messy_rows),
                        excl_filter,
                    )
                    .unwrap();
                m8.search_hot_filtered_with_scratch_le_bytes(
                    col.len(),
                    col.dim(),
                    &raw,
                    q,
                    10,
                    metric,
                    48,
                    &messy_rows,
                    excl_filter,
                    &mut scratch,
                    &mut out,
                )
                .unwrap();
                assert_eq!(out, ref_messy);
                assert!(out.iter().all(|nb| nb.row != 19 && nb.row != 100));

                // Out-of-bounds row IDs MUST fail closed identically to search_filtered_le_bytes,
                // even when k == 0!
                for k_test in [10usize, 0usize] {
                    assert_eq!(
                        m8.search_hot_filtered_with_scratch_le_bytes(
                            col.len(),
                            col.dim(),
                            &raw,
                            q,
                            k_test,
                            metric,
                            48,
                            &oob_rows,
                            RowFilter::All,
                            &mut scratch,
                            &mut out,
                        ),
                        Err(VectorError::DimMismatch {
                            expected: col.len(),
                            got: 9999,
                        })
                    );
                }
            }
            assert_eq!(
                scratch.capacity_bytes(),
                cap_before,
                "filtered hot loop must cause 0 B scratch growth"
            );

            // Degenerate zero-norm Cosine query over filtered rows must match nearest_k_le_bytes.
            if metric == Metric::Cosine {
                let zero_q = vec![0.0f32; 128];
                let exact_z = nearest_k_le_bytes(
                    col.len(),
                    col.dim(),
                    &raw,
                    &NearestK {
                        vector_col: 0,
                        query: zero_q.clone(),
                        k: 10,
                        metric: Metric::Cosine,
                        filter: Some(sorted_rows.clone()),
                    },
                )
                .unwrap();
                m8.search_hot_filtered_with_scratch_le_bytes(
                    col.len(),
                    col.dim(),
                    &raw,
                    &zero_q,
                    10,
                    Metric::Cosine,
                    48,
                    &sorted_rows,
                    RowFilter::All,
                    &mut scratch,
                    &mut out,
                )
                .unwrap();
                assert_eq!(
                    out, exact_z,
                    "zero-norm Cosine filtered hot must be bit-exact"
                );
            }
        }
    }

    #[test]
    fn bq1_rulq1_roundtrip_hot_scratch_zero_growth_and_fail_closed() {
        let col = gen_embeddings(2_048, 128, EMBED_SEED ^ 0xB011);
        let raw: Vec<u8> = col
            .as_slice()
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        let queries = gen_embeddings(8, 128, EMBED_SEED ^ 0xB012);
        let vec_checksum = 0x1234_5678_9ABC_DEF0u64;
        let shape = DataShapeProfile {
            sample_rows: 2_048,
            probe_queries: 16,
            cluster_contrast: 1.8,
            contrast_p25: 1.6,
            est_lid: 12.0,
            outlier_ratio: 2.5,
            regime: DataRegime::Clustered,
        };
        let rows: Vec<u32> = (0..2_048u32).filter(|r| r % 3 == 1).collect();

        for metric in [Metric::L2Squared, Metric::Cosine] {
            let idx = Bq1Index::build(&col, metric).unwrap();
            let mut buf = Vec::new();
            write_bq1_sidecar(&mut buf, &idx, vec_checksum, shape).unwrap();

            let expected_len = RULQ_HEADER_LEN
                + 2_048 * 16
                + if metric == Metric::Cosine {
                    2_048usize.div_ceil(64) * 8
                } else {
                    0
                }
                + 128 * 4;
            assert_eq!(buf.len(), expected_len);

            let mb =
                MappedBq1::from_backing(buf.clone(), 2_048, 128, metric, vec_checksum).unwrap();
            mb.verify_checksum().unwrap();

            let mut scratch = QuantScratch::with_capacity_and_rows(128, 128, rows.len());
            let cap_before = scratch.capacity_bytes();
            let mut out = Vec::with_capacity(16);
            let mut out_f = Vec::with_capacity(16);

            for qi in 0..8 {
                let q = queries.row(qi);
                let ref_un = idx
                    .search_filtered_le_bytes(
                        2_048,
                        128,
                        &raw,
                        q,
                        10,
                        metric,
                        96,
                        None,
                        RowFilter::All,
                    )
                    .unwrap();
                mb.search_hot_with_scratch_le_bytes(
                    2_048,
                    128,
                    &raw,
                    q,
                    10,
                    metric,
                    96,
                    RowFilter::All,
                    &mut scratch,
                    &mut out,
                )
                .unwrap();
                assert_eq!(out, ref_un);

                let ref_f = idx
                    .search_filtered_le_bytes(
                        2_048,
                        128,
                        &raw,
                        q,
                        10,
                        metric,
                        96,
                        Some(&rows),
                        RowFilter::All,
                    )
                    .unwrap();
                mb.search_hot_filtered_with_scratch_le_bytes(
                    2_048,
                    128,
                    &raw,
                    q,
                    10,
                    metric,
                    96,
                    &rows,
                    RowFilter::All,
                    &mut scratch,
                    &mut out_f,
                )
                .unwrap();
                assert_eq!(out_f, ref_f);
            }
            assert_eq!(
                scratch.capacity_bytes(),
                cap_before,
                "BQ1 QuantScratch must have 0 B steady-state growth"
            );

            // Fail-closed corruption checks:
            // 1. Corrupt header byte -> HeaderChecksumMismatch
            let mut bad_hdr = buf.clone();
            bad_hdr[12] ^= 1;
            assert_eq!(
                MappedBq1::from_backing(bad_hdr, 2_048, 128, metric, vec_checksum).err(),
                Some(QuantSidecarError::HeaderChecksumMismatch)
            );
            // 2. Corrupt payload (means byte) -> verify_checksum fails
            let mut bad_means = buf.clone();
            let last = bad_means.len() - 1;
            bad_means[last] ^= 0x01;
            let mb_bad =
                MappedBq1::from_backing(bad_means, 2_048, 128, metric, vec_checksum).unwrap();
            assert_eq!(
                mb_bad.verify_checksum(),
                Err(QuantSidecarError::PayloadChecksumMismatch)
            );
            // 3. Truncated means -> LengthMismatch
            let trunc = buf[..buf.len() - 4].to_vec();
            assert!(matches!(
                MappedBq1::from_backing(trunc, 2_048, 128, metric, vec_checksum).err(),
                Some(QuantSidecarError::LengthMismatch { .. })
            ));
            // 4. Non-finite mean inside valid checksummed header -> InvalidBounds
            let mut nan_buf = buf.clone();
            let mean0_off = nan_buf.len() - 128 * 4;
            nan_buf[mean0_off..mean0_off + 4].copy_from_slice(&f32::NAN.to_le_bytes());
            let new_ph = fnv1a_update(FNV_OFFSET, &nan_buf[RULQ_HEADER_LEN..]);
            nan_buf[112..120].copy_from_slice(&new_ph.to_le_bytes());
            let new_hh = fnv1a_update(FNV_OFFSET, &nan_buf[0..120]);
            nan_buf[120..128].copy_from_slice(&new_hh.to_le_bytes());
            assert_eq!(
                MappedBq1::from_backing(nan_buf, 2_048, 128, metric, vec_checksum).err(),
                Some(QuantSidecarError::InvalidBounds)
            );
        }
    }
}
