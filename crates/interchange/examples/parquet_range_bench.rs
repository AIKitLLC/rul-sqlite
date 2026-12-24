//! Reproducible 2-way benchmark for `#229` (`AsyncRangeReader` footer-first
//! Parquet projection + row-group zone-map pruning).
//!
//! Measures interleaved A/B BEFORE (full-file `import_parquet`) vs AFTER
//! (`read_parquet_range` via `CountingRangeReader` AND via a real local
//! HTTP/1.1 `206 Partial Content` Range server) on 100,000 rows × 6 columns
//! (10 row groups × 10,000 rows), checking bit-exact parity against both
//! full-file decode and an independent SQLite (`rusqlite`) oracle.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};
use std::time::Instant;

use arrow_array::{Float64Array, Int64Array, RecordBatch, StringArray};
use arrow_schema::{DataType, Field, Schema};
use bytes::Bytes;
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use parquet::arrow::arrow_writer::ArrowWriter;
use parquet::file::properties::WriterProperties;
use rulite_interchange::{
    read_parquet_range, read_parquet_range_async, AsyncRangeReader, BytesRangeReader,
    CountingRangeReader, IxError, ParquetRangeOptions, RangePred, RowGroupFilter,
};

fn build_fixture(num_rgs: usize, rg_rows: usize) -> Bytes {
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

fn full_decode_sum(pq_bytes: &Bytes, only_rg4: bool) -> (usize, f64) {
    let reader = ParquetRecordBatchReaderBuilder::try_new(pq_bytes.clone())
        .unwrap()
        .build()
        .unwrap();
    let mut rows = 0usize;
    let mut sum = 0.0f64;
    for batch in reader {
        let batch = batch.unwrap();
        let rg_key = batch
            .column(1)
            .as_any()
            .downcast_ref::<Float64Array>()
            .unwrap();
        let amt = batch
            .column(2)
            .as_any()
            .downcast_ref::<Float64Array>()
            .unwrap();
        for i in 0..batch.num_rows() {
            if !only_rg4 || (rg_key.value(i) >= 4000.0 && rg_key.value(i) <= 4999.0) {
                rows += 1;
                sum += amt.value(i);
            }
        }
    }
    (rows, sum)
}

struct LocalHttpRangeReader {
    addr: SocketAddr,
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
            let mut stream =
                TcpStream::connect(addr).map_err(|e| IxError::Format(format!("connect: {e}")))?;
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

fn block_on<F: std::future::Future>(f: F) -> F::Output {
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

fn median(mut xs: Vec<f64>) -> f64 {
    xs.sort_by(|a, b| a.total_cmp(b));
    xs[xs.len() / 2]
}

fn cold_and_warm(xs: &[f64]) -> (f64, f64) {
    let cold = xs[0];
    let warm = if xs.len() > 1 {
        median(xs[1..].to_vec())
    } else {
        cold
    };
    (cold, warm)
}

fn run_sqlite_baseline(
    num_rgs: usize,
    rg_rows: usize,
    iters: usize,
    want_all_bits: u64,
    want_rg4_bits: u64,
) {
    let t_load = Instant::now();
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "PRAGMA synchronous = OFF; PRAGMA journal_mode = MEMORY;
         CREATE TABLE events (
             id INTEGER PRIMARY KEY,
             rg_key REAL NOT NULL,
             amount REAL NOT NULL,
             pad1 REAL NOT NULL,
             pad2 REAL NOT NULL,
             tag TEXT NOT NULL
         );",
    )
    .unwrap();
    {
        let tx = conn.unchecked_transaction().unwrap();
        let mut ins = tx
            .prepare("INSERT INTO events VALUES (?1, ?2, ?3, ?4, ?5, ?6)")
            .unwrap();
        for rg in 0..num_rgs {
            let base = rg * rg_rows;
            for i in 0..rg_rows {
                let id = (base + i) as i64;
                let rg_key = (rg * 1000) as f64 + (i % 1000) as f64;
                let amount = ((base + i) % 10_000) as f64 + 0.5;
                let pad1 = (base + i) as f64 * 1.25;
                let pad2 = (base + i) as f64 * -0.75;
                let tag = format!("grp_{rg}_{}", i % 17);
                ins.execute(rusqlite::params![id, rg_key, amount, pad1, pad2, tag])
                    .unwrap();
            }
        }
        drop(ins);
        tx.commit().unwrap();
    }
    let load_ms = t_load.elapsed().as_secs_f64() * 1000.0;

    let mut full_ms = Vec::with_capacity(iters);
    let mut filt_ms = Vec::with_capacity(iters);
    let mut pk_us = Vec::with_capacity(iters);
    for _ in 0..iters {
        let t0 = Instant::now();
        let (cnt, sum): (i64, f64) = conn
            .query_row("SELECT COUNT(*), SUM(amount) FROM events", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        full_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        assert_eq!(cnt as usize, num_rgs * rg_rows);
        assert_eq!(sum.to_bits(), want_all_bits);

        let t1 = Instant::now();
        let (fcnt, fsum): (i64, f64) = conn
            .query_row(
                "SELECT COUNT(*), SUM(amount) FROM events WHERE rg_key BETWEEN 4000.0 AND 4999.0",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        filt_ms.push(t1.elapsed().as_secs_f64() * 1000.0);
        assert_eq!(fcnt as usize, rg_rows);
        assert_eq!(fsum.to_bits(), want_rg4_bits);

        let t2 = Instant::now();
        let amt: f64 = conn
            .query_row("SELECT amount FROM events WHERE id = 42424", [], |r| {
                r.get(0)
            })
            .unwrap();
        pk_us.push(t2.elapsed().as_secs_f64() * 1_000_000.0);
        assert_eq!(amt.to_bits(), (2424.5f64).to_bits());
    }
    let (full_cold, full_warm) = cold_and_warm(&full_ms);
    let (filt_cold, filt_warm) = cold_and_warm(&filt_ms);
    let (pk_cold, pk_warm) = cold_and_warm(&pk_us);
    println!(
        "sqlite_inmem (100k rows, local B-Tree): load={load_ms:.2}ms full_scan_cold={full_cold:.2}ms full_scan_warm={full_warm:.2}ms rg4_scan_cold={filt_cold:.2}ms rg4_scan_warm={filt_warm:.2}ms pk_point_cold={pk_cold:.1}us pk_point_warm={pk_warm:.1}us parity=EXACT"
    );
}

fn main() {
    let pq = build_fixture(10, 10_000);
    let total_bytes = pq.len() as u64;
    let iters = 15usize;

    // Scenario A: 2-column projection across all 100k rows (no row-group filter).
    let opts_proj = ParquetRangeOptions {
        columns: Some(&["id", "amount"]),
        ..Default::default()
    };
    // Scenario B: 2-column projection + single row-group zone-map filter (10k / 100k rows).
    let rg4_filter = [RowGroupFilter {
        column: "rg_key".into(),
        pred: RangePred::Between(4100.0, 4200.0),
    }];
    let opts_pruned = ParquetRangeOptions {
        columns: Some(&["id", "amount"]),
        filters: &rg4_filter,
        ..Default::default()
    };

    // Way 2: spawn real loopback HTTP/1.1 206 Partial Content server.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let srv_reqs = Arc::new(AtomicU64::new(0));
    let srv_bytes = Arc::new(AtomicU64::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let (pq_s, rq_s, by_s, st_s) = (
        pq.clone(),
        Arc::clone(&srv_reqs),
        Arc::clone(&srv_bytes),
        Arc::clone(&stop),
    );
    let srv = std::thread::spawn(move || {
        for stream in listener.incoming() {
            if st_s.load(Ordering::Relaxed) {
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
                let slice = &pq_s[start..=end_incl];
                rq_s.fetch_add(1, Ordering::Relaxed);
                by_s.fetch_add(slice.len() as u64, Ordering::Relaxed);
                let hdr = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    slice.len()
                );
                let _ = stream.write_all(hdr.as_bytes());
                let _ = stream.write_all(slice);
            }
        }
    });

    // Interleaved A/B timing for Scenario A (100k rows, 2-col projection).
    let mut full_a_ms = Vec::with_capacity(iters);
    let mut range_a_ms = Vec::with_capacity(iters);
    let mut http_a_ms = Vec::with_capacity(iters);
    let mut stats_a = None;
    let mut ref_a = None;
    let http_reader = LocalHttpRangeReader {
        addr,
        len: total_bytes,
    };

    for _ in 0..iters {
        let t0 = Instant::now();
        let (rows, sum) = full_decode_sum(&pq, false);
        full_a_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        ref_a = Some((rows, sum));

        let c = CountingRangeReader::new(BytesRangeReader::new(pq.clone()));
        let t1 = Instant::now();
        let res = read_parquet_range(&c, &opts_proj).unwrap();
        let sum_r: f64 = res.columns[1].as_f64().unwrap().iter().sum();
        range_a_ms.push(t1.elapsed().as_secs_f64() * 1000.0);
        assert_eq!((res.rows, sum_r.to_bits()), (rows, sum.to_bits()));
        stats_a = Some(res.stats);

        let r0 = srv_reqs.load(Ordering::Relaxed);
        let b0 = srv_bytes.load(Ordering::Relaxed);
        let t2 = Instant::now();
        let hres = block_on(read_parquet_range_async(&http_reader, &opts_proj)).unwrap();
        let sum_h: f64 = hres.columns[1].as_f64().unwrap().iter().sum();
        http_a_ms.push(t2.elapsed().as_secs_f64() * 1000.0);
        assert_eq!((hres.rows, sum_h.to_bits()), (rows, sum.to_bits()));
        assert_eq!(
            srv_reqs.load(Ordering::Relaxed) - r0,
            hres.stats.range_requests
        );
        assert_eq!(
            srv_bytes.load(Ordering::Relaxed) - b0,
            hres.stats.bytes_read
        );
    }

    // Interleaved A/B timing for Scenario B (100k rows, 2-col projection + 1/10 RG zone-map prune).
    let mut full_b_ms = Vec::with_capacity(iters);
    let mut range_b_ms = Vec::with_capacity(iters);
    let mut http_b_ms = Vec::with_capacity(iters);
    let mut stats_b = None;
    let mut ref_b = None;

    for _ in 0..iters {
        let t0 = Instant::now();
        let (rows, sum) = full_decode_sum(&pq, true);
        full_b_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        ref_b = Some((rows, sum));

        let c = CountingRangeReader::new(BytesRangeReader::new(pq.clone()));
        let t1 = Instant::now();
        let res = read_parquet_range(&c, &opts_pruned).unwrap();
        let sum_r: f64 = res.columns[1].as_f64().unwrap().iter().sum();
        range_b_ms.push(t1.elapsed().as_secs_f64() * 1000.0);
        assert_eq!((res.rows, sum_r.to_bits()), (rows, sum.to_bits()));
        stats_b = Some(res.stats);

        let r0 = srv_reqs.load(Ordering::Relaxed);
        let b0 = srv_bytes.load(Ordering::Relaxed);
        let t2 = Instant::now();
        let hres = block_on(read_parquet_range_async(&http_reader, &opts_pruned)).unwrap();
        let sum_h: f64 = hres.columns[1].as_f64().unwrap().iter().sum();
        http_b_ms.push(t2.elapsed().as_secs_f64() * 1000.0);
        assert_eq!((hres.rows, sum_h.to_bits()), (rows, sum.to_bits()));
        assert_eq!(
            srv_reqs.load(Ordering::Relaxed) - r0,
            hres.stats.range_requests
        );
        assert_eq!(
            srv_bytes.load(Ordering::Relaxed) - b0,
            hres.stats.bytes_read
        );
    }

    stop.store(true, Ordering::Relaxed);
    let _ = TcpStream::connect(addr);
    srv.join().unwrap();

    // Scenario C: standard single-RG 100k-row Parquet file (default Arrow/DuckDB RG sizing),
    // 2-column projection over real HTTP/1.1 206 Partial Content.
    let pq_single = build_fixture(1, 100_000);
    let single_bytes = pq_single.len() as u64;
    let l_c = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr_c = l_c.local_addr().unwrap();
    let c_reqs = Arc::new(AtomicU64::new(0));
    let c_bytes = Arc::new(AtomicU64::new(0));
    let c_stop = Arc::new(AtomicBool::new(false));
    let (pq_cs, rq_cs, by_cs, st_cs) = (
        pq_single.clone(),
        Arc::clone(&c_reqs),
        Arc::clone(&c_bytes),
        Arc::clone(&c_stop),
    );
    let srv_c = std::thread::spawn(move || {
        for stream in l_c.incoming() {
            if st_cs.load(Ordering::Relaxed) {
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
                let slice = &pq_cs[start..=end_incl];
                rq_cs.fetch_add(1, Ordering::Relaxed);
                by_cs.fetch_add(slice.len() as u64, Ordering::Relaxed);
                let hdr = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    slice.len()
                );
                let _ = stream.write_all(hdr.as_bytes());
                let _ = stream.write_all(slice);
            }
        }
    });
    let http_c = LocalHttpRangeReader {
        addr: addr_c,
        len: single_bytes,
    };
    let mut full_c_ms = Vec::with_capacity(iters);
    let mut range_c_ms = Vec::with_capacity(iters);
    let mut http_c_ms = Vec::with_capacity(iters);
    let mut stats_c = None;
    let mut ref_c = None;
    for _ in 0..iters {
        let t0 = Instant::now();
        let (rows, sum) = full_decode_sum(&pq_single, false);
        full_c_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        ref_c = Some((rows, sum));

        let c = CountingRangeReader::new(BytesRangeReader::new(pq_single.clone()));
        let t1 = Instant::now();
        let res = read_parquet_range(&c, &opts_proj).unwrap();
        let sum_r: f64 = res.columns[1].as_f64().unwrap().iter().sum();
        range_c_ms.push(t1.elapsed().as_secs_f64() * 1000.0);
        assert_eq!((res.rows, sum_r.to_bits()), (rows, sum.to_bits()));
        stats_c = Some(res.stats);

        let r0 = c_reqs.load(Ordering::Relaxed);
        let b0 = c_bytes.load(Ordering::Relaxed);
        let t2 = Instant::now();
        let hres = block_on(read_parquet_range_async(&http_c, &opts_proj)).unwrap();
        let sum_h: f64 = hres.columns[1].as_f64().unwrap().iter().sum();
        http_c_ms.push(t2.elapsed().as_secs_f64() * 1000.0);
        assert_eq!((hres.rows, sum_h.to_bits()), (rows, sum.to_bits()));
        assert_eq!(
            c_reqs.load(Ordering::Relaxed) - r0,
            hres.stats.range_requests
        );
        assert_eq!(c_bytes.load(Ordering::Relaxed) - b0, hres.stats.bytes_read);
    }
    c_stop.store(true, Ordering::Relaxed);
    let _ = TcpStream::connect(addr_c);
    srv_c.join().unwrap();

    let sa = stats_a.unwrap();
    let sb = stats_b.unwrap();
    let sc = stats_c.unwrap();
    let (ra_rows, ra_sum) = ref_a.unwrap();
    let (rb_rows, rb_sum) = ref_b.unwrap();
    let (rc_rows, rc_sum) = ref_c.unwrap();
    let (full_a_cold, full_a_warm) = cold_and_warm(&full_a_ms);
    let (range_a_cold, range_a_warm) = cold_and_warm(&range_a_ms);
    let (http_a_cold, http_a_warm) = cold_and_warm(&http_a_ms);
    let (full_b_cold, full_b_warm) = cold_and_warm(&full_b_ms);
    let (range_b_cold, range_b_warm) = cold_and_warm(&range_b_ms);
    let (http_b_cold, http_b_warm) = cold_and_warm(&http_b_ms);
    let (full_c_cold, full_c_warm) = cold_and_warm(&full_c_ms);
    let (range_c_cold, range_c_warm) = cold_and_warm(&range_c_ms);
    let (http_c_cold, http_c_warm) = cold_and_warm(&http_c_ms);

    println!("fixture: 100,000 rows (10 RGs x 10,000), 6 columns, total_file_bytes={total_bytes}, single_rg_bytes={single_bytes}, iters={iters}");
    println!(
        "scenario_A (10 RGs, 2-col projection, all 100k rows): full_cold={full_a_cold:.2}ms full_warm={full_a_warm:.2}ms range_mem_cold={range_a_cold:.2}ms range_mem_warm={range_a_warm:.2}ms range_http206_cold={http_a_cold:.2}ms range_http206_warm={http_a_warm:.2}ms reqs={} bytes={}/{} ({:.1}% saved) parity=EXACT(rows={},sum_bits={:#x})",
        sa.range_requests,
        sa.bytes_read,
        total_bytes,
        (1.0 - sa.bytes_read as f64 / total_bytes as f64) * 100.0,
        ra_rows,
        ra_sum.to_bits(),
    );
    println!(
        "scenario_B (10 RGs, 2-col projection + 1/10 RG zone-map prune): full_cold={full_b_cold:.2}ms full_warm={full_b_warm:.2}ms range_mem_cold={range_b_cold:.2}ms range_mem_warm={range_b_warm:.2}ms range_http206_cold={http_b_cold:.2}ms range_http206_warm={http_b_warm:.2}ms reqs={} pruned={}/{} bytes={}/{} ({:.1}% saved) parity=EXACT(rows={},sum_bits={:#x})",
        sb.range_requests,
        sb.pruned_row_groups,
        sb.total_row_groups,
        sb.bytes_read,
        total_bytes,
        (1.0 - sb.bytes_read as f64 / total_bytes as f64) * 100.0,
        rb_rows,
        rb_sum.to_bits(),
    );
    println!(
        "scenario_C (1 RG x 100k rows, 2-col projection): full_cold={full_c_cold:.2}ms full_warm={full_c_warm:.2}ms range_mem_cold={range_c_cold:.2}ms range_mem_warm={range_c_warm:.2}ms range_http206_cold={http_c_cold:.2}ms range_http206_warm={http_c_warm:.2}ms reqs={} bytes={}/{} ({:.1}% saved) parity=EXACT(rows={},sum_bits={:#x})",
        sc.range_requests,
        sc.bytes_read,
        single_bytes,
        (1.0 - sc.bytes_read as f64 / single_bytes as f64) * 100.0,
        rc_rows,
        rc_sum.to_bits(),
    );
    run_sqlite_baseline(10, 10_000, iters, ra_sum.to_bits(), rb_sum.to_bits());
}
