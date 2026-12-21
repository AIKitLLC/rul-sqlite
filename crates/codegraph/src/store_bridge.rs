//! Persistence bridge — master plan #108, phase P2(b).
//!
//! Code graphs are derived snapshots, and since P2 they persist
//! through `rulite-store` (the L4 store) instead of living only in
//! memory: six tables, one atomic `append_multi` commit, the
//! store's manifest + atomic-rename publish and its kill-9
//! recovery discipline — the bridge adds no write path of its own.
//!
//! Layout (table ids are fixed):
//! - `cg_nodes` (1): kind/name/path as f64 dictionary codes +
//!   the embedding as a `Vector(128)` column.
//! - `cg_edges` (2): src/kind/dst as f64.
//! - `cg_dict_kind` (3), `cg_dict_name` (4), `cg_dict_path` (5),
//!   `cg_dict_edge_kind` (6): one Text column each, rows = the
//!   dictionary values in code order, so a reload rebuilds the
//!   dictionaries with identical codes and the reloaded graph is
//!   structurally equal (`PartialEq`) to the saved one — not just
//!   report-equal.
//!
//! v1 contract: one graph per store. `save_graph` refuses a store
//! whose `cg_nodes` table already holds rows.

use rulite_columns::{Dictionary, TextColumn, VectorColumn};
use rulite_store::{ColKind, Column, ColumnDef, Store, StoreError, TableData};

use crate::{CodeGraph, Edge, Node, EMBED_DIM};

pub const T_NODES: u64 = 1;
pub const T_EDGES: u64 = 2;
pub const T_DICT_KIND: u64 = 3;
pub const T_DICT_NAME: u64 = 4;
pub const T_DICT_PATH: u64 = 5;
pub const T_DICT_EDGE_KIND: u64 = 6;
pub const T_DICT_SCOPE: u64 = 7;

fn f64_col(name: &str) -> ColumnDef {
    ColumnDef {
        name: name.to_string(),
        kind: ColKind::F64,
    }
}

fn text_col(name: &str) -> ColumnDef {
    ColumnDef {
        name: name.to_string(),
        kind: ColKind::Text,
    }
}

fn dict_table(id: u64, name: &str, d: &Dictionary) -> TableData {
    let mut dict = Dictionary::new();
    let mut codes = Vec::with_capacity(d.len());
    for s in d.values() {
        codes.push(dict.intern(s) as f64);
    }
    TableData {
        id,
        name: name.to_string(),
        defs: vec![text_col("value")],
        fks: vec![],
        columns: vec![Column::Text(TextColumn { dict, codes })],
        aggs: vec![],
    }
}

fn codes(nodes: &[Node], pick: impl Fn(&Node) -> u32) -> Vec<f64> {
    nodes.iter().map(|n| pick(n) as f64).collect()
}

fn build_graph_tables(g: &CodeGraph) -> Vec<TableData> {
    let nodes_table = TableData {
        id: T_NODES,
        name: "cg_nodes".to_string(),
        defs: vec![
            f64_col("kind"),
            f64_col("name"),
            f64_col("path"),
            ColumnDef {
                name: "embedding".to_string(),
                kind: ColKind::Vector(EMBED_DIM as u32),
            },
            f64_col("line"),
            f64_col("cyclomatic"),
            f64_col("cognitive"),
            f64_col("max_loop_depth"),
            f64_col("loc"),
            f64_col("scope"),
        ],
        fks: vec![],
        columns: vec![
            Column::F64(codes(&g.nodes, |n| n.kind)),
            Column::F64(codes(&g.nodes, |n| n.name)),
            Column::F64(codes(&g.nodes, |n| n.path)),
            Column::Vector(g.embeddings.clone()),
            Column::F64(codes(&g.nodes, |n| n.line)),
            Column::F64(codes(&g.nodes, |n| u32::from(n.cyclomatic))),
            Column::F64(codes(&g.nodes, |n| u32::from(n.cognitive))),
            Column::F64(codes(&g.nodes, |n| u32::from(n.max_loop_depth))),
            Column::F64(codes(&g.nodes, |n| n.loc)),
            Column::F64(codes(&g.nodes, |n| n.scope)),
        ],
        aggs: vec![],
    };
    let edges_table = TableData {
        id: T_EDGES,
        name: "cg_edges".to_string(),
        defs: vec![f64_col("src"), f64_col("kind"), f64_col("dst")],
        fks: vec![],
        columns: vec![
            Column::F64(g.edges.iter().map(|e| e.src as f64).collect()),
            Column::F64(g.edges.iter().map(|e| e.kind as f64).collect()),
            Column::F64(g.edges.iter().map(|e| e.dst as f64).collect()),
        ],
        aggs: vec![],
    };
    vec![
        nodes_table,
        edges_table,
        dict_table(T_DICT_KIND, "cg_dict_kind", &g.kind_dict),
        dict_table(T_DICT_NAME, "cg_dict_name", &g.name_dict),
        dict_table(T_DICT_PATH, "cg_dict_path", &g.path_dict),
        dict_table(T_DICT_EDGE_KIND, "cg_dict_edge_kind", &g.edge_kind_dict),
        dict_table(T_DICT_SCOPE, "cg_dict_scope", &g.scope_dict),
    ]
}

/// Save `g` into an empty `store` in ONE atomic commit (all six tables land
/// in the same epoch or none do). Refuses a store whose `cg_nodes` table
/// already holds rows; use [`save_graph_replace`] for atomic multi-generation
/// refresh (issue #304). Returns the commit epoch.
pub fn save_graph(store: &Store, g: &CodeGraph) -> Result<u64, StoreError> {
    if store.reader().rows(T_NODES).unwrap_or(0) > 0 {
        return Err(StoreError::Schema(
            "store already holds a code graph (v1: one graph per store)".to_string(),
        ));
    }
    store.commit_tables(build_graph_tables(g))
}

/// Atomically publish `g` as a new generation into `store` (issue #304),
/// replacing any prior graph in ONE atomic `MANIFEST` epoch flip.
///
/// Readers pinned to an earlier epoch continue observing the previous
/// generation cleanly without mixed-generation races; new readers observe the
/// new generation completely or not at all.
pub fn save_graph_replace(store: &Store, g: &CodeGraph) -> Result<u64, StoreError> {
    store.commit_tables(build_graph_tables(g))
}

/// Atomically publish `g` into compressed cache store `dir` without loading the
/// previous generation's columns and while garbage-collecting superseded epoch
/// files strictly after the new `MANIFEST` is published. Uses derived-cache
/// atomic temp→rename publication + FNV-1a checksums (omitting per-column
/// `F_FULLFSYNC` barriers since the cache is deterministically rebuildable).
pub fn save_graph_replace_dir(dir: &std::path::Path, g: &CodeGraph) -> Result<u64, StoreError> {
    Store::replace_all_cache_compressed(dir, build_graph_tables(g))
}

fn load_dict(r: &rulite_store::Reader, id: u64) -> Result<Dictionary, StoreError> {
    let t = r
        .table(id)
        .ok_or_else(|| StoreError::Schema(format!("missing dictionary table {id}")))?;
    match &t.columns[0] {
        Column::Text(tc) => {
            // Fast path: dict_table stores codes as 0..dict.len(), so tc.dict
            // already holds the exact dictionary in code order without
            // allocating Vec<String> or re-hashing every entry.
            if tc.codes.len() == tc.dict.len()
                && tc.codes.iter().enumerate().all(|(i, &c)| c == i as f64)
            {
                return Ok(tc.dict.clone());
            }
            let mut d = Dictionary::new();
            for s in tc.decode_all() {
                d.intern(&s);
            }
            Ok(d)
        }
        _ => Err(StoreError::Schema(format!("table {id} is not Text"))),
    }
}

fn f64s(t: &rulite_store::TableData, col: usize) -> &[f64] {
    t.columns[col].as_f64()
}

fn take_dict(
    tables: &mut std::collections::BTreeMap<u64, TableData>,
    id: u64,
) -> Result<Dictionary, StoreError> {
    let mut t = tables
        .remove(&id)
        .ok_or_else(|| StoreError::Schema(format!("missing dictionary table {id}")))?;
    if t.columns.is_empty() {
        return Err(StoreError::Schema(format!(
            "dictionary table {id} has no columns"
        )));
    }
    match t.columns.swap_remove(0) {
        Column::Text(tc) => {
            if tc.codes.len() == tc.dict.len()
                && tc.codes.iter().enumerate().all(|(i, &c)| c == i as f64)
            {
                return Ok(tc.dict);
            }
            let mut d = Dictionary::with_capacity(tc.codes.len());
            for s in tc.decode_all() {
                d.intern(&s);
            }
            Ok(d)
        }
        _ => Err(StoreError::Schema(format!("table {id} is not Text"))),
    }
}

/// Consume `store` and load the persisted [`CodeGraph`] without cloning the
/// embedding matrix or dictionaries when no other reader holds a snapshot.
pub fn load_graph_owned(store: Store) -> Result<Option<CodeGraph>, StoreError> {
    let mut tables = store.into_tables();
    let Some(mut nodes_t) = tables.remove(&T_NODES) else {
        return Ok(None);
    };
    if nodes_t.rows() == 0 {
        return Ok(None);
    }
    let edges_t = tables
        .remove(&T_EDGES)
        .ok_or_else(|| StoreError::Schema("cg_nodes present but cg_edges missing".to_string()))?;

    let kind_dict = take_dict(&mut tables, T_DICT_KIND)?;
    let name_dict = take_dict(&mut tables, T_DICT_NAME)?;
    let path_dict = take_dict(&mut tables, T_DICT_PATH)?;
    let edge_kind_dict = take_dict(&mut tables, T_DICT_EDGE_KIND)?;
    let (scope_dict, has_scope) =
        if nodes_t.columns.len() >= 10 && tables.contains_key(&T_DICT_SCOPE) {
            (take_dict(&mut tables, T_DICT_SCOPE)?, true)
        } else {
            let mut d = Dictionary::new();
            d.intern("");
            (d, false)
        };

    let kinds = f64s(&nodes_t, 0);
    let names = f64s(&nodes_t, 1);
    let paths = f64s(&nodes_t, 2);
    let lines = if nodes_t.columns.len() >= 5 {
        Some(f64s(&nodes_t, 4))
    } else {
        None
    };
    let complexity_cols = if nodes_t.columns.len() >= 9 {
        Some((
            f64s(&nodes_t, 5),
            f64s(&nodes_t, 6),
            f64s(&nodes_t, 7),
            f64s(&nodes_t, 8),
        ))
    } else {
        None
    };
    let scope_col = if has_scope {
        Some(f64s(&nodes_t, 9))
    } else {
        None
    };
    let nodes: Vec<Node> = (0..nodes_t.rows())
        .map(|i| Node {
            kind: kinds[i] as u32,
            name: names[i] as u32,
            path: paths[i] as u32,
            scope: scope_col.as_ref().map_or(0, |s| s[i] as u32),
            line: lines.as_ref().map_or(0, |l| l[i] as u32),
            cyclomatic: complexity_cols
                .as_ref()
                .map_or(0, |(c, _, _, _)| c[i] as u16),
            cognitive: complexity_cols
                .as_ref()
                .map_or(0, |(_, cog, _, _)| cog[i] as u16),
            max_loop_depth: complexity_cols
                .as_ref()
                .map_or(0, |(_, _, ld, _)| ld[i] as u8),
            loc: complexity_cols
                .as_ref()
                .map_or(0, |(_, _, _, loc)| loc[i] as u32),
        })
        .collect();

    let embeddings: VectorColumn =
        match std::mem::replace(&mut nodes_t.columns[3], Column::F64(Vec::new())) {
            Column::Vector(v) => v,
            _ => {
                return Err(StoreError::Schema(
                    "cg_nodes.embedding is not a Vector column".to_string(),
                ))
            }
        };

    let srcs = f64s(&edges_t, 0);
    let ekinds = f64s(&edges_t, 1);
    let dsts = f64s(&edges_t, 2);
    let edges: Vec<Edge> = (0..edges_t.rows())
        .map(|i| Edge {
            src: srcs[i] as u32,
            kind: ekinds[i] as u32,
            dst: dsts[i] as u32,
        })
        .collect();

    let mut out_deg = vec![0u32; nodes.len()];
    let mut in_deg = vec![0u32; nodes.len()];
    for e in &edges {
        out_deg[e.src as usize] += 1;
        in_deg[e.dst as usize] += 1;
    }
    let mut out_adj: Vec<Vec<(u32, u32)>> = out_deg
        .iter()
        .map(|&d| Vec::with_capacity(d as usize))
        .collect();
    let mut in_adj: Vec<Vec<(u32, u32)>> = in_deg
        .iter()
        .map(|&d| Vec::with_capacity(d as usize))
        .collect();
    for e in &edges {
        out_adj[e.src as usize].push((e.kind, e.dst));
        in_adj[e.dst as usize].push((e.kind, e.src));
    }

    Ok(Some(CodeGraph {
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
    }))
}

/// Load the graph saved by [`save_graph`] or [`save_graph_replace`], or
/// `Ok(None)` if the store holds no code graph. Captures ONE pinned
/// [`rulite_store::Reader`] snapshot so all 6 tables are guaranteed to come
/// from the exact same commit epoch (zero mixed-generation reads, issue #304).
pub fn load_graph(store: &Store) -> Result<Option<CodeGraph>, StoreError> {
    let r = store.reader();
    load_graph_from_reader(&r)
}

/// Load a code graph from an already-pinned [`rulite_store::Reader`] epoch
/// snapshot (issue #304).
pub fn load_graph_from_reader(r: &rulite_store::Reader) -> Result<Option<CodeGraph>, StoreError> {
    let Some(nodes_t) = r.table(T_NODES) else {
        return Ok(None);
    };
    if nodes_t.rows() == 0 {
        return Ok(None);
    }
    let edges_t = r
        .table(T_EDGES)
        .ok_or_else(|| StoreError::Schema("cg_nodes present but cg_edges missing".to_string()))?;

    let kind_dict = load_dict(r, T_DICT_KIND)?;
    let name_dict = load_dict(r, T_DICT_NAME)?;
    let path_dict = load_dict(r, T_DICT_PATH)?;
    let edge_kind_dict = load_dict(r, T_DICT_EDGE_KIND)?;
    let (scope_dict, scope_col) = if nodes_t.columns.len() >= 10 && r.table(T_DICT_SCOPE).is_some()
    {
        (load_dict(r, T_DICT_SCOPE)?, Some(f64s(&nodes_t, 9)))
    } else {
        let mut d = Dictionary::new();
        d.intern("");
        (d, None)
    };

    let kinds = f64s(&nodes_t, 0);
    let names = f64s(&nodes_t, 1);
    let paths = f64s(&nodes_t, 2);
    // Backward-compatible with v1 4-column and v2 5-column cg_nodes stores.
    let lines = if nodes_t.columns.len() >= 5 {
        Some(f64s(&nodes_t, 4))
    } else {
        None
    };
    let complexity_cols = if nodes_t.columns.len() >= 9 {
        Some((
            f64s(&nodes_t, 5),
            f64s(&nodes_t, 6),
            f64s(&nodes_t, 7),
            f64s(&nodes_t, 8),
        ))
    } else {
        None
    };
    let nodes: Vec<Node> = (0..nodes_t.rows())
        .map(|i| Node {
            kind: kinds[i] as u32,
            name: names[i] as u32,
            path: paths[i] as u32,
            scope: scope_col.as_ref().map_or(0, |s| s[i] as u32),
            line: lines.as_ref().map_or(0, |l| l[i] as u32),
            cyclomatic: complexity_cols
                .as_ref()
                .map_or(0, |(c, _, _, _)| c[i] as u16),
            cognitive: complexity_cols
                .as_ref()
                .map_or(0, |(_, cog, _, _)| cog[i] as u16),
            max_loop_depth: complexity_cols
                .as_ref()
                .map_or(0, |(_, _, ld, _)| ld[i] as u8),
            loc: complexity_cols
                .as_ref()
                .map_or(0, |(_, _, _, loc)| loc[i] as u32),
        })
        .collect();
    let embeddings: VectorColumn = match &nodes_t.columns[3] {
        Column::Vector(v) => v.clone(),
        _ => {
            return Err(StoreError::Schema(
                "cg_nodes.embedding is not a Vector column".to_string(),
            ))
        }
    };

    let srcs = f64s(&edges_t, 0);
    let ekinds = f64s(&edges_t, 1);
    let dsts = f64s(&edges_t, 2);
    let edges: Vec<Edge> = (0..edges_t.rows())
        .map(|i| Edge {
            src: srcs[i] as u32,
            kind: ekinds[i] as u32,
            dst: dsts[i] as u32,
        })
        .collect();

    let mut out_deg = vec![0u32; nodes.len()];
    let mut in_deg = vec![0u32; nodes.len()];
    for e in &edges {
        out_deg[e.src as usize] += 1;
        in_deg[e.dst as usize] += 1;
    }
    let mut out_adj: Vec<Vec<(u32, u32)>> = out_deg
        .iter()
        .map(|&d| Vec::with_capacity(d as usize))
        .collect();
    let mut in_adj: Vec<Vec<(u32, u32)>> = in_deg
        .iter()
        .map(|&d| Vec::with_capacity(d as usize))
        .collect();
    for e in &edges {
        out_adj[e.src as usize].push((e.kind, e.dst));
        in_adj[e.dst as usize].push((e.kind, e.src));
    }

    Ok(Some(CodeGraph {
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
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ingest_dir;
    use rulite_store::ColumnBatch;
    use std::fs;
    use std::path::PathBuf;

    fn tmp(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("rulite-cg-store-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A deterministic source tree with cross-file calls, types
    /// and a trait — big enough for the dictionaries to matter.
    fn gen_tree(root: &std::path::Path, files: usize) {
        for f in 0..files {
            let dir = root.join(format!("crates/m{f:02}/src"));
            fs::create_dir_all(&dir).unwrap();
            let next = (f + 1) % files;
            fs::write(
                dir.join("lib.rs"),
                format!(
                    "\npub trait Shape{f} {{\n    fn area(&self) -> i64;\n}}\n\npub struct Widget{f};\n\npub fn build{f}() -> i64 {{\n    helper{f}() + compute{next}()\n}}\n\npub fn helper{f}() -> i64 {{\n    1\n}}\n\npub fn compute{f}() -> i64 {{\n    helper{f}()\n}}\n"
                ),
            )
            .unwrap();
        }
    }

    #[test]
    fn save_load_roundtrip_structural_and_report_equality() {
        let src = tmp("src");
        gen_tree(&src, 12);
        let g = ingest_dir(&src).unwrap();
        assert!(g.node_count() > 50);

        let dir = tmp("store");
        let store = Store::open(&dir).unwrap();
        let epoch = save_graph(&store, &g).unwrap();
        assert!(epoch > 0);
        drop(store);

        // Reload through a FRESH Store::open (the persistence is
        // on disk, not in the handle).
        let store = Store::open(&dir).unwrap();
        let loaded = load_graph(&store).unwrap().expect("graph present");
        assert_eq!(loaded, g, "reloaded graph must be structurally equal");
        assert!(
            loaded.nodes.iter().any(|n| n.line > 0),
            "reloaded graph must preserve non-zero declaration line numbers"
        );
        assert!(
            loaded.nodes.iter().any(|n| n.cyclomatic > 0 && n.loc > 0),
            "reloaded graph must preserve function complexity metrics"
        );
        // Reports byte-identical after reload, both paths.
        assert_eq!(
            crate::build_report(&loaded).to_json(),
            crate::build_report(&g).to_json()
        );
        let mut h1 = crate::rul_host::RulHost::new();
        let mut h2 = crate::rul_host::RulHost::new();
        assert_eq!(
            crate::rul_host::report_json_rul(&mut h1, &loaded).unwrap(),
            crate::rul_host::report_json_rul(&mut h2, &g).unwrap()
        );
        // Second save into the same store is refused (v1 contract).
        assert!(save_graph(&store, &g).is_err());
        // Empty store loads as None.
        let empty = Store::open(&tmp("empty")).unwrap();
        assert!(load_graph(&empty).unwrap().is_none());
    }

    #[test]
    fn load_legacy_5col_store_defaults_complexity_to_zero() {
        let dir = tmp("legacy5");
        let store = Store::open(&dir).unwrap();
        store
            .create_table(
                T_NODES,
                "cg_nodes",
                vec![
                    f64_col("kind"),
                    f64_col("name"),
                    f64_col("path"),
                    ColumnDef {
                        name: "embedding".to_string(),
                        kind: ColKind::Vector(EMBED_DIM as u32),
                    },
                    f64_col("line"),
                ],
                vec![],
            )
            .unwrap();
        store
            .create_table(
                T_EDGES,
                "cg_edges",
                vec![f64_col("src"), f64_col("kind"), f64_col("dst")],
                vec![],
            )
            .unwrap();
        for (id, name) in [
            (T_DICT_KIND, "cg_dict_kind"),
            (T_DICT_NAME, "cg_dict_name"),
            (T_DICT_PATH, "cg_dict_path"),
            (T_DICT_EDGE_KIND, "cg_dict_edge_kind"),
        ] {
            store
                .create_table(id, name, vec![text_col("value")], vec![])
                .unwrap();
        }
        store
            .append_multi(vec![
                (
                    T_NODES,
                    vec![
                        ColumnBatch::F64(vec![2.0]),
                        ColumnBatch::F64(vec![0.0]),
                        ColumnBatch::F64(vec![0.0]),
                        ColumnBatch::Vector(vec![0.0; EMBED_DIM]),
                        ColumnBatch::F64(vec![12.0]),
                    ],
                ),
                (
                    T_EDGES,
                    vec![
                        ColumnBatch::F64(vec![]),
                        ColumnBatch::F64(vec![]),
                        ColumnBatch::F64(vec![]),
                    ],
                ),
                (
                    T_DICT_KIND,
                    vec![ColumnBatch::Text(vec![
                        "file".into(),
                        "module".into(),
                        "function".into(),
                        "type".into(),
                        "trait".into(),
                    ])],
                ),
                (
                    T_DICT_NAME,
                    vec![ColumnBatch::Text(vec!["legacy_fn".into()])],
                ),
                (T_DICT_PATH, vec![ColumnBatch::Text(vec!["lib.rs".into()])]),
                (
                    T_DICT_EDGE_KIND,
                    vec![ColumnBatch::Text(vec![
                        "calls".into(),
                        "imports".into(),
                        "uses".into(),
                        "inherits".into(),
                    ])],
                ),
            ])
            .unwrap();

        let loaded = load_graph(&store).unwrap().expect("legacy graph loads");
        assert_eq!(loaded.line_of(0), 12);
        assert_eq!(loaded.cyclomatic_of(0), 0);
        assert_eq!(loaded.cognitive_of(0), 0);
        assert_eq!(loaded.max_loop_depth_of(0), 0);
        assert_eq!(loaded.loc_of(0), 0);
    }

    /// Child-process writer for the kill-9 test: ingests the
    /// generated tree and saves it into per-iteration sub-stores,
    /// forever. The parent kills it at random points; every
    /// sub-store it touched must open cleanly and hold either no
    /// graph or the complete graph — never a torn one.
    #[test]
    fn crash_child_writer() {
        let Ok(base) = std::env::var("RULITE_CG_CRASH_DIR") else {
            return; // not running as the crash child
        };
        let base = PathBuf::from(base);
        let src = base.join("src");
        let g = ingest_dir(&src).unwrap();
        for i in 0..10_000u32 {
            let dir = base.join(format!("store{i}"));
            let store = Store::open(&dir).unwrap();
            save_graph(&store, &g).unwrap();
            // marker AFTER a fully published save
            fs::write(base.join(format!("done{i}")), b"").unwrap();
        }
    }

    #[test]
    fn kill9_mid_save_never_torn() {
        let base = tmp("crash");
        let src = base.join("src");
        gen_tree(&src, 40);
        let want = ingest_dir(&src).unwrap();
        let exe = std::env::current_exe().unwrap();
        let mut seed = 0x1234_5678_9abc_def0u64;
        let mut rnd = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for round in 0..8 {
            let mut child = std::process::Command::new(&exe)
                .args(["crash_child_writer", "--exact", "--nocapture"])
                .env("RULITE_CG_CRASH_DIR", &base)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap();
            std::thread::sleep(std::time::Duration::from_millis(5 + rnd() % 120));
            child.kill().unwrap();
            child.wait().unwrap();
            // Every sub-store the child touched must open, and any
            // graph in it must be the complete graph.
            for i in 0..10_000u32 {
                let dir = base.join(format!("store{i}"));
                if !dir.exists() {
                    break;
                }
                let store = Store::open(&dir).unwrap_or_else(|e| {
                    panic!("round {round} store{i}: must open after kill -9: {e}")
                });
                if let Some(g) = load_graph(&store).unwrap() {
                    assert_eq!(g, want, "round {round} store{i}: torn graph");
                }
            }
        }
    }

    #[test]
    fn empty_graph_save_loads_none_and_allows_resave() {
        let dir = tmp("empty_save_resave");
        let store = Store::open(&dir).unwrap();
        let empty = crate::ingest_rust_files(&[]);
        assert_eq!(empty.node_count(), 0);
        let e1 = save_graph(&store, &empty).unwrap();
        assert!(e1 > 0);
        assert!(load_graph(&store).unwrap().is_none());

        let populated = crate::ingest_rust_files(&[
            ("src/a.rs".into(), "pub fn alpha() {}\n".into()),
            (
                "src/b.rs".into(),
                "use crate::a::alpha;\npub fn beta() { alpha(); }\n".into(),
            ),
        ]);
        let e2 = save_graph(&store, &populated).unwrap();
        assert!(e2 > e1);
        let loaded = load_graph(&store).unwrap().expect("populated graph loads");
        assert_eq!(loaded, populated);
    }

    #[test]
    fn legacy_4col_nodes_defaults_line_and_complexity_to_zero() {
        let dir = tmp("legacy4");
        let store = Store::open(&dir).unwrap();
        store
            .create_table(
                T_NODES,
                "cg_nodes",
                vec![
                    f64_col("kind"),
                    f64_col("name"),
                    f64_col("path"),
                    ColumnDef {
                        name: "embedding".to_string(),
                        kind: ColKind::Vector(EMBED_DIM as u32),
                    },
                ],
                vec![],
            )
            .unwrap();
        store
            .create_table(
                T_EDGES,
                "cg_edges",
                vec![f64_col("src"), f64_col("kind"), f64_col("dst")],
                vec![],
            )
            .unwrap();
        for (id, name) in [
            (T_DICT_KIND, "cg_dict_kind"),
            (T_DICT_NAME, "cg_dict_name"),
            (T_DICT_PATH, "cg_dict_path"),
            (T_DICT_EDGE_KIND, "cg_dict_edge_kind"),
        ] {
            store
                .create_table(id, name, vec![text_col("value")], vec![])
                .unwrap();
        }
        store
            .append_multi(vec![
                (
                    T_NODES,
                    vec![
                        ColumnBatch::F64(vec![2.0]),
                        ColumnBatch::F64(vec![0.0]),
                        ColumnBatch::F64(vec![0.0]),
                        ColumnBatch::Vector(vec![0.0; EMBED_DIM]),
                    ],
                ),
                (
                    T_EDGES,
                    vec![
                        ColumnBatch::F64(vec![]),
                        ColumnBatch::F64(vec![]),
                        ColumnBatch::F64(vec![]),
                    ],
                ),
                (
                    T_DICT_KIND,
                    vec![ColumnBatch::Text(vec![
                        "file".into(),
                        "module".into(),
                        "function".into(),
                        "type".into(),
                        "trait".into(),
                    ])],
                ),
                (
                    T_DICT_NAME,
                    vec![ColumnBatch::Text(vec!["v1_legacy_fn".into()])],
                ),
                (
                    T_DICT_PATH,
                    vec![ColumnBatch::Text(vec!["src/v1.rs".into()])],
                ),
                (
                    T_DICT_EDGE_KIND,
                    vec![ColumnBatch::Text(vec![
                        "calls".into(),
                        "imports".into(),
                        "uses".into(),
                        "inherits".into(),
                    ])],
                ),
            ])
            .unwrap();

        let loaded = load_graph(&store).unwrap().expect("v1 legacy graph loads");
        assert_eq!(loaded.name_of(0), "v1_legacy_fn");
        assert_eq!(loaded.path_of(0), "src/v1.rs");
        assert_eq!(loaded.line_of(0), 0);
        assert_eq!(loaded.cyclomatic_of(0), 0);
        assert_eq!(loaded.cognitive_of(0), 0);
        assert_eq!(loaded.max_loop_depth_of(0), 0);
        assert_eq!(loaded.loc_of(0), 0);
    }

    #[test]
    fn load_graph_rejects_missing_edges_and_corrupt_dict_or_embedding_schema() {
        let s1 = Store::open(&tmp("schema_missing_edges")).unwrap();
        s1.create_table(
            T_NODES,
            "cg_nodes",
            vec![
                f64_col("kind"),
                f64_col("name"),
                f64_col("path"),
                ColumnDef {
                    name: "embedding".to_string(),
                    kind: ColKind::Vector(EMBED_DIM as u32),
                },
            ],
            vec![],
        )
        .unwrap();
        s1.append_multi(vec![(
            T_NODES,
            vec![
                ColumnBatch::F64(vec![0.0]),
                ColumnBatch::F64(vec![0.0]),
                ColumnBatch::F64(vec![0.0]),
                ColumnBatch::Vector(vec![0.0; EMBED_DIM]),
            ],
        )])
        .unwrap();
        assert!(matches!(load_graph(&s1), Err(StoreError::Schema(_))));

        let s2 = Store::open(&tmp("schema_missing_dict")).unwrap();
        s2.create_table(
            T_NODES,
            "cg_nodes",
            vec![
                f64_col("kind"),
                f64_col("name"),
                f64_col("path"),
                ColumnDef {
                    name: "embedding".to_string(),
                    kind: ColKind::Vector(EMBED_DIM as u32),
                },
            ],
            vec![],
        )
        .unwrap();
        s2.create_table(
            T_EDGES,
            "cg_edges",
            vec![f64_col("src"), f64_col("kind"), f64_col("dst")],
            vec![],
        )
        .unwrap();
        s2.append_multi(vec![(
            T_NODES,
            vec![
                ColumnBatch::F64(vec![0.0]),
                ColumnBatch::F64(vec![0.0]),
                ColumnBatch::F64(vec![0.0]),
                ColumnBatch::Vector(vec![0.0; EMBED_DIM]),
            ],
        )])
        .unwrap();
        assert!(matches!(load_graph(&s2), Err(StoreError::Schema(_))));

        let s3 = Store::open(&tmp("schema_bad_dict_type")).unwrap();
        s3.create_table(
            T_NODES,
            "cg_nodes",
            vec![
                f64_col("kind"),
                f64_col("name"),
                f64_col("path"),
                ColumnDef {
                    name: "embedding".to_string(),
                    kind: ColKind::Vector(EMBED_DIM as u32),
                },
            ],
            vec![],
        )
        .unwrap();
        s3.create_table(
            T_EDGES,
            "cg_edges",
            vec![f64_col("src"), f64_col("kind"), f64_col("dst")],
            vec![],
        )
        .unwrap();
        s3.create_table(T_DICT_KIND, "cg_dict_kind", vec![f64_col("value")], vec![])
            .unwrap();
        s3.append_multi(vec![(
            T_NODES,
            vec![
                ColumnBatch::F64(vec![0.0]),
                ColumnBatch::F64(vec![0.0]),
                ColumnBatch::F64(vec![0.0]),
                ColumnBatch::Vector(vec![0.0; EMBED_DIM]),
            ],
        )])
        .unwrap();
        assert!(matches!(load_graph(&s3), Err(StoreError::Schema(_))));

        let s4 = Store::open(&tmp("schema_bad_embed_type")).unwrap();
        s4.create_table(
            T_NODES,
            "cg_nodes",
            vec![
                f64_col("kind"),
                f64_col("name"),
                f64_col("path"),
                f64_col("embedding"),
            ],
            vec![],
        )
        .unwrap();
        s4.create_table(
            T_EDGES,
            "cg_edges",
            vec![f64_col("src"), f64_col("kind"), f64_col("dst")],
            vec![],
        )
        .unwrap();
        for (id, name) in [
            (T_DICT_KIND, "cg_dict_kind"),
            (T_DICT_NAME, "cg_dict_name"),
            (T_DICT_PATH, "cg_dict_path"),
            (T_DICT_EDGE_KIND, "cg_dict_edge_kind"),
        ] {
            s4.create_table(id, name, vec![text_col("value")], vec![])
                .unwrap();
        }
        s4.append_multi(vec![(
            T_NODES,
            vec![
                ColumnBatch::F64(vec![0.0]),
                ColumnBatch::F64(vec![0.0]),
                ColumnBatch::F64(vec![0.0]),
                ColumnBatch::F64(vec![0.0]),
            ],
        )])
        .unwrap();
        assert!(matches!(load_graph(&s4), Err(StoreError::Schema(_))));
    }

    #[test]
    fn roundtrip_preserves_unicode_expand_nearest_and_degrees() {
        let g = crate::ingest_rust_files(&[
            (
                "src/mô_đun/auth.rs".into(),
                "pub fn verify_token(x: u32) -> u32 {\n    if x > 0 { x } else { 0 }\n}\n".into(),
            ),
            (
                "src/mô_đun/api.rs".into(),
                "use crate::verify_token;\npub fn endpoint(x: u32) -> u32 {\n    for _ in 0..2 { let _ = verify_token(x); }\n    verify_token(x)\n}\n".into(),
            ),
        ]);
        let dir = tmp("unicode_roundtrip");
        let store = Store::open(&dir).unwrap();
        save_graph(&store, &g).unwrap();
        let reloaded = load_graph(&store).unwrap().expect("reloaded graph");
        assert_eq!(reloaded, g);

        for id in 0..g.node_count() as u32 {
            assert_eq!(reloaded.fan_in(id), g.fan_in(id));
            assert_eq!(reloaded.fan_out(id), g.fan_out(id));
            assert_eq!(reloaded.complexity_of(id), g.complexity_of(id));
            assert_eq!(reloaded.path_of(id), g.path_of(id));
            assert_eq!(reloaded.name_of(id), g.name_of(id));
        }

        let q = crate::CodeGraph::embed_text("verify token endpoint");
        assert_eq!(
            reloaded.nearest(&q, 5, None).unwrap(),
            g.nearest(&q, 5, None).unwrap()
        );
        let seeds: Vec<u32> = (0..g.node_count() as u32)
            .filter(|&id| g.name_of(id) == "endpoint")
            .collect();
        assert!(!seeds.is_empty());
        assert_eq!(reloaded.expand(&seeds, 2, None), g.expand(&seeds, 2, None));
        assert!(reloaded
            .path_dict
            .values()
            .iter()
            .any(|p| p.contains("mô_đun")));
    }

    fn dir_bytes(path: &std::path::Path) -> u64 {
        let mut total = 0u64;
        if let Ok(rd) = std::fs::read_dir(path) {
            for entry in rd.flatten() {
                if let Ok(m) = entry.metadata() {
                    if m.is_file() {
                        total += m.len();
                    }
                }
            }
        }
        total
    }

    #[test]
    fn compressed_store_v3_shrinks_disk_and_preserves_bit_exact_graph() {
        let src_dir = tmp("v3_src");
        gen_tree(&src_dir, 25);
        let g = ingest_dir(&src_dir).unwrap();

        let raw_dir = tmp("v3_raw");
        let raw_store = Store::open(&raw_dir).unwrap();
        save_graph(&raw_store, &g).unwrap();
        let raw_bytes = dir_bytes(&raw_dir);

        let comp_dir = tmp("v3_comp");
        let comp_store = Store::open_compressed(&comp_dir).unwrap();
        save_graph(&comp_store, &g).unwrap();
        let comp_bytes = dir_bytes(&comp_dir);

        assert!(
            comp_bytes * 2 < raw_bytes,
            "expected >=2x disk reduction: compressed={comp_bytes} B, raw={raw_bytes} B"
        );

        // Fresh Store::open transparently reads compressed .cvec + .ccol files.
        let reopened = Store::open(&comp_dir).unwrap();
        let reloaded = load_graph(&reopened).unwrap().expect("reloaded graph");
        assert_eq!(
            reloaded, g,
            "compressed store v3 must be bit-exact lossless"
        );
    }

    #[test]
    fn atomic_multi_generation_swap_isolates_pinned_readers() {
        let g1 = crate::ingest_rust_files(&[
            ("src/a.rs".into(), "pub fn alpha() -> i32 { 1 }\n".into()),
            (
                "src/b.rs".into(),
                "use crate::a::alpha;\npub fn beta() -> i32 { alpha() }\n".into(),
            ),
        ]);
        let g2 = crate::ingest_rust_files(&[
            ("src/x.rs".into(), "pub fn gamma() -> i32 { 2 }\n".into()),
            ("src/y.rs".into(), "pub fn delta() -> i32 { 3 }\n".into()),
            (
                "src/z.rs".into(),
                "use crate::x::gamma;\nuse crate::y::delta;\npub fn omega() -> i32 { gamma() + delta() }\n"
                    .into(),
            ),
        ]);

        let dir = tmp("atomic_swap");
        let store = Store::open_compressed(&dir).unwrap();
        let e1 = save_graph_replace(&store, &g1).unwrap();
        // Pin a reader to generation 1 BEFORE publishing generation 2.
        let pinned_r1 = store.reader();
        assert_eq!(pinned_r1.epoch(), e1);

        let e2 = save_graph_replace(&store, &g2).unwrap();
        assert!(e2 > e1);

        // Pinned generation-1 reader MUST still observe g1 completely (no mixed gen).
        let loaded_g1 = load_graph_from_reader(&pinned_r1).unwrap().unwrap();
        assert_eq!(loaded_g1, g1);

        // Current reader and freshly reopened store MUST observe g2 completely.
        let loaded_g2 = load_graph(&store).unwrap().unwrap();
        assert_eq!(loaded_g2, g2);
        let reopened = Store::open(&dir).unwrap();
        assert_eq!(load_graph(&reopened).unwrap().unwrap(), g2);
    }

    #[test]
    fn load_graph_owned_matches_load_graph_structurally() {
        let src_dir = tmp("owned_src");
        gen_tree(&src_dir, 20);
        let g = ingest_dir(&src_dir).unwrap();
        let store_dir = tmp("owned_store");
        let st = Store::open_compressed(&store_dir).unwrap();
        save_graph(&st, &g).unwrap();
        drop(st);

        let st_ref = Store::open_compressed(&store_dir).unwrap();
        let g_ref = load_graph(&st_ref).unwrap().unwrap();
        drop(st_ref);

        let st_owned = Store::open_compressed(&store_dir).unwrap();
        let g_owned = load_graph_owned(st_owned).unwrap().unwrap();

        assert_eq!(g_owned, g);
        assert_eq!(g_owned, g_ref);
        assert_eq!(
            crate::build_report(&g_owned).to_json(),
            crate::build_report(&g).to_json()
        );
        let _ = fs::remove_dir_all(&src_dir);
        let _ = fs::remove_dir_all(&store_dir);
    }
}
