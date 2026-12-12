//! Run with a fresh directory, reader count, seconds and optional pacing in us.
//! Zero pacing is the throughput test. Paced runs check long-lived snapshots.
use rulite_store::{ColKind, ColumnBatch, ColumnDef, Store};
use std::{
    sync::{Arc, Barrier},
    thread,
    time::{Duration, Instant},
};
fn main() {
    let mut args = std::env::args().skip(1);
    let dir = args.next().unwrap();
    let readers: usize = args.next().unwrap().parse().unwrap();
    let seconds: u64 = args.next().unwrap().parse().unwrap();
    let pause: u64 = args.next().map(|x| x.parse().unwrap()).unwrap_or(0);
    assert!((1..=64).contains(&readers) && seconds > 0);
    std::fs::create_dir(&dir).unwrap();
    let s = Arc::new(Store::open(std::path::Path::new(&dir)).unwrap());
    for i in 1..=8 {
        s.create_table(
            i,
            "t",
            vec![ColumnDef {
                name: "marker".into(),
                kind: ColKind::F64,
            }],
            vec![],
        )
        .unwrap();
    }
    let epoch = s.epoch();
    let pin = s.reader();
    let ready = Arc::new(Barrier::new(readers + 1));
    let mut workers = vec![];
    for _ in 0..readers {
        let store = s.clone();
        let gate = ready.clone();
        workers.push(thread::spawn(move || {
            gate.wait();
            let clock = Instant::now();
            let mut count = 0u64;
            let mut max_ns = 0;
            let mut stalls = 0;
            let mut last = epoch;
            while clock.elapsed().as_secs() < seconds {
                let start = Instant::now();
                let r = store.reader();
                let t = r.table(1).unwrap();
                assert!(r.epoch() >= last);
                last = r.epoch();
                let n = (last - epoch) as usize;
                let v = t.columns[0].as_f64();
                assert_eq!(v.len(), n);
                if n > 0 {
                    let i = (count as usize * 7919) % n;
                    assert_eq!((v[i], v[n - 1]), ((i + 1) as f64, n as f64));
                }
                let time = start.elapsed().as_nanos();
                max_ns = max_ns.max(time);
                stalls += u64::from(time >= 100_000_000);
                count += 1;
                if pause > 0 && count.is_multiple_of(16) {
                    thread::sleep(Duration::from_micros(pause));
                }
            }
            assert!(count > 0);
            (count, max_ns, stalls, clock.elapsed().as_nanos(), last)
        }));
    }
    ready.wait();
    let start = Instant::now();
    let mut ns = vec![];
    while start.elapsed().as_secs() < seconds {
        let val = vec![ColumnBatch::F64(vec![(ns.len() + 1) as f64])];
        let now = Instant::now();
        s.append(1, val).unwrap();
        ns.push(now.elapsed().as_nanos());
        thread::sleep(Duration::from_millis(if pause > 0 { 500 } else { 15 }));
    }
    let mut counts = vec![];
    let mut peak = vec![];
    let mut stalls = vec![];
    let mut elapsed = vec![];
    let mut seen = vec![];
    for w in workers {
        let (n, m, k, t, e) = w.join().unwrap();
        counts.push(n);
        peak.push(m);
        stalls.push(k);
        elapsed.push(t);
        seen.push(e - epoch);
    }
    assert_eq!(pin.rows(1), Some(0));
    assert_eq!(s.reader().rows(1), Some(ns.len()));
    assert!(seen.iter().all(|&n| n > 0));
    for (i, &v) in s.reader().table(1).unwrap().columns[0]
        .as_f64()
        .iter()
        .enumerate()
    {
        assert_eq!(v, (i + 1) as f64);
    }
    println!(
        r#"{{"readers":{readers},"seconds":{seconds},"pause_us":{pause},"read_counts":{counts:?},"reader_ns":{elapsed:?},"max_read_ns":{peak:?},"reads_ge_100ms":{stalls:?},"commits_seen":{seen:?},"commit_ns":{ns:?}}}"#
    );
}
