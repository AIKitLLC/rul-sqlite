//! ARCADE report: ingest a Rust tree (default: this repo),
//! build the Slice-3 metrics report, print JSON to stdout and
//! MEASURED timings to stderr.
//!
//! Usage: cargo run --release --example arcade_report -p rulite-codegraph -- [root] > report.json

use std::time::Instant;

use rulite_codegraph::{build_report, ingest_dir};

fn main() {
    let root = std::env::args()
        .nth(1)
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."));

    let t = Instant::now();
    let g = ingest_dir(&root).unwrap();
    let ingest_ms = t.elapsed().as_secs_f64() * 1e3;

    let t = Instant::now();
    let report = build_report(&g);
    let metrics_ms = t.elapsed().as_secs_f64() * 1e3;

    print!("{}", report.to_json());

    eprintln!("root: {}", root.display());
    eprintln!("ingest: {ingest_ms:.1} ms");
    eprintln!("metrics: {metrics_ms:.2} ms");
    eprintln!(
        "summary: {} nodes, {} edges, {} modules, {} SCCs (largest {}, {:.2}%), {} self-loops",
        report.summary.nodes,
        report.summary.edges,
        report.summary.modules,
        report.summary.scc_count,
        report.summary.largest_scc_size,
        report.summary.largest_scc_pct,
        report.summary.self_loop_count
    );
    eprintln!("modules (afferent/efferent/instability):");
    for m in &report.modules {
        eprintln!(
            "  {:<16} nodes {:>4}  in {:>4}  out {:>4}  instability {:.4}",
            m.module, m.nodes, m.afferent, m.efferent, m.instability
        );
    }
    eprintln!("top fan-in nodes:");
    let mut fans: Vec<_> = report.node_fans.iter().collect();
    fans.sort_by(|a, b| b.fan_in.cmp(&a.fan_in).then(a.node.cmp(&b.node)));
    for f in fans.iter().take(10) {
        eprintln!(
            "  in {:>3}  out {:>3}  {:<9} {} ({})",
            f.fan_in, f.fan_out, f.kind, f.name, f.path
        );
    }
}
