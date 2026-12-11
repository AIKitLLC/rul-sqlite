//! F7 ingest throughput bench (context numbers, not gated):
//! generates the deterministic 1M-row events dataset (id, category,
//! amount + city/status TEXT), serialises it to CSV and Arrow IPC,
//! then times ingest into a fresh store per format.
use std::io::Cursor;
use std::time::Instant;

use rulite_columns::gen_text_dataset;
use rulite_interchange::{export_arrow_ipc, import_arrow_ipc, ingest_csv_str};
use rulite_store::{ColKind, ColumnBatch, ColumnDef, Store};

fn tmpdir(tag: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("rulite-ix-bench-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn main() {
    let n: usize = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(1_000_000);
    let ds = gen_text_dataset(n);
    // CSV serialisation (outside the timed ingest).
    let mut csv = String::with_capacity(n * 40);
    csv.push_str("id,category,amount,city,status\n");
    let cities = ds.city.decode_all();
    let statuses = ds.status.decode_all();
    for i in 0..n {
        // Generated city/status values contain no commas/quotes, so
        // plain joining is valid CSV for this dataset.
        csv.push_str(&format!(
            "{},{},{},{},{}\n",
            ds.base.id[i] as i64,
            ds.base.category[i] as i64,
            ds.base.amount[i] as i64,
            cities[i],
            statuses[i]
        ));
    }
    // Arrow IPC bytes via a source store table.
    let dir0 = tmpdir("src");
    let src = Store::open(&dir0).unwrap();
    src.create_table(
        1,
        "events",
        vec![
            ColumnDef {
                name: "id".into(),
                kind: ColKind::F64,
            },
            ColumnDef {
                name: "category".into(),
                kind: ColKind::F64,
            },
            ColumnDef {
                name: "amount".into(),
                kind: ColKind::F64,
            },
            ColumnDef {
                name: "city".into(),
                kind: ColKind::Text,
            },
            ColumnDef {
                name: "status".into(),
                kind: ColKind::Text,
            },
        ],
        vec![],
    )
    .unwrap();
    src.append(
        1,
        vec![
            ColumnBatch::F64(ds.base.id.clone()),
            ColumnBatch::F64(ds.base.category.clone()),
            ColumnBatch::F64(ds.base.amount.clone()),
            ColumnBatch::Text(cities),
            ColumnBatch::Text(statuses),
        ],
    )
    .unwrap();
    let mut ipc: Vec<u8> = Vec::new();
    export_arrow_ipc(&src.reader().table(1).unwrap(), &mut ipc).unwrap();
    println!(
        "dataset rows={n} csv_bytes={} arrow_ipc_bytes={}",
        csv.len(),
        ipc.len()
    );

    let dir1 = tmpdir("csv");
    let s1 = Store::open(&dir1).unwrap();
    let t0 = Instant::now();
    ingest_csv_str(&s1, 1, "events", &csv).unwrap();
    let csv_secs = t0.elapsed().as_secs_f64();
    assert_eq!(s1.reader().rows(1), Some(n));
    println!(
        "CSV ingest: {n} rows in {csv_secs:.3}s = {:.0} rows/sec",
        n as f64 / csv_secs
    );

    let dir2 = tmpdir("arrow");
    let s2 = Store::open(&dir2).unwrap();
    let t0 = Instant::now();
    import_arrow_ipc(&s2, 1, "events", Cursor::new(ipc)).unwrap();
    let arrow_secs = t0.elapsed().as_secs_f64();
    assert_eq!(s2.reader().rows(1), Some(n));
    assert_eq!(
        s2.reader().table(1).unwrap().checksum(),
        src.reader().table(1).unwrap().checksum(),
        "arrow ingest checksum must equal source"
    );
    println!(
        "Arrow IPC ingest: {n} rows in {arrow_secs:.3}s = {:.0} rows/sec",
        n as f64 / arrow_secs
    );
    for d in [dir0, dir1, dir2] {
        let _ = std::fs::remove_dir_all(d);
    }
}
