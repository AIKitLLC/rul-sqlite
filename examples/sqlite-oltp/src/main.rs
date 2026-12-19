//! Ecosystem example (issue #61): "SQLite is enough" — a mixed
//! single-row OLTP workload where SQLite plainly wins, documented
//! with rulite's losing numbers printed unchanged.
//!
//! The honesty series: rulite is a frame-first analytics engine with
//! an L4 store whose write path is *epoch commits over immutable
//! column snapshots*. That design is exactly wrong for OLTP:
//!
//!   - a single-row INSERT is one `Store::append` of a 1-row batch =
//!     one full epoch commit (new column files for the whole table,
//!     fsync, atomic manifest publish);
//!   - a single-row UPDATE is a snapshot-rebuild commit over the
//!     whole table;
//!   - a point read scans the snapshot's id column (the L4 store has
//!     no per-row B-tree index; its reads are frame scans).
//!
//! SQLite's B-tree row store does each of these in O(log n) with one
//! small journal write per transaction. This example measures both,
//! on the same deterministic workload, and prints the table as-is.
//!
//! Steps (mirrors the #39/#40/#53/#54 example layout):
//!   1. this binary generates the deterministic workload
//!      (splitmix64, fixed seed): a seed load plus an interleaved
//!      stream of single-row inserts / updates / point reads. The
//!      op stream is written to `workload.json` and a shadow model
//!      (id -> balance) is maintained while generating, so every
//!      update carries its absolute post-update balance;
//!   2. the same binary then executes the stream against rulite's
//!      L4 store (`rulite_store::Store`), timing every op, checking
//!      every point read against the shadow model, and writes
//!      `results_rulite.json` (per-op-type timings, every read
//!      result, the final full table dump);
//!   3. `run_sqlite.py` replays the SAME `workload.json` against
//!      SQLite (Python stdlib `sqlite3`, file database, default
//!      journal/synchronous settings, one transaction per write op —
//!      the durable counterpart of one epoch commit per op) and
//!      writes `results_sqlite.json`;
//!   4. `compare.py` requires exact equality — every read result and
//!      the final table dump, integer-exact — and only then prints
//!      the combined table, SQLite's wins included.
//!
//! Balances are integer cents carried in f64 columns, and updates
//! add integer deltas, so exact equality is sound (no epsilon).
//!
//! Run the full comparison: `./run.sh` in this directory.

use rulite_frames::Pred;
use rulite_store::{ColKind, ColumnBatch, ColumnDef, Store};
use std::collections::HashMap;
use std::time::Instant;

// ---------------------------------------------------------------------------
// Deterministic workload generation (splitmix64, fixed seed)
// ---------------------------------------------------------------------------

const SEED: u64 = 0x061_5EED_0000_0001;
const SEED_ROWS: u64 = 2_000;
const MIXED_OPS: usize = 1_500;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

#[derive(Clone, Copy, PartialEq)]
enum OpKind {
    Insert,
    Update,
    Read,
}

struct Op {
    kind: OpKind,
    id: u64,
    /// Insert: initial balance. Update: absolute post-update balance.
    /// Read: unused (see `expected`).
    balance: i64,
    /// Read only: the balance the model holds for `id` at this point
    /// in the stream (None = the read must miss). Captured during
    /// generation, because the final model state is NOT the state a
    /// mid-stream read must see.
    expected: Option<i64>,
}

/// Generate the seed rows and the mixed op stream, maintaining the
/// shadow model. Returns (seed rows, ops, final model state).
fn generate() -> (Vec<(u64, i64)>, Vec<Op>, HashMap<u64, i64>) {
    let mut rng = Rng(SEED);
    let mut model: HashMap<u64, i64> = HashMap::new();
    let mut seed_rows = Vec::with_capacity(SEED_ROWS as usize);
    for id in 1..=SEED_ROWS {
        let bal = rng.below(100_000) as i64;
        model.insert(id, bal);
        seed_rows.push((id, bal));
    }
    let mut next_id = SEED_ROWS + 1;
    let mut ops = Vec::with_capacity(MIXED_OPS);
    for _ in 0..MIXED_OPS {
        match rng.below(100) {
            // 40% single-row inserts of brand-new ids
            0..=39 => {
                let bal = rng.below(100_000) as i64;
                model.insert(next_id, bal);
                ops.push(Op { kind: OpKind::Insert, id: next_id, balance: bal, expected: None });
                next_id += 1;
            }
            // 30% single-row updates of existing ids (integer delta,
            // clamped at 0 so balances stay non-negative)
            40..=69 => {
                let id = 1 + rng.below(next_id - 1);
                if let Some(cur) = model.get(&id).copied() {
                    let delta = rng.below(2_001) as i64 - 1_000;
                    let new = (cur + delta).max(0);
                    model.insert(id, new);
                    ops.push(Op { kind: OpKind::Update, id, balance: new, expected: None });
                }
            }
            // 30% point reads; the id range extends past next_id so
            // some reads miss — both engines must agree on the miss.
            _ => {
                let id = 1 + rng.below(next_id + 50);
                let expected = model.get(&id).copied();
                ops.push(Op { kind: OpKind::Read, id, balance: 0, expected });
            }
        }
    }
    (seed_rows, ops, model)
}

// ---------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let n = v.len();
    if n == 0 {
        return 0.0;
    }
    if n % 2 == 1 {
        v[n / 2]
    } else {
        (v[n / 2 - 1] + v[n / 2]) / 2.0
    }
}

fn stats(times_ms: &[f64]) -> (usize, f64, f64) {
    // (count, total ms, median ms per op)
    (times_ms.len(), times_ms.iter().sum(), median(times_ms.to_vec()))
}

fn dir_bytes(dir: &std::path::Path) -> u64 {
    let mut total = 0;
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            if let Ok(m) = e.metadata() {
                total += m.len();
            }
        }
    }
    total
}

// ---------------------------------------------------------------------------
// Main: generate, run rulite, write workload + results JSON
// ---------------------------------------------------------------------------

fn main() {
    let work = std::env::args().nth(1).unwrap_or_else(|| "out".to_string());
    let work = std::path::Path::new(&work);
    std::fs::create_dir_all(work).unwrap();

    let (seed_rows, ops, model) = generate();

    // -- workload.json (the exact stream run_sqlite.py replays) ----
    let mut w = String::from("{\"seed_rows\":[");
    for (i, (id, bal)) in seed_rows.iter().enumerate() {
        if i > 0 {
            w.push(',');
        }
        w.push_str(&format!("[{id},{bal}]"));
    }
    w.push_str("],\"ops\":[");
    for (i, op) in ops.iter().enumerate() {
        if i > 0 {
            w.push(',');
        }
        let k = match op.kind {
            OpKind::Insert => "insert",
            OpKind::Update => "update",
            OpKind::Read => "read",
        };
        // Read ops carry their generation-time expected balance
        // (null = must miss) so the SQLite replay can assert too.
        let bal = match op.kind {
            OpKind::Read => match op.expected {
                Some(b) => b.to_string(),
                None => "null".to_string(),
            },
            _ => op.balance.to_string(),
        };
        w.push_str(&format!("{{\"k\":\"{k}\",\"id\":{},\"bal\":{bal}}}", op.id));
    }
    w.push_str("]}");
    std::fs::write(work.join("workload.json"), &w).unwrap();

    // -- rulite L4 store run ----------------------------------------
    let store_dir = work.join("store_rulite");
    let _ = std::fs::remove_dir_all(&store_dir);
    let store = Store::open(&store_dir).unwrap();
    store
        .create_table(
            1,
            "accounts",
            vec![
                ColumnDef { name: "id".into(), kind: ColKind::F64 },
                ColumnDef { name: "balance".into(), kind: ColKind::F64 },
            ],
            vec![],
        )
        .unwrap();

    // Seed load: ONE batch append (rulite's bulk path — the honest
    // way to load it; the per-op cost is what the mixed phase shows).
    let t = Instant::now();
    store
        .append(
            1,
            vec![
                ColumnBatch::F64(seed_rows.iter().map(|(id, _)| *id as f64).collect()),
                ColumnBatch::F64(seed_rows.iter().map(|(_, b)| *b as f64).collect()),
            ],
        )
        .unwrap();
    let seed_ms = t.elapsed().as_secs_f64() * 1e3;

    let mut ins_ms: Vec<f64> = Vec::new();
    let mut upd_ms: Vec<f64> = Vec::new();
    let mut read_ms: Vec<f64> = Vec::new();
    // Every point-read result, in op order: (op index, id, balance|null)
    let mut reads: Vec<(usize, u64, Option<i64>)> = Vec::new();

    for (i, op) in ops.iter().enumerate() {
        match op.kind {
            OpKind::Insert => {
                let t = Instant::now();
                store
                    .append(
                        1,
                        vec![
                            ColumnBatch::F64(vec![op.id as f64]),
                            ColumnBatch::F64(vec![op.balance as f64]),
                        ],
                    )
                    .unwrap();
                ins_ms.push(t.elapsed().as_secs_f64() * 1e3);
            }
            OpKind::Update => {
                let t = Instant::now();
                store
                    .update(1, vec![(0, Pred::Eq, op.id as f64)], vec![(1, op.balance as f64)])
                    .unwrap();
                upd_ms.push(t.elapsed().as_secs_f64() * 1e3);
            }
            OpKind::Read => {
                let t = Instant::now();
                let reader = store.reader();
                let table = reader.table(1).unwrap();
                let ids = table.columns[0].as_f64();
                let bals = table.columns[1].as_f64();
                let got = ids
                    .iter()
                    .position(|&v| v == op.id as f64)
                    .map(|p| bals[p] as i64);
                read_ms.push(t.elapsed().as_secs_f64() * 1e3);
                // Internal gate: the store must agree with the
                // generation-time model value for this point in the
                // stream (not the final model state).
                assert_eq!(got, op.expected, "rulite read disagrees with model at op {i}");
                reads.push((i, op.id, got));
            }
        }
    }

    // Final full dump, sorted by id, for the cross-engine equality gate.
    let reader = store.reader();
    let table = reader.table(1).unwrap();
    let ids = table.columns[0].as_f64();
    let bals = table.columns[1].as_f64();
    let mut dump: Vec<(u64, i64)> =
        ids.iter().map(|&v| v as u64).zip(bals.iter().map(|&v| v as i64)).collect();
    dump.sort_unstable();
    assert_eq!(dump.len(), model.len(), "final row count disagrees with model");
    for (id, bal) in &dump {
        assert_eq!(Some(bal), model.get(id), "final dump disagrees with model at id {id}");
    }
    let store_bytes = dir_bytes(&store_dir);
    let final_epoch = store.epoch();
    drop(store);

    // -- results_rulite.json -----------------------------------------
    let (ic, it, im) = stats(&ins_ms);
    let (uc, ut, um) = stats(&upd_ms);
    let (rc, rt, rm) = stats(&read_ms);
    let mut out = String::new();
    out.push_str("{\n");
    out.push_str(&format!(
        "\"engine\":\"rulite L4 store (rulite-store, this checkout)\",\"seed_rows\":{},\"mixed_ops\":{},",
        seed_rows.len(),
        ops.len()
    ));
    out.push_str(&format!("\"seed_load_ms\":{seed_ms:.3},\n"));
    out.push_str(&format!(
        "\"insert\":{{\"count\":{ic},\"total_ms\":{it:.3},\"median_ms\":{im:.6}}},\n"
    ));
    out.push_str(&format!(
        "\"update\":{{\"count\":{uc},\"total_ms\":{ut:.3},\"median_ms\":{um:.6}}},\n"
    ));
    out.push_str(&format!(
        "\"read\":{{\"count\":{rc},\"total_ms\":{rt:.3},\"median_ms\":{rm:.6}}},\n"
    ));
    out.push_str(&format!("\"final_rows\":{},\"final_epoch\":{final_epoch},\"store_bytes\":{store_bytes},\n", dump.len()));
    out.push_str("\"reads\":[");
    for (i, (idx, id, bal)) in reads.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        match bal {
            Some(b) => out.push_str(&format!("[{idx},{id},{b}]")),
            None => out.push_str(&format!("[{idx},{id},null]")),
        }
    }
    out.push_str("],\n\"dump\":[");
    for (i, (id, bal)) in dump.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&format!("[{id},{bal}]"));
    }
    out.push_str("]\n}\n");
    std::fs::write(work.join("results_rulite.json"), &out).unwrap();

    eprintln!(
        "rulite: seed {:.1} ms; insert n={} median {:.4} ms; update n={} median {:.4} ms; read n={} median {:.4} ms; final {} rows @ epoch {}",
        seed_ms, ic, im, uc, um, rc, rm, dump.len(), final_epoch
    );
}
