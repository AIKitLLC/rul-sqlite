//! Machine-readable Q1–Q5 measurements. No cached files or formatted timing logs.
use rulite_engine::{
    build_zone_map, gen_dataset, group_by_single_pass, run_scalar, run_scalar_zm, Engine, Pred,
    Query,
};
use rusqlite::{params, Connection};
use std::{hint::black_box, time::Instant};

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

fn main() -> rusqlite::Result<()> {
    let engine = Engine::new(gen_dataset(N));
    let ds = engine.dataset();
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
    let sum = Query::SumAll { value_col: 2 };
    let full = engine.prepare(&sum, false).0.unwrap();
    let inputs = engine.inputs(&sum, None);
    measure(|_| vec![ds.n as f64, run_scalar(&full, &inputs)]);
    let filter = |count| Query::FilterAgg {
        filter_col: 2,
        pred: Pred::Gt,
        thr: 9900.,
        count,
    };
    let total = engine.prepare(&filter(false), false).0.unwrap();
    let count = engine.prepare(&filter(true), false).1.unwrap();
    let q = filter(false);
    let filtered = engine.inputs(&q, None);
    let zones = build_zone_map(&ds.amount);
    measure(|_| {
        vec![
            run_scalar_zm(&count, &filtered, &zones),
            run_scalar_zm(&total, &filtered, &zones),
        ]
    });
    let slice_sum = Engine::prepare_sized(1000, &sum, false).0.unwrap();
    let index = engine.pk_index();
    measure(|_| {
        let (lo, hi) = engine.range_bounds(500000., 501000.);
        vec![
            (hi - lo) as f64,
            run_scalar(&slice_sum, &[&index.amounts[lo..hi]]),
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
    Ok(())
}
