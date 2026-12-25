//! Async & sync byte-range Parquet reader with footer-first metadata parsing,
//! column projection, row-group min/max zone-map pruning, and coalesced range
//! fetching (issue #229).
//!
//! Designed for stateless object stores (Cloudflare R2, S3 / HTTP `Range`,
//! browser Fetch) and local files with **zero** async-runtime dependencies
//! (`std::future::Future` only) and full `wasm32` compatibility.

use std::cell::RefCell;
use std::future::Future;
use std::io::{Cursor, Read, Seek, SeekFrom};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::Instant;

use bytes::Bytes;
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use parquet::arrow::ProjectionMask;
use parquet::file::metadata::{ParquetMetaData, ParquetMetaDataReader};
use parquet::file::reader::{ChunkReader, Length};
use parquet::file::statistics::Statistics;
use rulite_store::{ColKind, ColumnDef, Store};

use crate::{decode_batches, fmt_err, publish, InCol, InTable, IxError, Result};

/// Default tail prefetch size (64 KiB) for footer-first Parquet metadata reads.
/// Most Parquet footers fit inside 64 KiB, completing metadata discovery in 1 Range request.
pub const DEFAULT_FOOTER_PREFETCH: usize = 64 * 1024;

/// Default maximum gap (16 KiB) between adjacent projected column chunks to
/// coalesce into a single Range request.
pub const DEFAULT_COALESCE_GAP: u64 = 16 * 1024;

/// Platform-agnostic async byte-range reader (#229).
///
/// Implementations may wrap Cloudflare R2 bindings (`bucket.get(key, { range })`),
/// HTTP `Range: bytes=start-end` clients, in-memory `Bytes`, or local files.
pub trait AsyncRangeReader {
    /// Total byte length of the object.
    fn byte_len(&self) -> u64;

    /// Read exact bytes in `[offset, offset + len)`.
    fn read_range(&self, offset: u64, len: usize) -> impl Future<Output = Result<Bytes>> + '_;

    /// Read multiple non-overlapping byte ranges (default executes sequentially;
    /// HTTP/2 or R2 implementations can override to issue concurrent requests).
    fn read_ranges<'a>(
        &'a self,
        ranges: &'a [(u64, usize)],
    ) -> impl Future<Output = Result<Vec<Bytes>>> + 'a {
        async move {
            let mut out = Vec::with_capacity(ranges.len());
            for &(offset, len) in ranges {
                out.push(self.read_range(offset, len).await?);
            }
            Ok(out)
        }
    }
}

/// Synchronous byte-range reader for local files and in-memory buffers.
pub trait RangeReader {
    fn byte_len(&self) -> u64;
    fn read_range(&self, offset: u64, len: usize) -> Result<Bytes>;
}

/// Adapter exposing any [`RangeReader`] as an [`AsyncRangeReader`] whose
/// futures resolve immediately (zero runtime overhead).
pub struct SyncRangeAdapter<'a, R: RangeReader + ?Sized>(pub &'a R);

impl<R: RangeReader + ?Sized> AsyncRangeReader for SyncRangeAdapter<'_, R> {
    fn byte_len(&self) -> u64 {
        self.0.byte_len()
    }

    fn read_range(&self, offset: u64, len: usize) -> impl Future<Output = Result<Bytes>> + '_ {
        std::future::ready(self.0.read_range(offset, len))
    }
}

/// In-memory [`RangeReader`] / [`AsyncRangeReader`] over [`Bytes`].
#[derive(Clone)]
pub struct BytesRangeReader {
    data: Bytes,
}

impl BytesRangeReader {
    pub fn new(data: Bytes) -> Self {
        Self { data }
    }
}

impl RangeReader for BytesRangeReader {
    fn byte_len(&self) -> u64 {
        self.data.len() as u64
    }

    fn read_range(&self, offset: u64, len: usize) -> Result<Bytes> {
        let start = usize::try_from(offset)
            .map_err(|_| fmt_err(format!("range offset overflow: {offset}")))?;
        let end = start
            .checked_add(len)
            .ok_or_else(|| fmt_err(format!("range length overflow: {offset} + {len}")))?;
        if end > self.data.len() {
            return Err(fmt_err(format!(
                "range [{start}..{end}) out of bounds for {} bytes",
                self.data.len()
            )));
        }
        Ok(self.data.slice(start..end))
    }
}

impl AsyncRangeReader for BytesRangeReader {
    fn byte_len(&self) -> u64 {
        RangeReader::byte_len(self)
    }

    fn read_range(&self, offset: u64, len: usize) -> impl Future<Output = Result<Bytes>> + '_ {
        std::future::ready(RangeReader::read_range(self, offset, len))
    }
}

/// Local-file [`RangeReader`] using `seek` + `read_exact` (never reads the whole file).
pub struct FileRangeReader {
    file: RefCell<std::fs::File>,
    len: u64,
}

impl FileRangeReader {
    pub fn new(file: std::fs::File) -> Result<Self> {
        let len = file
            .metadata()
            .map_err(|e| fmt_err(format!("stat parquet file: {e}")))?
            .len();
        Ok(Self {
            file: RefCell::new(file),
            len,
        })
    }
}

impl RangeReader for FileRangeReader {
    fn byte_len(&self) -> u64 {
        self.len
    }

    fn read_range(&self, offset: u64, len: usize) -> Result<Bytes> {
        let end = offset
            .checked_add(len as u64)
            .ok_or_else(|| fmt_err(format!("range overflow: {offset} + {len}")))?;
        if end > self.len {
            return Err(fmt_err(format!(
                "range [{offset}..{end}) out of bounds for {} bytes",
                self.len
            )));
        }
        let mut f = self.file.borrow_mut();
        f.seek(SeekFrom::Start(offset))
            .map_err(|e| fmt_err(format!("seek {offset}: {e}")))?;
        let mut buf = vec![0u8; len];
        f.read_exact(&mut buf)
            .map_err(|e| fmt_err(format!("read_exact {len} @ {offset}: {e}")))?;
        Ok(Bytes::from(buf))
    }
}

/// Instrumented wrapper counting exact Range requests and bytes fetched.
pub struct CountingRangeReader<R> {
    inner: R,
    requests: AtomicU64,
    bytes_read: AtomicU64,
}

impl<R> CountingRangeReader<R> {
    pub fn new(inner: R) -> Self {
        Self {
            inner,
            requests: AtomicU64::new(0),
            bytes_read: AtomicU64::new(0),
        }
    }

    pub fn requests(&self) -> u64 {
        self.requests.load(Ordering::Relaxed)
    }

    pub fn bytes_read(&self) -> u64 {
        self.bytes_read.load(Ordering::Relaxed)
    }

    pub fn inner(&self) -> &R {
        &self.inner
    }
}

impl<R: RangeReader> RangeReader for CountingRangeReader<R> {
    fn byte_len(&self) -> u64 {
        self.inner.byte_len()
    }

    fn read_range(&self, offset: u64, len: usize) -> Result<Bytes> {
        let b = self.inner.read_range(offset, len)?;
        self.requests.fetch_add(1, Ordering::Relaxed);
        self.bytes_read.fetch_add(b.len() as u64, Ordering::Relaxed);
        Ok(b)
    }
}

impl<R: AsyncRangeReader> AsyncRangeReader for CountingRangeReader<R> {
    fn byte_len(&self) -> u64 {
        self.inner.byte_len()
    }

    async fn read_range(&self, offset: u64, len: usize) -> Result<Bytes> {
        let b = self.inner.read_range(offset, len).await?;
        self.requests.fetch_add(1, Ordering::Relaxed);
        self.bytes_read.fetch_add(b.len() as u64, Ordering::Relaxed);
        Ok(b)
    }
}

/// Numeric zone-map predicate evaluated against Parquet row-group column min/max
/// statistics. Row groups whose `[min, max]` interval is strictly disjoint from
/// the predicate are pruned BEFORE any column chunk bytes are fetched.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RangePred {
    Eq(f64),
    Gt(f64),
    Ge(f64),
    Lt(f64),
    Le(f64),
    Between(f64, f64),
}

/// One column filter for row-group zone-map pruning.
#[derive(Clone, Debug, PartialEq)]
pub struct RowGroupFilter {
    pub column: String,
    pub pred: RangePred,
}

/// Options controlling footer-first Parquet range reads.
#[derive(Clone, Debug)]
pub struct ParquetRangeOptions<'a> {
    /// Optional column name projection. `None` reads all columns.
    pub columns: Option<&'a [&'a str]>,
    /// Row-group min/max pruning filters (ANDed). Row groups lacking statistics
    /// are conservatively kept (fail-open, never false-pruned).
    pub filters: &'a [RowGroupFilter],
    /// Initial tail prefetch bytes for the Parquet footer (default 64 KiB).
    pub footer_prefetch: usize,
    /// Maximum byte gap between adjacent projected chunks to coalesce into one
    /// Range request (default 16 KiB).
    pub coalesce_gap: u64,
    /// Optional Arrow decode batch size (default 65,536).
    pub batch_size: usize,
}

impl Default for ParquetRangeOptions<'_> {
    fn default() -> Self {
        Self {
            columns: None,
            filters: &[],
            footer_prefetch: DEFAULT_FOOTER_PREFETCH,
            coalesce_gap: DEFAULT_COALESCE_GAP,
            batch_size: 65_536,
        }
    }
}

/// Telemetry returned by [`read_parquet_range_async`] and [`read_parquet_range`].
#[derive(Clone, Debug)]
pub struct RangeReadStats {
    pub total_row_groups: usize,
    pub kept_row_groups: usize,
    pub pruned_row_groups: usize,
    pub total_columns: usize,
    pub projected_columns: usize,
    pub range_requests: u64,
    pub bytes_read: u64,
    pub file_bytes: u64,
    pub compute_ms: f64,
}

/// Decoded columnar result of a projected/pruned Parquet range read.
#[derive(Debug)]
pub enum RangeColumn {
    F64(Vec<f64>),
    Text(Vec<String>),
}

impl RangeColumn {
    pub fn len(&self) -> usize {
        match self {
            RangeColumn::F64(v) => v.len(),
            RangeColumn::Text(v) => v.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn as_f64(&self) -> Option<&[f64]> {
        match self {
            RangeColumn::F64(v) => Some(v),
            RangeColumn::Text(_) => None,
        }
    }

    pub fn as_text(&self) -> Option<&[String]> {
        match self {
            RangeColumn::Text(v) => Some(v),
            RangeColumn::F64(_) => None,
        }
    }
}

/// Output of [`read_parquet_range_async`] / [`read_parquet_range`].
#[derive(Debug)]
pub struct ParquetRangeResult {
    pub defs: Vec<ColumnDef>,
    pub columns: Vec<RangeColumn>,
    pub rows: usize,
    pub stats: RangeReadStats,
}

/// Minimal `ChunkReader` serving only the pre-fetched coalesced byte ranges.
/// Any read outside fetched ranges fails cleanly with `ParquetError::General`
/// rather than touching the whole file.
#[derive(Clone)]
struct SparseChunkReader {
    file_len: u64,
    /// Sorted, non-overlapping `(start_offset, bytes)` chunks.
    chunks: Arc<Vec<(u64, Bytes)>>,
}

impl Length for SparseChunkReader {
    fn len(&self) -> u64 {
        self.file_len
    }
}

impl ChunkReader for SparseChunkReader {
    type T = Cursor<Bytes>;

    fn get_read(&self, start: u64) -> parquet::errors::Result<Self::T> {
        for (off, data) in self.chunks.iter() {
            let end = off.saturating_add(data.len() as u64);
            if start >= *off && start < end {
                let rel = (start - *off) as usize;
                return Ok(Cursor::new(data.slice(rel..)));
            }
        }
        Err(parquet::errors::ParquetError::General(format!(
            "sparse chunk reader: offset {start} not fetched"
        )))
    }

    fn get_bytes(&self, start: u64, length: usize) -> parquet::errors::Result<Bytes> {
        let req_end = start.saturating_add(length as u64);
        for (off, data) in self.chunks.iter() {
            let end = off.saturating_add(data.len() as u64);
            if start >= *off && req_end <= end {
                let rel = (start - *off) as usize;
                return Ok(data.slice(rel..rel + length));
            }
        }
        Err(parquet::errors::ParquetError::General(format!(
            "sparse chunk reader: range [{start}..{req_end}) not fetched"
        )))
    }
}

/// Parse Parquet footer metadata using 1 tail Range request when the prefetch
/// covers the whole file, plus a 4-byte header-magic check when it does not
/// (and 1 more Range request if the footer exceeds `footer_prefetch`).
/// Fail-closed on bad leading/trailing magic, truncated or oversized reads,
/// or invalid footer lengths.
pub async fn read_parquet_metadata_async<R: AsyncRangeReader + ?Sized>(
    reader: &R,
    footer_prefetch: usize,
) -> Result<(ParquetMetaData, u64, u64)> {
    let (metadata, _header_verified, requests, bytes_read) =
        read_parquet_metadata_inner(reader, footer_prefetch, false).await?;
    Ok((metadata, requests, bytes_read))
}

async fn read_parquet_metadata_inner<R: AsyncRangeReader + ?Sized>(
    reader: &R,
    footer_prefetch: usize,
    defer_header_check: bool,
) -> Result<(ParquetMetaData, bool, u64, u64)> {
    let file_len = reader.byte_len();
    if file_len < 12 {
        return Err(fmt_err(format!(
            "parquet file too short ({file_len} bytes, minimum 12)"
        )));
    }
    let tail_len = (file_len as usize).min(footer_prefetch.max(8));
    let tail_off = file_len - tail_len as u64;
    let tail = reader.read_range(tail_off, tail_len).await?;
    let mut requests = 1u64;
    let mut bytes_read = tail.len() as u64;

    if tail.len() != tail_len || &tail[tail_len - 4..] != b"PAR1" {
        return Err(fmt_err("invalid parquet footer magic (expected PAR1)"));
    }
    let meta_len = u32::from_le_bytes(tail[tail_len - 8..tail_len - 4].try_into().unwrap()) as u64;
    let footer_total = meta_len
        .checked_add(8)
        .ok_or_else(|| fmt_err("parquet metadata length overflow"))?;
    if footer_total > file_len - 4 {
        return Err(fmt_err(format!(
            "parquet footer length {footer_total} exceeds file size {file_len} (minus 4-byte header magic)"
        )));
    }
    // Verify leading 4-byte PAR1 magic (already inside `tail` when `tail_off == 0`).
    // Callers of `read_parquet_range_async` may defer this check so `(0, 4)`
    // coalesces into the first data Range fetch, saving 1 RTT.
    let header_verified = if tail_off == 0 {
        if &tail[..4] != b"PAR1" {
            return Err(fmt_err("invalid parquet header magic (expected PAR1)"));
        }
        true
    } else if defer_header_check {
        false
    } else {
        let head = reader.read_range(0, 4).await?;
        requests += 1;
        bytes_read += head.len() as u64;
        if head.len() != 4 || &head[..] != b"PAR1" {
            return Err(fmt_err("invalid parquet header magic (expected PAR1)"));
        }
        true
    };

    let meta_bytes = if footer_total <= tail_len as u64 {
        let meta_start = tail_len - footer_total as usize;
        tail.slice(meta_start..tail_len - 8)
    } else {
        let expected_len = meta_len as usize;
        let meta_off = file_len - footer_total;
        let fetched = reader.read_range(meta_off, expected_len).await?;
        requests += 1;
        bytes_read += fetched.len() as u64;
        if fetched.len() != expected_len {
            return Err(fmt_err(format!(
                "parquet metadata range length mismatch (expected {expected_len}, got {})",
                fetched.len()
            )));
        }
        fetched
    };

    let metadata = ParquetMetaDataReader::decode_metadata(&meta_bytes)?;
    Ok((metadata, header_verified, requests, bytes_read))
}

/// Soundly convert `i64` to an `f64` lower bound (`out <= v`).
/// Uses `i128` comparison so `i64::MAX` (whose `as f64` rounds up to `2^63`)
/// is never masked by saturating `f64 as i64`.
fn i64_to_f64_floor(v: i64) -> f64 {
    let f = v as f64;
    if (f as i128) > (v as i128) {
        f.next_down()
    } else {
        f
    }
}

/// Soundly convert `i64` to an `f64` upper bound (`out >= v`).
fn i64_to_f64_ceil(v: i64) -> f64 {
    let f = v as f64;
    if (f as i128) < (v as i128) {
        f.next_up()
    } else {
        f
    }
}

fn stats_min_max_f64(stats: &Statistics) -> Option<(f64, f64)> {
    match stats {
        Statistics::Double(s) => Some((*s.min_opt()?, *s.max_opt()?)),
        Statistics::Float(s) => Some((*s.min_opt()? as f64, *s.max_opt()? as f64)),
        Statistics::Int64(s) => Some((
            i64_to_f64_floor(*s.min_opt()?),
            i64_to_f64_ceil(*s.max_opt()?),
        )),
        Statistics::Int32(s) => Some((*s.min_opt()? as f64, *s.max_opt()? as f64)),
        _ => None,
    }
}

fn interval_may_match(min: f64, max: f64, pred: RangePred) -> bool {
    if min.is_nan() || max.is_nan() {
        return true;
    }
    match pred {
        RangePred::Eq(v) => !v.is_nan() && v >= min && v <= max,
        RangePred::Gt(v) => !v.is_nan() && max > v,
        RangePred::Ge(v) => !v.is_nan() && max >= v,
        RangePred::Lt(v) => !v.is_nan() && min < v,
        RangePred::Le(v) => !v.is_nan() && min <= v,
        RangePred::Between(lo, hi) => !lo.is_nan() && !hi.is_nan() && max >= lo && min <= hi,
    }
}

fn coalesce_ranges(mut raw: Vec<(u64, u64)>, max_gap: u64) -> Vec<(u64, usize)> {
    if raw.is_empty() {
        return Vec::new();
    }
    raw.sort_unstable_by_key(|&(off, _)| off);
    let mut merged: Vec<(u64, u64)> = Vec::with_capacity(raw.len());
    for (start, len) in raw {
        if len == 0 {
            continue;
        }
        let end = start.saturating_add(len);
        if let Some(last) = merged.last_mut() {
            if start <= last.1.saturating_add(max_gap) {
                if end > last.1 {
                    last.1 = end;
                }
                continue;
            }
        }
        merged.push((start, end));
    }
    merged
        .into_iter()
        .map(|(s, e)| (s, (e - s) as usize))
        .collect()
}

/// Footer-first async Parquet range read with column projection, row-group
/// zone-map pruning, and coalesced byte-range fetching (#229).
pub async fn read_parquet_range_async<R: AsyncRangeReader + ?Sized>(
    reader: &R,
    opts: &ParquetRangeOptions<'_>,
) -> Result<ParquetRangeResult> {
    let t0 = Instant::now();
    let file_bytes = reader.byte_len();
    let (metadata, header_verified, mut range_requests, mut bytes_read) =
        read_parquet_metadata_inner(reader, opts.footer_prefetch, true).await?;

    let parquet_schema = metadata.file_metadata().schema_descr();
    let total_columns = parquet_schema.num_columns();
    let col_names: Vec<String> = (0..total_columns)
        .map(|i| parquet_schema.column(i).name().to_string())
        .collect();

    // Resolve projected leaf column indices.
    let proj_indices: Vec<usize> = match opts.columns {
        None => (0..total_columns).collect(),
        Some(wanted) => {
            if wanted.is_empty() {
                return Err(fmt_err(
                    "parquet projection must select at least one column",
                ));
            }
            let mut idxs = Vec::with_capacity(wanted.len());
            for &name in wanted {
                let Some(pos) = col_names.iter().position(|c| c == name) else {
                    return Err(fmt_err(format!("unknown parquet column {name:?}")));
                };
                if !idxs.contains(&pos) {
                    idxs.push(pos);
                }
            }
            idxs
        }
    };

    // Resolve row-group filter column indices once.
    let mut resolved_filters: Vec<(usize, RangePred)> = Vec::with_capacity(opts.filters.len());
    for f in opts.filters {
        let Some(pos) = col_names.iter().position(|c| *c == f.column) else {
            return Err(fmt_err(format!(
                "unknown parquet filter column {:?}",
                f.column
            )));
        };
        resolved_filters.push((pos, f.pred));
    }

    // Evaluate row-group zone-map pruning using footer statistics ONLY (0 data reads).
    let total_row_groups = metadata.num_row_groups();
    let mut kept_rgs: Vec<usize> = Vec::with_capacity(total_row_groups);
    for rg_idx in 0..total_row_groups {
        let rg = metadata.row_group(rg_idx);
        let mut keep = true;
        for &(col_idx, pred) in &resolved_filters {
            if let Some(stats) = rg.column(col_idx).statistics() {
                if let Some((min, max)) = stats_min_max_f64(stats) {
                    if !interval_may_match(min, max, pred) {
                        keep = false;
                        break;
                    }
                }
            }
        }
        if keep {
            kept_rgs.push(rg_idx);
        }
    }
    let pruned_row_groups = total_row_groups - kept_rgs.len();

    // Fast path: all row groups pruned -> zero column data Range requests!
    if kept_rgs.is_empty() {
        if !header_verified {
            let head = reader.read_range(0, 4).await?;
            range_requests += 1;
            bytes_read += head.len() as u64;
            if head.len() != 4 || &head[..] != b"PAR1" {
                return Err(fmt_err("invalid parquet header magic (expected PAR1)"));
            }
        }
        let arrow_schema = parquet::arrow::parquet_to_arrow_schema(
            parquet_schema,
            metadata.file_metadata().key_value_metadata(),
        )?;
        let mut defs = Vec::with_capacity(proj_indices.len());
        let mut columns = Vec::with_capacity(proj_indices.len());
        for &ci in &proj_indices {
            let field = arrow_schema.field(ci);
            if matches!(
                field.data_type(),
                arrow_schema::DataType::Utf8 | arrow_schema::DataType::LargeUtf8
            ) {
                defs.push(ColumnDef {
                    name: field.name().clone(),
                    kind: ColKind::Text,
                });
                columns.push(RangeColumn::Text(Vec::new()));
            } else {
                defs.push(ColumnDef {
                    name: field.name().clone(),
                    kind: ColKind::F64,
                });
                columns.push(RangeColumn::F64(Vec::new()));
            }
        }
        return Ok(ParquetRangeResult {
            defs,
            columns,
            rows: 0,
            stats: RangeReadStats {
                total_row_groups,
                kept_row_groups: 0,
                pruned_row_groups,
                total_columns,
                projected_columns: proj_indices.len(),
                range_requests,
                bytes_read,
                file_bytes,
                compute_ms: t0.elapsed().as_secs_f64() * 1e3,
            },
        });
    }

    // Collect exact byte ranges for ONLY (kept row groups × projected columns), then coalesce.
    // When leading PAR1 was not inside the tail prefetch, include `(0, 4)` so it merges
    // into the first data fetch whenever within `opts.coalesce_gap` (saving 1 RTT).
    let mut raw_ranges: Vec<(u64, u64)> =
        Vec::with_capacity(kept_rgs.len() * proj_indices.len() + usize::from(!header_verified));
    if !header_verified {
        raw_ranges.push((0, 4));
    }
    for &rg_idx in &kept_rgs {
        let rg = metadata.row_group(rg_idx);
        for &ci in &proj_indices {
            let (off, len) = rg.column(ci).byte_range();
            raw_ranges.push((off, len));
        }
    }
    let coalesced = coalesce_ranges(raw_ranges, opts.coalesce_gap);
    let fetched = reader.read_ranges(&coalesced).await?;
    if fetched.len() != coalesced.len() {
        return Err(fmt_err(format!(
            "parquet read_ranges count mismatch (expected {}, got {})",
            coalesced.len(),
            fetched.len()
        )));
    }
    range_requests += coalesced.len() as u64;
    for b in &fetched {
        bytes_read += b.len() as u64;
    }

    let chunks: Vec<(u64, Bytes)> = coalesced
        .into_iter()
        .map(|(off, _)| off)
        .zip(fetched)
        .collect();
    if !header_verified {
        let valid_header = chunks
            .first()
            .is_some_and(|(off, bytes)| *off == 0 && bytes.len() >= 4 && &bytes[..4] == b"PAR1");
        if !valid_header {
            return Err(fmt_err("invalid parquet header magic (expected PAR1)"));
        }
    }
    let sparse = SparseChunkReader {
        file_len: file_bytes,
        chunks: Arc::new(chunks),
    };

    let mask = ProjectionMask::leaves(parquet_schema, proj_indices.iter().copied());
    let arrow_meta = parquet::arrow::arrow_reader::ArrowReaderMetadata::try_new(
        Arc::new(metadata),
        Default::default(),
    )?;
    let builder = ParquetRecordBatchReaderBuilder::new_with_metadata(sparse, arrow_meta)
        .with_projection(mask)
        .with_row_groups(kept_rgs.clone())
        .with_batch_size(opts.batch_size.max(1));
    let batch_reader = builder.build()?;
    let mut batches = Vec::new();
    for b in batch_reader {
        batches.push(b?);
    }

    let InTable { defs, cols } = decode_batches(&batches)?;
    let rows = cols
        .first()
        .map(|c| match c {
            InCol::F64(v) => v.len(),
            InCol::Text(v) => v.len(),
        })
        .unwrap_or(0);
    let columns_raw: Vec<RangeColumn> = cols
        .into_iter()
        .map(|c| match c {
            InCol::F64(v) => RangeColumn::F64(v),
            InCol::Text(v) => RangeColumn::Text(v),
        })
        .collect();
    // `ProjectionMask::leaves` returns columns in file/schema order; reorder
    // back to the caller's requested `proj_indices` order to match the
    // all-pruned fast path.
    if defs.len() != proj_indices.len() || columns_raw.len() != proj_indices.len() {
        return Err(fmt_err(format!(
            "parquet projection width mismatch: expected {} columns, got {} defs / {} cols",
            proj_indices.len(),
            defs.len(),
            columns_raw.len()
        )));
    }
    let (defs, columns) = if proj_indices.windows(2).all(|w| w[0] < w[1]) {
        (defs, columns_raw)
    } else {
        let mut sorted_proj = proj_indices.clone();
        sorted_proj.sort_unstable();
        let mut defs_opt: Vec<Option<ColumnDef>> = defs.into_iter().map(Some).collect();
        let mut cols_opt: Vec<Option<RangeColumn>> = columns_raw.into_iter().map(Some).collect();
        let mut out_defs = Vec::with_capacity(proj_indices.len());
        let mut out_cols = Vec::with_capacity(proj_indices.len());
        for &ci in &proj_indices {
            let pos = sorted_proj
                .binary_search(&ci)
                .map_err(|_| fmt_err("parquet projection index missing from sorted projection"))?;
            out_defs.push(
                defs_opt[pos]
                    .take()
                    .ok_or_else(|| fmt_err("duplicate parquet projection index"))?,
            );
            out_cols.push(
                cols_opt[pos]
                    .take()
                    .ok_or_else(|| fmt_err("duplicate parquet projection index"))?,
            );
        }
        (out_defs, out_cols)
    };

    Ok(ParquetRangeResult {
        defs,
        columns,
        rows,
        stats: RangeReadStats {
            total_row_groups,
            kept_row_groups: kept_rgs.len(),
            pruned_row_groups,
            total_columns,
            projected_columns: proj_indices.len(),
            range_requests,
            bytes_read,
            file_bytes,
            compute_ms: t0.elapsed().as_secs_f64() * 1e3,
        },
    })
}

/// Zero-dependency executor for immediately-ready futures (used by sync wrappers).
fn poll_ready<F: Future>(fut: F) -> F::Output {
    let mut cx = Context::from_waker(Waker::noop());
    let mut fut = Box::pin(fut);
    match Pin::as_mut(&mut fut).poll(&mut cx) {
        Poll::Ready(out) => out,
        Poll::Pending => panic!("sync RangeReader future unexpectedly returned Pending"),
    }
}

/// Synchronous wrapper around [`read_parquet_range_async`] for any [`RangeReader`].
pub fn read_parquet_range<R: RangeReader + ?Sized>(
    reader: &R,
    opts: &ParquetRangeOptions<'_>,
) -> Result<ParquetRangeResult> {
    let adapter = SyncRangeAdapter(reader);
    poll_ready(read_parquet_range_async(&adapter, opts))
}

/// Async import of a projected/pruned Parquet object directly into a `rulite-store`
/// table in one atomic commit.
pub async fn import_parquet_range_async<R: AsyncRangeReader + ?Sized>(
    store: &Store,
    id: u64,
    name: &str,
    reader: &R,
    opts: &ParquetRangeOptions<'_>,
) -> Result<(u64, RangeReadStats)> {
    let res = read_parquet_range_async(reader, opts).await?;
    let cols = res
        .columns
        .into_iter()
        .map(|c| match c {
            RangeColumn::F64(v) => InCol::F64(v),
            RangeColumn::Text(v) => InCol::Text(v),
        })
        .collect();
    let epoch = publish(
        store,
        id,
        name,
        InTable {
            defs: res.defs,
            cols,
        },
        true,
    )?;
    Ok((epoch, res.stats))
}

/// Synchronous import of a projected/pruned Parquet object directly into a `rulite-store` table.
pub fn import_parquet_range<R: RangeReader + ?Sized>(
    store: &Store,
    id: u64,
    name: &str,
    reader: &R,
    opts: &ParquetRangeOptions<'_>,
) -> Result<(u64, RangeReadStats)> {
    let adapter = SyncRangeAdapter(reader);
    poll_ready(import_parquet_range_async(store, id, name, &adapter, opts))
}

impl From<std::io::Error> for IxError {
    fn from(e: std::io::Error) -> Self {
        IxError::Format(format!("io: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow_array::{Float64Array, Int64Array, RecordBatch, StringArray};
    use arrow_schema::{DataType, Field, Schema};
    use parquet::arrow::arrow_writer::ArrowWriter;

    fn build_parquet(ids: Vec<i64>, rg_keys: Vec<f64>, tags: Vec<&str>) -> Bytes {
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("rg_key", DataType::Float64, false),
            Field::new("tag", DataType::Utf8, false),
        ]));
        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(Int64Array::from(ids)),
                Arc::new(Float64Array::from(rg_keys)),
                Arc::new(StringArray::from(tags)),
            ],
        )
        .unwrap();
        let mut buf = Vec::new();
        let mut writer = ArrowWriter::try_new(&mut buf, schema, None).unwrap();
        writer.write(&batch).unwrap();
        writer.close().unwrap();
        Bytes::from(buf)
    }

    struct TamperedRangeReader {
        inner: BytesRangeReader,
        head_extra: Option<Vec<u8>>,
        head_trim: usize,
        meta_extra: Option<Vec<u8>>,
        meta_trim: usize,
    }

    impl AsyncRangeReader for TamperedRangeReader {
        fn byte_len(&self) -> u64 {
            RangeReader::byte_len(&self.inner)
        }

        async fn read_range(&self, offset: u64, len: usize) -> Result<Bytes> {
            let b = RangeReader::read_range(&self.inner, offset, len)?;
            let is_head = offset == 0 && len == 4;
            let is_tail = offset + len as u64 == RangeReader::byte_len(&self.inner);
            if is_head {
                if self.head_trim > 0 {
                    return Ok(b.slice(..b.len().saturating_sub(self.head_trim)));
                }
                if let Some(extra) = &self.head_extra {
                    let mut v = b.to_vec();
                    v.extend_from_slice(extra);
                    return Ok(Bytes::from(v));
                }
            }
            if !is_head && !is_tail {
                if self.meta_trim > 0 {
                    return Ok(b.slice(..b.len().saturating_sub(self.meta_trim)));
                }
                if let Some(extra) = &self.meta_extra {
                    let mut v = b.to_vec();
                    v.extend_from_slice(extra);
                    return Ok(Bytes::from(v));
                }
            }
            Ok(b)
        }
    }

    #[test]
    fn rejects_corrupt_leading_parquet_magic_full_and_small_prefetch() {
        let small = build_parquet(vec![1, 2], vec![10.0, 20.0], vec!["a", "b"]);
        assert!(small.len() < DEFAULT_FOOTER_PREFETCH);

        // Valid small file fits in 1 tail prefetch: header magic checked with 0 extra requests.
        let ok_res = read_parquet_range(
            &BytesRangeReader::new(small.clone()),
            &ParquetRangeOptions {
                filters: &[RowGroupFilter {
                    column: "rg_key".into(),
                    pred: RangePred::Gt(100.0),
                }],
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(ok_res.rows, 0);
        assert_eq!(ok_res.stats.range_requests, 1);

        // Corrupt leading magic on small file (`tail_off == 0`).
        let mut bad_small = small.to_vec();
        bad_small[0] = b'X';
        assert!(read_parquet_range(
            &BytesRangeReader::new(Bytes::from(bad_small)),
            &ParquetRangeOptions::default()
        )
        .is_err());

        // Large file (> DEFAULT_FOOTER_PREFETCH) so `tail_off > 0` even at default prefetch.
        let n = 12_000usize;
        let large = build_parquet(
            (0..n as i64).collect(),
            (0..n).map(|i| i as f64).collect(),
            vec!["payload_tag_value"; n],
        );
        assert!(large.len() > DEFAULT_FOOTER_PREFETCH);

        let mut bad_large = large.to_vec();
        bad_large[3] = b'9';
        let bad_large = Bytes::from(bad_large);
        for prefetch in [DEFAULT_FOOTER_PREFETCH, 16] {
            let err = read_parquet_range(
                &BytesRangeReader::new(bad_large.clone()),
                &ParquetRangeOptions {
                    footer_prefetch: prefetch,
                    ..Default::default()
                },
            )
            .unwrap_err();
            assert!(
                err.to_string().contains("header magic"),
                "prefetch={prefetch} unexpected error: {err}"
            );
        }

        // Overlapping footer length (`meta_len == file_len - 8`) must fail closed.
        let mut overlap = small.to_vec();
        let len = overlap.len();
        let bogus_meta = (len as u32 - 8).to_le_bytes();
        overlap[len - 8..len - 4].copy_from_slice(&bogus_meta);
        assert!(read_parquet_range(
            &BytesRangeReader::new(Bytes::from(overlap)),
            &ParquetRangeOptions::default()
        )
        .is_err());

        // Short or oversized header-magic reads must fail closed.
        let short_head = TamperedRangeReader {
            inner: BytesRangeReader::new(large.clone()),
            head_extra: None,
            head_trim: 1,
            meta_extra: None,
            meta_trim: 0,
        };
        assert!(poll_ready(read_parquet_metadata_async(&short_head, 16)).is_err());
        let long_head = TamperedRangeReader {
            inner: BytesRangeReader::new(large),
            head_extra: Some(vec![0]),
            head_trim: 0,
            meta_extra: None,
            meta_trim: 0,
        };
        assert!(poll_ready(read_parquet_metadata_async(&long_head, 16)).is_err());
    }

    #[test]
    fn rejects_mismatched_second_footer_fetch_length() {
        let pq = build_parquet(vec![1, 2, 3], vec![1.0, 2.0, 3.0], vec!["x", "y", "z"]);
        // Exact prefetch=16 guarantees footer_total > 16, triggering the 2nd footer fetch.
        assert!(poll_ready(read_parquet_metadata_async(
            &BytesRangeReader::new(pq.clone()),
            16
        ))
        .is_ok());

        let oversized = TamperedRangeReader {
            inner: BytesRangeReader::new(pq.clone()),
            head_extra: None,
            head_trim: 0,
            meta_extra: Some(vec![0xAA]),
            meta_trim: 0,
        };
        let err = poll_ready(read_parquet_metadata_async(&oversized, 16)).unwrap_err();
        assert!(
            err.to_string().contains("length mismatch"),
            "unexpected error: {err}"
        );

        let truncated = TamperedRangeReader {
            inner: BytesRangeReader::new(pq),
            head_extra: None,
            head_trim: 0,
            meta_extra: None,
            meta_trim: 1,
        };
        let err = poll_ready(read_parquet_metadata_async(&truncated, 16)).unwrap_err();
        assert!(
            err.to_string().contains("length mismatch"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn int64_bounds_never_false_prune_above_2_pow_53() {
        let two_53 = 1i64 << 53;
        let samples = [
            i64::MIN,
            i64::MIN + 1,
            -two_53 - 3,
            -two_53 - 1,
            -two_53,
            -1,
            0,
            1,
            two_53 - 1,
            two_53,
            two_53 + 1,
            two_53 + 3,
            i64::MAX - 1,
            i64::MAX,
        ];
        for v in samples {
            let lo = i64_to_f64_floor(v);
            let hi = i64_to_f64_ceil(v);
            assert!(
                (lo as i128) <= (v as i128) && (v as i128) <= (hi as i128),
                "v={v} not enclosed by [{lo}, {hi}]"
            );
            if (v as f64) as i128 == v as i128 {
                assert_eq!(lo, v as f64);
                assert_eq!(hi, v as f64);
            } else {
                assert_eq!(lo.next_up(), hi, "v={v} bounds not tight: [{lo}, {hi}]");
            }
        }

        // Positive > 2^53: (2^53 + 1) must NOT be pruned by Gt(2^53).
        let pos_pq = build_parquet(vec![two_53 + 1, two_53 + 1], vec![0.0, 0.0], vec!["a", "b"]);
        let kept_pos = read_parquet_range(
            &BytesRangeReader::new(pos_pq.clone()),
            &ParquetRangeOptions {
                filters: &[RowGroupFilter {
                    column: "id".into(),
                    pred: RangePred::Gt(two_53 as f64),
                }],
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(kept_pos.stats.kept_row_groups, 1);
        assert_eq!(kept_pos.rows, 2);
        let pruned_pos = read_parquet_range(
            &BytesRangeReader::new(pos_pq),
            &ParquetRangeOptions {
                filters: &[RowGroupFilter {
                    column: "id".into(),
                    pred: RangePred::Lt(two_53 as f64),
                }],
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(pruned_pos.stats.kept_row_groups, 0);

        // Negative < -2^53: (-2^53 - 1) must NOT be pruned by Lt(-2^53).
        let neg_pq = build_parquet(vec![-two_53 - 1], vec![0.0], vec!["a"]);
        let kept_neg = read_parquet_range(
            &BytesRangeReader::new(neg_pq),
            &ParquetRangeOptions {
                filters: &[RowGroupFilter {
                    column: "id".into(),
                    pred: RangePred::Lt((-two_53) as f64),
                }],
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(kept_neg.stats.kept_row_groups, 1);

        // i64::MAX (2^63 - 1) must NOT be pruned by Lt(2^63).
        let max_pq = build_parquet(vec![i64::MAX], vec![0.0], vec!["a"]);
        let kept_max = read_parquet_range(
            &BytesRangeReader::new(max_pq),
            &ParquetRangeOptions {
                filters: &[RowGroupFilter {
                    column: "id".into(),
                    pred: RangePred::Lt(9_223_372_036_854_775_808.0),
                }],
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(kept_max.stats.kept_row_groups, 1);
    }

    #[test]
    fn projection_column_order_matches_between_kept_and_all_pruned() {
        let pq = build_parquet(vec![10, 20], vec![1.0, 2.0], vec!["alpha", "beta"]);
        let reader = BytesRangeReader::new(pq);

        for proj in [&["tag", "id"][..], &["tag", "id", "tag"][..]] {
            let kept = read_parquet_range(
                &reader,
                &ParquetRangeOptions {
                    columns: Some(proj),
                    filters: &[RowGroupFilter {
                        column: "rg_key".into(),
                        pred: RangePred::Between(1.0, 2.0),
                    }],
                    ..Default::default()
                },
            )
            .unwrap();
            let pruned = read_parquet_range(
                &reader,
                &ParquetRangeOptions {
                    columns: Some(proj),
                    filters: &[RowGroupFilter {
                        column: "rg_key".into(),
                        pred: RangePred::Gt(99.0),
                    }],
                    ..Default::default()
                },
            )
            .unwrap();

            let kept_schema: Vec<(&str, ColKind)> = kept
                .defs
                .iter()
                .map(|d| (d.name.as_str(), d.kind))
                .collect();
            let pruned_schema: Vec<(&str, ColKind)> = pruned
                .defs
                .iter()
                .map(|d| (d.name.as_str(), d.kind))
                .collect();
            assert_eq!(
                kept_schema,
                vec![("tag", ColKind::Text), ("id", ColKind::F64)]
            );
            assert_eq!(kept_schema, pruned_schema);
            assert_eq!(kept.columns[0].as_text().unwrap(), &["alpha", "beta"]);
            assert_eq!(kept.columns[1].as_f64().unwrap(), &[10.0, 20.0]);
            assert_eq!(pruned.columns[0].as_text().unwrap(), &[] as &[String]);
            assert_eq!(pruned.columns[1].as_f64().unwrap(), &[] as &[f64]);
        }
    }

    #[test]
    fn coalesces_leading_par1_magic_and_rejects_corruption() {
        let n = 12_000usize;
        let large = build_parquet(
            (0..n as i64).collect(),
            (0..n).map(|i| i as f64).collect(),
            vec!["payload_tag_value"; n],
        );
        assert!(large.len() > DEFAULT_FOOTER_PREFETCH);

        // Projecting the first column merges `(0, 4)` into the data fetch -> 2 requests total
        // (1 footer tail + 1 coalesced `[0..id_end)`).
        let c = CountingRangeReader::new(BytesRangeReader::new(large.clone()));
        let res = read_parquet_range(
            &c,
            &ParquetRangeOptions {
                columns: Some(&["id"]),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(res.rows, n);
        assert_eq!(res.stats.range_requests, 2);
        assert_eq!(c.requests(), 2);

        // With `coalesce_gap = 0` on a later column, `(0, 4)` stays its own Range request
        // (footer + head + tag = 3 requests) and still rejects corrupt header magic.
        let c_sep = CountingRangeReader::new(BytesRangeReader::new(large.clone()));
        let sep = read_parquet_range(
            &c_sep,
            &ParquetRangeOptions {
                columns: Some(&["tag"]),
                coalesce_gap: 0,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(sep.rows, n);
        assert_eq!(sep.stats.range_requests, 3);
        assert_eq!(c_sep.requests(), 3);

        // Corrupt leading magic MUST fail closed on both coalesced and separated paths.
        let mut bad = large.to_vec();
        bad[0] = b'X';
        let bad = Bytes::from(bad);
        for (cols, gap) in [(&["id"][..], DEFAULT_COALESCE_GAP), (&["tag"][..], 0)] {
            let err = read_parquet_range(
                &BytesRangeReader::new(bad.clone()),
                &ParquetRangeOptions {
                    columns: Some(cols),
                    coalesce_gap: gap,
                    ..Default::default()
                },
            )
            .unwrap_err();
            assert!(
                err.to_string().contains("header magic"),
                "cols={cols:?} gap={gap} unexpected error: {err}"
            );
        }
    }
}
