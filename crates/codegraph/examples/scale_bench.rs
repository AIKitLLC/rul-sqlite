//! Scale dogfood (#108 P5): deterministic synthetic Rust
//! trees at 10k nodes / ~50k edges and 100k nodes / ~500k
//! edges; measure ingest, nearest, expand (hops 1–3),
//! blast radius, ARCADE report (oracle + Rul grouped) and
//! report sizes (full vs summary mode).
//!
//! The Rul BFS paths (expand_rul / blast via Rul) are only run
//! at the 10k scale: their cost model is O(H·F·V·E) program
//! runs, which at 100k nodes is astronomically beyond a bench
//! budget — the bench prints the projected row-visit count
//! instead of running them, and that projection IS the
//! finding (gap G2/G1-for-BFS, unchanged by P2c).
//!
//! Usage: cargo run --release --example scale_bench

use std::fmt::Write as _;
use std::path::PathBuf;
use std::time::Instant;

use rulite_codegraph::rul_host::{
    build_report_rul_fast, expand_rul, nearest_rul, report_json_rul, report_summary_json_rul,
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

fn run_scale(
    label: &str,
    files: usize,
    fns_per_file: usize,
    calls_per_fn: usize,
    run_rul_bfs: bool,
) {
    let root = std::env::temp_dir().join(format!("rulite-scale-{label}"));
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
    assert_eq!(
        direct.iter().map(|n| n.row).collect::<Vec<_>>(),
        via_rul.iter().map(|n| n.row).collect::<Vec<_>>(),
        "nearest top-k rows must agree"
    );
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
    if run_rul_bfs {
        let mut host = RulHost::new();
        let t = Instant::now();
        let out = expand_rul(&mut host, &g, &[seed_node], 1, None).expect("expand rul");
        println!(
            "expand rul hops=1: {:.1} ms ({} nodes, {} runs, {} row-visits)",
            ms(t),
            out.len(),
            host.runs,
            host.row_visits
        );
        let mut host = RulHost::new();
        let t = Instant::now();
        let br = semantic_blast_radius_rul(&mut host, &g, &query, 5, 1).expect("blast rul");
        println!(
            "blast_radius rul k=5 hops=1: {:.1} ms ({} seeds, {} nodes)",
            ms(t),
            br.seeds.len(),
            br.nodes.len()
        );
    } else {
        // Projection: one BFS hop costs ~F*V count-program runs
        // of E rows each; at this scale even F=1 is 100k runs.
        let proj = (v as u128) * (e as u128);
        println!(
            "expand/blast via Rul: NOT RUN — one hop at F=1 projects to ~{proj:.3e} row-visits (O(F*V*E)); see ADR gap G2"
        );
    }
    let t = Instant::now();
    let br = g.semantic_blast_radius(&query, 5, 1).expect("blast direct");
    println!(
        "blast_radius direct k=5 hops=1: {:.2} ms ({} seeds, {} nodes)",
        ms(t),
        br.seeds.len(),
        br.nodes.len()
    );

    // reports
    let t = Instant::now();
    let oracle = build_report(&g);
    let o_ms = ms(t);
    if v * 4 <= 65_536 {
        let mut host = RulHost::new();
        let t = Instant::now();
        let fast = build_report_rul_fast(&mut host, &g).expect("report grouped");
        let f_ms = ms(t);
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
    } else {
        // The grouped path's dense precondition fails here
        // (fan per-kind needs V*K groups over the 65,536 cap),
        // so the Rul report falls back to per-group programs —
        // ~10^11 row-visits at this scale, NOT RUN. Sizes come
        // from the oracle report (the Rul report is byte-equal
        // by gate, so its size is the same).
        println!(
            "arcade report: oracle {o_ms:.1} ms | rul paths NOT RUN (grouped precondition fails at V={v}: fan per-kind needs {} groups > 65,536; per-group fallback projects to ~1e11 row-visits) | full JSON {:.2} MB (oracle; Rul byte-equal by gate)",
            v * 4,
            oracle.to_json().len() as f64 / 1e6
        );
    }
    let _ = std::fs::remove_dir_all(&root);
}

fn main() {
    // ~10k nodes / ~50k edges: 200 files x 50 fns = 10,000 fns
    // (+200 file nodes); calls 4/fn = 40k call edges + 10k uses.
    run_scale("10k", 200, 50, 4, true);
    // ~100k nodes / ~500k edges: 2000 files x 50 fns = 100,000
    // fns; calls 4/fn = 400k call edges + 100k uses.
    run_scale("100k", 2000, 50, 4, false);
}
