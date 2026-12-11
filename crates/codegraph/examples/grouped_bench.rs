//! P2c measurement: per-group program path vs grouped intrinsic
//! path for the Rul ARCADE report, on a real ingest target.
//! Usage: cargo run --release --example grouped_bench -- <dir>
use std::time::Instant;

use rulite_codegraph::ingest_dir;
use rulite_codegraph::rul_host::{build_report_rul, build_report_rul_grouped, RulHost};

fn median(mut xs: Vec<f64>) -> f64 {
    xs.sort_by(|a, b| a.partial_cmp(b).unwrap());
    xs[xs.len() / 2]
}

fn main() {
    let dir = std::env::args().nth(1).expect("usage: grouped_bench <dir>");
    let g = ingest_dir(std::path::Path::new(&dir)).expect("ingest");
    println!("graph: {} nodes, {} edges", g.node_count(), g.edge_count());

    let mut slow = Vec::new();
    let mut slow_stats = (0, 0);
    for _ in 0..3 {
        let mut h = RulHost::new();
        let t = Instant::now();
        let r = build_report_rul(&mut h, &g).expect("per-group report");
        slow.push(t.elapsed().as_secs_f64() * 1e3);
        slow_stats = (h.runs, h.row_visits);
        std::hint::black_box(&r);
    }
    let mut fast = Vec::new();
    let mut fast_stats = (0, 0);
    for _ in 0..15 {
        let mut h = RulHost::new();
        let t = Instant::now();
        let r = build_report_rul_grouped(&mut h, &g).expect("grouped report");
        fast.push(t.elapsed().as_secs_f64() * 1e3);
        fast_stats = (h.runs, h.row_visits);
        std::hint::black_box(&r);
    }
    println!(
        "per-group programs: median {:.2} ms ({} runs, {} row-visits)",
        median(slow),
        slow_stats.0,
        slow_stats.1
    );
    println!(
        "grouped intrinsic:  median {:.2} ms ({} runs, {} row-visits)",
        median(fast),
        fast_stats.0,
        fast_stats.1
    );
}
