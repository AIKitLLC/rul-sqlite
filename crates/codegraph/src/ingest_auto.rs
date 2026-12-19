//! Polyglot auto-detect ingest frontend (`lang = "auto"`, issue #237).
//!
//! Walks `root` once to detect present language families (Rust, TypeScript/JS,
//! JVM [Kotlin/Java], Python, Go, C/C++, PHP). If a single language is present it
//! delegates directly with zero merge overhead; if multiple languages coexist
//! it runs each relevant frontend and merges them deterministically into one
//! single-epoch [`CodeGraph`] in canonical `(path, kind, name)` order.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use rulite_columns::{Dictionary, VectorColumn};

use crate::{CodeGraph, Edge, FnComplexity, Node, NodeKey, EMBED_DIM};

const SKIP_DIRS: &[&str] = &[
    "target",
    "node_modules",
    "__pycache__",
    ".venv",
    "venv",
    "vendor",
    "build",
    "dist",
    ".gradle",
];

#[derive(Default)]
struct LangFlags {
    rust: bool,
    ts: bool,
    jvm: bool,
    py: bool,
    go: bool,
    cpp: bool,
    php: bool,
}

fn is_ts_declaration_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.ends_with(".d.ts") || lower.ends_with(".d.mts") || lower.ends_with(".d.cts")
}

fn detect_languages(root: &Path) -> std::io::Result<LangFlags> {
    let mut flags = LangFlags::default();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let p = entry?.path();
            let name = p.file_name().unwrap_or_default().to_string_lossy();
            if p.is_dir() {
                if !SKIP_DIRS.contains(&name.as_ref())
                    && !name.starts_with('.')
                    && !name.starts_with("cmake-build-")
                {
                    stack.push(p);
                }
            } else if !is_ts_declaration_path(&name) {
                if let Some(ext) = p.extension().and_then(|e| e.to_str()) {
                    match ext.to_ascii_lowercase().as_str() {
                        "rs" => flags.rust = true,
                        "ts" | "tsx" | "mts" | "cts" | "js" | "jsx" | "mjs" | "cjs" => {
                            flags.ts = true;
                        }
                        "kt" | "java" => flags.jvm = true,
                        "py" => flags.py = true,
                        "go" => flags.go = true,
                        "c" | "h" | "cc" | "cpp" | "cxx" | "c++" | "hpp" | "hh" | "hxx" | "h++"
                        | "cu" | "cuh" => flags.cpp = true,
                        "php" => flags.php = true,
                        _ => {}
                    }
                }
            }
        }
    }
    Ok(flags)
}

/// Deterministically merge multiple [`CodeGraph`]s into a single canonical graph.
pub fn merge_graphs(graphs: Vec<CodeGraph>) -> CodeGraph {
    if graphs.len() == 1 {
        return graphs.into_iter().next().expect("len == 1");
    }

    // Collect unique nodes by canonical NodeKey = (path, kind, name).
    let mut node_meta: BTreeMap<NodeKey, (u32, FnComplexity, Vec<f32>)> = BTreeMap::new();
    for g in &graphs {
        for id in 0..g.node_count() as u32 {
            let key: NodeKey = (
                g.path_of(id).to_string(),
                g.kind_of(id),
                g.name_of(id).to_string(),
            );
            let comp = g.complexity_of(id);
            node_meta
                .entry(key)
                .and_modify(|(line, existing_comp, _)| {
                    if *line == 0 && g.line_of(id) > 0 {
                        *line = g.line_of(id);
                    }
                    if existing_comp.loc == 0 && comp.loc > 0 {
                        *existing_comp = comp;
                    }
                })
                .or_insert_with(|| (g.line_of(id), comp, g.embedding_of(id).to_vec()));
        }
    }

    let keys: Vec<NodeKey> = node_meta.keys().cloned().collect();
    let mut key_to_id: BTreeMap<NodeKey, u32> = BTreeMap::new();
    let mut name_dict = Dictionary::new();
    let mut path_dict = Dictionary::new();
    let mut kind_dict = Dictionary::new();
    for k in ["file", "module", "function", "type", "trait"] {
        kind_dict.intern(k);
    }
    let mut edge_kind_dict = Dictionary::new();
    for k in ["calls", "imports", "uses", "inherits"] {
        edge_kind_dict.intern(k);
    }

    let mut nodes = Vec::with_capacity(keys.len());
    let mut embeddings = VectorColumn::new(EMBED_DIM).expect("EMBED_DIM >= 1");
    for (idx, key) in keys.iter().enumerate() {
        key_to_id.insert(key.clone(), idx as u32);
        let (line, comp, emb) = &node_meta[key];
        let name = name_dict.intern(&key.2);
        let path = path_dict.intern(&key.0);
        nodes.push(Node {
            kind: key.1 as u32,
            name,
            path,
            line: *line,
            cyclomatic: comp.cyclomatic,
            cognitive: comp.cognitive,
            max_loop_depth: comp.max_loop_depth,
            loc: comp.loc,
        });
        embeddings
            .push_row(emb)
            .expect("merged embedding rows are finite and dim-aligned");
    }

    let mut edge_set: BTreeSet<Edge> = BTreeSet::new();
    for g in &graphs {
        let mut remap = Vec::with_capacity(g.node_count());
        for id in 0..g.node_count() as u32 {
            let key: NodeKey = (
                g.path_of(id).to_string(),
                g.kind_of(id),
                g.name_of(id).to_string(),
            );
            remap.push(key_to_id[&key]);
        }
        for e in &g.edges {
            let src = remap[e.src as usize];
            let dst = remap[e.dst as usize];
            edge_set.insert(Edge {
                src,
                kind: e.kind,
                dst,
            });
        }
    }

    let edges: Vec<Edge> = edge_set.into_iter().collect();
    let mut out_adj = vec![Vec::new(); nodes.len()];
    let mut in_adj = vec![Vec::new(); nodes.len()];
    for e in &edges {
        out_adj[e.src as usize].push((e.kind, e.dst));
        in_adj[e.dst as usize].push((e.kind, e.src));
    }

    CodeGraph {
        kind_dict,
        name_dict,
        path_dict,
        edge_kind_dict,
        nodes,
        edges,
        embeddings,
        out_adj,
        in_adj,
    }
}

/// Auto-detect and ingest all supported languages under `root` into one [`CodeGraph`].
pub fn ingest_auto_dir(root: &Path) -> std::io::Result<CodeGraph> {
    let flags = detect_languages(root)?;
    let mut graphs = Vec::new();
    if flags.rust {
        graphs
            .push(crate::ingest_dir_with_policy(root, crate::DecodePolicy::SkipInvalidUtf8)?.graph);
    }
    if flags.ts {
        graphs.push(crate::ingest_ts::ingest_ts_dir(root)?);
    }
    if flags.jvm {
        graphs.push(crate::ingest_jvm::ingest_jvm_dir(root)?);
    }
    if flags.py {
        graphs.push(crate::ingest_py::ingest_py_dir(root)?);
    }
    if flags.go {
        graphs.push(crate::ingest_go::ingest_go_dir(root)?);
    }
    if flags.cpp {
        graphs.push(crate::ingest_c_cpp::ingest_cpp_dir(root)?);
    }
    if flags.php {
        graphs.push(crate::ingest_php::ingest_php_dir(root)?);
    }
    if graphs.is_empty() {
        return Ok(crate::assemble_graph(
            BTreeMap::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
        ));
    }
    Ok(merge_graphs(graphs))
}

/// Pure in-memory, WASM-safe polyglot auto-detect ingest over
/// `(relative_path, source_text)` pairs (zero filesystem calls).
pub fn ingest_auto_files(files: &[(String, String)]) -> CodeGraph {
    let mut rust_files = Vec::new();
    let mut ts_files = Vec::new();
    let mut jvm_files = Vec::new();
    let mut py_files = Vec::new();
    let mut go_files = Vec::new();
    let mut cpp_files = Vec::new();
    let mut php_files = Vec::new();

    for (raw_path, content) in files {
        let norm = raw_path.replace('\\', "/");
        if is_ts_declaration_path(&norm) {
            continue;
        }
        let ext = Path::new(&norm)
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase);
        match ext.as_deref() {
            Some("rs") => rust_files.push((norm, content.clone())),
            Some("ts" | "tsx" | "mts" | "cts" | "js" | "jsx" | "mjs" | "cjs") => {
                ts_files.push((norm, content.clone()));
            }
            Some("kt" | "java") => jvm_files.push((norm, content.clone())),
            Some("py") => py_files.push((norm, content.clone())),
            Some("go") => go_files.push((norm, content.clone())),
            Some(
                "c" | "h" | "cc" | "cpp" | "cxx" | "c++" | "hpp" | "hh" | "hxx" | "h++" | "cu"
                | "cuh",
            ) => cpp_files.push((norm, content.clone())),
            Some("php") => php_files.push((norm, content.clone())),
            _ => {}
        }
    }

    let mut graphs = Vec::new();
    if !rust_files.is_empty() {
        graphs.push(crate::ingest_rust_files(&rust_files));
    }
    if !ts_files.is_empty() {
        graphs.push(crate::ingest_ts::ingest_ts_files(&ts_files));
    }
    if !jvm_files.is_empty() {
        graphs.push(crate::ingest_jvm::ingest_jvm_files(&jvm_files));
    }
    if !py_files.is_empty() {
        graphs.push(crate::ingest_py::ingest_py_files(&py_files));
    }
    if !go_files.is_empty() {
        graphs.push(crate::ingest_go::ingest_go_files(&go_files));
    }
    if !cpp_files.is_empty() {
        graphs.push(crate::ingest_c_cpp::ingest_c_cpp_files(&cpp_files));
    }
    if !php_files.is_empty() {
        graphs.push(crate::ingest_php::ingest_php_files(&php_files));
    }
    if graphs.is_empty() {
        return crate::assemble_graph(BTreeMap::new(), Vec::new(), Vec::new(), Vec::new());
    }
    merge_graphs(graphs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::NodeKind;
    use std::fs;

    #[test]
    fn auto_polyglot_ingests_rust_py_go_cpp_php_deterministically() {
        let dir = std::env::temp_dir().join(format!("rulite-auto-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(dir.join("src/a.rs"), "pub fn rust_fn() {\n}\n").unwrap();
        fs::write(dir.join("src/b.py"), "def py_fn():\n    return 1\n").unwrap();
        fs::write(dir.join("src/c.go"), "package c\nfunc go_fn() {\n}\n").unwrap();
        fs::write(
            dir.join("src/d.cpp"),
            "int cpp_fn(int x) {\n    return x;\n}\n",
        )
        .unwrap();
        fs::write(
            dir.join("src/e.php"),
            "<?php\nfunction php_fn() {\n    return 1;\n}\n",
        )
        .unwrap();

        let g1 = ingest_auto_dir(&dir).unwrap();
        let g2 = ingest_auto_dir(&dir).unwrap();
        assert_eq!(g1, g2);

        let fn_names: Vec<&str> = (0..g1.node_count() as u32)
            .filter(|&id| g1.kind_of(id) == NodeKind::Function)
            .map(|id| g1.name_of(id))
            .collect();
        for want in ["rust_fn", "py_fn", "go_fn", "cpp_fn", "php_fn"] {
            assert!(fn_names.contains(&want), "missing {want} in {fn_names:?}");
        }

        let _ = fs::remove_dir_all(&dir);
    }
}
