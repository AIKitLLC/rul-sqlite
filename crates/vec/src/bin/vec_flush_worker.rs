//! Kill-recovery test worker (issue #102, Slice 1): opens (or
//! creates) the `kill` collection in the store at argv[1], then
//! inserts and flushes `argv[2]` batches of `argv[3]` deterministic
//! rows of dimension `argv[4]`, printing `EPOCH <n>` after every
//! committed flush. The parent test SIGKILLs this process
//! mid-flush and asserts the store reopens at a committed epoch.
//! Data comes from `rulite_vec::gen_row`, so the parent can
//! regenerate the exact dataset from row indices alone.

use std::io::Write;

use rulite_vec::{gen_row, Metric, VecStore};

fn main() {
    let a: Vec<String> = std::env::args().collect();
    if a.get(1).map(|s| s.as_str()) == Some("--mutate") {
        run_mutate_worker(&a[2..]);
        return;
    }
    let dir = a[1].clone();
    let batches: usize = a[2].parse().expect("batches");
    let rows_per_batch: usize = a[3].parse().expect("rows_per_batch");
    let dim: usize = a[4].parse().expect("dim");
    let mut store = VecStore::open(&dir).expect("open store");
    let col = match store.collection("kill") {
        Some(c) => c,
        None => store
            .create_collection("kill", dim, Metric::L2Squared, &["m0"])
            .expect("create collection"),
    };
    assert_eq!(
        col.dim(),
        dim,
        "existing collection dim differs from worker arg"
    );
    let base = col.len() as u64;
    let stdout = std::io::stdout();
    for b in 0..batches {
        for i in 0..rows_per_batch {
            let g = base + (b * rows_per_batch + i) as u64;
            let (id, v, m) = gen_row(g, dim);
            col.insert(id, &v, &[m]).expect("insert");
        }
        let epoch = col.flush().expect("flush");
        let mut lock = stdout.lock();
        writeln!(lock, "EPOCH {epoch}").expect("print epoch");
        lock.flush().expect("flush stdout");
    }
}

/// Slice 2 kill-recovery worker: deterministic sequence of
/// stage 0 (initial bulk base), stage 1..N (interleaved upsert + delete +
/// flush + compact cycles), printing `STAGE <idx> <epoch>` after each atomic
/// commit so the parent test can SIGKILL mid-mutation/compaction.
fn run_mutate_worker(args: &[String]) {
    let dir = &args[0];
    let n_base: u64 = args[1].parse().expect("n_base");
    let rounds: u64 = args[2].parse().expect("rounds");
    let dim: usize = args[3].parse().expect("dim");

    let mut store = VecStore::open(dir).expect("open store");
    let col = match store.collection("mutkill") {
        Some(c) => c,
        None => store
            .create_collection("mutkill", dim, Metric::L2Squared, &["m0"])
            .expect("create collection"),
    };

    let stdout = std::io::stdout();
    for g in 0..n_base {
        let (id, v, m) = gen_row(g, dim);
        col.insert(id, &v, &[m]).expect("insert base");
    }
    let e0 = col.flush().expect("flush base");
    {
        let mut lock = stdout.lock();
        writeln!(lock, "STAGE 0 {e0}").unwrap();
        lock.flush().unwrap();
    }

    for r in 1..=rounds {
        // Delete 500 base/existing ids and upsert 500 ids (half overwrites, half new).
        let del_start = (r - 1) * 500;
        for j in 0..500u64 {
            let id = (del_start + j) % n_base + 1;
            let _ = col.delete(id).expect("delete");
        }
        for j in 0..500u64 {
            let id = if j < 250 {
                // Upsert existing base id with deterministic round-salted vector.
                (del_start + 1_000 + j) % n_base + 1
            } else {
                // Insert new id above n_base.
                n_base + (r - 1) * 250 + (j - 250) + 1
            };
            let seed = 0xA000_0000u64.wrapping_add(r * 100_000 + id);
            let v = rulite_vec::splitmix_vector(seed, dim);
            let m = ((id + r) % 7) as f64;
            col.upsert(id, &v, &[m]).expect("upsert");
        }
        let ef = col.flush().expect("flush delta");
        {
            let mut lock = stdout.lock();
            writeln!(lock, "STAGE {r}_flush {ef}").unwrap();
            lock.flush().unwrap();
        }
        let ec = col.compact().expect("compact");
        {
            let mut lock = stdout.lock();
            writeln!(lock, "STAGE {r}_compact {ec}").unwrap();
            lock.flush().unwrap();
        }
    }
}
