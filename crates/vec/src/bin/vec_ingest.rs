//! Bench support (issue #102, Slice 1): build a bench store in a
//! dedicated process. Args: <dir> <dim> <n>.
//!
//! Inserts `n` rows whose vectors are the `gen_embeddings` stream
//! (splitmix64, EMBED_SEED) regenerated row-by-row — external id =
//! row + 1, metadata `cat` = row % 16 and `score` from a second
//! splitmix stream in [0, 1000) — then one flush, then prints
//! `INGEST_S <seconds> BYTES <store bytes>`.
//!
//! Why a separate process: committing a 1M×768 snapshot peaks at
//! ~2× the vector bytes inside `rulite-store`'s commit (the column
//! plus its whole-column serialisation buffer — see the Slice 1
//! bench doc). Isolating ingest keeps that peak out of the search
//! bench's process, and the store persists for the bench to open.

use std::time::Instant;

use rulite_columns::{SplitMix64, EMBED_SEED};
use rulite_vec::{Metric, VecStore};

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let dir = a[1].clone();
    let dim: usize = a[2].parse().expect("dim");
    let n: usize = a[3].parse().expect("n");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut store = VecStore::open(&dir).expect("open");
    let coll = store
        .create_collection("bench", dim, Metric::L2Squared, &["cat", "score"])
        .expect("create");
    let coll_cos = if dim == 128 {
        Some(
            store
                .create_collection("bench_cos", dim, Metric::Cosine, &["cat", "score"])
                .expect("create cos"),
        )
    } else {
        None
    };
    let t = Instant::now();
    let mut rng = SplitMix64(EMBED_SEED);
    let mut rng_score = SplitMix64(0x5C0EE);
    let mut row: Vec<f32> = Vec::with_capacity(dim);
    for i in 0..n {
        row.clear();
        for _ in 0..dim {
            let u = (rng.next_u64() >> 40) as f32;
            row.push(u / 16_777_216.0 * 2.0 - 1.0);
        }
        let score = (rng_score.next_u64() >> 40) as f64 / 16_777_216.0 * 1000.0;
        let meta = [(i % 16) as f64, score];
        coll.insert(i as u64 + 1, &row, &meta).expect("insert");
        if let Some(c) = &coll_cos {
            c.insert(i as u64 + 1, &row, &meta).expect("insert cos");
        }
    }
    coll.flush().expect("flush");
    if let Some(c) = &coll_cos {
        c.flush().expect("flush cos");
    }
    let secs = t.elapsed().as_secs_f64();
    let mut bytes = 0u64;
    for e in std::fs::read_dir(&dir).unwrap() {
        bytes += e.unwrap().metadata().unwrap().len();
    }
    println!("INGEST_S {secs:.1} BYTES {bytes}");
}
