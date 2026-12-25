//! Shared helpers for the call-resolution red-team suites.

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
