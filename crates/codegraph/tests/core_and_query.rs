//! Integration tests covering `lib.rs`, `arcade.rs`, `bm25.rs`, and `delta.rs`.

use std::collections::{BTreeSet, VecDeque};
use std::fs;
use std::path::PathBuf;

use rulite_codegraph::arcade::{build_report, module_of_path, PERF_HOTSPOTS_TOP_N};
use rulite_codegraph::bm25::Bm25Index;
use rulite_codegraph::delta::delta_json;
use rulite_codegraph::{
    embed_tokens, ingest_dir, ingest_rust_files, tokenize, CodeGraph, EdgeKind, NodeKind, EMBED_DIM,
};

fn unique_tmp(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rulite-cg-core-{tag}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn find_node(g: &CodeGraph, name: &str) -> u32 {
    (0..g.node_count() as u32)
        .find(|&id| g.name_of(id) == name)
        .unwrap_or_else(|| panic!("node {name:?} not found"))
}

fn naive_expand(
    g: &CodeGraph,
    seeds: &[u32],
    hops: usize,
    edge_kinds: Option<&[EdgeKind]>,
) -> Vec<u32> {
    let mut visited = BTreeSet::new();
    let mut q = VecDeque::new();
    for &s in seeds {
        if (s as usize) < g.node_count() && visited.insert(s) {
            q.push_back((s, 0));
        }
    }
    while let Some((u, d)) = q.pop_front() {
        if d >= hops {
            continue;
        }
        for e in &g.edges {
            if e.src == u
                && edge_kinds
                    .map(|ks| ks.iter().any(|k| *k as u32 == e.kind))
                    .unwrap_or(true)
                && visited.insert(e.dst)
            {
                q.push_back((e.dst, d + 1));
            }
        }
    }
    visited.into_iter().collect()
}

// ---------------------------------------------------------------------------
// lib.rs (7 tests)
// ---------------------------------------------------------------------------

#[test]
fn tokenize_splits_snake_camel_digits_and_drops_short_tokens() {
    assert_eq!(tokenize(""), Vec::<String>::new());
    assert_eq!(tokenize("a b _ - 1 !"), Vec::<String>::new());
    assert_eq!(
        tokenize("parse_httpServer2Url"),
        vec!["parse", "http", "server2", "url"]
    );
    // Uppercase acronyms stay fused until a lowercase->uppercase transition.
    assert_eq!(tokenize("HTTPServer"), vec!["httpserver"]);
    assert_eq!(tokenize("getHTTPResponse"), vec!["get", "httpresponse"]);
    // Non-alphanumeric separators split; single-char tokens are discarded.
    assert_eq!(tokenize("x::foo_a::bar42"), vec!["foo", "bar42"]);
    // Non-ASCII alphanumeric chars remain intact without panicking.
    let uni = tokenize("mô_đun_auth");
    assert!(uni.contains(&"mô".to_string()));
    assert!(uni.contains(&"đun".to_string()));
    assert!(uni.contains(&"auth".to_string()));
}

#[test]
fn embed_tokens_empty_zero_vector_and_nonzero_unit_norm() {
    let empty = embed_tokens(&[]);
    assert_eq!(empty.len(), EMBED_DIM);
    assert!(empty.iter().all(|&v| v == 0.0));

    let short = CodeGraph::embed_text("a b c ! _");
    assert_eq!(short.len(), EMBED_DIM);
    assert!(short.iter().all(|&v| v == 0.0));

    let vec = CodeGraph::embed_text("authenticate billing invoice ledger");
    assert_eq!(vec.len(), EMBED_DIM);
    let norm: f32 = vec.iter().map(|v| v * v).sum::<f32>().sqrt();
    assert!((norm - 1.0).abs() < 1e-5, "expected unit norm, got {norm}");

    // Deterministic across repeated calls.
    assert_eq!(
        vec,
        CodeGraph::embed_text("authenticate billing invoice ledger")
    );
}

#[test]
fn nearest_boundary_conditions_empty_k_zero_and_empty_filter() {
    let empty = ingest_rust_files(&[]);
    let q = CodeGraph::embed_text("storage engine");
    assert!(empty.nearest(&q, 5, None).unwrap().is_empty());
    assert!(empty.nearest(&q, 0, None).unwrap().is_empty());

    let g = ingest_rust_files(&[(
        "crates/a/src/lib.rs".into(),
        "pub struct Engine;\npub fn run_engine() {}\n".into(),
    )]);
    assert!(g.nearest(&q, 0, None).unwrap().is_empty());
    assert!(g.nearest(&q, 5, Some(&[])).unwrap().is_empty());

    let only_traits = g.nearest(&q, 5, Some(&[NodeKind::Trait])).unwrap();
    assert!(only_traits.is_empty());

    let k_huge = g.nearest(&q, 1000, None).unwrap();
    assert_eq!(k_huge.len(), g.node_count());
}

#[test]
fn nearest_errors_on_dim_mismatch_nan_and_inf() {
    let g = ingest_rust_files(&[(
        "crates/a/src/lib.rs".into(),
        "pub fn alpha_op() {}\n".into(),
    )]);

    let short = vec![0.0_f32; EMBED_DIM - 1];
    assert!(g.nearest(&short, 1, None).is_err());

    let long = vec![0.0_f32; EMBED_DIM + 1];
    assert!(g.nearest(&long, 1, None).is_err());

    let mut nan_q = vec![0.0_f32; EMBED_DIM];
    nan_q[0] = f32::NAN;
    assert!(g.nearest(&nan_q, 1, None).is_err());

    let mut inf_q = vec![0.0_f32; EMBED_DIM];
    inf_q[3] = f32::INFINITY;
    assert!(g.nearest(&inf_q, 1, None).is_err());

    let mut neg_inf_q = vec![0.0_f32; EMBED_DIM];
    neg_inf_q[7] = f32::NEG_INFINITY;
    assert!(g.nearest(&neg_inf_q, 1, None).is_err());
}

#[test]
fn expand_edge_cases_empty_oob_duplicate_and_cycle_clamp() {
    let g = ingest_rust_files(&[(
        "crates/a/src/lib.rs".into(),
        "pub trait Base {}\npub struct Sub;\nimpl Base for Sub {}\npub fn ping() {\n    pong();\n}\npub fn pong() {\n    ping();\n}\n".into(),
    )]);
    let ping = find_node(&g, "ping");
    let sub = find_node(&g, "Sub");

    assert!(g.expand(&[], 3, None).is_empty());
    // Out-of-bounds seed ids are silently skipped by CodeGraph::expand.
    assert!(g.expand(&[9999, u32::MAX], 3, None).is_empty());
    assert_eq!(g.expand(&[ping, ping, 9999], 0, None), vec![ping]);
    assert!(g.expand(&[ping], 5, Some(&[])).len() == 1);

    // Cycle with huge hop count terminates and matches naive BFS.
    let exp_cycle = g.expand(&[ping], 100, Some(&[EdgeKind::Calls]));
    assert_eq!(
        exp_cycle,
        naive_expand(&g, &[ping], 100, Some(&[EdgeKind::Calls]))
    );
    assert!(exp_cycle.len() >= 2);

    // Inherits filter traverses Sub -> Base only.
    let exp_inh = g.expand(&[sub], 2, Some(&[EdgeKind::Inherits]));
    assert_eq!(
        exp_inh,
        naive_expand(&g, &[sub], 2, Some(&[EdgeKind::Inherits]))
    );
    assert!(exp_inh.contains(&find_node(&g, "Base")));
}

#[test]
fn semantic_blast_radius_propagates_errors_and_matches_text_helper() {
    let g = ingest_rust_files(&[
        (
            "crates/core/src/lib.rs".into(),
            "pub fn parse_manifest() {}\n".into(),
        ),
        (
            "crates/app/src/lib.rs".into(),
            "use core::parse_manifest;\npub fn boot_service() { parse_manifest(); }\n".into(),
        ),
    ]);

    let bad = vec![0.0_f32; EMBED_DIM - 4];
    assert!(g.semantic_blast_radius(&bad, 2, 1).is_err());

    let query_text = "parse manifest boot";
    let q = CodeGraph::embed_text(query_text);
    let r_vec = g.semantic_blast_radius(&q, 2, 2).unwrap();
    let r_txt = g.semantic_blast_radius_text(query_text, 2, 2).unwrap();
    assert_eq!(r_vec.seeds, r_txt.seeds);
    assert_eq!(r_vec.nodes, r_txt.nodes);

    let seed_ids: Vec<u32> = r_vec.seeds.iter().map(|s| s.row as u32).collect();
    assert_eq!(r_vec.nodes, g.expand(&seed_ids, 2, None));
}

#[test]
fn ingest_dir_skips_target_hidden_and_normalizes_crlf_and_leaf_targets() {
    let dir = unique_tmp("ingest_dir_skip");
    let write = |rel: &str, body: &str| {
        let p = dir.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, body).unwrap();
    };
    write("Cargo.toml", "[workspace]\nmembers = [\"crates/libx\"]\n");
    write(
        "crates/libx/Cargo.toml",
        "[package]\nname = \"libx\"\nversion = \"0.1.0\"\n",
    );
    write(
        "crates/libx/src/lib.rs",
        "pub fn entry_point() {\r\n    let _ = helper_fn();\r\n}\r\npub fn helper_fn() -> u32 { 7 }\r\n",
    );
    write(
        "crates/libx/src/bin/cli.rs",
        "fn main() { entry_point(); }\npub fn bin_only_fn() {}\n",
    );
    write(
        "crates/libx/tests/it.rs",
        "#[test]\nfn integration_only_fn() {}\n",
    );
    write(
        "target/generated.rs",
        "pub fn should_be_skipped_target() {}\n",
    );
    write(
        ".hidden/secret.rs",
        "pub fn should_be_skipped_hidden() {}\n",
    );

    let g = ingest_dir(&dir).unwrap();
    let names: BTreeSet<&str> = (0..g.node_count() as u32).map(|i| g.name_of(i)).collect();
    assert!(names.contains("entry_point"));
    assert!(names.contains("helper_fn"));
    assert!(!names.contains("should_be_skipped_target"));
    assert!(!names.contains("should_be_skipped_hidden"));

    assert!((0..g.node_count() as u32).all(|i| !g.path_of(i).contains('\\')));
    if names.contains("bin_only_fn") {
        let bin_id = find_node(&g, "bin_only_fn");
        let entry_id = find_node(&g, "entry_point");
        assert!(!g
            .edges
            .iter()
            .any(|e| e.src == entry_id && e.dst == bin_id && e.kind == EdgeKind::Calls as u32));
    }
    let _ = fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// arcade.rs (6 tests)
// ---------------------------------------------------------------------------

#[test]
fn arcade_empty_graph_zero_metrics_and_valid_json() {
    let g = ingest_rust_files(&[]);
    let r = build_report(&g);
    assert_eq!(r.summary.nodes, 0);
    assert_eq!(r.summary.edges, 0);
    assert_eq!(r.summary.modules, 0);
    assert_eq!(r.summary.scc_count, 0);
    assert_eq!(r.summary.largest_scc_size, 0);
    assert_eq!(r.summary.largest_scc_pct, 0.0);
    assert_eq!(r.summary.self_loop_count, 0);
    assert!(r.node_fans.is_empty());
    assert!(r.modules.is_empty());
    assert!(r.coupling.is_empty());
    assert!(r.sccs.is_empty());
    assert!(r.self_loops.is_empty());
    assert!(r.perf_hotspots.is_empty());

    let j = r.to_json();
    let trimmed = j.trim();
    assert!(trimmed.starts_with('{') && trimmed.ends_with('}'));
    assert!(trimmed.contains("\"nodes\":0"));
    assert!(trimmed.contains("\"largest_scc_pct\":0.00"));
}

#[test]
fn arcade_module_of_path_slashes_and_edge_shapes() {
    assert_eq!(module_of_path("/crates/engine/src/lib.rs"), "engine");
    assert_eq!(module_of_path("crates//storage//src/page.rs"), "storage");
    assert_eq!(module_of_path("src/main.rs"), "src");
    assert_eq!(module_of_path("wasm/src/lib.rs"), "wasm");
    assert_eq!(module_of_path("/single_file.rs"), "single_file.rs");
    assert_eq!(module_of_path("///"), "");
    assert_eq!(module_of_path("crates"), "crates");
    assert_eq!(module_of_path(""), "");
}

#[test]
fn arcade_perf_hotspots_truncates_top_25_and_tie_breaks() {
    let mut src = String::new();
    for i in 0..32 {
        src.push_str(&format!(
            "pub fn hotspot_{i:02}(n: u32) -> u32 {{\n    for _ in 0..n {{\n        if n > 0 {{ return 1; }}\n    }}\n    0\n}}\n"
        ));
    }
    let g = ingest_rust_files(&[("crates/perf/src/lib.rs".into(), src)]);
    let r = build_report(&g);
    assert_eq!(r.perf_hotspots.len(), PERF_HOTSPOTS_TOP_N);
    for w in r.perf_hotspots.windows(2) {
        let a = &w[0];
        let b = &w[1];
        let ord = b
            .score
            .cmp(&a.score)
            .then(b.max_loop_depth.cmp(&a.max_loop_depth))
            .then(b.fan_in.cmp(&a.fan_in))
            .then(b.cyclomatic.cmp(&a.cyclomatic))
            .then(a.node.cmp(&b.node));
        assert!(ord.is_le(), "out of order hotspots: {a:?} before {b:?}");
    }
}

#[test]
fn arcade_uses_and_inherits_excluded_from_sccs_and_self_loops() {
    let g = ingest_rust_files(&[
        (
            "crates/m1/src/lib.rs".into(),
            "pub trait Contract {}\npub struct Alpha;\nimpl Contract for Alpha {}\npub fn make_alpha() -> Alpha { Alpha }\n".into(),
        ),
        (
            "crates/m2/src/lib.rs".into(),
            "pub trait OtherContract {}\npub struct Beta;\nimpl OtherContract for Beta {}\n".into(),
        ),
    ]);
    let r = build_report(&g);
    assert_eq!(r.summary.scc_count, 0);
    assert_eq!(r.summary.self_loop_count, 0);
    assert!(r.summary.edges_by_kind[EdgeKind::Inherits as usize] >= 2);
}

#[test]
fn arcade_module_instability_isolated_and_pure_efferent() {
    let g = ingest_rust_files(&[
        (
            "crates/isolated/src/lib.rs".into(),
            "pub fn alone() {}\n".into(),
        ),
        (
            "crates/leaf/src/lib.rs".into(),
            "pub fn leaf_op() {}\n".into(),
        ),
        (
            "crates/caller/src/lib.rs".into(),
            "use leaf::leaf_op;\npub fn invoke_leaf() { leaf_op(); }\n".into(),
        ),
    ]);
    let r = build_report(&g);
    let find_mod = |m: &str| r.modules.iter().find(|s| s.module == m).unwrap();
    let iso = find_mod("isolated");
    assert_eq!(iso.afferent, 0);
    assert_eq!(iso.efferent, 0);
    assert_eq!(iso.instability, 0.0);

    let caller = find_mod("caller");
    assert_eq!(caller.afferent, 0);
    assert!(caller.efferent > 0);
    assert!((caller.instability - 1.0).abs() < 1e-12);

    let leaf = find_mod("leaf");
    assert!(leaf.afferent > 0);
    assert_eq!(leaf.efferent, 0);
    assert_eq!(leaf.instability, 0.0);
}

#[test]
fn arcade_report_json_escapes_special_chars_and_omits_non_fn_complexity() {
    let g = ingest_rust_files(&[(
        "crates/a\"b\\c/src/lib.rs".into(),
        "pub struct Widget;\npub fn compute(x: u32) -> u32 {\n    if x > 0 { 1 } else { 0 }\n}\n"
            .into(),
    )]);
    let r = build_report(&g);
    let j = r.to_json();
    assert!(
        j.contains("a\\\"b/c"),
        "expected quote-escaped path in JSON: {j}"
    );

    let slice_obj = |name: &str| -> &str {
        let needle = format!("\"name\":\"{name}\"");
        let start = j
            .find(&needle)
            .unwrap_or_else(|| panic!("{name} entry in JSON"));
        let rest = &j[start..];
        let end = rest
            .find("},{\"node\":")
            .or_else(|| rest.find("}],"))
            .unwrap_or(rest.len());
        &rest[..end]
    };
    let widget_obj = slice_obj("Widget");
    assert!(!widget_obj.contains("\"cyclomatic\":"), "got: {widget_obj}");
    assert!(!widget_obj.contains("\"cognitive\":"), "got: {widget_obj}");

    let fn_obj = slice_obj("compute");
    assert!(fn_obj.contains("\"cyclomatic\":"), "got: {fn_obj}");
    assert!(fn_obj.contains("\"cognitive\":"), "got: {fn_obj}");
}

// ---------------------------------------------------------------------------
// bm25.rs (5 tests)
// ---------------------------------------------------------------------------

#[test]
fn bm25_empty_index_freeze_and_search_return_empty() {
    let idx = Bm25Index::new().unwrap();
    assert!(idx.search("anything", 10).unwrap().is_empty());
    let frozen = idx.freeze().unwrap();
    assert_eq!(frozen.posting_bytes(), 0);
    assert!(frozen.search("anything", 10).unwrap().is_empty());
}

#[test]
fn bm25_docs_with_only_short_tokens_avoid_nan_and_div_by_zero() {
    let mut idx = Bm25Index::new().unwrap();
    let d0 = idx.push("a/b", "x y z 1 ! ?").unwrap();
    let d1 = idx.push("src/engine.rs", "fn execute_query() {}").unwrap();
    assert_eq!((d0, d1), (0, 1));

    let hits = idx.search("execute query", 5).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].0, d1);
    assert!(hits[0].1.is_finite() && hits[0].1 > 0.0);

    let frozen = idx.freeze().unwrap();
    assert_eq!(frozen.search("execute query", 5).unwrap(), hits);
}

#[test]
fn bm25_query_punctuation_and_short_tokens_return_empty() {
    let mut idx = Bm25Index::new().unwrap();
    idx.push("src/lib.rs", "alpha beta gamma delta").unwrap();
    assert!(idx.search("", 5).unwrap().is_empty());
    assert!(idx
        .search("a b c ! @ # $ % ^ & * ( )", 5)
        .unwrap()
        .is_empty());
    assert!(idx.search("alpha", 0).unwrap().is_empty());

    let frozen = idx.freeze().unwrap();
    assert!(frozen.search("a b c ! :: ()", 5).unwrap().is_empty());
    assert!(frozen.search("alpha", 0).unwrap().is_empty());
}

#[test]
fn bm25_mutable_and_frozen_match_over_20_query_terms() {
    let mut idx = Bm25Index::new().unwrap();
    let terms: Vec<String> = (0..22).map(|i| format!("term{i:02}")).collect();
    for doc in 0..12 {
        let slice = &terms[doc % 5..(doc % 5 + 12).min(terms.len())];
        idx.push(&format!("src/d{doc:02}.rs"), &slice.join(" "))
            .unwrap();
    }
    let query = terms.join(" ");
    let mut_hits = idx.search(&query, 12).unwrap();
    let frozen = idx.freeze().unwrap();
    let frz_hits = frozen.search(&query, 12).unwrap();
    assert_eq!(mut_hits.len(), frz_hits.len());
    assert!(!mut_hits.is_empty());
    for (a, b) in mut_hits.iter().zip(frz_hits.iter()) {
        assert_eq!(a.0, b.0);
        assert!(
            (a.1 - b.1).abs() < 1e-10,
            "score drift: mutable={} frozen={}",
            a.1,
            b.1
        );
    }
}

#[test]
fn bm25_unicode_and_crlf_in_path_and_source() {
    let mut idx = Bm25Index::new().unwrap();
    let d0 = idx
        .push(
            "src/mô_đun/auth.rs",
            "verify_session\r\ncamelCaseToken\r\nxin chào",
        )
        .unwrap();
    let d1 = idx
        .push("src/other.rs", "verify_session\nother_value")
        .unwrap();
    let hits = idx.search("camelCaseToken", 5).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].0, d0);
    let session_hits = idx.search("session", 5).unwrap();
    assert_eq!(session_hits.len(), 2);
    assert!(session_hits.iter().any(|h| h.0 == d1));
    // Unicode word boundaries stay intact: `"chào"` matches `"chào"`, not `"ch"`.
    assert_eq!(idx.search("chào", 5).unwrap().len(), 1);
    assert_eq!(idx.search("chào", 5).unwrap()[0].0, d0);
    assert!(idx.search("ch", 5).unwrap().is_empty());
    // Unindexed Unicode tokens yield zero hits.
    assert!(idx.search("àèì òù", 5).unwrap().is_empty());
}

// ---------------------------------------------------------------------------
// delta.rs (6 tests)
// ---------------------------------------------------------------------------

#[test]
fn delta_empty_to_empty_and_empty_to_nonempty() {
    let empty_r = build_report(&ingest_rust_files(&[]));
    let same = delta_json(&empty_r, &empty_r);
    assert!(same.contains("\"changed\":false"));
    assert!(same.contains("\"summary\":{}"));

    let nonempty = build_report(&ingest_rust_files(&[(
        "crates/a/src/lib.rs".into(),
        "pub fn alpha() {}\n".into(),
    )]));
    let d = delta_json(&empty_r, &nonempty);
    assert!(d.contains("\"changed\":true"));
    assert!(d.contains("\"nodes\":{\"base\":0,\"head\":"));
    assert!(d.contains("crates/a/src/lib.rs::alpha"));
}

#[test]
fn delta_tracks_added_scc_and_self_loops_across_shifted_node_ids() {
    let base_g =
        ingest_rust_files(&[("crates/z/src/lib.rs".into(), "pub fn z_leaf() {}\n".into())]);
    let head_g = ingest_rust_files(&[
        (
            "crates/a/src/lib.rs".into(),
            "pub fn loop_self() {\n    loop_self();\n}\npub fn cyc_a() {\n    cyc_b();\n}\npub fn cyc_b() {\n    cyc_a();\n}\n".into(),
        ),
        (
            "crates/z/src/lib.rs".into(),
            "pub fn z_leaf() {}\n".into(),
        ),
    ]);
    let mut head_r = build_report(&head_g);
    let loop_id = find_node(&head_g, "loop_self");
    head_r.self_loops.push(loop_id);
    head_r.summary.self_loop_count = 1;
    let d = delta_json(&build_report(&base_g), &head_r);
    assert!(d.contains("\"scc_count\":{\"base\":0,\"head\":1}"));
    assert!(d.contains("\"self_loop_count\":{\"base\":0,\"head\":1}"));
    assert!(d.contains("crates/a/src/lib.rs::cyc_a"));
    assert!(d.contains("crates/a/src/lib.rs::cyc_b"));
    assert!(d.contains("crates/a/src/lib.rs::loop_self"));
}

#[test]
fn delta_ignores_shifted_node_ids_for_unchanged_symbols() {
    let base_g = ingest_rust_files(&[(
        "crates/z/src/lib.rs".into(),
        "pub fn z_one() { z_two(); }\npub fn z_two() { z_one(); }\n".into(),
    )]);
    let head_g = ingest_rust_files(&[
        (
            "crates/a/src/lib.rs".into(),
            "pub fn a_brand_new() {}\n".into(),
        ),
        (
            "crates/z/src/lib.rs".into(),
            "pub fn z_one() { z_two(); }\npub fn z_two() { z_one(); }\n".into(),
        ),
    ]);
    let d = delta_json(&build_report(&base_g), &build_report(&head_g));
    assert!(!d.contains("\"removed\":[\"crates/z/src/lib.rs::z_one"));
    assert!(!d.contains("\"removed\":[\"crates/z/src/lib.rs::z_two"));
    assert!(d.contains(
        "\"sccs\":{\"added\":[],\"removed\":[],\"added_symbols\":[],\"removed_symbols\":[]}"
    ));
}

#[test]
fn delta_omits_unchanged_summary_fields_and_tracks_coupling_and_modules() {
    let base_g = ingest_rust_files(&[
        ("crates/a/src/lib.rs".into(), "pub fn fa() {}\n".into()),
        ("crates/b/src/lib.rs".into(), "pub fn fb() {}\n".into()),
    ]);
    let head_g = ingest_rust_files(&[
        (
            "crates/a/src/lib.rs".into(),
            "use b::fb;\npub fn fa() { fb(); }\n".into(),
        ),
        ("crates/b/src/lib.rs".into(), "pub fn fb() {}\n".into()),
    ]);
    let d = delta_json(&build_report(&base_g), &build_report(&head_g));
    let summary_line = d
        .lines()
        .find(|l| l.starts_with("\"summary\":"))
        .expect("summary line");
    assert!(!summary_line.contains("\"modules\":"));
    assert!(!summary_line.contains("\"scc_count\":"));
    assert!(!summary_line.contains("\"self_loop_count\":"));
    assert!(summary_line.contains("\"edges\":"));
    assert!(d.contains("\"coupling_changes\":"));
    assert!(d.contains("\"from\":\"a\",\"to\":\"b\""));
}

#[test]
fn delta_fan_movers_truncates_at_100_with_deterministic_tie_break() {
    let mut base_src = String::from("pub fn hub() {}\n");
    let mut head_src = String::from("pub fn hub() {}\n");
    for i in 0..115 {
        base_src.push_str(&format!("pub fn fn_{i:03}() {{}}\n"));
        head_src.push_str(&format!("pub fn fn_{i:03}() {{\n    hub();\n}}\n"));
    }
    let br = build_report(&ingest_rust_files(&[(
        "crates/m/src/lib.rs".into(),
        base_src,
    )]));
    let hr = build_report(&ingest_rust_files(&[(
        "crates/m/src/lib.rs".into(),
        head_src,
    )]));
    let d1 = delta_json(&br, &hr);
    let d2 = delta_json(&br, &hr);
    assert_eq!(d1, d2);
    assert!(d1.contains("\"fan_movers_total\":116"));
    let movers_line = d1
        .lines()
        .find(|l| l.starts_with("\"fan_movers\":["))
        .expect("fan_movers line");
    assert_eq!(movers_line.matches("\"node\":").count(), 100);
    assert!(movers_line.starts_with("\"fan_movers\":[{\"node\":\"crates/m/src/lib.rs::hub\""));
}

#[test]
fn delta_complexity_movers_flags_improvements_and_truncates_at_100() {
    let mut base_src = String::new();
    let mut head_src = String::new();
    for i in 0..110 {
        base_src.push_str(&format!(
            "pub fn comp_{i:03}(x: u32) -> u32 {{\n    for _ in 0..x {{\n        if x > 1 {{ return 2; }}\n    }}\n    0\n}}\n"
        ));
        head_src.push_str(&format!("pub fn comp_{i:03}(x: u32) -> u32 {{ x }}\n"));
    }
    let br = build_report(&ingest_rust_files(&[(
        "crates/c/src/lib.rs".into(),
        base_src,
    )]));
    let hr = build_report(&ingest_rust_files(&[(
        "crates/c/src/lib.rs".into(),
        head_src,
    )]));
    let d = delta_json(&br, &hr);
    assert!(d.contains("\"complexity_movers_total\":110"));
    assert!(d.contains("\"regression\":false"));
    assert!(!d.contains("\"regression\":true"));
    let cm_line = d
        .lines()
        .find(|l| l.starts_with("\"complexity_movers\":["))
        .expect("complexity_movers line");
    assert_eq!(cm_line.matches("\"node\":").count(), 100);
}
