//! Dogfood: ingest a Rust tree (default: this repo) into a
//! CodeGraph and run one hybrid query, printing MEASURED numbers.
//!
//! Usage: cargo run --release --example dogfood -p rulite-codegraph -- [root]

use std::time::Instant;

use rulite_codegraph::{ingest_dir, CodeGraph, NodeKind};

fn main() {
    let root = std::env::args()
        .nth(1)
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."));

    let t = Instant::now();
    let g = ingest_dir(&root).unwrap();
    let ingest_ms = t.elapsed().as_secs_f64() * 1e3;

    println!("root: {}", root.display());
    println!("ingest: {ingest_ms:.1} ms");
    println!("nodes: {}", g.node_count());
    for kind in [
        NodeKind::File,
        NodeKind::Module,
        NodeKind::Function,
        NodeKind::Type,
        NodeKind::Trait,
    ] {
        println!("  {:<9} {}", kind.as_str(), g.count_kind(kind));
    }
    println!("edges: {}", g.edge_count());
    for kind in ["calls", "imports", "uses", "inherits"] {
        let n = g
            .edges
            .iter()
            .filter(|e| g.edge_kind_dict.value(e.kind) == Some(kind))
            .count();
        println!("  {kind:<9} {n}");
    }

    let text = "exact nearest neighbour vector search distance";
    let q = CodeGraph::embed_text(text);
    let t = Instant::now();
    let blast = g.semantic_blast_radius(&q, 5, 2).unwrap();
    let query_us = t.elapsed().as_secs_f64() * 1e6;
    println!("query: semantic_blast_radius({text:?}, k=5, hops=2) in {query_us:.0} µs");
    println!("seeds:");
    for s in &blast.seeds {
        println!(
            "  {:>8.4}  {:<9} {} ({})",
            s.distance,
            g.kind_of(s.row).as_str(),
            g.name_of(s.row),
            g.path_of(s.row)
        );
    }
    println!("blast radius: {} nodes", blast.nodes.len());
}
