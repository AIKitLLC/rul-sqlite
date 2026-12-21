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
use std::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};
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

/// Parse Parquet footer metadata using 1 tail Range request (or 2 if the footer
/// exceeds `footer_prefetch`). Fail-closed on bad magic or truncated objects.
pub async fn read_parquet_metadata_async<R: AsyncRangeReader + ?Sized>(
    reader: &R,
    footer_prefetch: usize,
) -> Result<(ParquetMetaData, u64, u64)> {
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
    if footer_total > file_len {
        return Err(fmt_err(format!(
            "parquet footer length {footer_total} exceeds file size {file_len}"
        )));
    }

    let meta_bytes = if footer_total <= tail_len as u64 {
        let meta_start = tail_len - footer_total as usize;
        tail.slice(meta_start..tail_len - 8)
    } else {
        let meta_off = file_len - footer_total;
        let fetched = reader.read_range(meta_off, meta_len as usize).await?;
        requests += 1;
        bytes_read += fetched.len() as u64;
        fetched
    };

    let metadata = ParquetMetaDataReader::decode_metadata(&meta_bytes)?;
    Ok((metadata, requests, bytes_read))
}

fn stats_min_max_f64(stats: &Statistics) -> Option<(f64, f64)> {
    match stats {
        Statistics::Double(s) => Some((*s.min_opt()?, *s.max_opt()?)),
        Statistics::Float(s) => Some((*s.min_opt()? as f64, *s.max_opt()? as f64)),
        Statistics::Int64(s) => Some((*s.min_opt()? as f64, *s.max_opt()? as f64)),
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
    let (metadata, mut range_requests, mut bytes_read) =
        read_parquet_metadata_async(reader, opts.footer_prefetch).await?;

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
    let mut raw_ranges: Vec<(u64, u64)> = Vec::with_capacity(kept_rgs.len() * proj_indices.len());
    for &rg_idx in &kept_rgs {
        let rg = metadata.row_group(rg_idx);
        for &ci in &proj_indices {
            let (off, len) = rg.column(ci).byte_range();
            raw_ranges.push((off, len));
        }
    }
    let coalesced = coalesce_ranges(raw_ranges, opts.coalesce_gap);
    let fetched = reader.read_ranges(&coalesced).await?;
    range_requests += coalesced.len() as u64;
    for b in &fetched {
        bytes_read += b.len() as u64;
    }

    let chunks: Vec<(u64, Bytes)> = coalesced
        .into_iter()
        .map(|(off, _)| off)
        .zip(fetched)
        .collect();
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
    let columns: Vec<RangeColumn> = cols
        .into_iter()
        .map(|c| match c {
            InCol::F64(v) => RangeColumn::F64(v),
            InCol::Text(v) => RangeColumn::Text(v),
        })
        .collect();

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
    fn noop(_: *const ()) {}
    fn clone(p: *const ()) -> RawWaker {
        RawWaker::new(p, &VTABLE)
    }
    static VTABLE: RawWakerVTable = RawWakerVTable::new(clone, noop, noop, noop);
    // SAFETY: No-op waker carries a null data pointer that is never dereferenced.
    #[allow(unsafe_code)]
    let waker = unsafe { Waker::from_raw(RawWaker::new(std::ptr::null(), &VTABLE)) };
    let mut cx = Context::from_waker(&waker);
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
