//! L4 mandatory tests: round-trip, pinned-epoch readers, single
//! writer per table, multi-table epoch publication, FK-at-commit,
//! and the kill -9 mid-commit recovery loop (n=20).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use rulite_frames::Pred;
use rulite_store::{ColKind, Column, ColumnBatch, ColumnDef, ForeignKey, Store};

fn tmpdir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("rulite-store-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn f64defs(names: &[&str]) -> Vec<ColumnDef> {
    names
        .iter()
        .map(|n| ColumnDef {
            name: n.to_string(),
            kind: ColKind::F64,
        })
        .collect()
}

fn batch(cols: Vec<Vec<f64>>) -> Vec<ColumnBatch> {
    cols.into_iter().map(ColumnBatch::F64).collect()
}

#[test]
fn round_trip_exact_including_text() {
    let dir = tmpdir("roundtrip");
    let store = Store::open(&dir).unwrap();
    store
        .create_table(
            1,
            "events",
            vec![
                ColumnDef {
                    name: "id".into(),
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
            ],
            vec![],
        )
        .unwrap();
    let cities: Vec<String> = ["Zürich", "", "São Paulo", "Zürich", "東京"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    store
        .append(
            1,
            vec![
                ColumnBatch::F64(vec![0.0, 1.0, 2.0, 3.0, 4.0]),
                ColumnBatch::F64(vec![10.0, 20.0, 30.0, 40.0, 50.0]),
                ColumnBatch::Text(cities.clone()),
            ],
        )
        .unwrap();
    store
        .update(1, vec![(0, Pred::Eq, 2.0)], vec![(1, 99.0)])
        .unwrap();
    store.delete(1, vec![(0, Pred::Eq, 4.0)]).unwrap();
    let before = store.reader().table(1).unwrap();
    let sum_before = before.checksum();
    drop(store);

    let store2 = Store::open(&dir).unwrap();
    let t = store2.reader().table(1).unwrap();
    assert_eq!(
        t.checksum(),
        sum_before,
        "reloaded snapshot must be bit-exact"
    );
    assert_eq!(t.rows(), 4);
    assert_eq!(t.columns[1].as_f64(), &[10.0, 20.0, 99.0, 40.0]);
    match &t.columns[2] {
        Column::Text(tc) => assert_eq!(
            tc.decode_all(),
            vec![
                "Zürich".to_string(),
                "".to_string(),
                "São Paulo".to_string(),
                "Zürich".to_string()
            ]
        ),
        _ => panic!("city must reload as TEXT"),
    }
    assert!(
        store2.epoch() >= 4,
        "create+append+update+delete = >=4 epochs, got {}",
        store2.epoch()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn pinned_reader_sees_one_epoch_never_torn() {
    let dir = tmpdir("pin");
    let store = Arc::new(Store::open(&dir).unwrap());
    store.create_table(1, "t", f64defs(&["v"]), vec![]).unwrap();
    store.append(1, batch(vec![vec![1.0; 10]])).unwrap();
    let pinned = store.reader();
    let pinned_checksum = pinned.table(1).unwrap().checksum();
    store.append(1, batch(vec![vec![2.0; 10]])).unwrap();
    store.append(1, batch(vec![vec![3.0; 10]])).unwrap();
    assert_eq!(
        pinned.rows(1),
        Some(10),
        "pinned reader must stay on its epoch"
    );
    assert_eq!(pinned.table(1).unwrap().checksum(), pinned_checksum);
    assert_eq!(store.reader().rows(1), Some(30));
    let old = store.reader_at(pinned.epoch()).unwrap();
    assert_eq!(old.rows(1), Some(10));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn concurrent_readers_during_repeated_commits() {
    let dir = tmpdir("concread");
    let store = Arc::new(Store::open(&dir).unwrap());
    store.create_table(1, "t", f64defs(&["v"]), vec![]).unwrap();
    store.append(1, batch(vec![vec![0.0; 10]])).unwrap();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut readers = Vec::new();
    for _ in 0..4 {
        let (s, st) = (store.clone(), stop.clone());
        readers.push(std::thread::spawn(move || {
            while !st.load(std::sync::atomic::Ordering::Relaxed) {
                let r = s.reader();
                let t = r.table(1).unwrap();
                assert_eq!(
                    t.rows() % 10,
                    0,
                    "epoch {} torn row count {}",
                    r.epoch(),
                    t.rows()
                );
                let vals = t.columns[0].as_f64();
                // batches are marker-valued: batch k holds only k's,
                // in order — any single-epoch snapshot is a prefix of
                // whole batches with contiguous markers 0..=k.
                for (i, w) in vals.chunks(10).enumerate() {
                    assert!(
                        w.iter().all(|&v| v == i as f64),
                        "epoch {} mixed batch at chunk {i}",
                        r.epoch()
                    );
                }
            }
        }));
    }
    for k in 1..30 {
        store.append(1, batch(vec![vec![k as f64; 10]])).unwrap();
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    for r in readers {
        r.join().unwrap();
    }
    assert_eq!(store.reader().rows(1), Some(300));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn multi_table_commit_publishes_one_epoch_atomically() {
    let dir = tmpdir("multi");
    let store = Arc::new(Store::open(&dir).unwrap());
    store.create_table(1, "a", f64defs(&["v"]), vec![]).unwrap();
    store.create_table(2, "b", f64defs(&["v"]), vec![]).unwrap();
    // Deliberately pass parts in reverse id order: locks must still be
    // taken in increasing table-id order internally.
    store
        .append_multi(vec![
            (2, batch(vec![vec![7.0; 5]])),
            (1, batch(vec![vec![7.0; 5]])),
        ])
        .unwrap();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let s2 = store.clone();
    let st2 = stop.clone();
    let reader = std::thread::spawn(move || {
        while !st2.load(std::sync::atomic::Ordering::Relaxed) {
            let r = s2.reader();
            let a = r.table(1).unwrap();
            let b = r.table(2).unwrap();
            assert_eq!(
                a.rows(),
                b.rows(),
                "epoch {}: multi-table commit torn across tables",
                r.epoch()
            );
            assert_eq!(
                a.checksum(),
                b.checksum(),
                "epoch {}: marker mismatch across tables",
                r.epoch()
            );
        }
    });
    for k in 1..20 {
        let v = k as f64;
        store
            .append_multi(vec![
                (1, batch(vec![vec![v; 5]])),
                (2, batch(vec![vec![v; 5]])),
            ])
            .unwrap();
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    reader.join().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn single_writer_per_table_serialises_and_diff_tables_parallel() {
    let dir = tmpdir("writers");
    let store = Arc::new(Store::open(&dir).unwrap());
    store.create_table(1, "a", f64defs(&["v"]), vec![]).unwrap();
    store.create_table(2, "b", f64defs(&["v"]), vec![]).unwrap();
    // Same table: 4 concurrent writers x 25 batches x 10 rows = 1000.
    let mut hs = Vec::new();
    for _ in 0..4 {
        let s = store.clone();
        hs.push(std::thread::spawn(move || {
            for _ in 0..25 {
                s.append(1, batch(vec![vec![1.0; 10]])).unwrap();
            }
        }));
    }
    // Different table concurrently: must also succeed fully.
    let s = store.clone();
    hs.push(std::thread::spawn(move || {
        for _ in 0..50 {
            s.append(2, batch(vec![vec![2.0; 10]])).unwrap();
        }
    }));
    for h in hs {
        h.join().unwrap();
    }
    assert_eq!(
        store.reader().rows(1),
        Some(1000),
        "no lost appends on the shared table"
    );
    assert_eq!(store.reader().rows(2), Some(500));
    // And it all survives a reopen.
    drop(store);
    let store = Store::open(&dir).unwrap();
    assert_eq!(store.reader().rows(1), Some(1000));
    assert_eq!(store.reader().rows(2), Some(500));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn fk_checked_at_commit_and_violation_aborts() {
    let dir = tmpdir("fk");
    let store = Store::open(&dir).unwrap();
    store
        .create_table(1, "dim", f64defs(&["k"]), vec![])
        .unwrap();
    store
        .create_table(
            2,
            "fact",
            f64defs(&["k"]),
            vec![ForeignKey {
                column: 0,
                ref_table: 1,
                ref_column: 0,
            }],
        )
        .unwrap();
    store.append(1, batch(vec![vec![1.0, 2.0, 3.0]])).unwrap();
    store.append(2, batch(vec![vec![1.0, 2.0]])).unwrap();
    let epoch_before = store.epoch();
    let err = store.append(2, batch(vec![vec![99.0]])).unwrap_err();
    assert!(
        format!("{err}").contains("FK violation"),
        "unexpected error: {err}"
    );
    assert_eq!(
        store.epoch(),
        epoch_before,
        "failed FK commit must not publish an epoch"
    );
    assert_eq!(
        store.reader().rows(2),
        Some(2),
        "failed FK commit must not swap the table"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// kill -9 mid-commit recovery: child process appends forever; the
// parent kills it at randomised points (20 rounds) and after each
// kill the store must open as either the old or the new manifest,
// fully consistent (open() verifies every checksum; aggregates here
// verify the sequential-value invariant).
// ---------------------------------------------------------------------------

const CRASH_ROUNDS: usize = 20;

#[test]
fn crash_child_writer() {
    let Ok(dir) = std::env::var("RULITE_CRASH_DIR") else {
        return;
    };
    let dir = PathBuf::from(dir);
    let store = Store::open(&dir).unwrap();
    if store.reader().table(1).is_none() {
        store
            .create_table(1, "t", f64defs(&["id", "amount", "dbl"]), vec![])
            .unwrap();
    }
    loop {
        let start = store.reader().rows(1).unwrap_or(0) as f64;
        let ids: Vec<f64> = (0..50).map(|i| start + i as f64).collect();
        let dbl: Vec<f64> = ids.iter().map(|v| v * 2.0).collect();
        store.append(1, batch(vec![ids.clone(), ids, dbl])).unwrap();
    }
}

#[test]
fn kill9_mid_commit_recovery_20_rounds() {
    if std::env::var("RULITE_CRASH_DIR").is_ok() {
        return;
    }
    let dir = tmpdir("kill9");
    let exe = std::env::current_exe().unwrap();
    let mut seed = 0x1234_5678_9abc_def0u64;
    let mut next_rand = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    for round in 0..CRASH_ROUNDS {
        let mut child = std::process::Command::new(&exe)
            .args(["crash_child_writer", "--exact", "--nocapture"])
            .env("RULITE_CRASH_DIR", &dir)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let delay_ms = 5 + (next_rand() % 75);
        std::thread::sleep(std::time::Duration::from_millis(delay_ms));
        child.kill().unwrap(); // SIGKILL on unix
        child.wait().unwrap();
        // Opening verifies manifest checksums; now verify semantics:
        // rows are whole batches of 50 sequential ids, amount == id,
        // dbl == 2*id, sum(id) == rows*(rows-1)/2 exactly.
        let store = Store::open(&dir)
            .unwrap_or_else(|e| panic!("round {round}: store must open after kill -9, got {e}"));
        if let Some(t) = store.reader().table(1) {
            let rows = t.rows();
            assert_eq!(rows % 50, 0, "round {round}: torn batch, rows={rows}");
            let (cnt, sum) = t.agg(1);
            assert_eq!(cnt as usize, rows);
            let expect = rows as f64 * (rows as f64 - 1.0) / 2.0;
            assert_eq!(
                sum, expect,
                "round {round}: aggregate mismatch at rows={rows}"
            );
            let (_, sum2) = t.agg(2);
            assert_eq!(
                sum2,
                expect * 2.0,
                "round {round}: second column torn at rows={rows}"
            );
        }
        drop(store);
    }
    println!("kill9 recovery: {CRASH_ROUNDS}/{CRASH_ROUNDS} rounds consistent");
    let _ = std::fs::remove_dir_all(&dir);
    let _ = Path::new(&dir);
}

#[test]
fn compressed_round_trip_bit_exact_and_smaller() {
    // F1: same data through a compression-enabled store must reload
    // bit-exact (checksum is over decoded values) and the on-disk
    // column files must be smaller than the raw layout.
    let dir = tmpdir("compressed");
    let n = 100_000usize;
    let ids: Vec<f64> = (0..n).map(|i| i as f64).collect();
    let amounts: Vec<f64> = (0..n).map(|i| (1 + (i * 7919) % 10_000) as f64).collect();
    let store = Store::open_compressed(&dir).unwrap();
    store
        .create_table(1, "events", f64defs(&["id", "amount"]), vec![])
        .unwrap();
    store.append(1, batch(vec![ids, amounts])).unwrap();
    let before = store.reader().table(1).unwrap().checksum();
    drop(store);

    let mut disk: u64 = 0;
    for e in std::fs::read_dir(&dir).unwrap() {
        let e = e.unwrap();
        let name = e.file_name().to_string_lossy().to_string();
        if name.ends_with(".ccol") {
            disk += e.metadata().unwrap().len();
        }
        assert!(
            !name.ends_with(".col"),
            "compressed store must not write raw .col files: {name}"
        );
    }
    let raw = (n * 8 * 2 + 16) as u64;
    assert!(
        disk * 2 <= raw,
        "compressed disk {disk} must be <=50% of raw {raw}"
    );

    // Plain open() reads the compressed store too (format-driven).
    let store2 = Store::open(&dir).unwrap();
    let t = store2.reader().table(1).unwrap();
    assert_eq!(t.checksum(), before, "compressed reload must be bit-exact");
    assert_eq!(
        t.agg(1),
        (n as i64, t.columns[1].as_f64().iter().sum::<f64>())
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cursor_refreshes_after_publication_and_keeps_owned_pins() {
    let dir = tmpdir("cursor");
    let db = Store::open(&dir).unwrap();
    let mut c = db.cursor();
    assert!(c.current().table_ref(1).is_none());
    for id in 1..=2 {
        db.create_table(id, "events", f64defs(&["amount"]), vec![])
            .unwrap();
    }
    let old = c.current().clone();
    db.append(1, vec![]).unwrap_err();
    assert_eq!(c.current().epoch(), old.epoch());
    for i in 1..=8 {
        let a = batch(vec![vec![i as f64]]);
        let b = batch(vec![vec![-(i as f64)]]);
        let epoch = db.append_multi(vec![(1, a), (2, b)]).unwrap();
        let r = c.current();
        assert_eq!(r.epoch(), epoch);
        for (id, sign) in [(1, 1.), (2, -1.)] {
            assert_eq!(r.rows(id), Some(i));
            assert_eq!(
                r.table_ref(id).unwrap().columns[0].as_f64()[i - 1],
                sign * i as f64
            );
            assert_eq!(old.rows(id), Some(0));
        }
        assert_eq!(c.current().epoch(), epoch);
    }
    let epoch = db.epoch();
    drop(db);
    let reopened = Store::open(&dir).unwrap();
    assert_eq!(reopened.cursor().current().epoch(), epoch);
    assert_eq!(reopened.cursor().current().rows(2), Some(8));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn cursor_wait_does_not_lose_early_or_concurrent_publications() {
    use std::time::Duration;
    let dir = tmpdir("cursor-wake");
    let db = Store::open(&dir).unwrap();
    let mut c = db.cursor();
    assert!(!c.wait_for_change(Duration::from_millis(1)));
    db.create_table(1, "events", f64defs(&["x"]), vec![])
        .unwrap();
    assert!(c.wait_for_change(Duration::ZERO));
    let old = c.current().clone();
    let gate = std::sync::Barrier::new(5);
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                let mut cursor = db.cursor();
                gate.wait();
                assert!(cursor.wait_for_change(Duration::from_secs(10)));
                assert_eq!(cursor.current().rows(1), Some(1));
                assert!(!cursor.wait_for_change(Duration::ZERO));
            });
        }
        gate.wait();
        db.append(1, batch(vec![vec![42.]])).unwrap();
    });
    assert_eq!(old.rows(1), Some(0));
    assert!(c.wait_for_change(Duration::ZERO));
    assert_eq!(c.current().rows(1), Some(1));
    std::fs::remove_dir_all(dir).unwrap();
}
