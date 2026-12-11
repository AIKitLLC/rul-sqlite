//! Issue #102 recovery gate: SIGKILL the flush worker mid-flush;
//! the store must reopen at a committed epoch — a whole number of
//! flushed batches, never a torn one — and search over the
//! reopened snapshot must be bit-exact against the naive reference
//! over exactly the rows that epoch contains.
//!
//! Slice 1's flush design makes this nearly free (the store's
//! commit is one atomic MANIFEST rename after fsync; an
//! interrupted flush leaves either the old or the new manifest,
//! both complete) — the gate proves it with a real kill anyway,
//! per the spec.

use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Command, Stdio};

use rulite_vec::{gen_row, splitmix_vector, Hit, MetaFilter, Predicate, VecStore};

const BATCH: u64 = 60_000;
const DIM: usize = 128;

fn l2(a: &[f32], b: &[f32]) -> f64 {
    a.iter()
        .zip(b.iter())
        .map(|(&x, &y)| {
            let d = x as f64 - y as f64;
            d * d
        })
        .sum()
}

/// Naive reference over the first `rows` deterministic rows, in
/// row-position order (tie-break by position, per the contract).
fn reference(rows: u64, query: &[f32], k: usize, only_meta3: bool) -> Vec<Hit> {
    let mut scored: Vec<(u64, u64, f64)> = Vec::new(); // (position, id, dist)
    for g in 0..rows {
        let (id, v, m) = gen_row(g, DIM);
        if only_meta3 && m != 3.0 {
            continue;
        }
        scored.push((g, id, l2(&v, query)));
    }
    scored.sort_by(|a, b| a.2.total_cmp(&b.2).then(a.0.cmp(&b.0)));
    scored.truncate(k);
    scored
        .iter()
        .map(|&(_, id, d)| Hit { id, distance: d })
        .collect()
}

#[test]
fn kill9_mid_flush_reopens_at_committed_epoch() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/vec-tests")
        .join(format!("kill-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let worker = env!("CARGO_BIN_EXE_vec_flush_worker");
    let mut child = Command::new(worker)
        .args([
            dir.to_str().unwrap(),
            "8",
            &BATCH.to_string(),
            &DIM.to_string(),
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn flush worker");
    let stdout = child.stdout.take().unwrap();
    let mut lines = BufReader::new(stdout).lines();
    let mut epochs_seen = 0;
    while epochs_seen < 2 {
        let line = lines
            .next()
            .expect("worker stdout closed early")
            .expect("read epoch line");
        if line.starts_with("EPOCH") {
            epochs_seen += 1;
        }
    }
    // SIGKILL — almost certainly inside the third flush's file
    // writes / fsyncs / manifest publish.
    child.kill().expect("SIGKILL the worker");
    child.wait().expect("reap worker");

    // The store must open cleanly (manifest + checksums verify)
    // and hold a whole number of committed batches.
    let store = VecStore::open(&dir).expect("store must reopen after kill -9");
    let col = store
        .collection("kill")
        .expect("kill collection must survive");
    let rows = col.len() as u64;
    assert!(
        rows >= 2 * BATCH,
        "at least the two printed epochs must be durable, got {rows} rows"
    );
    assert_eq!(
        rows % BATCH,
        0,
        "rows {rows} is not a whole number of committed batches — torn flush"
    );

    // Search over the reopened snapshot is bit-exact vs the naive
    // reference over exactly those rows — unfiltered and filtered.
    let query = splitmix_vector(0x9999, DIM);
    let got = col.search(&query, 10, None).unwrap();
    assert_eq!(
        got,
        reference(rows, &query, 10, false),
        "unfiltered search after kill -9"
    );
    let filter = vec![MetaFilter {
        column: "m0".into(),
        pred: Predicate::Eq,
        threshold: 3.0,
    }];
    let got_f = col.search(&query, 10, Some(&filter)).unwrap();
    assert_eq!(
        got_f,
        reference(rows, &query, 10, true),
        "filtered search after kill -9"
    );
}
