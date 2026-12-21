//! Reproducible benchmark for `#102` Slice 2 (delta/tombstone flush vs full
//! base compaction + search overhead before/after compaction on 100,000 × 128).
//!
//! Usage:
//!   cargo run --release -p rulite-vec --example mutation_bench -- [dir] [n_base] [batch] [dim]

use std::path::PathBuf;
use std::time::Instant;

use rulite_vec::{gen_row, splitmix_vector, MetaFilter, Metric, Predicate, VecStore};

fn median(mut xs: Vec<f64>) -> f64 {
    xs.sort_by(|a, b| a.total_cmp(b));
    xs[xs.len() / 2]
}

fn digest(hits: &[rulite_vec::Hit]) -> String {
    hits.iter()
        .map(|h| format!("{}:{:#x}", h.id, h.distance.to_bits()))
        .collect::<Vec<_>>()
        .join(",")
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let dir = args.get(1).map(PathBuf::from).unwrap_or_else(|| {
        std::env::temp_dir().join(format!("rulite_vec_mut_bench_{}", std::process::id()))
    });
    let n_base: u64 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(100_000);
    let batch: u64 = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(1_000);
    let dim: usize = args.get(4).and_then(|s| s.parse().ok()).unwrap_or(128);

    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let mut store = VecStore::open(&dir).unwrap();
    let col = store
        .create_collection("bench", dim, Metric::L2Squared, &["m0"])
        .unwrap();

    // 1. Bulk base ingest.
    let t_base = Instant::now();
    for g in 0..n_base {
        let (id, v, m) = gen_row(g, dim);
        col.insert(id, &v, &[m]).unwrap();
    }
    col.flush().unwrap();
    let base_flush_ms = t_base.elapsed().as_secs_f64() * 1000.0;

    let query = splitmix_vector(0x51C2_0001, dim);
    let filt = [MetaFilter {
        column: "m0".into(),
        pred: Predicate::Eq,
        threshold: 3.0,
    }];

    // Baseline search on pure base (7 runs).
    let mut base_q_ms = Vec::new();
    let mut base_fq_ms = Vec::new();
    for _ in 0..7 {
        let t = Instant::now();
        let _ = col.search(&query, 10, None).unwrap();
        base_q_ms.push(t.elapsed().as_secs_f64() * 1000.0);
        let tf = Instant::now();
        let _ = col.search(&query, 10, Some(&filt)).unwrap();
        base_fq_ms.push(tf.elapsed().as_secs_f64() * 1000.0);
    }

    // 2. Delta flush: delete `batch/2` base rows + upsert `batch/2` base rows + insert `batch/2` new rows.
    let half = batch / 2;
    let t_delta = Instant::now();
    for j in 0..half {
        col.delete(j + 1).unwrap();
    }
    for j in 0..half {
        let id = half + j + 1;
        let v = splitmix_vector(0x7000_0000 + id, dim);
        col.upsert(id, &v, &[((id + 1) % 7) as f64]).unwrap();
    }
    for j in 0..half {
        let id = n_base + j + 1;
        let v = splitmix_vector(0x8000_0000 + id, dim);
        col.insert(id, &v, &[(id % 7) as f64]).unwrap();
    }
    col.flush().unwrap();
    let delta_flush_ms = t_delta.elapsed().as_secs_f64() * 1000.0;

    let mut delta_q_ms = Vec::new();
    let mut delta_fq_ms = Vec::new();
    let mut pre_plain = Vec::new();
    let mut pre_filt = Vec::new();
    for _ in 0..7 {
        let t = Instant::now();
        pre_plain = col.search(&query, 10, None).unwrap();
        delta_q_ms.push(t.elapsed().as_secs_f64() * 1000.0);
        let tf = Instant::now();
        pre_filt = col.search(&query, 10, Some(&filt)).unwrap();
        delta_fq_ms.push(tf.elapsed().as_secs_f64() * 1000.0);
    }

    // 3. Compaction (merges base\tombstones + delta into clean base -> full base rewrite).
    let t_cmp = Instant::now();
    col.compact().unwrap();
    let compact_ms = t_cmp.elapsed().as_secs_f64() * 1000.0;

    let mut post_q_ms = Vec::new();
    let mut post_fq_ms = Vec::new();
    let mut post_plain = Vec::new();
    let mut post_filt = Vec::new();
    for _ in 0..7 {
        let t = Instant::now();
        post_plain = col.search(&query, 10, None).unwrap();
        post_q_ms.push(t.elapsed().as_secs_f64() * 1000.0);
        let tf = Instant::now();
        post_filt = col.search(&query, 10, Some(&filt)).unwrap();
        post_fq_ms.push(tf.elapsed().as_secs_f64() * 1000.0);
    }
    assert_eq!(pre_plain, post_plain, "pre vs post compact plain bit-exact");
    assert_eq!(pre_filt, post_filt, "pre vs post compact filt bit-exact");

    // Cross-check MmapVecStore parity.
    let mmap = VecStore::open_mmap(&dir).unwrap();
    let mcol = mmap.collection("bench").unwrap();
    assert_eq!(mcol.search(&query, 10, None).unwrap(), post_plain);
    assert_eq!(mcol.search(&query, 10, Some(&filt)).unwrap(), post_filt);

    println!(
        "config: n_base={n_base} batch_muts={} dim={dim} live_after={}",
        half * 3,
        col.len()
    );
    println!(
        "flush: base_bulk={base_flush_ms:.2}ms delta_tombstone={delta_flush_ms:.2}ms compact_full_base={compact_ms:.2}ms (delta_vs_compact={:.1}x faster)",
        compact_ms / delta_flush_ms.max(0.001)
    );
    println!(
        "search_plain_med: base_only={:.2}ms base+delta+tomb={:.2}ms post_compact={:.2}ms",
        median(base_q_ms),
        median(delta_q_ms),
        median(post_q_ms)
    );
    println!(
        "search_filt_med: base_only={:.2}ms base+delta+tomb={:.2}ms post_compact={:.2}ms",
        median(base_fq_ms),
        median(delta_fq_ms),
        median(post_fq_ms)
    );
    println!("plain_digest={}", digest(&post_plain));
    println!("filt_digest={}", digest(&post_filt));

    if args.get(1).is_none() {
        let _ = std::fs::remove_dir_all(&dir);
    }
}
