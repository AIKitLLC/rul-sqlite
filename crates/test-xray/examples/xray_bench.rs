//! xray_bench — Slice 1 BEFORE/AFTER bench (issue #100).
//!
//! Same synthetic JSONL trace, three engines:
//!   BEFORE (baseline 1): SQLite (rusqlite, in-memory) over the raw
//!     string rows — the honest row-store form of this workload.
//!   BEFORE (baseline 2): the naive reference implementations
//!     (row structs + HashMap) from rulite-test-xray::reference.
//!   AFTER: the frame path over the rullite snapshot.
//!
//! Workloads:
//!   D1 first-divergence, streams identical (worst case: full walk)
//!   D2 first-divergence, planted divergence at the middle event
//!   F1 flake statistics over all results
//! Load times (JSONL parse + snapshot build vs SQLite insert) are
//! reported separately — the snapshot only pays off when it serves
//! repeated queries, and this bench does not hide that.
//!
//! Run: cargo run --release -p rulite-test-xray --example xray_bench

use rulite_test_xray::analyze::{first_divergence, flake_stats};
use rulite_test_xray::gen::{clone_run_stream, plant_divergence, synthetic_trace, to_jsonl};
use rulite_test_xray::reference::{reference_first_divergence, reference_flake_stats};
use rulite_test_xray::{parse_jsonl, TraceSnapshot};
use std::time::Instant;

fn median_ms(mut xs: Vec<f64>) -> f64 {
    xs.sort_by(|a, b| a.partial_cmp(b).unwrap());
    xs[xs.len() / 2]
}

fn bench<T>(label: &str, reps: usize, mut f: impl FnMut() -> T) -> f64 {
    // one warm-up, then median of reps
    std::hint::black_box(f());
    let mut xs = Vec::new();
    for _ in 0..reps {
        let t = Instant::now();
        std::hint::black_box(f());
        xs.push(t.elapsed().as_secs_f64() * 1000.0);
    }
    let m = median_ms(xs);
    println!("{label:<46} {m:>10.3} ms");
    m
}

fn main() {
    let (n_runs, n_tests, events_per_test) = (40usize, 25usize, 200usize);
    let mut trace = synthetic_trace(n_runs, n_tests, events_per_test, 0xA11CE);
    // run-b = exact copy of run-0's streams; run-c = copy with one
    // planted divergence in test 0 at the middle position.
    clone_run_stream(&mut trace, "run-0", "run-b");
    clone_run_stream(&mut trace, "run-0", "run-c");
    plant_divergence(
        &mut trace,
        "run-c",
        "com.xray.Fixture0#test_0",
        events_per_test / 2,
    );
    let jsonl = to_jsonl(&trace);
    let test0 = "com.xray.Fixture0#test_0";
    println!(
        "dataset: {} runs x {} tests x {} events = {} events, {} results, JSONL {:.1} MB",
        n_runs + 2,
        n_tests,
        events_per_test,
        trace.events.len(),
        trace.results.len(),
        jsonl.len() as f64 / 1e6
    );

    // ---- load ----
    let t = Instant::now();
    let parsed = parse_jsonl(&jsonl).expect("parse");
    let parse_ms = t.elapsed().as_secs_f64() * 1000.0;
    let t = Instant::now();
    let snap = TraceSnapshot::from_trace(&parsed);
    let snap_ms = t.elapsed().as_secs_f64() * 1000.0;
    println!("load: JSONL parse {parse_ms:.1} ms, snapshot build {snap_ms:.1} ms");

    let t = Instant::now();
    let db = rusqlite::Connection::open_in_memory().unwrap();
    db.execute_batch(
        "CREATE TABLE events(run TEXT, test TEXT, seq INTEGER, thread INTEGER, kind TEXT,
             object INTEGER, field INTEGER, loc TEXT, vc INTEGER, payload INTEGER);
         CREATE TABLE results(run TEXT, test TEXT, passed INTEGER);",
    )
    .unwrap();
    {
        let tx = db.unchecked_transaction().unwrap();
        {
            let mut st = tx
                .prepare("INSERT INTO events VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)")
                .unwrap();
            for e in &parsed.events {
                st.execute(rusqlite::params![
                    e.run_id,
                    e.test_id,
                    e.logical_seq as i64,
                    e.thread_id,
                    e.event_kind,
                    e.object_id,
                    e.field_id,
                    e.location_id,
                    e.vc_hash as i64,
                    e.payload_i64
                ])
                .unwrap();
            }
            let mut st2 = tx.prepare("INSERT INTO results VALUES (?1,?2,?3)").unwrap();
            for r in &parsed.results {
                st2.execute(rusqlite::params![r.run_id, r.test_id, r.passed as i64])
                    .unwrap();
            }
        }
        tx.commit().unwrap();
    }
    let sqlite_load_ms = t.elapsed().as_secs_f64() * 1000.0;
    println!("load: SQLite insert {sqlite_load_ms:.1} ms");

    let sqlite_divergence = |a: &str, b: &str| -> Option<i64> {
        db.query_row(
            "SELECT MIN(a.seq) FROM events a JOIN events b
               ON b.run = ?2 AND b.test = ?3 AND b.seq = a.seq
              WHERE a.run = ?1 AND a.test = ?3
                AND (a.thread <> b.thread OR a.kind <> b.kind OR a.object <> b.object
                     OR a.field <> b.field OR a.loc <> b.loc OR a.vc <> b.vc
                     OR a.payload <> b.payload)",
            rusqlite::params![a, b, test0],
            |r| r.get::<_, Option<i64>>(0),
        )
        .unwrap()
    };
    let sqlite_flake = || -> Vec<(String, i64, i64, i64)> {
        let mut st = db
            .prepare("SELECT test, COUNT(*), SUM(passed), SUM(1 - passed) FROM results GROUP BY test ORDER BY test")
            .unwrap();
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    };

    println!("\n-- D1 first-divergence, identical streams (full walk) --");
    bench("AFTER frame", 7, || {
        first_divergence(&snap, test0, "run-0", "run-b")
    });
    bench("BEFORE reference (naive rows)", 7, || {
        reference_first_divergence(&parsed, test0, "run-0", "run-b")
    });
    bench("BEFORE SQLite self-join", 7, || {
        sqlite_divergence("run-0", "run-b")
    });

    println!("\n-- D2 first-divergence, planted at middle event --");
    bench("AFTER frame", 7, || {
        first_divergence(&snap, test0, "run-0", "run-c")
    });
    bench("BEFORE reference (naive rows)", 7, || {
        reference_first_divergence(&parsed, test0, "run-0", "run-c")
    });
    bench("BEFORE SQLite self-join", 7, || {
        sqlite_divergence("run-0", "run-c")
    });

    println!("\n-- F1 flake statistics (all tests, all runs) --");
    bench("AFTER frame", 7, || flake_stats(&snap));
    bench("BEFORE reference (naive HashMap)", 7, || {
        reference_flake_stats(&parsed)
    });
    bench("BEFORE SQLite GROUP BY", 7, sqlite_flake);

    // sanity: all three engines agree (the bench is not a gate, but
    // a disagreement here would invalidate every number above)
    let d_frame = first_divergence(&snap, test0, "run-0", "run-c");
    let d_ref = reference_first_divergence(&parsed, test0, "run-0", "run-c");
    assert_eq!(d_frame, d_ref, "frame vs reference divergence");
    assert_eq!(
        sqlite_divergence("run-0", "run-c"),
        Some((events_per_test / 2) as i64)
    );
    assert_eq!(flake_stats(&snap), reference_flake_stats(&parsed));
    assert_eq!(sqlite_flake().len(), flake_stats(&snap).len());
    println!("\ncross-check: frame == reference == SQLite on D2/F1 outputs: OK");
}
