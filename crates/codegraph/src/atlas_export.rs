//! Symbol-level containment and full ARCADE export for GitHub Atlas (`RULATLS2`).
//!
//! Pure-Rust, zero-unsafe, `wasm32-unknown-unknown`-safe, deterministic bundle
//! generator over [`CodeGraph`] — zero `serde` dependencies.
//!
//! Exposes:
//! - [`ingest_dir_for_lang`]: unified multi-language directory/SCIP ingest router
//!   covering `rust`, `ts`, `jvm`/`kotlin`/`java`, `python`/`py`, `go`, `c`,
//!   `cpp`/`c++`/`cxx`, `php`, `scip`, and `auto`.
//! - [`symbol_parents`]: deterministic containment hierarchy linking `Function`
//!   methods to their enclosing `Type`/`Trait` (via `Owner::method` /
//!   `Owner.method` prefixes or nearest preceding `Type`/`Trait` in the same
//!   file) and top-level `Type`/`Trait`/`Function`/`Module` symbols to their
//!   declaring `File` node.
//! - [`export_atlas_bundle`] + [`AtlasSymbolBundle::to_json`]: columnar-ready
//!   `symbols` (6-col), `symbol_edges` (4-col), weighted `file_edges` (4-col),
//!   `summary`, and full multi-algorithm `arcade` analysis (`pkg`, `wca`, `acdc`,
//!   `arc`, `limbo`).

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::Path;

use crate::arcade::{by_kind_json, esc};
use crate::metrics::{analyze_architecture, FullAnalysis};
use crate::recover::RecoveryAlgorithm;
use crate::{CodeGraph, EdgeKind, NodeKind};

/// All five ARCADE architecture recovery algorithms in canonical order.
pub const ALL_RECOVERY_ALGORITHMS: [RecoveryAlgorithm; 5] = [
    RecoveryAlgorithm::Pkg,
    RecoveryAlgorithm::Wca,
    RecoveryAlgorithm::Acdc,
    RecoveryAlgorithm::Arc,
    RecoveryAlgorithm::Limbo,
];

/// Unified multi-language directory (or SCIP file/dir) ingest entrypoint.
///
/// Supported language selectors (case-insensitive):
/// `"rust"` (`"rs"`), `"ts"` (`"typescript"`, `"js"`, `"javascript"` — requires
/// default Cargo feature `ts-ast`; returns `io::ErrorKind::Unsupported` when disabled),
/// `"jvm"` (`"kotlin"`, `"java"`), `"python"` (`"py"`), `"go"` (`"golang"`),
/// `"c"`, `"cpp"` (`"c++"`, `"cxx"`), `"php"`, `"wasm"` (`"wit"`, `"wat"`),
/// `"alien"` (`"aln"`), `"scip"`, and `"auto"`.
pub fn ingest_dir_for_lang(root: &Path, lang: &str) -> io::Result<CodeGraph> {
    match lang.trim().to_ascii_lowercase().as_str() {
        "rust" | "rs" => crate::ingest_dir(root),
        #[cfg(feature = "ts-ast")]
        "ts" | "typescript" | "js" | "javascript" => crate::ingest_ts::ingest_ts_dir(root),
        #[cfg(not(feature = "ts-ast"))]
        "ts" | "typescript" | "js" | "javascript" => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "language \"ts\" requires Cargo feature `ts-ast`",
        )),
        "jvm" | "kotlin" | "java" => crate::ingest_jvm::ingest_jvm_dir(root),
        "python" | "py" => crate::ingest_py::ingest_py_dir(root),
        "go" | "golang" => crate::ingest_go::ingest_go_dir(root),
        "c" => crate::ingest_c_cpp::ingest_c_dir(root),
        "cpp" | "c++" | "cxx" => crate::ingest_c_cpp::ingest_cpp_dir(root),
        "php" => crate::ingest_php::ingest_php_dir(root),
        "wasm" | "wit" | "wat" => crate::ingest_wasm::ingest_wasm_dir(root),
        "alien" | "aln" => crate::ingest_alien::ingest_alien_dir(root),
        "scip" => crate::ingest_scip::ingest_scip_path(root),
        "auto" => crate::ingest_auto::ingest_auto_dir(root),
        other => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "unknown lang {other:?} (expected rust|ts|jvm|kotlin|java|python|py|go|c|cpp|c++|cxx|php|wasm|wit|wat|alien|aln|scip|auto)"
            ),
        )),
    }
}

/// Pure in-memory, `wasm32-unknown-unknown`-safe multi-language ingest over
/// `(relative_path, source_text)` pairs — zero filesystem (`std::fs`) calls.
///
/// Supported language selectors (case-insensitive):
/// `"rust"` (`"rs"`), `"ts"` (`"typescript"`, `"js"`, `"javascript"` — requires
/// default Cargo feature `ts-ast`; returns an empty [`CodeGraph`] when disabled),
/// `"jvm"` (`"kotlin"`, `"java"`), `"python"` (`"py"`), `"go"` (`"golang"`),
/// `"c"`, `"cpp"` (`"c++"`, `"cxx"`), `"php"`, `"wasm"` (`"wit"`, `"wat"`),
/// `"alien"` (`"aln"`), and `"auto"` (default fallback).
pub fn ingest_memory_files(files: &[(String, String)], lang: &str) -> CodeGraph {
    match lang.trim().to_ascii_lowercase().as_str() {
        "rust" | "rs" => crate::ingest_rust_files(files),
        #[cfg(feature = "ts-ast")]
        "ts" | "typescript" | "js" | "javascript" => crate::ingest_ts::ingest_ts_files(files),
        #[cfg(not(feature = "ts-ast"))]
        "ts" | "typescript" | "js" | "javascript" => {
            crate::assemble_graph(BTreeMap::new(), Vec::new(), Vec::new(), Vec::new())
        }
        "jvm" | "kotlin" | "java" => crate::ingest_jvm::ingest_jvm_files(files),
        "python" | "py" => crate::ingest_py::ingest_py_files(files),
        "go" | "golang" => crate::ingest_go::ingest_go_files(files),
        "c" | "cpp" | "c++" | "cxx" => crate::ingest_c_cpp::ingest_c_cpp_files(files),
        "php" => crate::ingest_php::ingest_php_files(files),
        "wasm" | "wit" | "wat" => crate::ingest_wasm::ingest_wasm_files(files),
        "alien" | "aln" => crate::ingest_alien::ingest_alien_files(files),
        _ => crate::ingest_auto::ingest_auto_files(files),
    }
}

/// Pure in-memory one-call WASM entrypoint: ingests `(path, content)` pairs
/// using [`ingest_memory_files`], runs [`export_atlas_bundle`] (defaulting to
/// [`ALL_RECOVERY_ALGORITHMS`] when `algorithms` is empty), and returns the
/// deterministic JSON bundle (`summary`, `symbols`, `symbol_edges`,
/// `file_edges`, `arcade`).
pub fn analyze_memory_files_json(
    files: &[(String, String)],
    lang: &str,
    algorithms: &[RecoveryAlgorithm],
) -> String {
    let g = ingest_memory_files(files, lang);
    let algs = if algorithms.is_empty() {
        &ALL_RECOVERY_ALGORITHMS[..]
    } else {
        algorithms
    };
    export_atlas_bundle(&g, algs).to_json()
}

/// Extract an explicit enclosing owner candidate from qualified method names
/// such as `Class::method`, `ns::Class::method`, or `Class.method`.
fn explicit_owner_prefix(name: &str) -> Option<&str> {
    if let Some((owner, method)) = name.rsplit_once("::") {
        if !owner.is_empty() && !method.is_empty() {
            return Some(owner);
        }
    }
    if let Some((owner, method)) = name.rsplit_once('.') {
        if !owner.is_empty() && !method.is_empty() {
            return Some(owner);
        }
    }
    None
}

/// Deterministic symbol containment mapping `node_id -> Option<parent_node_id>`.
///
/// Rules (acyclic forest of max depth 2: `File` -> `Type`/`Trait` -> `Function`):
/// - `NodeKind::File` -> `None`.
/// - `NodeKind::Module` / `NodeKind::Type` / `NodeKind::Trait` -> declaring `File` node (if present).
/// - `NodeKind::Function`:
///   1. If `name` carries an explicit `Owner::method` or `Owner.method` prefix
///      matching a `Type`/`Trait` in the same file, parent is that `Type`/`Trait`.
///   2. Otherwise, if `line > 0` and there is a preceding `Type`/`Trait` in the
///      same file (`0 < container_line <= fn_line`), parent is the nearest
///      preceding `Type`/`Trait`.
///   3. Otherwise, parent is the declaring `File` node (if present).
pub fn symbol_parents(g: &CodeGraph) -> Vec<Option<u32>> {
    let n = g.node_count();
    let mut parents = vec![None; n];
    if n == 0 {
        return parents;
    }

    let mut file_by_path: BTreeMap<&str, u32> = BTreeMap::new();
    let mut container_by_name: BTreeMap<(&str, &str), u32> = BTreeMap::new();
    let mut containers_by_path: BTreeMap<&str, Vec<(u32, u32)>> = BTreeMap::new();

    for id in 0..n as u32 {
        let path = g.path_of(id);
        match g.kind_of(id) {
            NodeKind::File => {
                file_by_path.entry(path).or_insert(id);
            }
            NodeKind::Type | NodeKind::Trait => {
                let name = g.name_of(id);
                container_by_name.entry((path, name)).or_insert(id);
                let line = g.line_of(id);
                if line > 0 {
                    containers_by_path.entry(path).or_default().push((line, id));
                }
            }
            NodeKind::Module | NodeKind::Function => {}
        }
    }

    for list in containers_by_path.values_mut() {
        list.sort_unstable();
    }

    for id in 0..n as u32 {
        let path = g.path_of(id);
        let file_parent = file_by_path.get(path).copied().filter(|&fid| fid != id);
        let parent = match g.kind_of(id) {
            NodeKind::File => None,
            NodeKind::Module | NodeKind::Type | NodeKind::Trait => file_parent,
            NodeKind::Function => {
                let name = g.name_of(id);
                let mut resolved: Option<u32> = None;

                // 1. Explicit qualified prefix (`Class::method` / `Class.method`).
                if let Some(owner) = explicit_owner_prefix(name) {
                    if let Some(&cid) = container_by_name.get(&(path, owner)) {
                        if cid != id {
                            resolved = Some(cid);
                        }
                    } else if let Some(leaf) =
                        owner.rsplit("::").next().and_then(|s| s.rsplit('.').next())
                    {
                        if let Some(&cid) = container_by_name.get(&(path, leaf)) {
                            if cid != id {
                                resolved = Some(cid);
                            }
                        }
                    }
                }

                // 2. Nearest preceding Type/Trait in the same file.
                if resolved.is_none() {
                    let fn_line = g.line_of(id);
                    if fn_line > 0 {
                        if let Some(list) = containers_by_path.get(path) {
                            let pos = list.partition_point(|&(c_line, _)| c_line <= fn_line);
                            if let Some(prev_idx) = pos.checked_sub(1) {
                                let cid = list[prev_idx].1;
                                if cid != id {
                                    resolved = Some(cid);
                                }
                            }
                        }
                    }
                }

                // 3. Fallback to declaring File node.
                resolved.or(file_parent)
            }
        };
        parents[id as usize] = parent;
    }

    parents
}

/// Summary counters for an [`AtlasSymbolBundle`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AtlasSummary {
    pub files: usize,
    pub modules: usize,
    pub types: usize,
    pub traits: usize,
    pub functions: usize,
    pub total_nodes: usize,
    pub total_edges: usize,
    /// Counts ordered by `[calls, imports, uses, inherits]`.
    pub edges_by_kind: [usize; 4],
    /// Count of `NodeKind::Trait` nodes with zero incoming cross-file references.
    pub unused_interfaces: usize,
}

/// One symbol row matching the 6-column `RULATLS2` `symbols` table:
/// `[file_path, symbol_id_str, parent_id_str, kind, name, line_str]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AtlasSymbolRow {
    pub file_path: String,
    pub symbol_id: u32,
    pub parent_id: Option<u32>,
    pub kind: NodeKind,
    pub name: String,
    pub line: u32,
}

impl AtlasSymbolRow {
    /// Materialise this symbol as the 6-column string tuple for `RULATLS2`.
    pub fn as_columns(&self) -> [String; 6] {
        [
            self.file_path.clone(),
            self.symbol_id.to_string(),
            self.parent_id.map(|p| p.to_string()).unwrap_or_default(),
            self.kind.as_str().to_string(),
            self.name.clone(),
            self.line.to_string(),
        ]
    }
}

/// One symbol edge row matching the 4-column `RULATLS2` `symbol_edges` table:
/// `[src_id_str, dst_id_str, edge_kind, line_str]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AtlasSymbolEdgeRow {
    pub src_id: u32,
    pub dst_id: u32,
    pub kind: EdgeKind,
    pub line: u32,
}

impl AtlasSymbolEdgeRow {
    /// Materialise this edge as the 4-column string tuple for `RULATLS2`.
    pub fn as_columns(&self) -> [String; 4] {
        [
            self.src_id.to_string(),
            self.dst_id.to_string(),
            self.kind.as_str().to_string(),
            self.line.to_string(),
        ]
    }
}

/// One cross-file weighted edge projection derived from symbol edges:
/// `[src_file, dst_file, weight, kinds_csv]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AtlasFileEdgeRow {
    pub src_file: String,
    pub dst_file: String,
    pub weight: usize,
    pub kinds: Vec<EdgeKind>,
}

impl AtlasFileEdgeRow {
    /// Comma-separated canonical edge kind list (e.g. `"calls,imports"`).
    pub fn kinds_csv(&self) -> String {
        let mut out = String::new();
        for (i, k) in self.kinds.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str(k.as_str());
        }
        out
    }
}

/// Complete Atlas symbol-level + multi-algorithm ARCADE bundle.
#[derive(Clone, Debug, PartialEq)]
pub struct AtlasSymbolBundle {
    pub summary: AtlasSummary,
    pub symbols: Vec<AtlasSymbolRow>,
    pub symbol_edges: Vec<AtlasSymbolEdgeRow>,
    pub file_edges: Vec<AtlasFileEdgeRow>,
    /// Keyed by algorithm slug (`"acdc"`, `"arc"`, `"limbo"`, `"pkg"`, `"wca"`).
    pub arcade: BTreeMap<String, FullAnalysis>,
}

fn count_unused_interfaces(g: &CodeGraph) -> usize {
    let mut count = 0usize;
    for nid in 0..g.node_count() as u32 {
        if g.kind_of(nid) != NodeKind::Trait {
            continue;
        }
        let my_path = g.nodes[nid as usize].path;
        let has_external_ref = g.in_adj.get(nid as usize).is_some_and(|adj| {
            adj.iter()
                .any(|&(_, src)| g.nodes[src as usize].path != my_path)
        });
        if !has_external_ref {
            count += 1;
        }
    }
    count
}

fn decode_edge_kind(g: &CodeGraph, kind_id: u32) -> EdgeKind {
    match g.edge_kind_dict.value(kind_id) {
        Some("calls") => EdgeKind::Calls,
        Some("imports") => EdgeKind::Imports,
        Some("uses") => EdgeKind::Uses,
        Some("inherits") => EdgeKind::Inherits,
        _ => match kind_id {
            0 => EdgeKind::Calls,
            1 => EdgeKind::Imports,
            2 => EdgeKind::Uses,
            _ => EdgeKind::Inherits,
        },
    }
}

/// Export a deterministic [`AtlasSymbolBundle`] from `g` using the requested
/// ARCADE `algorithms` (pass `&ALL_RECOVERY_ALGORITHMS` for all five).
pub fn export_atlas_bundle(g: &CodeGraph, algorithms: &[RecoveryAlgorithm]) -> AtlasSymbolBundle {
    let parents = symbol_parents(g);
    let n = g.node_count();

    let mut symbols = Vec::with_capacity(n);
    for id in 0..n as u32 {
        symbols.push(AtlasSymbolRow {
            file_path: g.path_of(id).to_string(),
            symbol_id: id,
            parent_id: parents[id as usize],
            kind: g.kind_of(id),
            name: g.name_of(id).to_string(),
            line: g.line_of(id),
        });
    }
    symbols.sort_by(|a, b| {
        a.file_path
            .cmp(&b.file_path)
            .then_with(|| a.line.cmp(&b.line))
            .then_with(|| a.symbol_id.cmp(&b.symbol_id))
    });

    let mut symbol_edges: Vec<AtlasSymbolEdgeRow> = Vec::with_capacity(g.edges.len());
    for e in &g.edges {
        if (e.src as usize) >= n || (e.dst as usize) >= n {
            continue;
        }
        symbol_edges.push(AtlasSymbolEdgeRow {
            src_id: e.src,
            dst_id: e.dst,
            kind: decode_edge_kind(g, e.kind),
            line: g.line_of(e.src),
        });
    }
    symbol_edges.sort_by(|a, b| {
        a.src_id
            .cmp(&b.src_id)
            .then_with(|| a.dst_id.cmp(&b.dst_id))
            .then_with(|| a.kind.cmp(&b.kind))
            .then_with(|| a.line.cmp(&b.line))
    });
    symbol_edges.dedup();

    let mut edges_by_kind = [0usize; 4];
    let mut file_edge_acc: BTreeMap<(String, String), (usize, BTreeSet<EdgeKind>)> =
        BTreeMap::new();
    for e in &symbol_edges {
        let kind_idx = e.kind as usize;
        if kind_idx < edges_by_kind.len() {
            edges_by_kind[kind_idx] += 1;
        }
        let src_file = g.path_of(e.src_id);
        let dst_file = g.path_of(e.dst_id);
        if !src_file.is_empty() && !dst_file.is_empty() && src_file != dst_file {
            let entry = file_edge_acc
                .entry((src_file.to_string(), dst_file.to_string()))
                .or_insert_with(|| (0, BTreeSet::new()));
            entry.0 += 1;
            entry.1.insert(e.kind);
        }
    }

    let file_edges: Vec<AtlasFileEdgeRow> = file_edge_acc
        .into_iter()
        .map(
            |((src_file, dst_file), (weight, kind_set))| AtlasFileEdgeRow {
                src_file,
                dst_file,
                weight,
                kinds: kind_set.into_iter().collect(),
            },
        )
        .collect();

    let summary = AtlasSummary {
        files: g.count_kind(NodeKind::File),
        modules: g.count_kind(NodeKind::Module),
        types: g.count_kind(NodeKind::Type),
        traits: g.count_kind(NodeKind::Trait),
        functions: g.count_kind(NodeKind::Function),
        total_nodes: n,
        total_edges: symbol_edges.len(),
        edges_by_kind,
        unused_interfaces: count_unused_interfaces(g),
    };

    let mut arcade: BTreeMap<String, FullAnalysis> = BTreeMap::new();
    for &alg in algorithms {
        let key = alg.as_str().to_string();
        arcade
            .entry(key)
            .or_insert_with(|| analyze_architecture(g, alg, None));
    }

    AtlasSymbolBundle {
        summary,
        symbols,
        symbol_edges,
        file_edges,
        arcade,
    }
}

impl AtlasSymbolBundle {
    /// Deterministic JSON serialisation (byte-identical for identical graphs).
    pub fn to_json(&self) -> String {
        let cap = 1024
            + self.symbols.len().saturating_mul(64)
            + self.symbol_edges.len().saturating_mul(28)
            + self.file_edges.len().saturating_mul(48)
            + self.arcade.len().saturating_mul(2048);
        let mut out = String::with_capacity(cap);

        let s = &self.summary;
        out.push_str(&format!(
            "{{\"summary\":{{\"files\":{},\"modules\":{},\"types\":{},\"traits\":{},\"functions\":{},\"total_nodes\":{},\"total_edges\":{},\"edges_by_kind\":",
            s.files, s.modules, s.types, s.traits, s.functions, s.total_nodes, s.total_edges
        ));
        by_kind_json(&s.edges_by_kind, &mut out);
        out.push_str(&format!(",\"unused_interfaces\":{}}}", s.unused_interfaces));

        out.push_str(",\"symbols\":[");
        for (i, sym) in self.symbols.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push('[');
            esc(&sym.file_path, &mut out);
            out.push(',');
            esc(&sym.symbol_id.to_string(), &mut out);
            out.push(',');
            match sym.parent_id {
                Some(pid) => esc(&pid.to_string(), &mut out),
                None => out.push_str("\"\""),
            }
            out.push(',');
            esc(sym.kind.as_str(), &mut out);
            out.push(',');
            esc(&sym.name, &mut out);
            out.push(',');
            esc(&sym.line.to_string(), &mut out);
            out.push(']');
        }

        out.push_str("],\"symbol_edges\":[");
        for (i, edge) in self.symbol_edges.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push('[');
            esc(&edge.src_id.to_string(), &mut out);
            out.push(',');
            esc(&edge.dst_id.to_string(), &mut out);
            out.push(',');
            esc(edge.kind.as_str(), &mut out);
            out.push(',');
            esc(&edge.line.to_string(), &mut out);
            out.push(']');
        }

        out.push_str("],\"file_edges\":[");
        for (i, fe) in self.file_edges.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push('[');
            esc(&fe.src_file, &mut out);
            out.push(',');
            esc(&fe.dst_file, &mut out);
            out.push_str(&format!(",{},", fe.weight));
            esc(&fe.kinds_csv(), &mut out);
            out.push(']');
        }

        out.push_str("],\"arcade\":{");
        for (i, (alg_name, analysis)) in self.arcade.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            esc(alg_name, &mut out);
            out.push(':');
            out.push_str(analysis.to_json().trim_end());
        }
        out.push_str("}}\n");
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::smells::SmellKind;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(label: &str) -> Self {
            let seq = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "rulite-atlas-export-{label}-{}-{seq}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write_file(root: &Path, rel: &str, body: &str) {
        let p = root.join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(p, body).unwrap();
    }

    #[test]
    fn ingest_dir_for_lang_dispatches_and_rejects_unknown() {
        let tmp = TempDirGuard::new("dispatch");
        write_file(
            tmp.path(),
            "crates/core/src/lib.rs",
            "pub trait Runner {\n    fn run(&self);\n}\npub struct Engine;\nimpl Runner for Engine {\n    fn run(&self) { helper(); }\n}\npub fn helper() {}\n",
        );
        write_file(
            tmp.path(),
            "web/app.ts",
            "export class UserService {\n  createUser() { return helperTs(); }\n}\nexport function helperTs() { return 1; }\n",
        );
        write_file(
            tmp.path(),
            "pypkg/service.py",
            "class BaseSvc:\n    def ping(self):\n        pass\n\nclass Worker(BaseSvc):\n    def work(self):\n        self.ping()\n",
        );
        write_file(
            tmp.path(),
            "gosvc/server.go",
            "package gosvc\ntype Handler interface {\n    Serve()\n}\ntype Server struct{}\nfunc (s *Server) Serve() { boot() }\nfunc boot() {}\n",
        );

        let g_rs = ingest_dir_for_lang(tmp.path(), "rust").unwrap();
        assert!(g_rs.count_kind(NodeKind::Trait) >= 1);
        assert!(g_rs.count_kind(NodeKind::Type) >= 1);
        assert!(g_rs.count_kind(NodeKind::Function) >= 2);

        #[cfg(feature = "ts-ast")]
        {
            let g_ts = ingest_dir_for_lang(tmp.path(), "ts").unwrap();
            assert!(g_ts.count_kind(NodeKind::Type) >= 1);
            assert!(g_ts.count_kind(NodeKind::Function) >= 2);
        }
        #[cfg(not(feature = "ts-ast"))]
        {
            let err = ingest_dir_for_lang(tmp.path(), "ts").unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::Unsupported);
        }

        let g_py = ingest_dir_for_lang(tmp.path(), "python").unwrap();
        assert!(g_py.count_kind(NodeKind::Type) >= 2);
        assert!(g_py.count_kind(NodeKind::Function) >= 2);

        let g_py_alias = ingest_dir_for_lang(tmp.path(), "PY").unwrap();
        assert_eq!(g_py.node_count(), g_py_alias.node_count());

        let g_go = ingest_dir_for_lang(tmp.path(), "go").unwrap();
        assert!(g_go.count_kind(NodeKind::Trait) >= 1);
        assert!(g_go.count_kind(NodeKind::Type) >= 1);
        assert!(g_go.count_kind(NodeKind::Function) >= 2);

        let g_auto = ingest_dir_for_lang(tmp.path(), "auto").unwrap();
        let expected_files = if cfg!(feature = "ts-ast") { 4 } else { 3 };
        assert!(
            g_auto.count_kind(NodeKind::File) >= expected_files,
            "auto ingest should merge all {expected_files} enabled languages, got {} files",
            g_auto.count_kind(NodeKind::File)
        );

        let err = ingest_dir_for_lang(tmp.path(), "cobol").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn symbol_parents_links_methods_to_types_and_top_level_to_files() {
        let tmp = TempDirGuard::new("parents");
        // Rust: top-level fn BEFORE struct -> File; method AFTER struct -> Type
        write_file(
            tmp.path(),
            "crates/alpha/src/lib.rs",
            "pub fn top_before() {}\npub trait Speaker {\n    fn speak(&self);\n}\npub struct Robot;\nimpl Speaker for Robot {\n    fn speak(&self) { top_before(); }\n}\n",
        );
        // Python: two classes with methods
        write_file(
            tmp.path(),
            "py/models.py",
            "def top_py():\n    pass\n\nclass Base:\n    def base_method(self):\n        top_py()\n\nclass Derived(Base):\n    def derived_method(self):\n        self.base_method()\n",
        );
        // TypeScript: top-level fn before class + class method
        write_file(
            tmp.path(),
            "ts/repo.ts",
            "export function initRepo() { return 1; }\nexport class UserRepo {\n  save() { return initRepo(); }\n}\n",
        );

        let g = ingest_dir_for_lang(tmp.path(), "auto").unwrap();
        let parents = symbol_parents(&g);
        assert_eq!(parents.len(), g.node_count());

        let find_in = |path_suffix: &str, kind: NodeKind, name: &str| -> u32 {
            (0..g.node_count() as u32)
                .find(|&id| {
                    g.path_of(id).ends_with(path_suffix)
                        && g.kind_of(id) == kind
                        && g.name_of(id) == name
                })
                .unwrap_or_else(|| panic!("missing {kind:?} {name} in {path_suffix}"))
        };

        // Rust checks
        let rs_file = find_in("lib.rs", NodeKind::File, "crates/alpha/src/lib.rs");
        let rs_top = find_in("lib.rs", NodeKind::Function, "top_before");
        let rs_trait = find_in("lib.rs", NodeKind::Trait, "Speaker");
        let rs_robot = find_in("lib.rs", NodeKind::Type, "Robot");
        let rs_speak = find_in("lib.rs", NodeKind::Function, "speak");
        assert_eq!(parents[rs_file as usize], None);
        assert_eq!(parents[rs_top as usize], Some(rs_file));
        assert_eq!(parents[rs_trait as usize], Some(rs_file));
        assert_eq!(parents[rs_robot as usize], Some(rs_file));
        assert!(
            parents[rs_speak as usize] == Some(rs_trait)
                || parents[rs_speak as usize] == Some(rs_robot),
            "speak should parent to Speaker or Robot"
        );

        // Python checks
        let py_file = find_in("models.py", NodeKind::File, "py/models.py");
        let py_top = find_in("models.py", NodeKind::Function, "top_py");
        let py_base = find_in("models.py", NodeKind::Type, "Base");
        let py_base_m = find_in("models.py", NodeKind::Function, "base_method");
        let py_derived = find_in("models.py", NodeKind::Type, "Derived");
        let py_derived_m = find_in("models.py", NodeKind::Function, "derived_method");
        assert_eq!(parents[py_file as usize], None);
        assert_eq!(parents[py_top as usize], Some(py_file));
        assert_eq!(parents[py_base as usize], Some(py_file));
        assert_eq!(parents[py_base_m as usize], Some(py_base));
        assert_eq!(parents[py_derived as usize], Some(py_file));
        assert_eq!(parents[py_derived_m as usize], Some(py_derived));

        // TS checks
        #[cfg(feature = "ts-ast")]
        {
            let ts_file = find_in("repo.ts", NodeKind::File, "ts/repo.ts");
            let ts_top = find_in("repo.ts", NodeKind::Function, "initRepo");
            let ts_cls = find_in("repo.ts", NodeKind::Type, "UserRepo");
            let ts_save = find_in("repo.ts", NodeKind::Function, "save");
            assert_eq!(parents[ts_file as usize], None);
            assert_eq!(parents[ts_top as usize], Some(ts_file));
            assert_eq!(parents[ts_cls as usize], Some(ts_file));
            assert_eq!(parents[ts_save as usize], Some(ts_cls));
        }
    }

    #[test]
    fn symbol_parents_resolves_qualified_prefixes_over_positional_order() {
        let mut raw = BTreeMap::new();
        let rel = "src/repo.rs".to_string();
        raw.insert(
            (rel.clone(), NodeKind::File, rel.clone(), String::new()),
            crate::RawNode {
                tokens: crate::tokens::Tokens::default(),
                line: 0,
                complexity: crate::FnComplexity::default(),
            },
        );
        raw.insert(
            (
                rel.clone(),
                NodeKind::Type,
                "Alpha".to_string(),
                String::new(),
            ),
            crate::RawNode {
                tokens: crate::tokens::Tokens::of("alpha"),
                line: 2,
                complexity: crate::FnComplexity::default(),
            },
        );
        raw.insert(
            (
                rel.clone(),
                NodeKind::Type,
                "Beta".to_string(),
                String::new(),
            ),
            crate::RawNode {
                tokens: crate::tokens::Tokens::of("beta"),
                line: 5,
                complexity: crate::FnComplexity::default(),
            },
        );
        raw.insert(
            (
                rel.clone(),
                NodeKind::Function,
                "Alpha::save".to_string(),
                String::new(),
            ),
            crate::RawNode {
                tokens: crate::tokens::Tokens::of("alpha save"),
                line: 10,
                complexity: crate::FnComplexity::default(),
            },
        );
        raw.insert(
            (
                rel.clone(),
                NodeKind::Function,
                "Alpha.load".to_string(),
                String::new(),
            ),
            crate::RawNode {
                tokens: crate::tokens::Tokens::of("alpha load"),
                line: 12,
                complexity: crate::FnComplexity::default(),
            },
        );
        let g = crate::assemble_graph(raw, Vec::new(), Vec::new(), Vec::new());
        let parents = symbol_parents(&g);
        let alpha = (0..g.node_count() as u32)
            .find(|&id| g.kind_of(id) == NodeKind::Type && g.name_of(id) == "Alpha")
            .unwrap();
        let save = (0..g.node_count() as u32)
            .find(|&id| g.kind_of(id) == NodeKind::Function && g.name_of(id) == "Alpha::save")
            .unwrap();
        let load = (0..g.node_count() as u32)
            .find(|&id| g.kind_of(id) == NodeKind::Function && g.name_of(id) == "Alpha.load")
            .unwrap();
        assert_eq!(
            parents[save as usize],
            Some(alpha),
            "qualified Alpha::save must attach to Alpha even when Beta precedes it"
        );
        assert_eq!(
            parents[load as usize],
            Some(alpha),
            "qualified Alpha.load must attach to Alpha even when Beta precedes it"
        );
    }

    #[test]
    fn export_bundle_polyglot_columns_file_edges_arcade_and_determinism() {
        let tmp = TempDirGuard::new("bundle");
        // Multi-crate Rust with cycle + traits (including unused interfaces) + calls + inherits
        write_file(
            tmp.path(),
            "crates/mod_a/src/lib.rs",
            "pub trait UnusedOne {\n    fn u1(&self);\n}\n\
             pub trait UnusedTwo {\n    fn u2(&self);\n}\n\
             pub trait UnusedThree {\n    fn u3(&self);\n}\n\
             pub trait SharedContract {\n    fn execute(&self);\n}\n\
             pub struct ServiceA;\n\
             impl SharedContract for ServiceA {\n\
                 fn execute(&self) {\n\
                     from_b();\n\
                 }\n\
             }\n\
             pub fn from_a() {\n\
                 from_b();\n\
             }\n",
        );
        write_file(
            tmp.path(),
            "crates/mod_b/src/lib.rs",
            "use mod_a::SharedContract;\n\
             pub struct ServiceB;\n\
             impl SharedContract for ServiceB {\n\
                 fn execute(&self) {\n\
                     from_a();\n\
                 }\n\
             }\n\
             pub fn from_b() {\n\
                 from_a();\n\
             }\n",
        );
        // TS cross-file import + call
        write_file(
            tmp.path(),
            "web/util.ts",
            "export function formatLabel(v: string) { return v; }\n",
        );
        write_file(
            tmp.path(),
            "web/view.ts",
            "import { formatLabel } from './util';\n\
             export class View {\n\
               render() { return formatLabel('ok'); }\n\
             }\n",
        );
        // Python cross-file inherit + call
        write_file(
            tmp.path(),
            "py/base.py",
            "class BaseTask:\n    def prepare(self):\n        pass\n",
        );
        write_file(
            tmp.path(),
            "py/job.py",
            "from base import BaseTask\n\
             class RunJob(BaseTask):\n    def run_job(self):\n        self.prepare()\n",
        );
        // Go cross-file call
        write_file(
            tmp.path(),
            "go/api.go",
            "package goapi\ntype Api interface { Handle() }\nfunc coreCall() {}\n",
        );
        write_file(
            tmp.path(),
            "go/impl.go",
            "package goapi\ntype Impl struct{}\nfunc (i *Impl) Handle() { coreCall() }\n",
        );

        let g = ingest_dir_for_lang(tmp.path(), "auto").unwrap();
        let b1 = export_atlas_bundle(&g, &ALL_RECOVERY_ALGORITHMS);
        let b2 = export_atlas_bundle(&g, &ALL_RECOVERY_ALGORITHMS);

        // Determinism: byte-identical JSON across runs
        let j1 = b1.to_json();
        let j2 = b2.to_json();
        assert_eq!(j1, j2, "AtlasSymbolBundle::to_json must be byte-identical");

        // Summary invariants
        assert_eq!(b1.summary.total_nodes, b1.symbols.len());
        assert_eq!(b1.summary.total_edges, b1.symbol_edges.len());
        assert_eq!(
            b1.summary.edges_by_kind.iter().sum::<usize>(),
            b1.summary.total_edges
        );
        let expected_files = if cfg!(feature = "ts-ast") { 8 } else { 6 };
        assert!(
            b1.summary.files >= expected_files,
            "expected >= {expected_files} polyglot files, got {}",
            b1.summary.files
        );
        assert!(
            b1.summary.unused_interfaces >= 3,
            "expected >= 3 unused interfaces, got {}",
            b1.summary.unused_interfaces
        );

        // Column shape + canonical sort checks
        assert!(!b1.symbols.is_empty());
        for sym in &b1.symbols {
            let cols = sym.as_columns();
            assert_eq!(cols.len(), 6);
            assert!(!cols[0].is_empty());
            assert!(!cols[1].is_empty());
            assert!(!cols[3].is_empty());
        }
        assert!(b1.symbols.windows(2).all(|w| {
            (w[0].file_path.as_str(), w[0].line, w[0].symbol_id)
                <= (w[1].file_path.as_str(), w[1].line, w[1].symbol_id)
        }));

        // Symbol edges cover calls + inherits + imports and are canonically sorted
        assert!(!b1.symbol_edges.is_empty());
        assert!(b1.symbol_edges.iter().any(|e| e.kind == EdgeKind::Calls));
        assert!(b1.symbol_edges.iter().any(|e| e.kind == EdgeKind::Inherits));
        assert!(b1.symbol_edges.windows(2).all(|w| {
            (w[0].src_id, w[0].dst_id, w[0].kind, w[0].line)
                <= (w[1].src_id, w[1].dst_id, w[1].kind, w[1].line)
        }));

        // Real weighted cross-file edges projected from symbol edges
        assert!(
            !b1.file_edges.is_empty(),
            "expected cross-file edges in polyglot fixture"
        );
        for fe in &b1.file_edges {
            assert_ne!(fe.src_file, fe.dst_file);
            assert!(fe.weight >= 1);
            assert!(!fe.kinds_csv().is_empty());
        }

        // All 5 ARCADE recovery algorithms populated
        for alg in ALL_RECOVERY_ALGORITHMS {
            let entry = b1
                .arcade
                .get(alg.as_str())
                .unwrap_or_else(|| panic!("missing arcade entry for {}", alg.as_str()));
            assert!(!entry.architecture.components.is_empty());
            assert_eq!(entry.metrics.risks.len(), 3);
            assert_eq!(entry.metrics.strengths.len(), 3);
        }

        // PKG detects DependencyCycle + UnusedInterface on mod_a/mod_b
        let pkg = b1.arcade.get("pkg").unwrap();
        assert!(
            pkg.smells
                .iter()
                .any(|s| s.kind == SmellKind::DependencyCycle),
            "expected DependencyCycle smell in pkg analysis, got {:?}",
            pkg.smells
        );
        assert!(
            pkg.smells
                .iter()
                .any(|s| s.kind == SmellKind::UnusedInterface),
            "expected UnusedInterface smell in pkg analysis, got {:?}",
            pkg.smells
        );

        // JSON structural sanity checks (single-line JSON terminated by \n)
        assert!(j1.ends_with("}}\n"));
        assert!(!j1.trim_end().contains('\n'));
        assert!(j1.contains("\"summary\":{"));
        assert!(j1.contains("\"symbols\":["));
        assert!(j1.contains("\"symbol_edges\":["));
        assert!(j1.contains("\"file_edges\":["));
        assert!(j1.contains("\"arcade\":{"));
        assert!(j1.contains("\"pkg\":{"));
        assert!(j1.contains("\"wca\":{"));
        assert!(j1.contains("\"acdc\":{"));
        assert!(j1.contains("\"arc\":{"));
        assert!(j1.contains("\"limbo\":{"));
        assert!(j1.contains("\"score_drivers\":{"));
        assert!(j1.contains("\"BalancedArchitectureScore\":"));
    }

    #[test]
    fn export_bundle_surfaces_all_five_arcade_smells() {
        let tmp = TempDirGuard::new("all-smells");
        // Hub component + 4 spokes with scattered concern token "billing" + cycle + 3 unused traits + oversized low-cohesion god crate.
        write_file(
            tmp.path(),
            "crates/hub/src/lib.rs",
            "pub trait DeadOne {\n    fn d1(&self);\n}\n\
             pub trait DeadTwo {\n    fn d2(&self);\n}\n\
             pub trait DeadThree {\n    fn d3(&self);\n}\n\
             pub fn billing_hub_entry() {\n\
                 billing_alpha();\n\
             }\n",
        );
        let mut god = String::from(
            "pub fn billing_god_entry() {\n    billing_hub_entry();\n    billing_alpha();\n    billing_beta();\n    billing_gamma();\n}\n",
        );
        for i in 0..24 {
            god.push_str(&format!(
                "pub fn god_action_{i}() {{\n    billing_hub_entry();\n    billing_alpha();\n    billing_beta();\n    billing_gamma();\n}}\n"
            ));
        }
        write_file(tmp.path(), "crates/god/src/lib.rs", &god);
        write_file(
            tmp.path(),
            "crates/alpha/src/lib.rs",
            "pub fn billing_alpha() {\n    billing_hub_entry();\n    billing_beta();\n}\n",
        );
        write_file(
            tmp.path(),
            "crates/beta/src/lib.rs",
            "pub fn billing_beta() {\n    billing_hub_entry();\n    billing_gamma();\n}\n",
        );
        write_file(
            tmp.path(),
            "crates/gamma/src/lib.rs",
            "pub fn billing_gamma() {\n    billing_hub_entry();\n}\n",
        );

        let g = ingest_dir_for_lang(tmp.path(), "rust").unwrap();
        let bundle = export_atlas_bundle(&g, &ALL_RECOVERY_ALGORITHMS);
        let pkg = bundle.arcade.get("pkg").unwrap();
        let kinds: BTreeSet<SmellKind> = pkg.smells.iter().map(|s| s.kind).collect();
        for expected in [
            SmellKind::DependencyCycle,
            SmellKind::ConcernOverload,
            SmellKind::ScatteredFunctionality,
            SmellKind::LinkOverload,
            SmellKind::UnusedInterface,
        ] {
            assert!(
                kinds.contains(&expected),
                "missing expected smell {expected:?} in {kinds:?}"
            );
        }
        let json = bundle.to_json();
        assert!(json.contains("\"Dependency Cycle\""));
        assert!(json.contains("\"Concern Overload\""));
        assert!(json.contains("\"Scattered Parasitic Functionality\""));
        assert!(json.contains("\"Link/Upstream Overload\""));
        assert!(json.contains("\"Unused Interface\""));
    }

    #[test]
    fn ingest_memory_files_and_analyze_json_cover_all_languages_without_fs() {
        let polyglot: Vec<(String, String)> = vec![
            (
                "crates/mod_a/src/lib.rs".to_string(),
                "pub trait SharedApi {\n    fn ping(&self);\n}\n\
                 pub trait DeadA {\n    fn d1(&self);\n}\n\
                 pub trait DeadB {\n    fn d2(&self);\n}\n\
                 pub trait DeadC {\n    fn d3(&self);\n}\n\
                 pub struct SvcA;\n\
                 impl SharedApi for SvcA {\n\
                     fn ping(&self) {\n\
                         call_b();\n\
                     }\n\
                 }\n\
                 pub fn call_a() {\n\
                     call_b();\n\
                 }\n"
                .to_string(),
            ),
            (
                "crates/mod_b/src/lib.rs".to_string(),
                "pub fn call_b() {\n    call_a();\n}\n".to_string(),
            ),
            (
                "web/util.ts".to_string(),
                "export function fmt(x: string) { return x; }\n".to_string(),
            ),
            (
                "web/app.ts".to_string(),
                "import { fmt } from './util';\n\
                 export class App {\n\
                   render() { return fmt('hi'); }\n\
                 }\n"
                .to_string(),
            ),
            (
                "py/base.py".to_string(),
                "class BaseRunner:\n    def boot(self):\n        pass\n".to_string(),
            ),
            (
                "py/worker.py".to_string(),
                "from base import BaseRunner\n\
                 class Worker(BaseRunner):\n    def work(self):\n        self.boot()\n"
                .to_string(),
            ),
            (
                "go/api.go".to_string(),
                "package api\ntype Runner interface {\n    Run()\n}\nfunc coreRun() {}\n"
                    .to_string(),
            ),
            (
                "go/impl.go".to_string(),
                "package api\ntype Svc struct{}\nfunc (s *Svc) Run() {\n    coreRun()\n}\n"
                    .to_string(),
            ),
            (
                "jvm/Engine.kt".to_string(),
                "interface Bootable {\n    fun bootJvm()\n}\n\
                 class Engine : Bootable {\n\
                     override fun bootJvm() {\n\
                         helperJvm()\n\
                     }\n\
                 }\n\
                 fun helperJvm() {}\n"
                .to_string(),
            ),
            (
                "cpp/core.cpp".to_string(),
                "class BaseCpp {\n};\nclass ImplCpp : public BaseCpp {\n};\nint run_cpp() {\n    return 1;\n}\n"
                    .to_string(),
            ),
            (
                "php/Service.php".to_string(),
                "<?php\ninterface ContractPhp {}\nclass ServicePhp implements ContractPhp {\n    public function serve() { return 1; }\n}\n"
                    .to_string(),
            ),
        ];

        // Individual language selectors
        let g_rs = ingest_memory_files(&polyglot[..2], "rust");
        assert!(g_rs.count_kind(NodeKind::Trait) >= 4);
        assert!(g_rs.count_kind(NodeKind::Function) >= 3);

        let g_ts = ingest_memory_files(&polyglot[2..4], "ts");
        #[cfg(feature = "ts-ast")]
        {
            assert!(g_ts.count_kind(NodeKind::Type) >= 1);
            assert!(g_ts.count_kind(NodeKind::Function) >= 2);
        }
        #[cfg(not(feature = "ts-ast"))]
        assert_eq!(g_ts.node_count(), 0);

        let g_py = ingest_memory_files(&polyglot[4..6], "python");
        assert!(g_py.count_kind(NodeKind::Type) >= 2);
        assert!(g_py.count_kind(NodeKind::Function) >= 2);

        let g_go = ingest_memory_files(&polyglot[6..8], "go");
        assert!(g_go.count_kind(NodeKind::Trait) >= 1);
        assert!(g_go.count_kind(NodeKind::Function) >= 2);

        let g_jvm = ingest_memory_files(&polyglot[8..9], "kotlin");
        assert!(g_jvm.count_kind(NodeKind::Trait) >= 1);
        assert!(g_jvm.count_kind(NodeKind::Type) >= 1);

        let g_cpp = ingest_memory_files(&polyglot[9..10], "cpp");
        assert!(g_cpp.count_kind(NodeKind::Type) >= 2);

        let g_php = ingest_memory_files(&polyglot[10..11], "php");
        assert!(g_php.count_kind(NodeKind::Trait) >= 1);
        assert!(g_php.count_kind(NodeKind::Type) >= 1);

        // Polyglot auto + full 5-algorithm JSON (empty algorithms slice defaults to ALL)
        let json_default = analyze_memory_files_json(&polyglot, "auto", &[]);
        let json_explicit = analyze_memory_files_json(&polyglot, "auto", &ALL_RECOVERY_ALGORITHMS);
        assert_eq!(
            json_default, json_explicit,
            "empty algorithms slice must default to ALL_RECOVERY_ALGORITHMS deterministically"
        );
        // Order-independence of input Vec
        let mut reversed = polyglot.clone();
        reversed.reverse();
        assert_eq!(
            json_default,
            analyze_memory_files_json(&reversed, "auto", &ALL_RECOVERY_ALGORITHMS),
            "in-memory ingest must be independent of caller file ordering"
        );
        assert!(json_default.contains("\"Dependency Cycle\""));
        assert!(json_default.contains("\"Unused Interface\""));
        for alg in [
            "\"pkg\":{",
            "\"wca\":{",
            "\"acdc\":{",
            "\"arc\":{",
            "\"limbo\":{",
        ] {
            assert!(json_default.contains(alg), "missing {alg} in memory JSON");
        }
        assert!(json_default.contains("\"inherits\""));
        assert!(json_default.contains("\"calls\""));
    }

    #[test]
    fn export_bundle_handles_empty_graph_gracefully() {
        let tmp = TempDirGuard::new("empty");
        let g = ingest_dir_for_lang(tmp.path(), "auto").unwrap();
        let b = export_atlas_bundle(&g, &ALL_RECOVERY_ALGORITHMS);
        assert_eq!(b.summary.total_nodes, 0);
        assert_eq!(b.summary.total_edges, 0);
        assert_eq!(b.summary.unused_interfaces, 0);
        assert!(b.symbols.is_empty());
        assert!(b.symbol_edges.is_empty());
        assert!(b.file_edges.is_empty());
        assert_eq!(b.arcade.len(), 5);
        let j = b.to_json();
        assert!(j.starts_with("{\"summary\":{"));
        assert!(j.ends_with("}}\n"));
    }
}
