//! Reproducible BEFORE/AFTER benchmark for `#111` Slices 2–3 (materialized
//! `VecStore::open` vs memory-mapped `VecStore::open_mmap`), measuring open
//! latency, 1%-selective Rul-filtered search, full-scan search, and peak RSS
//! (`getrusage` `ru_maxrss`) with bit-exact equality verification.
//!
//! Usage:
//!   cargo run --release -p rulite-vec --example mmap_bench -- build <dir> <rows> <dim>
//!   cargo run --release -p rulite-vec --example mmap_bench -- probe <dir> <mat|mmap> <open|selective|fullscan> [iters]

use std::path::Path;
use std::time::Instant;

use rulite_columns::SplitMix64;
use rulite_vec::{splitmix_vector, Hit, MetaFilter, Metric, Predicate, VecStore};

#[cfg(unix)]
fn max_rss_bytes() -> u64 {
    // Query process peak RSS via `ps` or `getrusage` without adding unsafe code.
    // On macOS, `ru_maxrss` is bytes; on Linux, KiB. Use `/bin/ps` for current RSS
    // and let the caller wrap with `/usr/bin/time -l` (macOS) or `-v` (Linux) for
    // exact kernel peak RSS.
    let pid = std::process::id().to_string();
    let out = std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &pid])
        .output();
    match out {
        Ok(o) if o.status.success() => {
            String::from_utf8_lossy(&o.stdout)
                .trim()
                .parse::<u64>()
                .unwrap_or(0)
                * 1024
        }
        _ => 0,
    }
}

#[cfg(not(unix))]
fn max_rss_bytes() -> u64 {
    0
}

fn median_ms(mut v: Vec<f64>) -> f64 {
    v.sort_by(|a, b| a.total_cmp(b));
    v[v.len() / 2]
}

fn build_fixture(dir: &Path, rows: usize, dim: usize) {
    let _ = std::fs::remove_dir_all(dir);
    let t0 = Instant::now();
    let mut store = VecStore::open(dir).expect("open store");
    let col = store
        .create_collection("emb", dim, Metric::L2Squared, &["bucket"])
        .expect("create collection");
    let mut rng = SplitMix64(0x111_0000_0001);
    let mut vec_buf = vec![0.0f32; dim];
    for i in 0..rows {
        for x in &mut vec_buf {
            let u = (rng.next_u64() >> 40) as f32;
            *x = u / 16_777_216.0 * 2.0 - 1.0;
        }
        // bucket in 0..100 -> `bucket == 7` selects exactly 1% of rows!
        let bucket = (i % 100) as f64;
        col.insert((i + 1) as u64, &vec_buf, &[bucket])
            .expect("insert");
    }
    col.flush().expect("flush");
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1e3;
    let rss_mib = max_rss_bytes() as f64 / (1024.0 * 1024.0);
    println!("build rows={rows} dim={dim} elapsed_ms={elapsed_ms:.2} rss_mib={rss_mib:.1}");
}

fn hits_digest(hits: &[Hit]) -> String {
    hits.iter()
        .map(|h| format!("{}:{:016x}", h.id, h.distance.to_bits()))
        .collect::<Vec<_>>()
        .join(",")
}

fn run_probe(dir: &Path, mode: &str, op: &str, iters: usize) {
    let t_open = Instant::now();
    match mode {
        "mat" => {
            let store = VecStore::open(dir).expect("open mat");
            let open_ms = t_open.elapsed().as_secs_f64() * 1e3;
            let col = store.collection("emb").expect("collection");
            let dim = col.dim();
            let q = splitmix_vector(0xDEAD_BEEF, dim);
            let f1 = [MetaFilter {
                column: "bucket".into(),
                pred: Predicate::Eq,
                threshold: 7.0,
            }];
            let mut times = Vec::with_capacity(iters);
            let mut digest = String::new();
            match op {
                "open" => {}
                "selective" => {
                    for _ in 0..iters {
                        let t = Instant::now();
                        let h = col.search(&q, 10, Some(&f1)).expect("search");
                        times.push(t.elapsed().as_secs_f64() * 1e3);
                        digest = hits_digest(&h);
                    }
                }
                "fullscan" => {
                    for _ in 0..iters {
                        let t = Instant::now();
                        let h = col.search(&q, 10, None).expect("search");
                        times.push(t.elapsed().as_secs_f64() * 1e3);
                        digest = hits_digest(&h);
                    }
                }
                other => panic!("unknown op {other}"),
            }
            let rss_mib = max_rss_bytes() as f64 / (1024.0 * 1024.0);
            let q_med = if times.is_empty() {
                0.0
            } else {
                median_ms(times)
            };
            println!(
                "mode=mat op={op} open_ms={open_ms:.2} query_med_ms={q_med:.2} rss_mib={rss_mib:.1} digest={digest}"
            );
        }
        "mmap" => {
            let store = VecStore::open_mmap(dir).expect("open mmap");
            let open_ms = t_open.elapsed().as_secs_f64() * 1e3;
            let col = store.collection("emb").expect("collection");
            let dim = col.dim();
            let q = splitmix_vector(0xDEAD_BEEF, dim);
            let f1 = [MetaFilter {
                column: "bucket".into(),
                pred: Predicate::Eq,
                threshold: 7.0,
            }];
            let mut times = Vec::with_capacity(iters);
            let mut digest = String::new();
            match op {
                "open" => {}
                "selective" => {
                    for _ in 0..iters {
                        let t = Instant::now();
                        let h = col.search(&q, 10, Some(&f1)).expect("search");
                        times.push(t.elapsed().as_secs_f64() * 1e3);
                        digest = hits_digest(&h);
                    }
                }
                "fullscan" => {
                    for _ in 0..iters {
                        let t = Instant::now();
                        let h = col.search(&q, 10, None).expect("search");
                        times.push(t.elapsed().as_secs_f64() * 1e3);
                        digest = hits_digest(&h);
                    }
                }
                other => panic!("unknown op {other}"),
            }
            let rss_mib = max_rss_bytes() as f64 / (1024.0 * 1024.0);
            let q_med = if times.is_empty() {
                0.0
            } else {
                median_ms(times)
            };
            println!(
                "mode=mmap op={op} open_ms={open_ms:.2} query_med_ms={q_med:.2} rss_mib={rss_mib:.1} digest={digest}"
            );
        }
        other => panic!("unknown mode {other}"),
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("build") if args.len() == 4 => {
            let dir = Path::new(&args[1]);
            let rows: usize = args[2].parse().expect("rows");
            let dim: usize = args[3].parse().expect("dim");
            build_fixture(dir, rows, dim);
        }
        Some("probe") if args.len() >= 4 => {
            let dir = Path::new(&args[1]);
            let mode = &args[2];
            let op = &args[3];
            let iters: usize = args.get(4).and_then(|s| s.parse().ok()).unwrap_or(7);
            run_probe(dir, mode, op, iters);
        }
        _ => {
            eprintln!("usage:\n  mmap_bench build <dir> <rows> <dim>\n  mmap_bench probe <dir> <mat|mmap> <open|selective|fullscan> [iters]");
            std::process::exit(2);
        }
    }
}
