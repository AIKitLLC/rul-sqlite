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

use rulite_columns::{Dictionary, VectorColumn};
use rulite_store::{ColKind, Column, ColumnBatch, ColumnDef, Store, StoreError};

use crate::{CodeGraph, Edge, Node, EMBED_DIM};

pub const T_NODES: u64 = 1;
pub const T_EDGES: u64 = 2;
pub const T_DICT_KIND: u64 = 3;
pub const T_DICT_NAME: u64 = 4;
pub const T_DICT_PATH: u64 = 5;
pub const T_DICT_EDGE_KIND: u64 = 6;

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

fn dict_batch(d: &Dictionary) -> ColumnBatch {
    ColumnBatch::Text(d.values().to_vec())
}

fn codes(nodes: &[Node], pick: impl Fn(&Node) -> u32) -> Vec<f64> {
    nodes.iter().map(|n| pick(n) as f64).collect()
}

/// Save `g` into `store` in ONE atomic commit (all six tables land
/// in the same epoch or none do). Returns the commit epoch.
pub fn save_graph(store: &Store, g: &CodeGraph) -> Result<u64, StoreError> {
    let ids = store.table_ids();
    if !ids.contains(&T_NODES) {
        store.create_table(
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
                f64_col("cyclomatic"),
                f64_col("cognitive"),
                f64_col("max_loop_depth"),
                f64_col("loc"),
            ],
            vec![],
        )?;
        store.create_table(
            T_EDGES,
            "cg_edges",
            vec![f64_col("src"), f64_col("kind"), f64_col("dst")],
            vec![],
        )?;
        for (id, name) in [
            (T_DICT_KIND, "cg_dict_kind"),
            (T_DICT_NAME, "cg_dict_name"),
            (T_DICT_PATH, "cg_dict_path"),
            (T_DICT_EDGE_KIND, "cg_dict_edge_kind"),
        ] {
            store.create_table(id, name, vec![text_col("value")], vec![])?;
        }
    } else if store.reader().rows(T_NODES).unwrap_or(0) > 0 {
        return Err(StoreError::Schema(
            "store already holds a code graph (v1: one graph per store)".to_string(),
        ));
    }

    let flat: Vec<f32> = g.embeddings.as_slice().to_vec();
    store.append_multi(vec![
        (
            T_NODES,
            vec![
                ColumnBatch::F64(codes(&g.nodes, |n| n.kind)),
                ColumnBatch::F64(codes(&g.nodes, |n| n.name)),
                ColumnBatch::F64(codes(&g.nodes, |n| n.path)),
                ColumnBatch::Vector(flat),
                ColumnBatch::F64(codes(&g.nodes, |n| n.line)),
                ColumnBatch::F64(codes(&g.nodes, |n| u32::from(n.cyclomatic))),
                ColumnBatch::F64(codes(&g.nodes, |n| u32::from(n.cognitive))),
                ColumnBatch::F64(codes(&g.nodes, |n| u32::from(n.max_loop_depth))),
                ColumnBatch::F64(codes(&g.nodes, |n| n.loc)),
            ],
        ),
        (
            T_EDGES,
            vec![
                ColumnBatch::F64(g.edges.iter().map(|e| e.src as f64).collect()),
                ColumnBatch::F64(g.edges.iter().map(|e| e.kind as f64).collect()),
                ColumnBatch::F64(g.edges.iter().map(|e| e.dst as f64).collect()),
            ],
        ),
        (T_DICT_KIND, vec![dict_batch(&g.kind_dict)]),
        (T_DICT_NAME, vec![dict_batch(&g.name_dict)]),
        (T_DICT_PATH, vec![dict_batch(&g.path_dict)]),
        (T_DICT_EDGE_KIND, vec![dict_batch(&g.edge_kind_dict)]),
    ])
}

fn load_dict(store: &Store, id: u64) -> Result<Dictionary, StoreError> {
    let r = store.reader();
    let t = r
        .table(id)
        .ok_or_else(|| StoreError::Schema(format!("missing dictionary table {id}")))?;
    let mut d = Dictionary::new();
    match &t.columns[0] {
        Column::Text(tc) => {
            for s in tc.decode_all() {
                d.intern(&s);
            }
        }
        _ => return Err(StoreError::Schema(format!("table {id} is not Text"))),
    }
    Ok(d)
}

fn f64s(t: &rulite_store::TableData, col: usize) -> Vec<f64> {
    t.columns[col].as_f64().to_vec()
}

/// Load the graph saved by [`save_graph`], or `Ok(None)` if the
/// store holds no code graph. The reconstruction rebuilds the
/// materialised adjacency exactly as ingest does (edges are stored
/// in the graph's canonical sorted order).
pub fn load_graph(store: &Store) -> Result<Option<CodeGraph>, StoreError> {
    let r = store.reader();
    let Some(nodes_t) = r.table(T_NODES) else {
        return Ok(None);
    };
    if nodes_t.rows() == 0 {
        return Ok(None);
    }
    let edges_t = r
        .table(T_EDGES)
        .ok_or_else(|| StoreError::Schema("cg_nodes present but cg_edges missing".to_string()))?;

    let kind_dict = load_dict(store, T_DICT_KIND)?;
    let name_dict = load_dict(store, T_DICT_NAME)?;
    let path_dict = load_dict(store, T_DICT_PATH)?;
    let edge_kind_dict = load_dict(store, T_DICT_EDGE_KIND)?;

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

    let mut out_adj: Vec<Vec<(u32, u32)>> = vec![Vec::new(); nodes.len()];
    let mut in_adj: Vec<Vec<(u32, u32)>> = vec![Vec::new(); nodes.len()];
    for e in &edges {
        out_adj[e.src as usize].push((e.kind, e.dst));
        in_adj[e.dst as usize].push((e.kind, e.src));
    }

    Ok(Some(CodeGraph {
        kind_dict,
        name_dict,
        path_dict,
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
}
