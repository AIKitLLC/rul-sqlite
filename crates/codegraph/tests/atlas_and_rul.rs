//! Integration tests covering `atlas_export.rs` and `rul_host.rs`.

use std::fs;
use std::path::PathBuf;

use rulite_codegraph::atlas_export::{
    analyze_memory_files_json, export_atlas_bundle, ingest_dir_for_lang, ingest_memory_files,
    symbol_parents, ALL_RECOVERY_ALGORITHMS,
};
use rulite_codegraph::recover::RecoveryAlgorithm;
use rulite_codegraph::rul_host::{
    build_report_rul, build_report_rul_fast, build_report_rul_grouped, expand_rul,
    report_json_from_report, report_json_rul, report_summary_json_from_report,
    report_summary_json_rul, semantic_blast_radius_rul, RulHost,
};
use rulite_codegraph::{build_report, ingest_rust_files, CodeGraph, NodeKind, EMBED_DIM};

fn unique_tmp(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rulite-cg-atlas-rul-{tag}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_file(root: &std::path::Path, rel: &str, body: &str) {
    let p = root.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, body).unwrap();
}

// ---------------------------------------------------------------------------
// atlas_export.rs (6 tests)
// ---------------------------------------------------------------------------

#[test]
fn atlas_ingest_dir_for_lang_aliases_and_whitespace() {
    let dir = unique_tmp("lang_aliases");
    write_file(&dir, "src/lib.rs", "pub fn rs_fn() {}\n");
    write_file(&dir, "src/app.ts", "export function tsFn() { return 1; }\n");
    write_file(&dir, "src/main.go", "package main\nfunc GoFn() {}\n");
    write_file(
        &dir,
        "src/App.java",
        "public class App {\n    public void javaFn() {\n    }\n}\n",
    );
    write_file(&dir, "src/mod.c", "void plainCFn() {\n}\n");
    write_file(
        &dir,
        "src/mod.cpp",
        "class Widget { public: void cppFn() {\n}\n};\n",
    );
    write_file(&dir, "src/idx.php", "<?php\nfunction phpFn() {}\n");
    write_file(&dir, "src/mod.py", "def py_fn():\n    return 1\n");

    for alias in ["rs", " rust ", "RUST"] {
        let g = ingest_dir_for_lang(&dir, alias).unwrap();
        assert!((0..g.node_count() as u32).any(|i| g.name_of(i) == "rs_fn"));
    }
    for alias in ["typescript", "ts", "js", "javascript"] {
        #[cfg(feature = "ts-ast")]
        {
            let g = ingest_dir_for_lang(&dir, alias).unwrap();
            assert!((0..g.node_count() as u32).any(|i| g.name_of(i) == "tsFn"));
        }
        #[cfg(not(feature = "ts-ast"))]
        {
            let err = ingest_dir_for_lang(&dir, alias).unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::Unsupported);
        }
    }
    for alias in ["go", "golang"] {
        let g = ingest_dir_for_lang(&dir, alias).unwrap();
        assert!((0..g.node_count() as u32).any(|i| g.name_of(i) == "GoFn"));
    }
    for alias in ["java", "jvm", "kotlin"] {
        let g = ingest_dir_for_lang(&dir, alias).unwrap();
        assert!((0..g.node_count() as u32).any(|i| g.name_of(i) == "javaFn"));
    }
    for alias in ["c", "cpp", "c++", "cxx"] {
        let g = ingest_dir_for_lang(&dir, alias).unwrap();
        assert!(g.node_count() > 0);
    }
    let php_g = ingest_dir_for_lang(&dir, " php ").unwrap();
    assert!((0..php_g.node_count() as u32).any(|i| php_g.name_of(i) == "phpFn"));
    let py_g = ingest_dir_for_lang(&dir, "python").unwrap();
    assert!(py_g.node_count() > 0);
    assert!(ingest_dir_for_lang(&dir, "scip").is_err());
    assert!(ingest_dir_for_lang(&dir, "brainfuck").is_err());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn atlas_ingest_memory_files_unknown_lang_falls_back_to_auto() {
    let files = vec![
        ("src/a.rs".into(), "pub fn mem_rs() {}\n".into()),
        ("src/b.py".into(), "def mem_py():\n    return 2\n".into()),
    ];
    let auto_g = ingest_memory_files(&files, "auto");
    let fallback_g = ingest_memory_files(&files, "totally-unknown-lang");
    assert_eq!(fallback_g, auto_g);
    let names: Vec<&str> = (0..fallback_g.node_count() as u32)
        .map(|i| fallback_g.name_of(i))
        .collect();
    assert!(names.contains(&"mem_rs"));
    assert!(names.contains(&"mem_py"));
}

#[test]
fn atlas_export_bundle_empty_vs_duplicate_algorithms_and_default_json() {
    let g = ingest_rust_files(&[
        ("crates/a/src/lib.rs".into(), "pub fn fa() {}\n".into()),
        (
            "crates/b/src/lib.rs".into(),
            "use a::fa;\npub fn fb() { fa(); }\n".into(),
        ),
    ]);

    let empty_algs = export_atlas_bundle(&g, &[]);
    assert!(empty_algs.arcade.is_empty());

    let dup_algs = export_atlas_bundle(
        &g,
        &[
            RecoveryAlgorithm::Pkg,
            RecoveryAlgorithm::Pkg,
            RecoveryAlgorithm::Wca,
        ],
    );
    assert_eq!(dup_algs.arcade.len(), 2);
    assert!(dup_algs.arcade.contains_key("pkg"));
    assert!(dup_algs.arcade.contains_key("wca"));

    let files = vec![("crates/a/src/lib.rs".into(), "pub fn fa() {}\n".into())];
    let j = analyze_memory_files_json(&files, "rust", &[]);
    for alg in ALL_RECOVERY_ALGORITHMS {
        assert!(
            j.contains(&format!("\"{}\":", alg.as_str())),
            "missing {}",
            alg.as_str()
        );
    }
}

#[test]
fn atlas_symbol_parents_acyclic_depth_two_and_same_line_container() {
    let g = ingest_rust_files(&[(
        "src/same_line.rs".into(),
        "pub struct Boxed;\nimpl Boxed {\n    pub fn open(&self) {}\n}\npub fn standalone() {}\n"
            .into(),
    )]);
    let parents = symbol_parents(&g);
    assert_eq!(parents.len(), g.node_count());

    for id in 0..g.node_count() as u32 {
        let mut cur = id;
        let mut depth = 0usize;
        while let Some(p) = parents[cur as usize] {
            assert_ne!(p, cur, "self-parent cycle");
            depth += 1;
            assert!(depth <= 2, "expected parent depth <= 2, got {depth}");
            cur = p;
        }
    }

    let boxed = (0..g.node_count() as u32)
        .find(|&i| g.name_of(i) == "Boxed" && g.kind_of(i) == NodeKind::Type)
        .unwrap();
    let open = (0..g.node_count() as u32)
        .find(|&i| g.name_of(i) == "open" && g.kind_of(i) == NodeKind::Function)
        .unwrap();
    let file_id = (0..g.node_count() as u32)
        .find(|&i| g.kind_of(i) == NodeKind::File)
        .unwrap();
    assert_eq!(parents[open as usize], Some(boxed));
    assert_eq!(parents[boxed as usize], Some(file_id));
}

#[test]
fn atlas_row_columns_and_file_edges_kinds_csv_exclude_same_file() {
    let g = ingest_rust_files(&[
        (
            "crates/a/src/lib.rs".into(),
            "pub trait Api {}\npub fn intra_a() {}\npub fn intra_b() {\n    intra_a();\n}\n".into(),
        ),
        (
            "crates/b/src/lib.rs".into(),
            "use a::intra_a;\npub struct Impl;\nimpl a::Api for Impl {}\npub fn call_cross() {\n    intra_a();\n}\n".into(),
        ),
    ]);
    let bundle = export_atlas_bundle(&g, &[RecoveryAlgorithm::Pkg]);
    assert!(!bundle.symbols.is_empty());
    let cols = bundle.symbols[0].as_columns();
    assert_eq!(cols.len(), 6);
    assert_eq!(cols[1], bundle.symbols[0].symbol_id.to_string());

    if let Some(edge_row) = bundle.symbol_edges.first() {
        let ecols = edge_row.as_columns();
        assert_eq!(ecols[0], edge_row.src_id.to_string());
        assert_eq!(ecols[1], edge_row.dst_id.to_string());
        assert_eq!(ecols[2], edge_row.kind.as_str());
    }

    assert!(
        bundle
            .file_edges
            .iter()
            .all(|fe| fe.src_file != fe.dst_file),
        "same-file edges must be excluded from file_edges"
    );
    let cross = bundle
        .file_edges
        .iter()
        .find(|fe| fe.src_file.ends_with("b/src/lib.rs") && fe.dst_file.ends_with("a/src/lib.rs"))
        .expect("cross-file edge b -> a");
    let csv = cross.kinds_csv();
    assert!(csv.contains("calls"));
    assert!(csv.contains("imports"));
    let expected: Vec<&str> = cross.kinds.iter().map(|k| k.as_str()).collect();
    assert_eq!(csv, expected.join(","));
}

#[test]
fn atlas_unused_interfaces_requires_cross_file_reference() {
    let g = ingest_rust_files(&[
        (
            "crates/a/src/lib.rs".into(),
            "pub trait SameFileOnly {}\npub struct LocalImpl;\nimpl SameFileOnly for LocalImpl {}\npub trait CrossFileUsed {}\n".into(),
        ),
        (
            "crates/b/src/lib.rs".into(),
            "use a::CrossFileUsed;\npub struct RemoteImpl;\nimpl CrossFileUsed for RemoteImpl {}\n".into(),
        ),
    ]);
    let bundle = export_atlas_bundle(&g, &[RecoveryAlgorithm::Pkg]);
    assert_eq!(
        bundle.summary.unused_interfaces, 1,
        "SameFileOnly must still count as unused; CrossFileUsed is referenced cross-file"
    );
}

// ---------------------------------------------------------------------------
// rul_host.rs (6 tests)
// ---------------------------------------------------------------------------

#[test]
fn rul_empty_graph_all_entrypoints_succeed() {
    let empty = ingest_rust_files(&[]);
    let mut host = RulHost::new();
    let oracle = build_report(&empty);

    let r1 = build_report_rul(&mut host, &empty).unwrap();
    let r2 = build_report_rul_grouped(&mut host, &empty).unwrap();
    let r3 = build_report_rul_fast(&mut host, &empty).unwrap();
    assert_eq!(r1.to_json(), oracle.to_json());
    assert_eq!(r2.to_json(), oracle.to_json());
    assert_eq!(r3.to_json(), oracle.to_json());

    let j_rul = report_json_rul(&mut host, &empty).unwrap();
    assert_eq!(j_rul, report_json_from_report(&oracle).unwrap());

    let s_rul = report_summary_json_rul(&mut host, &empty).unwrap();
    assert_eq!(s_rul, report_summary_json_from_report(&oracle));

    assert!(expand_rul(&mut host, &empty, &[], 2, None)
        .unwrap()
        .is_empty());
    let q = CodeGraph::embed_text("anything");
    let br = semantic_blast_radius_rul(&mut host, &empty, &q, 3, 2).unwrap();
    assert!(br.seeds.is_empty());
    assert!(br.nodes.is_empty());
}

#[test]
fn rul_node_only_zero_edges_report_and_summary_parity() {
    let g = ingest_rust_files(&[
        ("crates/a/src/lib.rs".into(), "".into()),
        ("crates/b/src/lib.rs".into(), "".into()),
    ]);
    assert_eq!(g.node_count(), 2);
    assert_eq!(g.edge_count(), 0);

    let oracle = build_report(&g);
    let mut host = RulHost::new();
    assert_eq!(
        build_report_rul(&mut host, &g).unwrap().to_json(),
        oracle.to_json()
    );
    assert_eq!(
        build_report_rul_grouped(&mut host, &g).unwrap().to_json(),
        oracle.to_json()
    );
    assert_eq!(
        build_report_rul_fast(&mut host, &g).unwrap().to_json(),
        oracle.to_json()
    );
    assert_eq!(
        report_summary_json_rul(&mut host, &g).unwrap(),
        report_summary_json_from_report(&oracle)
    );
}

#[test]
fn rul_semantic_blast_radius_matches_codegraph_oracle() {
    let g = ingest_rust_files(&[
        (
            "crates/core/src/lib.rs".into(),
            "pub fn decode_frame() {}\npub fn checksum_frame() { decode_frame(); }\n".into(),
        ),
        (
            "crates/net/src/lib.rs".into(),
            "use core::checksum_frame;\npub fn recv_packet() { checksum_frame(); }\n".into(),
        ),
    ]);
    let q = CodeGraph::embed_text("decode checksum frame packet");
    let oracle = g.semantic_blast_radius(&q, 2, 2).unwrap();
    let mut host = RulHost::new();
    let rul = semantic_blast_radius_rul(&mut host, &g, &q, 2, 2).unwrap();

    assert_eq!(rul.nodes, oracle.nodes);
    assert_eq!(rul.seeds.len(), oracle.seeds.len());
    for (a, b) in rul.seeds.iter().zip(oracle.seeds.iter()) {
        assert_eq!(a.row, b.row);
        assert!((a.distance - b.distance).abs() < 1e-5);
    }
}

#[test]
fn rul_report_summary_truncates_top_fans_at_50_and_sorts_sccs() {
    let mut files = vec![
        (
            "crates/c1/src/lib.rs".into(),
            "use c2::b1;\npub fn a1() {\n    b1();\n}\npub fn a2() {\n    a3();\n}\npub fn a3() {\n    a4();\n}\npub fn a4() {\n    a2();\n}\n".into(),
        ),
        (
            "crates/c2/src/lib.rs".into(),
            "use c1::a1;\npub fn b1() {\n    a1();\n}\n".into(),
        ),
    ];
    let mut many = String::new();
    for i in 0..60 {
        many.push_str(&format!("pub fn pad_{i:02}() {{}}\n"));
    }
    files.push(("crates/pad/src/lib.rs".into(), many));
    let g = ingest_rust_files(&files);
    assert!(g.node_count() > 50);

    let r = build_report(&g);
    let summary = report_summary_json_from_report(&r);
    assert!(summary.contains(&format!("\"node_fans_total\":{}", g.node_count())));
    assert!(summary.contains("\"scc_sizes\":[3,2]"));
    let top_fans_line = summary
        .lines()
        .find(|l| l.starts_with("\"top_fans\":["))
        .expect("top_fans line");
    assert_eq!(top_fans_line.matches("\"node\":").count(), 50);
}

#[test]
fn rul_semantic_blast_radius_errors_on_wrong_dim_nan_and_handles_k_zero() {
    let g = ingest_rust_files(&[("crates/a/src/lib.rs".into(), "pub fn alpha() {}\n".into())]);
    let mut host = RulHost::new();

    let short = vec![0.0_f32; EMBED_DIM - 1];
    assert!(semantic_blast_radius_rul(&mut host, &g, &short, 1, 1).is_err());

    let mut nan_q = vec![0.0_f32; EMBED_DIM];
    nan_q[0] = f32::NAN;
    assert!(semantic_blast_radius_rul(&mut host, &g, &nan_q, 1, 1).is_err());

    let ok_q = CodeGraph::embed_text("alpha");
    let br_zero = semantic_blast_radius_rul(&mut host, &g, &ok_q, 0, 2).unwrap();
    assert!(br_zero.seeds.is_empty());
    assert!(br_zero.nodes.is_empty());
}

#[test]
fn rul_fast_report_over_25_functions_parity_and_host_reuse() {
    let mut src_a = String::new();
    let mut src_b = String::new();
    for i in 0..30 {
        src_a.push_str(&format!(
            "pub fn hot_{i:02}(n: u32) -> u32 {{\n    for _ in 0..n {{\n        for _ in 0..n {{ if n > {i} {{ return 1; }} }}\n    }}\n    0\n}}\n"
        ));
        src_b.push_str(&format!(
            "use a::hot_{i:02};\npub fn wrap_{i:02}(n: u32) -> u32 {{ hot_{i:02}(n) }}\n"
        ));
    }
    let g = ingest_rust_files(&[
        ("crates/a/src/lib.rs".into(), src_a),
        ("crates/b/src/lib.rs".into(), src_b),
    ]);
    let oracle = build_report(&g);
    let mut host = RulHost::new();

    let r1 = build_report_rul_fast(&mut host, &g).unwrap();
    let runs_after_first = host.runs;
    let visits_after_first = host.row_visits;
    assert!(runs_after_first > 0);
    assert!(visits_after_first > 0);

    let r2 = build_report_rul_fast(&mut host, &g).unwrap();
    assert!(host.runs > runs_after_first);
    assert!(host.row_visits > visits_after_first);

    assert_eq!(r1.to_json(), oracle.to_json());
    assert_eq!(r2.to_json(), oracle.to_json());
    assert_eq!(r1.perf_hotspots.len(), 25);
}
