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
