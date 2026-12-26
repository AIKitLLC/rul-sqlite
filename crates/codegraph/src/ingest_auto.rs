//! Polyglot auto-detect ingest frontend (`lang = "auto"`, issue #237).
//!
//! Walks `root` once to detect present language families (Rust, TypeScript/JS,
//! JVM [Kotlin/Java], Python, Go, C/C++, PHP). If a single language is present it
//! delegates directly with zero merge overhead; if multiple languages coexist
//! it runs each relevant frontend and merges them deterministically into one
//! single-epoch [`CodeGraph`] in canonical `(path, kind, name)` order.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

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
    #[cfg(feature = "ts-ast")]
    ts: bool,
    jvm: bool,
    py: bool,
    go: bool,
    cpp: bool,
    php: bool,
    wasm: bool,
    alien: bool,
}

fn is_ts_declaration_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.ends_with(".d.ts") || lower.ends_with(".d.mts") || lower.ends_with(".d.cts")
}

fn detect_languages(root: &Path) -> std::io::Result<LangFlags> {
    let mut flags = LangFlags::default();
    let files = crate::walk_files(
        root,
        |d| SKIP_DIRS.contains(&d) || d.starts_with("cmake-build-"),
        |p| !is_ts_declaration_path(&p.to_string_lossy()),
    )?;
    for ext in files.iter().filter_map(|p| p.extension()?.to_str()) {
        match ext.to_ascii_lowercase().as_str() {
            "rs" => flags.rust = true,
            #[cfg(feature = "ts-ast")]
            "ts" | "tsx" | "mts" | "cts" | "js" | "jsx" | "mjs" | "cjs" => flags.ts = true,
            "kt" | "java" => flags.jvm = true,
            "py" => flags.py = true,
            "go" => flags.go = true,
            "c" | "h" | "cc" | "cpp" | "cxx" | "c++" | "hpp" | "hh" | "hxx" | "h++" | "cu"
            | "cuh" => flags.cpp = true,
            "php" => flags.php = true,
            "wit" | "wat" => flags.wasm = true,
            "aln" => flags.alien = true,
            _ => {}
        }
    }
    Ok(flags)
}

/// The languages [`ingest_auto_dir`] would read under `root`, by `lang` name.
/// Empty when there is none, or when `root` cannot be read.
pub fn detected_languages(root: &Path) -> Vec<&'static str> {
    let flags = detect_languages(root).unwrap_or_default();
    #[cfg(feature = "ts-ast")]
    let ts = flags.ts;
    #[cfg(not(feature = "ts-ast"))]
    let ts = false;
    [
        (flags.rust, "rust"),
        (ts, "ts"),
        (flags.jvm, "jvm"),
        (flags.py, "python"),
        (flags.go, "go"),
        (flags.cpp, "cpp"),
        (flags.php, "php"),
        (flags.wasm, "wasm"),
        (flags.alien, "alien"),
    ]
    .into_iter()
    .filter_map(|(found, name)| found.then_some(name))
    .collect()
}

/// Deterministically merge multiple [`CodeGraph`]s into a single canonical graph.
pub fn merge_graphs(graphs: Vec<CodeGraph>) -> CodeGraph {
    if graphs.len() == 1 {
        return graphs.into_iter().next().expect("len == 1");
    }

    // Collect unique nodes by canonical NodeKey = (path, kind, name, scope).
    let mut node_meta: BTreeMap<NodeKey, (u32, FnComplexity, Vec<f32>)> = BTreeMap::new();
    for g in &graphs {
        for id in 0..g.node_count() as u32 {
            let key: NodeKey = (
                g.path_of(id).to_string(),
                g.kind_of(id),
                g.name_of(id).to_string(),
                g.scope_of(id).to_string(),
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
    let mut scope_dict = Dictionary::new();
    scope_dict.intern("");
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
        let scope = scope_dict.intern(&key.3);
        nodes.push(Node {
            kind: key.1 as u32,
            name,
            path,
            scope,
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
                g.scope_of(id).to_string(),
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
        scope_dict,
        edge_kind_dict,
        nodes,
        edges,
        embeddings,
        out_adj,
        in_adj,
    }
}

/// Discover top-level `.scip` compiler index files under `root` or `root/.scip/`
/// in deterministic sorted order. Performs at most two shallow directory reads
/// so repositories without `.scip` files pay negligible overhead.
pub fn discover_scip_files(root: &Path) -> Vec<PathBuf> {
    let mut found = BTreeSet::new();
    for dir in [root.to_path_buf(), root.join(".scip")] {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let p = entry.path();
            if !p.is_file() {
                continue;
            }
            if p.extension()
                .and_then(|e| e.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("scip"))
            {
                found.insert(p);
            }
        }
    }
    found.into_iter().collect()
}

/// Overlay a compiler-verified SCIP [`CodeGraph`] onto a heuristic/AST `base`
/// [`CodeGraph`] (issue #301).
///
/// For every file path covered by `scip`:
/// - Compiler-verified nodes and outgoing edges from `scip` **supersede**
///   heuristic nodes/edges from `base`, eliminating name-collision phantom
///   edges (e.g. `UserRepo.save` vs `OrderRepo.save`).
/// - Missing declaration lines (`line == 0`) and complexity metrics (`loc == 0`)
///   on matching `(path, kind, name)` nodes are enriched from `base`.
///
/// For files NOT covered by `scip`:
/// - All `base` nodes and edges are preserved, including cross-file edges into
///   matching symbols defined in SCIP-covered files.
pub fn overlay_scip(base: CodeGraph, scip: CodeGraph) -> CodeGraph {
    if scip.node_count() == 0 {
        return base;
    }
    if base.node_count() == 0 {
        return scip;
    }

    let scip_paths: BTreeSet<String> = (0..scip.node_count() as u32)
        .map(|id| scip.path_of(id).to_string())
        .filter(|p| !p.is_empty())
        .collect();

    let mut node_meta: BTreeMap<NodeKey, (u32, FnComplexity, Vec<f32>)> = BTreeMap::new();

    // 1. Insert all compiler-verified SCIP nodes first.
    for id in 0..scip.node_count() as u32 {
        let key: NodeKey = (
            scip.path_of(id).to_string(),
            scip.kind_of(id),
            scip.name_of(id).to_string(),
            scip.scope_of(id).to_string(),
        );
        node_meta.insert(
            key,
            (
                scip.line_of(id),
                scip.complexity_of(id),
                scip.embedding_of(id).to_vec(),
            ),
        );
    }

    // 2. Keep all base nodes from uncovered files; for SCIP-covered files,
    //    only enrich missing line/complexity metadata on already-verified nodes.
    for id in 0..base.node_count() as u32 {
        let path = base.path_of(id);
        let key: NodeKey = (
            path.to_string(),
            base.kind_of(id),
            base.name_of(id).to_string(),
            base.scope_of(id).to_string(),
        );
        if scip_paths.contains(path) {
            if let Some((line, existing_comp, _)) = node_meta.get_mut(&key) {
                if *line == 0 && base.line_of(id) > 0 {
                    *line = base.line_of(id);
                }
                let comp = base.complexity_of(id);
                if existing_comp.loc == 0 && comp.loc > 0 {
                    *existing_comp = comp;
                }
            }
        } else {
            node_meta.entry(key).or_insert_with(|| {
                (
                    base.line_of(id),
                    base.complexity_of(id),
                    base.embedding_of(id).to_vec(),
                )
            });
        }
    }

    let keys: Vec<NodeKey> = node_meta.keys().cloned().collect();
    let mut key_to_id: BTreeMap<NodeKey, u32> = BTreeMap::new();
    let mut name_dict = Dictionary::new();
    let mut path_dict = Dictionary::new();
    let mut scope_dict = Dictionary::new();
    scope_dict.intern("");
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
        let scope = scope_dict.intern(&key.3);
        nodes.push(Node {
            kind: key.1 as u32,
            name,
            path,
            scope,
            line: *line,
            cyclomatic: comp.cyclomatic,
            cognitive: comp.cognitive,
            max_loop_depth: comp.max_loop_depth,
            loc: comp.loc,
        });
        embeddings
            .push_row(emb)
            .expect("overlaid embedding rows are finite and dim-aligned");
    }

    let mut edge_set: BTreeSet<Edge> = BTreeSet::new();

    // 3. Emit all compiler-verified SCIP edges.
    let scip_remap: Vec<u32> = (0..scip.node_count() as u32)
        .map(|id| {
            let key: NodeKey = (
                scip.path_of(id).to_string(),
                scip.kind_of(id),
                scip.name_of(id).to_string(),
                scip.scope_of(id).to_string(),
            );
            key_to_id[&key]
        })
        .collect();
    for e in &scip.edges {
        edge_set.insert(Edge {
            src: scip_remap[e.src as usize],
            kind: e.kind,
            dst: scip_remap[e.dst as usize],
        });
    }

    // 4. Emit base edges ONLY when their source file is NOT covered by SCIP,
    //    and both endpoints resolve in the merged node table.
    let base_remap: Vec<Option<u32>> = (0..base.node_count() as u32)
        .map(|id| {
            let key: NodeKey = (
                base.path_of(id).to_string(),
                base.kind_of(id),
                base.name_of(id).to_string(),
                base.scope_of(id).to_string(),
            );
            key_to_id.get(&key).copied()
        })
        .collect();
    for e in &base.edges {
        let src_path = base.path_of(e.src);
        if scip_paths.contains(src_path) {
            continue;
        }
        if let (Some(src), Some(dst)) = (base_remap[e.src as usize], base_remap[e.dst as usize]) {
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
        scope_dict,
        edge_kind_dict,
        nodes,
        edges,
        embeddings,
        out_adj,
        in_adj,
    }
}

/// Auto-detect and ingest all supported languages under `root` into one [`CodeGraph`].
/// If top-level `.scip` files exist (`root/*.scip` or `root/.scip/*.scip`),
/// compiler-verified SCIP edges automatically overlay heuristic edges for
/// SCIP-covered files (issue #301).
///
/// TypeScript/JavaScript/TSX ingestion requires the default `ts-ast` Cargo feature;
/// when disabled, `.ts`/`.tsx`/`.mts`/`.cts`/`.js`/`.jsx`/`.mjs`/`.cjs` files are
/// skipped cleanly while all other frontends and SCIP overlay continue normally.
pub fn ingest_auto_dir(root: &Path) -> std::io::Result<CodeGraph> {
    let flags = detect_languages(root)?;
    let mut graphs = Vec::new();
    if flags.rust {
        graphs
            .push(crate::ingest_dir_with_policy(root, crate::DecodePolicy::SkipInvalidUtf8)?.graph);
    }
    #[cfg(feature = "ts-ast")]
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
    if flags.wasm {
        graphs.push(crate::ingest_wasm::ingest_wasm_dir(root)?);
    }
    if flags.alien {
        graphs.push(crate::ingest_alien::ingest_alien_dir(root)?);
    }
    let base = if graphs.is_empty() {
        crate::assemble_graph(BTreeMap::new(), Vec::new(), Vec::new(), Vec::new())
    } else {
        merge_graphs(graphs)
    };

    let scip_files = discover_scip_files(root);
    if scip_files.is_empty() {
        return Ok(base);
    }
    let mut scip_graphs = Vec::with_capacity(scip_files.len());
    for scip_path in scip_files {
        scip_graphs.push(crate::ingest_scip::ingest_scip_path(&scip_path)?);
    }
    let scip_merged = merge_graphs(scip_graphs);
    Ok(overlay_scip(base, scip_merged))
}

/// Pure in-memory, WASM-safe polyglot auto-detect ingest over
/// `(relative_path, source_text)` pairs (zero filesystem calls).
///
/// TypeScript/JavaScript/TSX sources require the default `ts-ast` Cargo feature;
/// when disabled, they are skipped cleanly without panicking.
pub fn ingest_auto_files(files: &[(String, String)]) -> CodeGraph {
    let mut rust_files = Vec::new();
    #[cfg(feature = "ts-ast")]
    let mut ts_files = Vec::new();
    let mut jvm_files = Vec::new();
    let mut py_files = Vec::new();
    let mut go_files = Vec::new();
    let mut cpp_files = Vec::new();
    let mut php_files = Vec::new();
    let mut wasm_files = Vec::new();
    let mut alien_files = Vec::new();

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
            #[cfg(feature = "ts-ast")]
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
            Some("wit" | "wat") => wasm_files.push((norm, content.clone())),
            Some("aln") => alien_files.push((norm, content.clone())),
            _ => {}
        }
    }

    let mut graphs = Vec::new();
    if !rust_files.is_empty() {
        graphs.push(crate::ingest_rust_files(&rust_files));
    }
    #[cfg(feature = "ts-ast")]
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
    if !wasm_files.is_empty() {
        graphs.push(crate::ingest_wasm::ingest_wasm_files(&wasm_files));
    }
    if !alien_files.is_empty() {
        graphs.push(crate::ingest_alien::ingest_alien_files(&alien_files));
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

    #[test]
    fn rust_and_auto_ingest_skip_vendor_directory() {
        let dir =
            std::env::temp_dir().join(format!("rulite-vendor-skip-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::create_dir_all(dir.join("vendor/third_party/src")).unwrap();
        fs::write(dir.join("src/lib.rs"), "pub fn owned_fn() -> i32 { 1 }\n").unwrap();
        fs::write(
            dir.join("vendor/third_party/src/lib.rs"),
            "pub fn vendored_noise_fn() -> i32 { 2 }\n",
        )
        .unwrap();

        let g_rust = crate::ingest_dir(&dir).unwrap();
        let g_auto = ingest_auto_dir(&dir).unwrap();
        for g in [&g_rust, &g_auto] {
            let names: Vec<&str> = (0..g.node_count() as u32).map(|id| g.name_of(id)).collect();
            assert!(names.contains(&"owned_fn"), "missing owned_fn: {names:?}");
            assert!(
                !names.contains(&"vendored_noise_fn"),
                "vendor/ must be skipped: {names:?}"
            );
        }
        let _ = fs::remove_dir_all(&dir);
    }

    fn push_varint(buf: &mut Vec<u8>, mut v: u64) {
        loop {
            let mut b = (v & 0x7f) as u8;
            v >>= 7;
            if v != 0 {
                b |= 0x80;
            }
            buf.push(b);
            if v == 0 {
                break;
            }
        }
    }

    fn encode_ld(field: u32, payload: &[u8], out: &mut Vec<u8>) {
        push_varint(out, ((field as u64) << 3) | 2);
        push_varint(out, payload.len() as u64);
        out.extend_from_slice(payload);
    }

    fn encode_occ(symbol: &str, roles: i32, line: i32) -> Vec<u8> {
        let mut occ = Vec::new();
        let mut range = Vec::new();
        for v in [line, 0, 10] {
            push_varint(&mut range, v as u64);
        }
        encode_ld(1, &range, &mut occ);
        encode_ld(2, symbol.as_bytes(), &mut occ);
        if roles != 0 {
            push_varint(&mut occ, 3 << 3);
            push_varint(&mut occ, roles as u64);
        }
        occ
    }

    fn encode_doc(path: &str, occs: &[Vec<u8>]) -> Vec<u8> {
        let mut doc = Vec::new();
        encode_ld(1, path.as_bytes(), &mut doc);
        for o in occs {
            encode_ld(2, o, &mut doc);
        }
        doc
    }

    #[test]
    fn scip_hybrid_overlay_eliminates_phantom_edges_and_preserves_polyglot_files() {
        let dir =
            std::env::temp_dir().join(format!("rulite-scip-overlay-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("src")).unwrap();

        // Ambiguous method name `save` in two files + a caller in `app.rs`
        // that calls `save()` only on `UserRepo`, plus an uncovered Python file.
        fs::write(
            dir.join("src/user_repo.rs"),
            "pub fn save(id: u64) -> u64 {\n    if id > 0 { id } else { 0 }\n}\n",
        )
        .unwrap();
        fs::write(
            dir.join("src/order_repo.rs"),
            "pub fn save(id: u64) -> u64 {\n    id + 1\n}\n",
        )
        .unwrap();
        fs::write(
            dir.join("src/app.rs"),
            "use crate::user_repo::save;\npub fn run_user(x: u64) -> u64 {\n    save(x)\n}\n",
        )
        .unwrap();
        fs::write(
            dir.join("src/worker.py"),
            "def py_helper(x):\n    return x * 2\n",
        )
        .unwrap();

        // Build a compiler-verified `.scip` index covering only the 3 Rust files,
        // asserting `run_user` calls ONLY `user_repo::save` (NOT `order_repo::save`).
        let sym_user = "rust-analyzer cargo app 0.1.0 src/`user_repo.rs`/save().";
        let sym_order = "rust-analyzer cargo app 0.1.0 src/`order_repo.rs`/save().";
        let sym_run = "rust-analyzer cargo app 0.1.0 src/`app.rs`/run_user().";

        let doc_user = encode_doc("src/user_repo.rs", &[encode_occ(sym_user, 1, 0)]);
        let doc_order = encode_doc("src/order_repo.rs", &[encode_occ(sym_order, 1, 0)]);
        let doc_app = encode_doc(
            "src/app.rs",
            &[encode_occ(sym_run, 1, 1), encode_occ(sym_user, 0, 2)],
        );

        let mut scip_bytes = Vec::new();
        encode_ld(2, &doc_user, &mut scip_bytes);
        encode_ld(2, &doc_order, &mut scip_bytes);
        encode_ld(2, &doc_app, &mut scip_bytes);
        fs::write(dir.join("index.scip"), &scip_bytes).unwrap();

        let g = ingest_auto_dir(&dir).unwrap();

        // Uncovered Python file MUST survive the SCIP overlay.
        assert!(
            (0..g.node_count() as u32)
                .any(|id| g.kind_of(id) == NodeKind::Function && g.name_of(id) == "py_helper"),
            "uncovered polyglot Python function must be preserved"
        );

        // Locate `run_user` and verify it calls ONLY `src/user_repo.rs::save`,
        // NEVER `src/order_repo.rs::save`.
        let run_id = (0..g.node_count() as u32)
            .find(|&id| g.kind_of(id) == NodeKind::Function && g.name_of(id) == "run_user")
            .expect("run_user function present");
        let callee_paths: Vec<(&str, &str)> = g
            .outgoing(run_id)
            .iter()
            .map(|&(_, dst)| (g.path_of(dst), g.name_of(dst)))
            .collect();
        assert!(
            callee_paths.contains(&("src/user_repo.rs", "save")),
            "expected compiler-verified edge to user_repo.rs::save, got {callee_paths:?}"
        );
        assert!(
            !callee_paths.contains(&("src/order_repo.rs", "save")),
            "SCIP overlay must suppress phantom edge to order_repo.rs::save, got {callee_paths:?}"
        );

        // Enriched complexity from base Rust frontend should be retained on SCIP node.
        let user_save_id = (0..g.node_count() as u32)
            .find(|&id| {
                g.kind_of(id) == NodeKind::Function
                    && g.path_of(id) == "src/user_repo.rs"
                    && g.name_of(id) == "save"
            })
            .expect("user_repo::save present");
        assert!(
            g.complexity_of(user_save_id).cyclomatic >= 2,
            "SCIP node should retain cyclomatic complexity >= 2"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn auto_mixed_repo_with_ts_rs_py_scip_handles_ts_ast_feature_cleanly() {
        let dir = std::env::temp_dir().join(format!(
            "rulite-auto-ts-feature-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("src")).unwrap();

        let ts_src = "export function ts_only_fn(x: number): number { return x + 1; }\n";
        let tsx_src = "export const Panel = () => null;\n";
        let rs_src = "pub fn rust_keep_fn() -> u32 { 7 }\n";
        let py_src = "def py_keep_fn():\n    return 9\n";
        fs::write(dir.join("src/web.ts"), ts_src).unwrap();
        fs::write(dir.join("src/panel.tsx"), tsx_src).unwrap();
        fs::write(
            dir.join("src/types.d.ts"),
            "export declare function dts_skip(): void;\n",
        )
        .unwrap();
        fs::write(dir.join("src/core.rs"), rs_src).unwrap();
        fs::write(dir.join("src/job.py"), py_src).unwrap();

        // Include a SCIP file covering `src/core.rs` to verify overlay works alongside `.ts`.
        let sym_rs = "rust-analyzer cargo mix 0.1.0 src/`core.rs`/rust_keep_fn().";
        let doc_rs = encode_doc("src/core.rs", &[encode_occ(sym_rs, 1, 0)]);
        let mut scip_bytes = Vec::new();
        encode_ld(2, &doc_rs, &mut scip_bytes);
        fs::write(dir.join("index.scip"), &scip_bytes).unwrap();

        let g1 = ingest_auto_dir(&dir).unwrap();
        let g2 = ingest_auto_dir(&dir).unwrap();
        assert_eq!(g1, g2);

        let names: Vec<&str> = (0..g1.node_count() as u32)
            .filter(|&id| g1.kind_of(id) == NodeKind::Function)
            .map(|id| g1.name_of(id))
            .collect();
        assert!(
            names.contains(&"rust_keep_fn"),
            "missing rust_keep_fn: {names:?}"
        );
        assert!(
            names.contains(&"py_keep_fn"),
            "missing py_keep_fn: {names:?}"
        );
        assert!(
            !names.contains(&"dts_skip"),
            ".d.ts must always be skipped: {names:?}"
        );
        if cfg!(feature = "ts-ast") {
            assert!(
                names.contains(&"ts_only_fn"),
                "missing ts_only_fn: {names:?}"
            );
        } else {
            assert!(
                !names.contains(&"ts_only_fn"),
                "ts_only_fn must be skipped when ts-ast is disabled: {names:?}"
            );
            assert!(
                !names.contains(&"Panel"),
                "Panel must be skipped when ts-ast is disabled: {names:?}"
            );
        }

        // In-memory parity + reverse order determinism.
        let mem_fwd = vec![
            ("src/web.ts".to_string(), ts_src.to_string()),
            ("src/panel.tsx".to_string(), tsx_src.to_string()),
            (
                "src/types.d.ts".to_string(),
                "export declare function dts_skip(): void;\n".to_string(),
            ),
            ("src/core.rs".to_string(), rs_src.to_string()),
            ("src/job.py".to_string(), py_src.to_string()),
        ];
        let mut mem_rev = mem_fwd.clone();
        mem_rev.reverse();
        let m1 = ingest_auto_files(&mem_fwd);
        let m2 = ingest_auto_files(&mem_rev);
        assert_eq!(m1, m2);
        let m_names: Vec<&str> = (0..m1.node_count() as u32)
            .filter(|&id| m1.kind_of(id) == NodeKind::Function)
            .map(|id| m1.name_of(id))
            .collect();
        assert!(m_names.contains(&"rust_keep_fn"));
        assert!(m_names.contains(&"py_keep_fn"));
        assert!(!m_names.contains(&"dts_skip"));
        assert_eq!(m_names.contains(&"ts_only_fn"), cfg!(feature = "ts-ast"));

        // TS-only directory & in-memory input must never panic when ts-ast is disabled.
        let ts_only_dir = std::env::temp_dir().join(format!(
            "rulite-auto-ts-only-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&ts_only_dir);
        fs::create_dir_all(&ts_only_dir).unwrap();
        fs::write(ts_only_dir.join("only.ts"), ts_src).unwrap();
        let ts_dir_g = ingest_auto_dir(&ts_only_dir).unwrap();
        let ts_mem_g = ingest_auto_files(&[("only.ts".to_string(), ts_src.to_string())]);
        assert_eq!(ts_dir_g, ts_mem_g);
        if cfg!(feature = "ts-ast") {
            assert!(ts_dir_g.node_count() >= 2);
        } else {
            assert_eq!(ts_dir_g.node_count(), 0);
            assert_eq!(ts_dir_g.edge_count(), 0);
        }

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&ts_only_dir);
    }
}
