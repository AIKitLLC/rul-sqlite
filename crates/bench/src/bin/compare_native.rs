//! Machine-readable Q1–Q5 measurements. No cached files or formatted timing logs.
use rulite_engine::{gen_dataset, group_by_single_pass, run_scalar, Engine, Query};
use rulite_store::{ColKind, ColumnBatch, ColumnDef, Store};
use rusqlite::{params, Connection};
use std::{env, fs, hint::black_box, path::Path, time::Instant};

const N: usize = 1_000_000;
const REPS: usize = 15;

fn measure(mut query: impl FnMut(usize) -> Vec<f64>) {
    let mut results = Vec::new();
    let mut samples = Vec::new();
    for i in 0..REPS + 3 {
        let key = (731947 + i * 104729) % N;
        let start = Instant::now();
        let row = black_box(query(black_box(key)));
        let elapsed = start.elapsed().as_nanos();
        assert!(row.iter().all(|x| x.is_finite()));
        if i >= 3 {
            results.push(row);
            samples.push(elapsed);
        }
    }
    println!(r#"{{"results":{results:?},"ns":{samples:?}}}"#);
}

fn dir_size(path: &Path) -> u64 {
    let mut total = 0u64;
    for entry in fs::read_dir(path).unwrap() {
        let entry = entry.unwrap();
        let meta = entry.metadata().unwrap();
        if meta.is_dir() {
            total += dir_size(&entry.path());
        } else {
            total += meta.len();
        }
    }
    total
}

fn run_sqlite(ds: &rulite_columns::Dataset) -> rusqlite::Result<()> {
    let mut db = Connection::open_in_memory()?;
    db.execute_batch("CREATE TABLE events(id INTEGER PRIMARY KEY, category INTEGER, amount REAL)")?;
    let tx = db.transaction()?;
    {
        let mut insert = tx.prepare("INSERT INTO events VALUES (?,?,?)")?;
        for i in 0..N {
            insert.execute(params![
                ds.id[i] as i64,
                ds.category[i] as i64,
                ds.amount[i]
            ])?;
        }
    }
    tx.commit()?;
    println!(r#"{{"sqlite":"{}"}}"#, rusqlite::version());
    for sql in include_str!("../../compare.sql").lines() {
        let mut stmt = db.prepare(sql)?;
        let cols = stmt.column_count();
        let point = stmt.parameter_count() == 1;
        measure(|key| {
            let mut rows = if point {
                stmt.query([key as i64])
            } else {
                stmt.query([])
            }
            .unwrap();
            let mut out = Vec::new();
            while let Some(row) = rows.next().unwrap() {
                for i in 0..cols {
                    out.push(row.get::<_, f64>(i).unwrap());
                }
            }
            out
        });
    }
    Ok(())
}

fn run_rul_sqlite(engine: &Engine) {
    let ds = engine.dataset();
    let sum = Query::SumAll { value_col: 2 };
    let full = engine.prepare(&sum, false).0.unwrap();
    let inputs = engine.inputs(&sum, None);
    measure(|_| vec![ds.n as f64, run_scalar(&full, &inputs)]);
    let q2 = engine.prepare_amount_gt(9900.).unwrap();
    assert!(q2.is_packed());
    measure(|_| {
        let (count, sum) = q2.execute();
        vec![count as f64, sum]
    });
    let slice_sum = rulite_engine::TileSum::prepare(1000).unwrap();
    let index = engine.pk_index();
    measure(|_| {
        let (lo, hi) = engine.range_bounds(500000., 501000.);
        vec![
            (hi - lo) as f64,
            slice_sum.execute(&index.amounts[lo..hi]).unwrap(),
        ]
    });
    measure(|key| vec![engine.point(key as f64).unwrap()]);
    let categories = engine.categories_u8();
    measure(|_| {
        let (counts, sums) = group_by_single_pass(&categories, &ds.amount);
        (0..16)
            .flat_map(|i| [i as f64, counts[i] as f64, sums[i]])
            .collect()
    });
}

fn measure_disk_footprint(dir: &Path) -> rusqlite::Result<()> {
    let ds = gen_dataset(N);

    // 1. rul-sqlite native L4 + F1 compressed store
    let rul_dir = dir.join("rulite-store");
    let _ = fs::remove_dir_all(&rul_dir);
    {
        let store = Store::open_compressed(&rul_dir).unwrap();
        let defs = ["id", "category", "amount"]
            .into_iter()
            .map(|name| ColumnDef {
                name: name.to_string(),
                kind: ColKind::F64,
            })
            .collect();
        store.create_table(1, "events", defs, vec![]).unwrap();
        store
            .append(
                1,
                vec![
                    ColumnBatch::F64(ds.id.clone()),
                    ColumnBatch::F64(ds.category.clone()),
                    ColumnBatch::F64(ds.amount.clone()),
                ],
            )
            .unwrap();
        assert_eq!(store.reader().table(1).unwrap().rows(), N);
    }
    let rul_bytes = dir_size(&rul_dir);

    // 2. SQLite native on-disk .db file (same schema and rows)
    let sqlite_path = dir.join("events.sqlite");
    let _ = fs::remove_file(&sqlite_path);
    {
        let mut db = Connection::open(&sqlite_path)?;
        db.execute_batch(
            "CREATE TABLE events(id INTEGER PRIMARY KEY, category INTEGER, amount REAL)",
        )?;
        let tx = db.transaction()?;
        {
            let mut insert = tx.prepare("INSERT INTO events VALUES (?,?,?)")?;
            for i in 0..N {
                insert.execute(params![
                    ds.id[i] as i64,
                    ds.category[i] as i64,
                    ds.amount[i]
                ])?;
            }
        }
        tx.commit()?;
        let count: i64 = db.query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0))?;
        assert_eq!(count as usize, N);
    }
    let sqlite_bytes = fs::metadata(&sqlite_path).unwrap().len();

    println!(r#"{{"rul-sqlite":{rul_bytes},"SQLite":{sqlite_bytes}}}"#);
    Ok(())
}

fn main() -> rusqlite::Result<()> {
    let args: Vec<String> = env::args().collect();
    match args.get(1).map(String::as_str) {
        None => {
            let engine = Engine::new(gen_dataset(N));
            run_sqlite(engine.dataset())?;
            run_rul_sqlite(&engine);
            Ok(())
        }
        Some("--only") => match args.get(2).map(String::as_str) {
            Some("sqlite") => {
                let ds = gen_dataset(N);
                run_sqlite(&ds)
            }
            Some("rul-sqlite") => {
                let engine = Engine::new(gen_dataset(N));
                run_rul_sqlite(&engine);
                Ok(())
            }
            other => panic!("expected `sqlite` or `rul-sqlite` after --only, got {other:?}"),
        },
        Some("--disk-footprint") => {
            let dir = args
                .get(2)
                .expect("expected directory path after --disk-footprint");
            measure_disk_footprint(Path::new(dir))
        }
        other => panic!("unexpected argument {other:?}"),
    }
}
