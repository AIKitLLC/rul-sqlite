//! Shared helpers for the call-resolution red-team suites.

use rulite_codegraph::atlas_export::ingest_dir_for_lang;
use rulite_codegraph::incremental::ingest_dir_cached;
use rulite_codegraph::{CodeGraph, EdgeKind};

/// Build the `(path, source)` list the in-memory frontends take.
pub fn files(list: &[(&str, &str)]) -> Vec<(String, String)> {
    list.iter()
        .map(|(p, s)| (p.to_string(), s.to_string()))
        .collect()
}

/// `path#Scope.name` for scoped nodes, `path#name` for free ones.
fn label(g: &CodeGraph, n: u32) -> String {
    match g.scope_of(n) {
        "" => format!("{}#{}", g.path_of(n), g.name_of(n)),
        s => format!("{}#{}.{}", g.path_of(n), s, g.name_of(n)),
    }
}

/// Every `calls` edge as `src -> dst`, sorted.
pub fn calls(g: &CodeGraph) -> Vec<String> {
    let mut out: Vec<String> = g
        .edges
        .iter()
        .filter(|e| g.edge_kind_name(e.kind) == EdgeKind::Calls.as_str())
        .map(|e| format!("{} -> {}", label(g, e.src), label(g, e.dst)))
        .collect();
    out.sort();
    out
}

/// The graph's `calls` edges must be exactly `want`: no phantom, none lost.
#[track_caller]
pub fn assert_calls(g: &CodeGraph, want: &[&str]) {
    let mut want: Vec<String> = want.iter().map(|s| s.to_string()).collect();
    want.sort();
    assert_eq!(calls(g), want, "calls edges differ (left = graph)");
}

/// Ingest `list` cold, warm, and after an edit to one unrelated file: the calls
/// decoded from cached units must equal both `want` and an uncached ingest.
#[allow(dead_code)] // not every suite has a cached language in every feature set
#[track_caller]
pub fn assert_cached_calls(tag: &str, lang: &str, list: &[(&str, &str)], want: &[&str]) {
    let base = std::env::temp_dir().join(format!("rulite-redteam-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let (root, cache) = (base.join("repo"), base.join("cache"));
    std::fs::create_dir_all(&root).unwrap();
    let ext = list[0].0.rsplit('.').next().unwrap();
    for (p, s) in list {
        std::fs::write(root.join(p), s).unwrap();
    }
    for i in 0..6 {
        std::fs::write(root.join(format!("pad{i}.{ext}")), "\n").unwrap();
    }
    let cold = ingest_dir_cached(&root, lang, &cache).unwrap();
    assert_calls(&cold.graph, want);
    let warm = ingest_dir_cached(&root, lang, &cache).unwrap();
    assert_eq!(warm.graph, cold.graph);

    std::fs::write(root.join(format!("pad0.{ext}")), "// edited\n").unwrap();
    let dirty = ingest_dir_cached(&root, lang, &cache).unwrap();
    assert!(dirty.incremental_reparse && dirty.reparsed_files == 1);
    assert_eq!(dirty.graph, ingest_dir_for_lang(&root, lang).unwrap());
    assert_calls(&dirty.graph, want);
    let _ = std::fs::remove_dir_all(&base);
}
