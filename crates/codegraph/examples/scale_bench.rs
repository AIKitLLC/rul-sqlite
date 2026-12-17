//! Scale dogfood (#108 P5): deterministic synthetic Rust
//! trees at 10k nodes / ~50k edges and 100k nodes / ~500k
//! edges; measure ingest, nearest, expand (hops 1–3),
//! blast radius, ARCADE report (oracle + Rul grouped) and
//! report sizes (full vs summary mode).
//!
//! Usage: cargo run --release --example scale_bench

use std::fmt::Write as _;
use std::path::PathBuf;
use std::time::Instant;

use rulite_codegraph::rul_host::{
    build_report_rul_grouped, expand_rul, nearest_rul, report_json_rul, report_summary_json_rul,
    semantic_blast_radius_rul, RulHost,
};
use rulite_codegraph::{build_report, ingest_dir};

struct SplitMix64(u64);
impl SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next_u64() % (n.max(1) as u64)) as usize
    }
}

/// Generate a synthetic tree: `files` files across 8 module
/// dirs, each with `fns_per_file` functions; each function
/// calls `calls_per_fn` pseudo-random others (seeded).
/// Multi-line bodies (the ingest context stack needs them).
fn gen_tree(root: &PathBuf, files: usize, fns_per_file: usize, calls_per_fn: usize, seed: u64) {
    let _ = std::fs::remove_dir_all(root);
    let total_fns = files * fns_per_file;
    let mut rng = SplitMix64(seed);
    // Pre-draw the call matrix so generation is order-stable.
    let mut calls: Vec<Vec<usize>> = Vec::with_capacity(total_fns);
    for i in 0..total_fns {
        let mut v = Vec::new();
        for _ in 0..calls_per_fn {
            let t = rng.below(total_fns);
            if t != i {
                v.push(t);
            }
        }
        calls.push(v);
    }
    for f in 0..files {
        let dir = root.join(format!("mod{}", f % 8));
        std::fs::create_dir_all(&dir).unwrap();
        let mut text = String::new();
        for j in 0..fns_per_file {
            let idx = f * fns_per_file + j;
            let _ = writeln!(text, "pub fn fn_{idx}() {{");
            for &t in &calls[idx] {
                let _ = writeln!(text, "    fn_{t}();");
            }
            text.push_str("}\n\n");
        }
        std::fs::write(dir.join(format!("file_{f}.rs")), text).unwrap();
    }
}

fn ms(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1e3
}

fn run_scale(label: &str, files: usize, fns_per_file: usize, calls_per_fn: usize) {
    let root = std::env::temp_dir().join(format!("rulite-scale-{label}-{}", std::process::id()));
    gen_tree(&root, files, fns_per_file, calls_per_fn, 0x5CA1E);
    let t = Instant::now();
    let g = ingest_dir(&root).expect("ingest synthetic tree");
    let ingest_ms = ms(t);
    let v = g.node_count();
    let e = g.edge_count();
    println!("\n## scale {label}: {v} nodes, {e} edges (ingest {ingest_ms:.1} ms)");

    // nearest: direct exact vs Rul programs
    let query = rulite_codegraph::CodeGraph::embed_text("fn_42 calls fn_7");
    let t = Instant::now();
    let direct = g.nearest(&query, 10, None).expect("nearest");
    let n_direct = ms(t);
    let mut host = RulHost::new();
    let t = Instant::now();
    let via_rul = nearest_rul(
        &mut host,
        &g,
        &query,
        10,
        None,
        rulite_index::VectorMetric::Cosine,
    )
    .expect("nearest rul");
    let n_rul = ms(t);
    assert_eq!(direct, via_rul, "nearest scores and rows must agree");
    assert_eq!(host.runs, 32 * (v as u64 + 1).div_ceil(512));
    println!("nearest k=10: direct {n_direct:.2} ms | rul {n_rul:.2} ms (rows agree)");

    // expand direct, hops 1..=3
    let seed_node = direct[0].row;
    for hops in 1..=3usize {
        let t = Instant::now();
        let out = g.expand(&[seed_node], hops, None);
        println!(
            "expand direct hops={hops}: {:.2} ms ({} nodes)",
            ms(t),
            out.len()
        );
    }
    for hops in 1..=3 {
        let expected = g.expand(&[seed_node], hops, None);
        let mut host = RulHost::new();
        let mut samples = Vec::new();
        for i in 0..18 {
            host.row_visits = 0;
            host.runs = 0;
            let t = Instant::now();
            let out = expand_rul(&mut host, &g, &[seed_node], hops, None).expect("expand rul");
            let ns = t.elapsed().as_nanos();
            assert_eq!(out, expected);
            if i >= 3 {
                samples.push(ns);
            }
        }
        println!(
            "expand rul hops={hops}: {} nodes, {} runs, {} row-visits, ns={samples:?}",
            expected.len(),
            host.runs,
            host.row_visits
        );
    }
    let mut host = RulHost::new();
    let t = Instant::now();
    let rul = semantic_blast_radius_rul(&mut host, &g, &query, 5, 1).expect("blast rul");
    println!("blast_radius rul k=5 hops=1: {:.3} ms", ms(t));
    let t = Instant::now();
    let br = g.semantic_blast_radius(&query, 5, 1).expect("blast direct");
    println!(
        "blast_radius direct k=5 hops=1: {:.2} ms ({} seeds, {} nodes)",
        ms(t),
        br.seeds.len(),
        br.nodes.len()
    );

    assert_eq!(rul.nodes, br.nodes);
    assert_eq!(rul.seeds, br.seeds);

    // reports
    let t = Instant::now();
    let oracle = build_report(&g);
    let o_ms = ms(t);
    {
        let mut host = RulHost::new();
        let t = Instant::now();
        let fast = build_report_rul_grouped(&mut host, &g).expect("report grouped");
        let f_ms = ms(t);
        let scored_fns = oracle
            .node_fans
            .iter()
            .filter(|f| {
                f.kind == "function"
                    && (f.cyclomatic > 0 || f.cognitive > 0 || f.max_loop_depth > 0)
            })
            .count() as u64;
        assert_eq!(host.row_visits, (7 * e + v) as u64 + scored_fns);
        println!("grouped runs={} row_visits={}", host.runs, host.row_visits);
        assert_eq!(fast, oracle, "grouped report must equal oracle at scale");
        let mut host = RulHost::new();
        let full = report_json_rul(&mut host, &g).expect("full json");
        let mut host = RulHost::new();
        let summary = report_summary_json_rul(&mut host, &g).expect("summary json");
        println!(
            "arcade report: oracle {o_ms:.1} ms | rul grouped {f_ms:.1} ms (equal) | full JSON {:.2} MB | summary JSON {:.1} KB",
            full.len() as f64 / 1e6,
            summary.len() as f64 / 1e3
        );
    }
    let _ = std::fs::remove_dir_all(&root);
}

fn main() {
    // ~10k nodes / ~50k edges: 200 files x 50 fns = 10,000 fns
    // (+200 file nodes); calls 4/fn = 40k call edges + 10k uses.
    run_scale("10k", 200, 50, 4);
    // ~100k nodes / ~500k edges: 2000 files x 50 fns = 100,000
    // fns; calls 4/fn = 400k call edges + 100k uses.
    run_scale("100k", 2000, 50, 4);
}
