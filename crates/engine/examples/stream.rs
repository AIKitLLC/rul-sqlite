//! Fixed-cadence appends and continuously checked Rul reads. Use a fresh directory.
use rulite_engine::TileSum;
use rulite_store::{AggSpec, ColKind, ColumnBatch, ColumnDef, Store};
use std::{
    path::Path,
    sync::Barrier,
    thread,
    time::{Duration, Instant},
};

const BATCH: usize = 128;
const LIMIT: usize = 65536;
fn nanos(t: Duration) -> u64 {
    t.as_nanos().try_into().unwrap()
}
fn triangular(n: usize) -> u64 {
    n as u64 * (n + 1) as u64 / 2
}

struct Observations {
    bins: Vec<u64>,
    max: u64,
    stalls: u64,
    first: Vec<Instant>,
    skipped: usize,
    counts: Vec<u64>,
}
fn main() {
    let mut args = std::env::args().skip(1);
    let dir = args.next().unwrap();
    let readers: usize = args.next().unwrap().parse().unwrap();
    let batches: usize = args.next().unwrap().parse().unwrap();
    let period: u64 = args.next().unwrap().parse().unwrap();
    assert!(
        (1..=64).contains(&readers)
            && (2..=512).contains(&batches)
            && (1..=10000).contains(&period)
    );
    let wait_ms: u64 = args.next().map(|x| x.parse().unwrap()).unwrap_or(0);
    let burst: u64 = args.next().map(|x| x.parse().unwrap()).unwrap_or(0);
    assert!(wait_ms <= 10000 && (burst == 0 || wait_ms == 0));
    std::fs::create_dir(&dir).unwrap();
    let db = Store::open(Path::new(&dir)).unwrap();
    let values = |i: usize| {
        vec![ColumnBatch::F64(
            (i * BATCH + 1..=(i + 1) * BATCH)
                .map(|x| x as f64)
                .collect(),
        )]
    };
    db.create_table_with_batch(
        1,
        "events",
        vec![ColumnDef {
            name: "amount".into(),
            kind: ColKind::F64,
        }],
        values(0),
    )
    .unwrap();
    db.register_aggregate(1, "totals", AggSpec::CountSum { value_col: 0 })
        .unwrap();
    let old = db.reader();
    let epoch = old.epoch();
    let ready = Barrier::new(readers + 1);
    let mut publish = Vec::with_capacity(batches);
    let mut due = Vec::with_capacity(batches);
    let mut commit = Vec::with_capacity(batches);
    let mut intervals = Vec::with_capacity(batches);
    let mut bins = vec![0u64; LIMIT + 1];
    let mut slow = 0;
    let mut worst = 0;
    let mut skipped = 0;
    let mut counts = vec![0u64; batches];
    let mut lag = Vec::new();
    let mut ingest = Vec::new();
    thread::scope(|scope| {
        let mut handles = vec![];
        for _ in 0..readers {
            handles.push(scope.spawn(|| {
                let q = TileSum::prepare(BATCH).unwrap();
                let mut obs = Observations {
                    bins: vec![0; LIMIT + 1],
                    max: 0,
                    stalls: 0,
                    first: Vec::with_capacity(batches),
                    skipped: 0,
                    counts: vec![0; batches],
                };
                let mut cursor = db.cursor();
                let mut last = 0;
                ready.wait();
                loop {
                    let start = Instant::now();
                    let r = cursor.current();
                    let table = r.table_ref(1).unwrap();
                    let i = (r.epoch() - epoch) as usize;
                    assert!((last..=batches).contains(&i));
                    let n = (i + 1) * BATCH;
                    let v = table.columns[0].as_f64();
                    assert_eq!(v.len(), n);
                    assert_eq!(
                        q.execute(&v[n - BATCH..]).unwrap(),
                        (triangular(n) - triangular(n - BATCH)) as f64
                    );
                    assert_eq!(
                        r.maintained_agg(1, "totals").unwrap().state.count_sum(),
                        Some((n as i64, triangular(n) as f64))
                    );
                    let end = Instant::now();
                    let ns = nanos(end - start);
                    obs.bins[ns.min(LIMIT as u64) as usize] += 1;
                    obs.max = obs.max.max(ns);
                    obs.stalls += u64::from(ns >= 100_000_000);
                    if i > last {
                        obs.skipped += i - last - 1;
                        obs.first.resize(i, end);
                        last = i;
                    }
                    if i == batches {
                        break;
                    }
                    obs.counts[i] += 1;
                    if burst != 0 && obs.counts[i].is_multiple_of(burst) {
                        cursor.wait_for_change(Duration::from_micros(100));
                    } else if wait_ms != 0 {
                        cursor.wait_for_change(Duration::from_millis(wait_ms));
                    }
                }
                obs
            }));
        }
        ready.wait();
        let origin = Instant::now();
        let mut previous = origin;
        for i in 1..=batches {
            let batch = values(i);
            let target = origin + Duration::from_millis(period * i as u64);
            thread::sleep(target.saturating_duration_since(Instant::now()));
            let start = Instant::now();
            let result = db.append(1, batch).unwrap();
            let end = Instant::now();
            assert_eq!(result, epoch + i as u64);
            due.push(target);
            publish.push(end);
            commit.push(nanos(end - start));
            intervals.push(nanos(end - previous));
            previous = end;
        }
        for h in handles {
            let o = h.join().unwrap();
            for (i, t) in o.first.into_iter().enumerate() {
                lag.push(nanos(t.saturating_duration_since(publish[i])));
                ingest.push(nanos(t.duration_since(due[i])));
            }
            for (a, b) in counts.iter_mut().zip(o.counts) {
                *a += b;
            }
            for (a, b) in bins.iter_mut().zip(o.bins) {
                *a += b;
            }
            slow += o.stalls;
            worst = worst.max(o.max);
            skipped += o.skipped;
        }
    });
    assert_eq!(old.rows(1), Some(BATCH));
    assert_eq!(old.epoch(), epoch);
    for i in 0..=batches {
        let r = db.reader_at(epoch + i as u64).unwrap();
        let t = r.table(1).unwrap();
        let v = t.columns[0].as_f64();
        assert_eq!(v.len(), (i + 1) * BATCH);
        assert!(v.iter().enumerate().all(|(j, &x)| x == (j + 1) as f64));
    }
    let total = counts.iter().sum::<u64>();
    assert_eq!(total + readers as u64, bins.iter().sum::<u64>());
    let hist: Vec<_> = bins
        .iter()
        .enumerate()
        .filter(|(_, v)| **v > 0)
        .map(|(i, &n)| [i as u64, n])
        .collect();
    println!(
        r#"{{"readers":{readers},"period_ms":{period},"wait_ms":{wait_ms},"burst":{burst},"batch":{BATCH},"counts":{counts:?},"interval_ns":{intervals:?},"commit_ns":{commit:?},"visibility_ns":{lag:?},"ingest_ns":{ingest:?},"skipped":{skipped},"stalls":{slow},"max_ns":{worst},"hist_ns":{hist:?}}}"#
    );
}
