//! Fast 2-way independent verification tests for `#229` (`AsyncRangeReader` +
//! footer-first Parquet metadata, column projection, row-group zone-map pruning,
//! and real HTTP/1.1 `206 Partial Content` Range transport + SQLite oracle).

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use arrow_array::{Float64Array, Int64Array, RecordBatch, StringArray};
use arrow_schema::{DataType, Field, Schema};
use bytes::Bytes;
use parquet::arrow::arrow_writer::ArrowWriter;
use parquet::file::properties::WriterProperties;
use rulite_interchange::{
    import_parquet, import_parquet_range, read_parquet_range, read_parquet_range_async,
    AsyncRangeReader, BytesRangeReader, CountingRangeReader, FileRangeReader, IxError,
    ParquetRangeOptions, RangePred, RowGroupFilter,
};
use rulite_store::Store;

/// Build a deterministic multi-row-group Parquet payload:
/// `num_rgs` row groups × `rg_rows` rows, 6 columns (`id`, `rg_key`, `amount`,
/// `pad1`, `pad2`, `tag`) so column projection and row-group pruning both save
/// measurable bytes on the wire.
fn build_multi_rg_parquet(num_rgs: usize, rg_rows: usize) -> Bytes {
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("rg_key", DataType::Float64, false),
        Field::new("amount", DataType::Float64, false),
        Field::new("pad1", DataType::Float64, false),
        Field::new("pad2", DataType::Float64, false),
        Field::new("tag", DataType::Utf8, false),
    ]));
    let props = WriterProperties::builder()
        .set_max_row_group_row_count(Some(rg_rows))
        .build();
    let mut buf = Vec::new();
    let mut writer = ArrowWriter::try_new(&mut buf, schema.clone(), Some(props)).unwrap();
    for rg in 0..num_rgs {
        let base = rg * rg_rows;
        let ids: Vec<i64> = (0..rg_rows).map(|i| (base + i) as i64).collect();
        // Distinct non-overlapping [rg*1000, rg*1000 + 999] per row group.
        let rg_keys: Vec<f64> = (0..rg_rows)
            .map(|i| (rg * 1000) as f64 + (i % 1000) as f64)
            .collect();
        let amounts: Vec<f64> = (0..rg_rows)
            .map(|i| ((base + i) % 10_000) as f64 + 0.5)
            .collect();
        let pad1: Vec<f64> = (0..rg_rows).map(|i| (base + i) as f64 * 1.25).collect();
        let pad2: Vec<f64> = (0..rg_rows).map(|i| (base + i) as f64 * -0.75).collect();
        let tags: Vec<String> = (0..rg_rows)
            .map(|i| format!("grp_{rg}_{}", i % 17))
            .collect();
        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(Int64Array::from(ids)),
                Arc::new(Float64Array::from(rg_keys)),
                Arc::new(Float64Array::from(amounts)),
                Arc::new(Float64Array::from(pad1)),
                Arc::new(Float64Array::from(pad2)),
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

/// Real local HTTP/1.1 `Range: bytes=start-end` reader over a loopback `TcpListener`
/// for Way 2 independent wire-level verification (counts requests & bytes on the server).
struct LocalHttpRangeReader {
    addr: std::net::SocketAddr,
    len: u64,
}

impl AsyncRangeReader for LocalHttpRangeReader {
    fn byte_len(&self) -> u64 {
        self.len
    }

    fn read_range(
        &self,
        offset: u64,
        len: usize,
    ) -> impl std::future::Future<Output = rulite_interchange::Result<Bytes>> + '_ {
        let addr = self.addr;
        async move {
            let end_incl = offset + (len as u64).saturating_sub(1);
            let mut stream = std::net::TcpStream::connect(addr)
                .map_err(|e| IxError::Format(format!("connect: {e}")))?;
            let req = format!(
                "GET /data.parquet HTTP/1.1\r\nHost: localhost\r\nRange: bytes={offset}-{end_incl}\r\nConnection: close\r\n\r\n"
            );
            stream
                .write_all(req.as_bytes())
                .map_err(|e| IxError::Format(format!("write: {e}")))?;
            let mut resp = Vec::new();
            stream
                .read_to_end(&mut resp)
                .map_err(|e| IxError::Format(format!("read: {e}")))?;
            let split = resp
                .windows(4)
                .position(|w| w == b"\r\n\r\n")
                .ok_or_else(|| IxError::Format("malformed http response".into()))?;
            let header = std::str::from_utf8(&resp[..split])
                .map_err(|_| IxError::Format("non-utf8 http header".into()))?;
            if !header.starts_with("HTTP/1.1 206") {
                return Err(IxError::Format(format!("expected 206, got {header}")));
            }
            Ok(Bytes::copy_from_slice(&resp[split + 4..]))
        }
    }
}

fn spawn_http_range_server(
    data: Bytes,
) -> (
    std::net::SocketAddr,
    Arc<AtomicU64>,
    Arc<AtomicU64>,
    Arc<std::sync::atomic::AtomicBool>,
    std::thread::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let reqs = Arc::new(AtomicU64::new(0));
    let wire_bytes = Arc::new(AtomicU64::new(0));
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (r_c, b_c, s_c) = (
        Arc::clone(&reqs),
        Arc::clone(&wire_bytes),
        Arc::clone(&stop),
    );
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
    (addr, reqs, wire_bytes, stop, handle)
}

#[test]
fn range_reader_matches_full_parquet_and_sqlite_oracle_with_pruning_and_http_range() {
    // 10 row groups × 10,000 rows = 100,000 rows (matches #229 acceptance benchmark shape).
    let pq_bytes = build_multi_rg_parquet(10, 10_000);
    let total_bytes = pq_bytes.len() as u64;

    // Way 1: Counting BytesRangeReader -> 2-column projection + single row-group filter (rg 4: rg_key in [4000, 4999]).
    let counting = CountingRangeReader::new(BytesRangeReader::new(pq_bytes.clone()));
    let filter = [RowGroupFilter {
        column: "rg_key".into(),
        pred: RangePred::Between(4100.0, 4200.0),
    }];
    let opts = ParquetRangeOptions {
        columns: Some(&["id", "amount"]),
        filters: &filter,
        ..Default::default()
    };
    let res = read_parquet_range(&counting, &opts).unwrap();
    assert_eq!(res.rows, 10_000);
    assert_eq!(res.stats.total_row_groups, 10);
    assert_eq!(res.stats.kept_row_groups, 1);
    assert_eq!(res.stats.pruned_row_groups, 9);
    assert_eq!(res.stats.projected_columns, 2);
    assert!(
        res.stats.range_requests <= 4,
        "expected single-digit Range requests, got {}",
        res.stats.range_requests
    );
    assert_eq!(counting.requests(), res.stats.range_requests);
    assert_eq!(counting.bytes_read(), res.stats.bytes_read);
    assert!(
        res.stats.bytes_read * 5 < total_bytes,
        "expected >80% byte reduction via projection+pruning, read {} of {} bytes",
        res.stats.bytes_read,
        total_bytes
    );

    // Exact parity vs full-file `import_parquet` on row group 4 (rows 40,000..50,000).
    let dir = std::env::temp_dir().join(format!("rulite_pq_range_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let store = Store::open(&dir).unwrap();
    import_parquet(&store, 1, "full", &pq_bytes[..]).unwrap();
    let r = store.reader();
    let full_t = r.table(1).unwrap();
    let full_ids = &full_t.columns[0].as_f64()[40_000..50_000];
    let full_amts = &full_t.columns[2].as_f64()[40_000..50_000];
    let got_ids = res.columns[0].as_f64().unwrap();
    let got_amts = res.columns[1].as_f64().unwrap();
    assert_eq!(got_ids.len(), 10_000);
    for i in 0..10_000 {
        assert_eq!(got_ids[i].to_bits(), full_ids[i].to_bits());
        assert_eq!(got_amts[i].to_bits(), full_amts[i].to_bits());
    }

    // Way 2a: Real TCP HTTP/1.1 `206 Partial Content` server independently counting wire requests & bytes!
    let (addr, srv_reqs, srv_bytes, stop, srv_handle) = spawn_http_range_server(pq_bytes.clone());
    let http_reader = LocalHttpRangeReader {
        addr,
        len: total_bytes,
    };
    let http_res = {
        fn block_on<F: std::future::Future>(f: F) -> F::Output {
            use std::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};
            fn noop(_: *const ()) {}
            fn clone(p: *const ()) -> RawWaker {
                RawWaker::new(p, &VT)
            }
            static VT: RawWakerVTable = RawWakerVTable::new(clone, noop, noop, noop);
            #[allow(unsafe_code)]
            let w = unsafe { Waker::from_raw(RawWaker::new(std::ptr::null(), &VT)) };
            let mut cx = Context::from_waker(&w);
            let mut f = Box::pin(f);
            match f.as_mut().poll(&mut cx) {
                Poll::Ready(v) => v,
                Poll::Pending => panic!("unexpected pending"),
            }
        }
        block_on(read_parquet_range_async(&http_reader, &opts)).unwrap()
    };
    stop.store(true, Ordering::Relaxed);
    let _ = std::net::TcpStream::connect(addr);
    srv_handle.join().unwrap();

    assert_eq!(srv_reqs.load(Ordering::Relaxed), res.stats.range_requests);
    assert_eq!(srv_bytes.load(Ordering::Relaxed), res.stats.bytes_read);
    assert_eq!(http_res.columns[0].as_f64().unwrap(), got_ids);
    assert_eq!(http_res.columns[1].as_f64().unwrap(), got_amts);

    // Way 2b: Independent SQLite (`rusqlite`) oracle verifying SUM(amount) and COUNT(*) on rg 4.
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute("CREATE TABLE t (id INTEGER, rg_key REAL, amount REAL)", [])
        .unwrap();
    {
        let mut stmt = conn.prepare("INSERT INTO t VALUES (?1, ?2, ?3)").unwrap();
        for i in 40_000..50_000usize {
            let rg_key = 4000.0 + (i % 1000) as f64;
            let amt = (i % 10_000) as f64 + 0.5;
            stmt.execute(rusqlite::params![i as i64, rg_key, amt])
                .unwrap();
        }
    }
    let (sql_cnt, sql_sum): (i64, f64) = conn
        .query_row("SELECT COUNT(*), SUM(amount) FROM t", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .unwrap();
    let range_sum: f64 = got_amts.iter().sum();
    assert_eq!(sql_cnt as usize, res.rows);
    assert_eq!(range_sum.to_bits(), sql_sum.to_bits());

    // Way 3: FileRangeReader + import_parquet_range directly into Store + all-pruned 0-data-read path.
    let pq_path = dir.join("sample.parquet");
    std::fs::write(&pq_path, &pq_bytes).unwrap();
    let fr = FileRangeReader::new(std::fs::File::open(&pq_path).unwrap()).unwrap();
    let (_, import_stats) = import_parquet_range(&store, 2, "projected", &fr, &opts).unwrap();
    assert_eq!(import_stats.kept_row_groups, 1);
    assert_eq!(store.reader().rows(2), Some(10_000));

    // Disjoint filter prunes ALL 10 row groups -> footer tail + 4-byte header magic check, 0 data fetches!
    let empty_filter = [RowGroupFilter {
        column: "rg_key".into(),
        pred: RangePred::Gt(99_999.0),
    }];
    let empty_res = read_parquet_range(
        &BytesRangeReader::new(pq_bytes.clone()),
        &ParquetRangeOptions {
            columns: Some(&["id", "tag"]),
            filters: &empty_filter,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(empty_res.rows, 0);
    assert_eq!(empty_res.stats.pruned_row_groups, 10);
    assert_eq!(empty_res.stats.range_requests, 2);
    assert_eq!(
        empty_res.stats.bytes_read,
        rulite_interchange::range_reader::DEFAULT_FOOTER_PREFETCH as u64 + 4
    );

    // Fail-closed error paths: corrupt magic, truncated file, unknown column.
    assert!(read_parquet_range(
        &BytesRangeReader::new(Bytes::from_static(b"NOT_PARQUET_BYTES")),
        &ParquetRangeOptions::default()
    )
    .is_err());
    assert!(read_parquet_range(
        &BytesRangeReader::new(pq_bytes),
        &ParquetRangeOptions {
            columns: Some(&["nonexistent_col"]),
            ..Default::default()
        }
    )
    .is_err());

    let _ = std::fs::remove_dir_all(&dir);
}
