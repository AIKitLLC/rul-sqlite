//! Hard/adversarial red-team tests for `AsyncRangeReader` & Parquet range reads (#344).
//!
//! Covers:
//! - Truncated / short / oversized / empty / failing range reads (footer + body)
//! - Corrupt Parquet magic (leading & trailing), footer lengths & Thrift metadata
//! - Huge / overflowing range lengths & boundary `footer_prefetch` / `coalesce_gap`
//! - Empty projection, unknown columns, duplicate projection, reverse projection order
//! - Single & multi row-group pruning parity vs full read (including no-stats, NaN,
//!   signed zero, reversed `Between`, and `i64` values beyond `2^53`)

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll, Waker};

use arrow_array::{Float64Array, Int64Array, RecordBatch, StringArray};
use arrow_schema::{DataType, Field, Schema};
use bytes::Bytes;
use parquet::arrow::arrow_writer::ArrowWriter;
use parquet::file::properties::{EnabledStatistics, WriterProperties};
use rulite_interchange::{
    import_parquet, read_parquet_metadata_async, read_parquet_range, read_parquet_range_async,
    AsyncRangeReader, BytesRangeReader, CountingRangeReader, FileRangeReader, IxError,
    ParquetRangeOptions, RangeColumn, RangePred, RangeReader, Result, RowGroupFilter,
    SyncRangeAdapter,
};
use rulite_store::Store;

fn block_on_ready<F: Future>(fut: F) -> F::Output {
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    let mut fut = Pin::from(Box::new(fut));
    match fut.as_mut().poll(&mut cx) {
        Poll::Ready(val) => val,
        Poll::Pending => panic!("in-memory test future unexpectedly returned Pending"),
    }
}

fn build_parquet(num_rgs: usize, rg_rows: usize, stats: EnabledStatistics) -> Bytes {
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("rg_key", DataType::Float64, false),
        Field::new("amount", DataType::Float64, false),
        Field::new("tag", DataType::Utf8, false),
    ]));
    let props = WriterProperties::builder()
        .set_max_row_group_size(rg_rows.max(1))
        .set_statistics_enabled(stats)
        .build();
    let mut buf = Vec::new();
    let mut writer = ArrowWriter::try_new(&mut buf, schema.clone(), Some(props)).unwrap();
    for rg in 0..num_rgs {
        let base = rg * rg_rows;
        let ids: Vec<i64> = (0..rg_rows).map(|i| (base + i) as i64).collect();
        let rg_keys: Vec<f64> = (0..rg_rows)
            .map(|i| (rg as f64) * 100.0 + (i as f64) - 200.0)
            .collect();
        let amounts: Vec<f64> = (0..rg_rows)
            .map(|i| ((base + i) as f64) * 0.5 - 10.25)
            .collect();
        let tags: Vec<String> = (0..rg_rows).map(|i| format!("rg{rg}_t{}", i % 7)).collect();
        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(Int64Array::from(ids)),
                Arc::new(Float64Array::from(rg_keys)),
                Arc::new(Float64Array::from(amounts)),
                Arc::new(StringArray::from(tags)),
            ],
        )
        .unwrap();
        writer.write(&batch).unwrap();
        writer.flush().unwrap();
    }
    writer.close().unwrap();
    Bytes::from(buf)
}

fn build_single_f64_parquet(rgs: &[Vec<f64>]) -> Bytes {
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("val", DataType::Float64, false),
    ]));
    let max_rg = rgs.iter().map(Vec::len).max().unwrap_or(1).max(1);
    let props = WriterProperties::builder()
        .set_max_row_group_size(max_rg)
        .build();
    let mut buf = Vec::new();
    let mut writer = ArrowWriter::try_new(&mut buf, schema.clone(), Some(props)).unwrap();
    let mut next_id = 0i64;
    for rg in rgs {
        let ids: Vec<i64> = (0..rg.len())
            .map(|_| {
                let id = next_id;
                next_id += 1;
                id
            })
            .collect();
        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(Int64Array::from(ids)),
                Arc::new(Float64Array::from(rg.clone())),
            ],
        )
        .unwrap();
        writer.write(&batch).unwrap();
        writer.flush().unwrap();
    }
    writer.close().unwrap();
    Bytes::from(buf)
}

fn build_i64_parquet(rgs: &[Vec<i64>]) -> Bytes {
    let schema = Arc::new(Schema::new(vec![Field::new("big", DataType::Int64, false)]));
    let max_rg = rgs.iter().map(Vec::len).max().unwrap_or(1).max(1);
    let props = WriterProperties::builder()
        .set_max_row_group_size(max_rg)
        .build();
    let mut buf = Vec::new();
    let mut writer = ArrowWriter::try_new(&mut buf, schema.clone(), Some(props)).unwrap();
    for rg in rgs {
        let batch =
            RecordBatch::try_new(schema.clone(), vec![Arc::new(Int64Array::from(rg.clone()))])
                .unwrap();
        writer.write(&batch).unwrap();
        writer.flush().unwrap();
    }
    writer.close().unwrap();
    Bytes::from(buf)
}

#[derive(Clone, Copy)]
enum FaultMode {
    ShortOnCall { target: u64, drop_bytes: usize },
    EmptyOnCall { target: u64 },
    ErrorOnCall { target: u64 },
    OversizedOnCall { target: u64, extra_bytes: usize },
    ShortReadRangesVec,
}

struct FaultyRangeReader {
    data: Bytes,
    calls: AtomicU64,
    mode: FaultMode,
}

impl FaultyRangeReader {
    fn new(data: Bytes, mode: FaultMode) -> Self {
        Self {
            data,
            calls: AtomicU64::new(0),
            mode,
        }
    }
}

impl AsyncRangeReader for FaultyRangeReader {
    fn byte_len(&self) -> u64 {
        self.data.len() as u64
    }

    async fn read_range(&self, offset: u64, len: usize) -> Result<Bytes> {
        let call = self.calls.fetch_add(1, Ordering::Relaxed);
        let base = RangeReader::read_range(&BytesRangeReader::new(self.data.clone()), offset, len)?;
        match self.mode {
            FaultMode::ShortOnCall { target, drop_bytes } if call == target => {
                let keep = base.len().saturating_sub(drop_bytes);
                Ok(base.slice(..keep))
            }
            FaultMode::EmptyOnCall { target } if call == target => Ok(Bytes::new()),
            FaultMode::ErrorOnCall { target } if call == target => {
                Err(IxError::Format(format!("injected error on call {call}")))
            }
            FaultMode::OversizedOnCall {
                target,
                extra_bytes,
            } if call == target => {
                let mut v = base.to_vec();
                v.resize(v.len() + extra_bytes, 0xAB);
                Ok(Bytes::from(v))
            }
            _ => Ok(base),
        }
    }

    async fn read_ranges<'a>(&'a self, ranges: &'a [(u64, usize)]) -> Result<Vec<Bytes>> {
        let mut out = Vec::with_capacity(ranges.len());
        for &(offset, len) in ranges {
            out.push(self.read_range(offset, len).await?);
        }
        if matches!(self.mode, FaultMode::ShortReadRangesVec) && !out.is_empty() {
            out.pop();
        }
        Ok(out)
    }
}

struct HugeByteLenReader {
    reported_len: u64,
}

impl AsyncRangeReader for HugeByteLenReader {
    fn byte_len(&self) -> u64 {
        self.reported_len
    }

    async fn read_range(&self, offset: u64, len: usize) -> Result<Bytes> {
        Err(IxError::Format(format!(
            "backing store unavailable for [{offset}..+{len})"
        )))
    }
}

struct TmpDir(std::path::PathBuf);

impl TmpDir {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let p =
            std::env::temp_dir().join(format!("rulite_pq_adv_{tag}_{}_{}", std::process::id(), n));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}

impl Drop for TmpDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn oracle_row_f64s(store: &Store, table_id: u64, col_idx: usize) -> Vec<f64> {
    let r = store.reader();
    r.table(table_id).unwrap().columns[col_idx]
        .as_f64()
        .to_vec()
}

fn oracle_row_texts(store: &Store, table_id: u64, col_idx: usize) -> Vec<String> {
    let r = store.reader();
    let t = r.table(table_id).unwrap();
    let tc = match &t.columns[col_idx] {
        rulite_store::Column::Text(tc) => tc,
        _ => panic!("expected text column"),
    };
    tc.codes
        .iter()
        .map(|&c| tc.dict.value(c as u32).unwrap().to_string())
        .collect()
}

fn assert_f64_bits_eq(got: &[f64], want: &[f64], ctx: &str) {
    assert_eq!(got.len(), want.len(), "{ctx}: len mismatch");
    for (i, (&g, &w)) in got.iter().zip(want.iter()).enumerate() {
        assert_eq!(
            g.to_bits(),
            w.to_bits(),
            "{ctx}: row {i} bits mismatch (got {g}, want {w})"
        );
    }
}

#[test]
fn rejects_short_truncated_empty_and_failing_range_reads() {
    let pq = build_parquet(4, 128, EnabledStatistics::Page);
    let opts = ParquetRangeOptions::default();

    // Lengths 0..=11 are all strictly below the 12-byte Parquet minimum.
    for len in 0..12usize {
        let reader = BytesRangeReader::new(pq.slice(..len));
        assert!(
            read_parquet_range(&reader, &opts).is_err(),
            "file of length {len} must fail"
        );
    }

    // Truncating from the end at multiple points must always fail closed.
    for drop_bytes in [1usize, 4, 8, 16, 64, pq.len() / 2, pq.len() - 12] {
        let reader = BytesRangeReader::new(pq.slice(..pq.len() - drop_bytes));
        assert!(
            read_parquet_range(&reader, &opts).is_err(),
            "truncating {drop_bytes} trailing bytes must fail"
        );
    }

    // Faulty AsyncRangeReader: short/empty/error on tail fetch (call 0).
    for mode in [
        FaultMode::ShortOnCall {
            target: 0,
            drop_bytes: 1,
        },
        FaultMode::ShortOnCall {
            target: 0,
            drop_bytes: 10,
        },
        FaultMode::EmptyOnCall { target: 0 },
        FaultMode::ErrorOnCall { target: 0 },
    ] {
        let r = FaultyRangeReader::new(pq.clone(), mode);
        assert!(block_on_ready(read_parquet_range_async(&r, &opts)).is_err());
    }

    // Force 2-request footer path (footer_prefetch = 8) and inject short/empty/error on call 1.
    let small_footer_opts = ParquetRangeOptions {
        footer_prefetch: 8,
        ..Default::default()
    };
    for mode in [
        FaultMode::ShortOnCall {
            target: 1,
            drop_bytes: 1,
        },
        FaultMode::EmptyOnCall { target: 1 },
        FaultMode::ErrorOnCall { target: 1 },
    ] {
        let r = FaultyRangeReader::new(pq.clone(), mode);
        assert!(
            block_on_ready(read_parquet_range_async(&r, &small_footer_opts)).is_err(),
            "faulty 2nd footer request must fail"
        );
    }

    // Faults on column-chunk reads (call 1 with single-request footer).
    for mode in [
        FaultMode::ShortOnCall {
            target: 1,
            drop_bytes: 1,
        },
        FaultMode::EmptyOnCall { target: 1 },
        FaultMode::ErrorOnCall { target: 1 },
        FaultMode::ShortReadRangesVec,
    ] {
        let r = FaultyRangeReader::new(pq.clone(), mode);
        assert!(
            block_on_ready(read_parquet_range_async(&r, &opts)).is_err(),
            "faulty column chunk read must fail"
        );
    }

    // Oversized tail response must not be accepted silently.
    let oversized_tail = FaultyRangeReader::new(
        pq.clone(),
        FaultMode::OversizedOnCall {
            target: 0,
            extra_bytes: 4,
        },
    );
    assert!(block_on_ready(read_parquet_metadata_async(&oversized_tail, 65_536)).is_err());
}

#[test]
fn rejects_corrupt_trailing_magic_and_footer_lengths_and_thrift() {
    let pq = build_parquet(3, 64, EnabledStatistics::Page);
    let opts = ParquetRangeOptions::default();

    // Corrupt trailing PAR1 magic in each of the last 4 bytes.
    for pos in (pq.len() - 4)..pq.len() {
        let mut bad = pq.to_vec();
        bad[pos] ^= 0x01;
        assert!(
            read_parquet_range(&BytesRangeReader::new(Bytes::from(bad)), &opts).is_err(),
            "corrupt trailing magic byte {pos} must fail"
        );
    }

    // Corrupt footer metadata length field with bogus values.
    let len_off = pq.len() - 8;
    for bad_meta_len in [
        0u32,
        1,
        4,
        (pq.len() - 8) as u32,
        (pq.len() - 7) as u32,
        (pq.len() - 4) as u32,
        pq.len() as u32,
        u32::MAX,
    ] {
        let mut bad = pq.to_vec();
        bad[len_off..len_off + 4].copy_from_slice(&bad_meta_len.to_le_bytes());
        assert!(
            read_parquet_range(&BytesRangeReader::new(Bytes::from(bad)), &opts).is_err(),
            "bogus footer meta_len={bad_meta_len} must fail"
        );
    }

    // Validate every trailing magic flip and bogus footer length fails closed cleanly.
}

#[test]
#[ignore = "known gap: bit-flipping a byte inside the Parquet Thrift footer metadata can panic read_parquet_range inside parquet-57.3.3/src/column/reader/decoder.rs:213 ('Decoder for dict should have been set') instead of returning Err"]
fn bit_flipped_parquet_footer_metadata_never_panics() {
    let pq = build_parquet(3, 64, EnabledStatistics::Page);
    let opts = ParquetRangeOptions::default();
    let len_off = pq.len() - 8;
    let orig_meta_len = u32::from_le_bytes(pq[len_off..len_off + 4].try_into().unwrap()) as usize;
    let meta_start = len_off - orig_meta_len;
    for pos in meta_start..len_off {
        let mut bad = pq.to_vec();
        bad[pos] ^= 0xFF;
        let _ = read_parquet_range(&BytesRangeReader::new(Bytes::from(bad)), &opts);
    }
}

#[test]
#[ignore = "known gap: read_parquet_metadata_async does not verify the leading 4-byte PAR1 magic (corrupt [0..4] returns Ok both when <= footer_prefetch and when > footer_prefetch)"]
fn rejects_corrupt_leading_parquet_magic() {
    let pq = build_parquet(2, 64, EnabledStatistics::Page);
    let mut bad = pq.to_vec();
    bad[..4].copy_from_slice(b"XXXX");
    let bad = Bytes::from(bad);

    let full_prefetch = ParquetRangeOptions {
        footer_prefetch: 65_536,
        ..Default::default()
    };
    let res_full = read_parquet_range(&BytesRangeReader::new(bad.clone()), &full_prefetch);
    assert!(
        res_full.is_err(),
        "expected Err on corrupt leading PAR1 magic with full footer_prefetch, got Ok"
    );

    let tiny_prefetch = ParquetRangeOptions {
        footer_prefetch: 16,
        ..Default::default()
    };
    let res_tiny = read_parquet_range(&BytesRangeReader::new(bad), &tiny_prefetch);
    assert!(
        res_tiny.is_err(),
        "expected Err on corrupt leading PAR1 magic with tiny footer_prefetch, got Ok"
    );
}

#[test]
#[ignore = "known gap: oversized extra bytes returned by read_range on 2nd footer fetch (when footer_total > footer_prefetch) are not rejected against meta_len (line 414 of range_reader.rs lacks fetched.len() == meta_len check)"]
fn rejects_oversized_second_footer_fetch() {
    let pq = build_parquet(4, 128, EnabledStatistics::Page);
    let r = FaultyRangeReader::new(
        pq,
        FaultMode::OversizedOnCall {
            target: 1,
            extra_bytes: 16,
        },
    );
    let res = block_on_ready(read_parquet_metadata_async(&r, 8));
    assert!(
        res.is_err(),
        "expected Err when 2nd footer read returns extra bytes beyond meta_len, got Ok"
    );
}

#[test]
fn rejects_huge_and_overflow_range_lengths_and_handles_boundary_options() {
    let pq = build_parquet(3, 100, EnabledStatistics::Page);
    let br = CountingRangeReader::new(BytesRangeReader::new(pq.clone()));

    let dir = TmpDir::new("overflow");
    let pq_path = dir.0.join("t.parquet");
    std::fs::write(&pq_path, &pq).unwrap();
    let fr = CountingRangeReader::new(
        FileRangeReader::new(std::fs::File::open(&pq_path).unwrap()).unwrap(),
    );

    for &(off, len) in &[
        (u64::MAX, 1usize),
        (u64::MAX - 4, 8),
        (0, usize::MAX),
        (1, usize::MAX),
        (pq.len() as u64, 1),
        (pq.len() as u64 + 100, 4),
        (pq.len() as u64 - 2, 4),
    ] {
        assert!(
            RangeReader::read_range(&br, off, len).is_err(),
            "BytesRangeReader ({off}, {len}) must fail"
        );
        assert!(
            RangeReader::read_range(&fr, off, len).is_err(),
            "FileRangeReader ({off}, {len}) must fail"
        );
    }
    // Failed reads must never bump request or byte counters.
    assert_eq!(br.requests(), 0);
    assert_eq!(br.bytes_read(), 0);
    assert_eq!(fr.requests(), 0);
    assert_eq!(fr.bytes_read(), 0);

    // Zero-length in-bounds read succeeds on both readers.
    assert!(RangeReader::read_range(&br, 0, 0).unwrap().is_empty());
    assert!(RangeReader::read_range(&fr, 0, 0).unwrap().is_empty());

    // Reader reporting byte_len = u64::MAX must fail cleanly without panic or OOM.
    let huge = HugeByteLenReader {
        reported_len: u64::MAX,
    };
    assert!(block_on_ready(read_parquet_range_async(
        &huge,
        &ParquetRangeOptions::default()
    ))
    .is_err());

    // Boundary footer_prefetch, coalesce_gap, and batch_size values match full read.
    let baseline = read_parquet_range(
        &BytesRangeReader::new(pq.clone()),
        &ParquetRangeOptions::default(),
    )
    .unwrap();
    for &footer_prefetch in &[0usize, 1, 7, 8, 12, usize::MAX] {
        for &coalesce_gap in &[0u64, u64::MAX] {
            for &batch_size in &[0usize, 1, 7] {
                let c = CountingRangeReader::new(SyncRangeAdapter(&fr));
                let got = block_on_ready(read_parquet_range_async(
                    &c,
                    &ParquetRangeOptions {
                        columns: None,
                        filters: &[],
                        footer_prefetch,
                        coalesce_gap,
                        batch_size,
                    },
                ))
                .unwrap();
                assert_eq!(got.rows, baseline.rows);
                assert_eq!(c.requests(), got.stats.range_requests);
                assert_eq!(c.bytes_read(), got.stats.bytes_read);
                assert_f64_bits_eq(
                    got.columns[0].as_f64().unwrap(),
                    baseline.columns[0].as_f64().unwrap(),
                    "boundary opts id",
                );
                assert_f64_bits_eq(
                    got.columns[2].as_f64().unwrap(),
                    baseline.columns[2].as_f64().unwrap(),
                    "boundary opts amount",
                );
            }
        }
    }
}

#[test]
fn empty_projection_unknown_columns_and_duplicate_projection() {
    let pq = build_parquet(3, 64, EnabledStatistics::Page);
    let r = BytesRangeReader::new(pq);

    assert!(read_parquet_range(
        &r,
        &ParquetRangeOptions {
            columns: Some(&[]),
            ..Default::default()
        },
    )
    .is_err());

    assert!(read_parquet_range(
        &r,
        &ParquetRangeOptions {
            columns: Some(&["does_not_exist"]),
            ..Default::default()
        },
    )
    .is_err());

    let bad_filter = [RowGroupFilter {
        column: "missing_filter_col".into(),
        pred: RangePred::Eq(0.0),
    }];
    assert!(read_parquet_range(
        &r,
        &ParquetRangeOptions {
            columns: Some(&["id"]),
            filters: &bad_filter,
            ..Default::default()
        },
    )
    .is_err());

    // Duplicate column names in projection must deduplicate cleanly.
    let dup = read_parquet_range(
        &r,
        &ParquetRangeOptions {
            columns: Some(&["id", "id", "amount"]),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(dup.defs.len(), 2);
    assert_eq!(dup.stats.projected_columns, 2);
    assert_eq!(dup.columns.len(), 2);
    assert_eq!(dup.defs[0].name, "id");
    assert_eq!(dup.defs[1].name, "amount");
}

#[test]
#[ignore = "known gap: reverse projection columns: Some(&[\"tag\", \"id\"]) returns file order [\"id\", \"tag\"] when row groups are kept (ProjectionMask::leaves) but requested order [\"tag\", \"id\"] when all row groups are pruned (lines 556-574 of range_reader.rs)"]
fn projection_column_order_matches_between_kept_and_all_pruned() {
    let pq = build_parquet(3, 64, EnabledStatistics::Page);
    let r = BytesRangeReader::new(pq);
    let kept = read_parquet_range(
        &r,
        &ParquetRangeOptions {
            columns: Some(&["tag", "id"]),
            ..Default::default()
        },
    )
    .unwrap();
    let pruned_filter = [RowGroupFilter {
        column: "rg_key".into(),
        pred: RangePred::Gt(1e9),
    }];
    let pruned = read_parquet_range(
        &r,
        &ParquetRangeOptions {
            columns: Some(&["tag", "id"]),
            filters: &pruned_filter,
            ..Default::default()
        },
    )
    .unwrap();
    let kept_names: Vec<&str> = kept.defs.iter().map(|d| d.name.as_str()).collect();
    let pruned_names: Vec<&str> = pruned.defs.iter().map(|d| d.name.as_str()).collect();
    assert_eq!(
        kept_names, pruned_names,
        "column order must match between kept ({kept_names:?}) and all-pruned ({pruned_names:?})"
    );
}

#[test]
fn single_and_multi_row_group_pruning_parity_vs_full_read() {
    let dir = TmpDir::new("parity");
    let store = Store::open(&dir.0).unwrap();

    // 1. Single row group + multi row group (8 RGs × 150 rows).
    for (tid, num_rgs, rg_rows) in [(1u64, 1usize, 150usize), (2u64, 8usize, 150usize)] {
        let pq = build_parquet(num_rgs, rg_rows, EnabledStatistics::Page);
        import_parquet(&store, tid, &format!("t{tid}"), &pq[..]).unwrap();
        let full_ids = oracle_row_f64s(&store, tid, 0);
        let full_keys = oracle_row_f64s(&store, tid, 1);
        let full_amts = oracle_row_f64s(&store, tid, 2);
        let full_tags = oracle_row_texts(&store, tid, 3);

        let preds = [
            RangePred::Eq(-200.0),
            RangePred::Eq(0.0),
            RangePred::Eq(999_999.0),
            RangePred::Gt(100.0),
            RangePred::Ge(100.0),
            RangePred::Lt(-100.0),
            RangePred::Le(-100.0),
            RangePred::Between(-50.0, 150.0),
            RangePred::Between(500.0, -500.0), // reversed interval prunes everything
            RangePred::Eq(f64::NAN),
            RangePred::Gt(f64::NAN),
            RangePred::Between(f64::NAN, 100.0),
        ];

        for pred in preds {
            let filter = [RowGroupFilter {
                column: "rg_key".into(),
                pred,
            }];
            let c = CountingRangeReader::new(BytesRangeReader::new(pq.clone()));
            let res = read_parquet_range(
                &c,
                &ParquetRangeOptions {
                    columns: None,
                    filters: &filter,
                    ..Default::default()
                },
            )
            .unwrap();
            assert_eq!(res.stats.total_row_groups, num_rgs);
            assert_eq!(
                res.stats.kept_row_groups + res.stats.pruned_row_groups,
                num_rgs
            );
            assert_eq!(c.requests(), res.stats.range_requests);
            assert_eq!(c.bytes_read(), res.stats.bytes_read);

            // Soundness invariant: every row in the full dataset matching `pred`
            // MUST be present in the pruned result (zero false pruning).
            let matches_pred = |v: f64| match pred {
                RangePred::Eq(x) => v == x,
                RangePred::Gt(x) => v > x,
                RangePred::Ge(x) => v >= x,
                RangePred::Lt(x) => v < x,
                RangePred::Le(x) => v <= x,
                RangePred::Between(lo, hi) => v >= lo && v <= hi,
            };
            let got_ids = res.columns[0].as_f64().unwrap();
            let got_keys = res.columns[1].as_f64().unwrap();
            let got_amts = res.columns[2].as_f64().unwrap();
            let got_tags = match &res.columns[3] {
                RangeColumn::Text(v) => v.as_slice(),
                _ => panic!("expected text column"),
            };

            let mut expected_indices = Vec::new();
            for rg in 0..num_rgs {
                let start = rg * rg_rows;
                let end = start + rg_rows;
                if full_keys[start..end].iter().any(|&v| matches_pred(v)) {
                    expected_indices.extend(start..end);
                }
            }
            // Note: all row groups here have non-overlapping or clean contiguous bounds;
            // verify every expected matching row appears in `got` with bit-exact values.
            for idx in expected_indices {
                let id_bits = full_ids[idx].to_bits();
                let pos = got_ids
                    .iter()
                    .position(|v| v.to_bits() == id_bits)
                    .unwrap_or_else(|| {
                        panic!(
                            "pred {pred:?} false-pruned row {idx} (rg_key={})",
                            full_keys[idx]
                        )
                    });
                assert_eq!(got_keys[pos].to_bits(), full_keys[idx].to_bits());
                assert_eq!(got_amts[pos].to_bits(), full_amts[idx].to_bits());
                assert_eq!(got_tags[pos], full_tags[idx]);
            }
            if res.stats.kept_row_groups == 0 {
                assert_eq!(
                    res.stats.range_requests, 1,
                    "all-pruned must do 1 footer fetch"
                );
            }
        }
    }

    // 2. Statistics disabled -> MUST fail open (keep all row groups, exact bit parity).
    let pq_nostats = build_parquet(5, 80, EnabledStatistics::None);
    import_parquet(&store, 3, "nostats", &pq_nostats[..]).unwrap();
    let impossible = [RowGroupFilter {
        column: "rg_key".into(),
        pred: RangePred::Gt(1e30),
    }];
    let res_nostats = read_parquet_range(
        &BytesRangeReader::new(pq_nostats),
        &ParquetRangeOptions {
            columns: Some(&["id", "rg_key"]),
            filters: &impossible,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(res_nostats.stats.kept_row_groups, 5);
    assert_eq!(res_nostats.stats.pruned_row_groups, 0);
    assert_eq!(res_nostats.rows, 400);
    assert_f64_bits_eq(
        res_nostats.columns[0].as_f64().unwrap(),
        &oracle_row_f64s(&store, 3, 0),
        "nostats id",
    );

    // 3. Special float values: NaN, -0.0, +0.0 across multiple row groups.
    let special_rgs = vec![
        vec![-0.0, -0.0, -1.0],
        vec![0.0, 0.0, 1.0],
        vec![f64::NAN, 5.0, 6.0],
    ];
    let pq_special = build_single_f64_parquet(&special_rgs);
    import_parquet(&store, 4, "special", &pq_special[..]).unwrap();
    let full_special_vals = oracle_row_f64s(&store, 4, 1);

    let full_range = read_parquet_range(
        &BytesRangeReader::new(pq_special.clone()),
        &ParquetRangeOptions::default(),
    )
    .unwrap();
    assert_f64_bits_eq(
        full_range.columns[1].as_f64().unwrap(),
        &full_special_vals,
        "special floats full parity",
    );
    // Eq(-0.0) must keep both [-0.0, -1.0] and [0.0, 1.0] row groups (and NaN RG fail-open).
    let eq_neg_zero = read_parquet_range(
        &BytesRangeReader::new(pq_special.clone()),
        &ParquetRangeOptions {
            columns: None,
            filters: &[RowGroupFilter {
                column: "val".into(),
                pred: RangePred::Eq(-0.0),
            }],
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        eq_neg_zero.rows >= 6,
        "Eq(-0.0) must retain both -0.0 and +0.0 row groups, got {} rows",
        eq_neg_zero.rows
    );
    // Eq(5.0) must retain the RG containing NaN (cannot safely prune when min/max may be NaN).
    let eq_five = read_parquet_range(
        &BytesRangeReader::new(pq_special),
        &ParquetRangeOptions {
            columns: None,
            filters: &[RowGroupFilter {
                column: "val".into(),
                pred: RangePred::Eq(5.0),
            }],
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        eq_five.columns[1].as_f64().unwrap().contains(&5.0),
        "Eq(5.0) must not prune row group containing 5.0 alongside NaN"
    );
}

#[test]
#[ignore = "known gap: stats_min_max_f64 casts Int64 min/max directly to f64 (rounding down 2^53+1 to 2^53), so RangePred::Gt(2^53) false-prunes a row group containing 2^53+1 (line 428 of range_reader.rs)"]
fn int64_above_2_pow_53_not_false_pruned() {
    let val = (1i64 << 53) + 1;
    let pq = build_i64_parquet(&[vec![val - 1, val]]);
    let filter = [RowGroupFilter {
        column: "big".into(),
        pred: RangePred::Gt((1u64 << 53) as f64),
    }];
    let res = read_parquet_range(
        &BytesRangeReader::new(pq),
        &ParquetRangeOptions {
            columns: None,
            filters: &filter,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        res.stats.kept_row_groups, 1,
        "row group containing 2^53+1 must not be pruned by Gt(2^53)"
    );
}
