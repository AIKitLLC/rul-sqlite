//! F3 (issue #10) acceptance tests: maintained aggregates.
//!
//! - Exactness: after 1M appends in batches, the maintained GROUP BY
//!   / COUNT+SUM / HLL states equal the from-scratch single-pass
//!   results EXACTLY (HLL: register-byte equality, since merging /
//!   incremental add is an exact sketch operation).
//! - Mixed sequence: appends interleaved with pinned-epoch reads —
//!   each pinned reader sees its own epoch's aggregate state.
//! - Latency: maintained-aggregate query at 100k and 1M rows,
//!   target < 10 µs and independent of table size.
//! - Incremental cost: per-appended-row maintenance cost vs the
//!   per-row scan cost of the equivalent from-scratch aggregate.
//! - Crash consistency: kill -9 mid-commit with aggregates
//!   registered (12 rounds); after recovery the maintained state at
//!   the recovered epoch equals the from-scratch aggregate of the
//!   recovered data exactly.
//! - Reopen persistence and UPDATE/DELETE rebuild behaviour.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Instant;

use rulite_frames::Pred;
use rulite_store::{compute_agg_state, AggSpec, ColKind, Column, ColumnBatch, ColumnDef, Store};

fn tmpdir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("rulite-f3-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn defs() -> Vec<ColumnDef> {
    ["id", "category", "amount"]
        .iter()
        .map(|n| ColumnDef {
            name: n.to_string(),
            kind: ColKind::F64,
        })
        .collect()
}

/// The bench dataset generator (splitmix64, seed of
/// scripts/bench_compare/gen_dataset.py): row i → id=i,
/// category = next % 16, amount = 1 + next % 10000.
struct Gen(u64);
impl Gen {
    fn new() -> Gen {
        Gen(0x0A17_5EED_0000_0001)
    }
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        rulite_kernels::approx::splitmix64(self.0)
    }
    fn batch(&mut self, start: usize, n: usize) -> Vec<ColumnBatch> {
        let mut ids = Vec::with_capacity(n);
        let mut cats = Vec::with_capacity(n);
        let mut amts = Vec::with_capacity(n);
        for i in 0..n {
            ids.push((start + i) as f64);
            cats.push((self.next_u64() % 16) as f64);
            amts.push((1 + self.next_u64() % 10_000) as f64);
        }
        vec![
            ColumnBatch::F64(ids),
            ColumnBatch::F64(cats),
            ColumnBatch::F64(amts),
        ]
    }
}

fn register_all(store: &Store) {
    store
        .register_aggregate(
            1,
            "q5",
            AggSpec::GroupBy {
                key_col: 1,
                value_col: 2,
            },
        )
        .unwrap();
    store
        .register_aggregate(1, "q1", AggSpec::CountSum { value_col: 2 })
        .unwrap();
    store
        .register_aggregate(1, "dc", AggSpec::ApproxDistinct { col: 1 })
        .unwrap();
}

fn assert_states_exact(store: &Store) {
    let r = store.reader();
    let t = r.table(1).unwrap();
    for agg in &t.aggs {
        let scratch = compute_agg_state(&agg.spec, &t.columns);
        assert_eq!(
            agg.state,
            scratch,
            "agg {} diverged from from-scratch at {} rows",
            agg.name,
            t.rows()
        );
    }
}

#[test]
fn exactness_1m_appends_all_kinds() {
    let dir = tmpdir("exact1m");
    let store = Store::open(&dir).unwrap();
    store.create_table(1, "events", defs(), vec![]).unwrap();
    register_all(&store);
    let mut g = Gen::new();
    let mut done = 0usize;
    // Batch sizes vary (incl. odd sizes) to stress tail handling.
    for &b in &[100_000usize, 1, 999, 250_000, 65_536, 333_464, 250_000] {
        store.append(1, g.batch(done, b)).unwrap();
        done += b;
        assert_states_exact(&store);
    }
    assert_eq!(done, 1_000_000);
    // Q5 group-by cross-check against an independent in-test scan.
    let r = store.reader();
    let t = r.table(1).unwrap();
    let mut want: HashMap<u64, (i64, f64)> = HashMap::new();
    let cats = t.columns[1].as_f64();
    let amts = t.columns[2].as_f64();
    for i in 0..t.rows() {
        let e = want.entry(cats[i].to_bits()).or_insert((0, 0.0));
        e.0 += 1;
        e.1 += amts[i];
    }
    let gb = r.maintained_agg(1, "q5").unwrap();
    assert_eq!(
        gb.state.groups().unwrap(),
        &want,
        "Q5 maintained group-by != independent scan"
    );
    assert_eq!(want.len(), 16);
    let (cnt, sum) = r
        .maintained_agg(1, "q1")
        .unwrap()
        .state
        .count_sum()
        .unwrap();
    assert_eq!(cnt, 1_000_000);
    assert_eq!(sum, amts.iter().sum::<f64>());
    println!("exactness 1M: group-by (16 groups), count/sum and HLL states all exact");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn mixed_appends_and_pinned_epoch_reads() {
    let dir = tmpdir("mixed");
    let store = Store::open(&dir).unwrap();
    store.create_table(1, "events", defs(), vec![]).unwrap();
    register_all(&store);
    let mut g = Gen::new();
    let mut done = 0usize;
    let mut pins = Vec::new();
    for k in 0..10 {
        store.append(1, g.batch(done, 1_000)).unwrap();
        done += 1_000;
        if k % 3 == 0 {
            pins.push(store.reader());
        }
        // The current reader always matches a from-scratch pass.
        assert_states_exact(&store);
    }
    // Every pinned reader still sees ITS epoch's state, exactly the
    // from-scratch state of ITS epoch's snapshot.
    for p in &pins {
        let t = p.table(1).unwrap();
        for agg in &t.aggs {
            assert_eq!(
                agg.state,
                compute_agg_state(&agg.spec, &t.columns),
                "pinned epoch {} agg {} stale/torn",
                p.epoch(),
                agg.name
            );
        }
        // And reader_at agrees with the pin.
        let again = store.reader_at(p.epoch()).unwrap();
        assert_eq!(
            again.maintained_agg(1, "q1").unwrap().state,
            p.maintained_agg(1, "q1").unwrap().state
        );
    }
    assert_eq!(store.reader().rows(1), Some(10_000));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn latency_under_10us_at_100k_and_1m() {
    let dir = tmpdir("latency");
    let store = Store::open(&dir).unwrap();
    store.create_table(1, "events", defs(), vec![]).unwrap();
    register_all(&store);
    let mut g = Gen::new();
    let mut done = 0usize;
    let mut results = Vec::new();
    for target in [100_000usize, 1_000_000] {
        while done < target {
            let b = (target - done).min(100_000);
            store.append(1, g.batch(done, b)).unwrap();
            done += b;
        }
        let r = store.reader();
        // Warm + measure the maintained-aggregate query: name lookup
        // + reading the precomputed count/sum and the full group map.
        let iters = 20_000u32;
        let mut acc = 0.0f64;
        let t0 = Instant::now();
        for _ in 0..iters {
            let gb = r.maintained_agg(1, "q5").unwrap();
            acc += gb
                .state
                .groups()
                .unwrap()
                .values()
                .map(|g| g.1)
                .sum::<f64>();
            let cs = r.maintained_agg(1, "q1").unwrap();
            acc += cs.state.count_sum().unwrap().1;
        }
        let per = t0.elapsed().as_nanos() as f64 / (iters as f64 * 1_000.0); // µs per query pair
        assert!(acc.is_finite() && acc > 0.0);
        println!(
            "latency at {target} rows: {per:.3} µs per maintained-agg query (group-by + count/sum)"
        );
        assert!(
            per < 10.0,
            "maintained query {per:.3} µs must be < 10 µs at {target} rows"
        );
        results.push(per);
    }
    println!(
        "latency 100k = {:.3} µs, 1M = {:.3} µs (size-independent)",
        results[0], results[1]
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// Timing-sensitive perf assertion: split out of the gating test job
// (owner decision 2026-12-10, issue #123). Wall-clock ratios on shared
// CI runners flaked red on main (261.43 vs 194.49 ns/row, ratio 1.34)
// while the underlying costs were unchanged. It still runs — and can
// still fail — in the dedicated non-gating `perf-timing` workflow
// (.github/workflows/perf-timing.yml); run locally with:
//   cargo test --release -p rulite-store --test maintained_tests \
//     incremental_cost_per_row_vs_scan_cost -- --ignored --exact
#[test]
#[ignore = "timing-sensitive: runs in the non-gating perf-timing workflow, not the PR gate (issue #123)"]
fn incremental_cost_per_row_vs_scan_cost() {
    // Direct measurement on the maintenance primitive: folding a
    // batch into an existing GROUP BY state (what the append path
    // does) vs an independent from-scratch single-pass group-by
    // over the same rows (HashMap scan written here in the test).
    let n = 200_000usize;
    let mut g = Gen::new();
    let batch = g.batch(0, n);
    let cols: Vec<Column> = batch
        .into_iter()
        .map(|b| match b {
            ColumnBatch::F64(v) => Column::F64(v),
            _ => unreachable!(),
        })
        .collect();
    let spec = AggSpec::GroupBy {
        key_col: 1,
        value_col: 2,
    };
    let cats = cols[1].as_f64();
    let amts = cols[2].as_f64();

    let scan = |reps: u32| -> f64 {
        let mut best = f64::MAX;
        for _ in 0..reps {
            let t0 = Instant::now();
            let mut m: HashMap<u64, (i64, f64)> = HashMap::new();
            for i in 0..n {
                let e = m.entry(cats[i].to_bits()).or_insert((0, 0.0));
                e.0 += 1;
                e.1 += amts[i];
            }
            std::hint::black_box(&m);
            best = best.min(t0.elapsed().as_nanos() as f64 / n as f64);
        }
        best
    };
    let maint = |reps: u32| -> f64 {
        let mut best = f64::MAX;
        for _ in 0..reps {
            // Pre-populate with the 16 groups, as a live state would be.
            let mut st = compute_agg_state(&spec, &cols);
            let t0 = Instant::now();
            st.apply_appended(&spec, &cols, 0);
            std::hint::black_box(&st);
            best = best.min(t0.elapsed().as_nanos() as f64 / n as f64);
        }
        best
    };
    let scan_ns = scan(7);
    let maint_ns = maint(7);
    println!("per-row cost: incremental maintenance {maint_ns:.2} ns/row vs from-scratch scan {scan_ns:.2} ns/row (ratio {:.2})", maint_ns / scan_ns);
    assert!(
        maint_ns <= scan_ns,
        "incremental {maint_ns:.2} ns/row must be <= scan {scan_ns:.2} ns/row"
    );
}

#[test]
fn reopen_persistence_state_intact_and_exact() {
    let dir = tmpdir("reopen");
    {
        let store = Store::open(&dir).unwrap();
        store.create_table(1, "events", defs(), vec![]).unwrap();
        // Register AFTER some data exists too: initial state must be
        // the from-scratch state of the existing snapshot.
        let mut g = Gen::new();
        store.append(1, g.batch(0, 5_000)).unwrap();
        register_all(&store);
        assert_states_exact(&store);
        store.append(1, g.batch(5_000, 5_000)).unwrap();
        assert_states_exact(&store);
    }
    let store = Store::open(&dir).unwrap();
    assert_eq!(
        store.maintained_aggs(1).len(),
        3,
        "registrations must survive reopen"
    );
    assert_states_exact(&store);
    // And maintenance continues incrementally after reopen.
    let mut g = Gen::new();
    // Regenerate the same first 10k rows to continue the sequence.
    let _ = g.batch(0, 10_000);
    store.append(1, g.batch(10_000, 1_000)).unwrap();
    assert_states_exact(&store);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn update_delete_rebuild_state() {
    let dir = tmpdir("upd");
    let store = Store::open(&dir).unwrap();
    store.create_table(1, "events", defs(), vec![]).unwrap();
    register_all(&store);
    let mut g = Gen::new();
    store.append(1, g.batch(0, 10_000)).unwrap();
    store
        .update(1, vec![(1, Pred::Eq, 3.0)], vec![(2, 7.0)])
        .unwrap();
    assert_states_exact(&store);
    store.delete(1, vec![(1, Pred::Eq, 5.0)]).unwrap();
    assert_states_exact(&store);
    println!("update/delete: states rebuilt from scratch and exact (documented v1 behaviour)");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn registration_validation() {
    let dir = tmpdir("valid");
    let store = Store::open(&dir).unwrap();
    store.create_table(1, "events", defs(), vec![]).unwrap();
    assert!(store
        .register_aggregate(1, "bad name!", AggSpec::CountSum { value_col: 2 })
        .is_err());
    assert!(store
        .register_aggregate(1, "x", AggSpec::CountSum { value_col: 9 })
        .is_err());
    store
        .register_aggregate(1, "x", AggSpec::CountSum { value_col: 2 })
        .unwrap();
    assert!(
        store
            .register_aggregate(1, "x", AggSpec::CountSum { value_col: 2 })
            .is_err(),
        "duplicate name must fail"
    );
    assert!(store
        .register_aggregate(99, "y", AggSpec::CountSum { value_col: 2 })
        .is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// Crash consistency: child registers aggregates, then appends
// forever; parent kill -9s it at randomised points (12 rounds) and
// after each kill the recovered maintained state must equal the
// from-scratch aggregate of the recovered data exactly.
// ---------------------------------------------------------------------------

const CRASH_ROUNDS: usize = 12;

#[test]
fn crash_child_writer_f3() {
    let Ok(dir) = std::env::var("RULITE_F3_CRASH_DIR") else {
        return;
    };
    let dir = PathBuf::from(dir);
    let store = Store::open(&dir).unwrap();
    if store.reader().table(1).is_none() {
        store.create_table(1, "events", defs(), vec![]).unwrap();
        register_all(&store);
    }
    let mut g = Gen::new();
    let mut done = store.reader().rows(1).unwrap_or(0);
    // Fast-forward the generator past already-committed rows.
    if done > 0 {
        let _ = g.batch(0, done);
    }
    loop {
        store.append(1, g.batch(done, 50)).unwrap();
        done += 50;
    }
}

#[test]
fn kill9_mid_commit_maintained_consistency() {
    if std::env::var("RULITE_F3_CRASH_DIR").is_ok() {
        return;
    }
    let dir = tmpdir("kill9");
    // Issue #58: complete the one-time setup (create_table +
    // register_all, 4 separate commits) HERE, in the parent, before
    // any child is spawned. Previously the first child performed the
    // setup, so a SIGKILL landing mid-register_all left a recovered
    // table with 1–2 of the 3 registrations and the parent asserted
    // "registrations lost" — the test was racing its own setup
    // instead of testing mid-append crash consistency. With setup
    // done up front, every kill lands in the append loop (the child
    // sees the table exists and skips setup), which is the window
    // this test exists to exercise.
    {
        let store = Store::open(&dir).unwrap();
        store.create_table(1, "events", defs(), vec![]).unwrap();
        register_all(&store);
    }
    let exe = std::env::current_exe().unwrap();
    let mut seed = 0xdead_beef_cafe_f00du64;
    let mut next_rand = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    for round in 0..CRASH_ROUNDS {
        let mut child = std::process::Command::new(&exe)
            .args(["crash_child_writer_f3", "--exact", "--nocapture"])
            .env("RULITE_F3_CRASH_DIR", &dir)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let delay_ms = 5 + (next_rand() % 75);
        std::thread::sleep(std::time::Duration::from_millis(delay_ms));
        child.kill().unwrap(); // SIGKILL on unix
        child.wait().unwrap();
        let store = Store::open(&dir)
            .unwrap_or_else(|e| panic!("round {round}: store must open after kill -9, got {e}"));
        if let Some(t) = store.reader().table(1) {
            assert_eq!(
                t.rows() % 50,
                0,
                "round {round}: torn batch, rows={}",
                t.rows()
            );
            assert_eq!(
                t.aggs.len(),
                3,
                "round {round}: registrations lost after crash"
            );
            for agg in &t.aggs {
                let scratch = compute_agg_state(&agg.spec, &t.columns);
                assert_eq!(
                    agg.state,
                    scratch,
                    "round {round}: agg {} disagrees with recovered data at {} rows",
                    agg.name,
                    t.rows()
                );
            }
        }
        drop(store);
    }
    println!("kill9 maintained-agg recovery: {CRASH_ROUNDS}/{CRASH_ROUNDS} rounds consistent");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn category_slots_preserve_existing_sums_and_raw_key_bits() {
    let spec = AggSpec::GroupBy {
        key_col: 0,
        value_col: 1,
    };
    for boundary in [0, 1, 127, 128, 160, 256] {
        let mut keys: Vec<f64> = (0..256).map(|i| (i % 16) as f64).collect();
        if boundary < keys.len() {
            for (k, special) in keys[boundary..].iter_mut().zip([
                -0.0,
                0.25,
                16.,
                f64::INFINITY,
                f64::from_bits(0x7ff8_0000_0000_0001),
                f64::from_bits(0x7ff8_0000_0000_0002),
                -1.,
                0.,
            ]) {
                *k = special;
            }
        }
        let mut vals = vec![1.; 256];
        vals[240] = -1e18;
        let cols = [Column::F64(keys), Column::F64(vals)];
        let mut state = compute_agg_state(
            &spec,
            &[Column::F64(vec![0., 40.]), Column::F64(vec![1e18, 9.])],
        );
        let mut expected = state.groups().unwrap().clone();
        for i in 0..256 {
            let g = expected
                .entry(cols[0].as_f64()[i].to_bits())
                .or_insert((0, 0.));
            g.0 += 1;
            g.1 += cols[1].as_f64()[i];
        }
        state.apply_appended(&spec, &cols, 0);
        assert_eq!(state.groups().unwrap(), &expected);
    }
}
