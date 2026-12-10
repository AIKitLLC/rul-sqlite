//! ARCADE report via the hand-written Rul programs (issue
//! #104): ingest a Rust tree (default: this repo), compute the
//! metrics with the `.rl` programs in `crates/codegraph/rul/`,
//! gate them against the Rust oracle IN-PROCESS (panic on any
//! mismatch — the report is only printed if the gate passes),
//! print the JSON report (oracle schema + stats / complexity /
//! provenance blocks) to stdout and MEASURED timings + the
//! bottleneck counters to stderr.
//!
//! Usage: cargo run --release --example arcade_report_rul -p rulite-codegraph -- [root] > report.json

use std::time::Instant;

use rulite_codegraph::rul_host::{build_report_rul, report_json_rul, RulHost};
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
    let oracle = build_report(&g);
    let oracle_ms = t.elapsed().as_secs_f64() * 1e3;

    let mut host = RulHost::new();
    let t = Instant::now();
    let rul = build_report_rul(&mut host, &g).unwrap();
    let rul_ms = t.elapsed().as_secs_f64() * 1e3;

    // The exact-equality gate, enforced before anything prints.
    assert_eq!(rul, oracle, "Rul report != Rust oracle report");

    let json = report_json_rul(&mut RulHost::new(), &g).unwrap();
    print!("{json}");

    eprintln!("root: {}", root.display());
    eprintln!("ingest: {ingest_ms:.1} ms");
    eprintln!("oracle metrics (Rust): {oracle_ms:.2} ms");
    eprintln!("rul metrics (programs): {rul_ms:.2} ms");
    eprintln!(
        "rul host: {} program runs, {} row-visits (V={}, E={}; V*E = {})",
        host.runs,
        host.row_visits,
        g.node_count(),
        g.edge_count(),
        g.node_count() * g.edge_count()
    );
    eprintln!("gate: Rul report == oracle report (exact)");
    eprintln!(
        "summary: {} nodes, {} edges, {} modules, {} SCCs (largest {}, {:.2}%), {} self-loops",
        rul.summary.nodes,
        rul.summary.edges,
        rul.summary.modules,
        rul.summary.scc_count,
        rul.summary.largest_scc_size,
        rul.summary.largest_scc_pct,
        rul.summary.self_loop_count
    );
    eprintln!("strongest coupling:");
    let mut coupling: Vec<_> = rul.coupling.iter().collect();
    coupling.sort_by(|a, b| {
        b.total
            .cmp(&a.total)
            .then(a.from.cmp(&b.from))
            .then(a.to.cmp(&b.to))
    });
    for c in coupling.iter().take(5) {
        eprintln!("  {} -> {}: {} edges", c.from, c.to, c.total);
    }
}
