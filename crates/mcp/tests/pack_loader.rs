//! Issue #141 — external snapshot loader: integration gates.
//!
//! - A fixture pack shaped exactly like the dev-reference
//!   pack (mime-db + Public Suffix List tables, real canonical
//!   rows) loads, verifies, and serves through the
//!   search → execute meta-tools.
//! - PARITY GATE: `rulite.execute` on `<name>.lookup` returns
//!   rows identical to reading the same store directly through
//!   rulite-store — field by field.
//! - Refusals: sha256 mismatch, row-count mismatch, missing
//!   store, duplicate snapshot names all refuse the load.
//! - Demo mode is untouched when no pack is configured.
//! - ACCEPTANCE (env-gated): with `RULITE_MCP_DEVREF_DIR`
//!   pointing at the dev-reference pack checkout, the FULL
//!   canonical mime-db (2,601 rows) and Public Suffix List
//!   (10,590 rows) TSVs are built into a rulite-store fixture
//!   (the pack's own release-step conversion), registered via
//!   a pack manifest, and search→execute lookups are checked
//!   against the canonical TSVs themselves. This is the #141
//!   acceptance signal; it skips silently without the env var
//!   so CI stays self-contained.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use rulite_mcp::json::{self, Value};
use rulite_mcp::packs;
use rulite_mcp::sha256::sha256_hex;
use rulite_mcp::McpServer;
use rulite_store::{ColKind, Column, ColumnBatch, ColumnDef, Store};

// ---------------------------------------------------------------------
// Fixture plumbing.
// ---------------------------------------------------------------------

static COUNTER: AtomicUsize = AtomicUsize::new(0);

fn tempdir(tag: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let d = std::env::temp_dir().join(format!("rulite-mcp-pack-{tag}-{}-{n}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn text_col(name: &str) -> ColumnDef {
    ColumnDef {
        name: name.to_string(),
        kind: ColKind::Text,
    }
}

fn f64_col(name: &str) -> ColumnDef {
    ColumnDef {
        name: name.to_string(),
        kind: ColKind::F64,
    }
}

/// One table of a fixture store: defs + text/f64 column data
/// in row order (all columns the same length).
struct FixtureTable {
    name: String,
    defs: Vec<ColumnDef>,
    batches: Vec<ColumnBatch>,
    rows: usize,
}

/// Build a compressed rulite-store at `dir` from fixture
/// tables, then write a pack.json next to it and return the
/// manifest path. `catalog_json` is written as catalog.json
/// and referenced when given.
fn build_pack(
    root: &Path,
    name: &str,
    version: &str,
    tables: Vec<FixtureTable>,
    catalog_json: Option<&str>,
) -> PathBuf {
    let store_dir = root.join("store");
    {
        let store = Store::open_compressed(&store_dir).unwrap();
        for (i, t) in tables.iter().enumerate() {
            store
                .create_table((i + 1) as u64, &t.name, t.defs.clone(), vec![])
                .unwrap();
            if t.rows > 0 {
                store.append((i + 1) as u64, t.batches.clone()).unwrap();
            }
        }
    } // store dropped: MANIFEST is final on disk
    let manifest_bytes = std::fs::read(store_dir.join("MANIFEST")).unwrap();
    let sha = sha256_hex(&manifest_bytes);
    let tables_json: Vec<String> = tables
        .iter()
        .map(|t| format!("{:?}: {}", t.name, t.rows))
        .collect();
    let catalog_field = if let Some(catalog) = catalog_json {
        std::fs::write(root.join("catalog.json"), catalog).unwrap();
        ",\n  \"catalog\": \"catalog.json\""
    } else {
        ""
    };
    let pack_json = format!(
        "{{\n  \"name\": {name:?},\n  \"version\": {version:?},\n  \"source\": \"fixture (test)\",\n  \"license\": \"MIT (mime-db fixture rows); MPL-2.0 (PSL fixture rows)\",\n  \"store\": \"store\",\n  \"manifest_sha256\": {sha:?},\n  \"tables\": {{ {} }}{catalog_field}\n}}",
        tables_json.join(", ")
    );
    let path = root.join("pack.json");
    std::fs::write(&path, pack_json).unwrap();
    path
}

fn text_batch(values: &[&str]) -> ColumnBatch {
    ColumnBatch::Text(values.iter().map(|s| s.to_string()).collect())
}

/// The dev-reference-shaped fixture: real canonical rows from
/// mime-db 1.54.0 and the Public Suffix List.
fn devref_fixture_tables() -> Vec<FixtureTable> {
    vec![
        FixtureTable {
            name: "mime_types".to_string(),
            defs: vec![
                text_col("mime_type"),
                text_col("source"),
                text_col("charset"),
                text_col("compressible"),
                text_col("extensions"),
            ],
            batches: vec![
                text_batch(&[
                    "application/json",
                    "image/png",
                    "text/html",
                    "application/pdf",
                ]),
                text_batch(&["iana", "iana", "iana", "iana"]),
                text_batch(&["UTF-8", "", "", ""]),
                text_batch(&["true", "false", "true", ""]),
                text_batch(&["json,map", "png", "html,htm,shtml", "pdf"]),
            ],
            rows: 4,
        },
        FixtureTable {
            name: "public_suffixes".to_string(),
            defs: vec![text_col("suffix"), text_col("section"), text_col("kind")],
            batches: vec![
                text_batch(&["com", "*.ck", "!www.ck", "github.io"]),
                text_batch(&["ICANN", "ICANN", "ICANN", "PRIVATE"]),
                text_batch(&["plain", "wildcard", "exception", "plain"]),
            ],
            rows: 4,
        },
    ]
}

const DEVREF_CATALOG: &str = r#"{
  "dataset": {
    "name": "dev-reference",
    "channel": "dev-reference",
    "description": "Fixture catalog for the loader tests."
  },
  "tables": [
    {
      "name": "mime_types",
      "channel": "dev-reference",
      "kind": "table",
      "description": "Every MIME type in mime-db with its source registry, charset, compressibility and extensions.",
      "why": "Offline replacement for mime-db lookups.",
      "what": {"source": "mime-db db.json", "rows": 4},
      "how": "Exact-match on mime_type or extensions.",
      "caveats": "Fixture subset."
    },
    {
      "name": "public_suffixes",
      "channel": "dev-reference",
      "kind": "table",
      "description": "Every entry of the Public Suffix List.",
      "why": "Offline public-suffix checks.",
      "what": {"source": "public_suffix_list.dat", "rows": 4},
      "how": "Exact-match on suffix.",
      "caveats": "Fixture subset."
    }
  ],
  "operations": [
    {
      "name": "lookup_mime_type",
      "channel": "dev-reference.mime-db",
      "kind": "operation",
      "description": "Return source/charset/compressible/extensions for one exact MIME type.",
      "input_schema": {
        "type": "object",
        "required": ["mime_type"],
        "properties": {"mime_type": {"type": "string"}}
      }
    }
  ]
}"#;

fn devref_server() -> (PathBuf, McpServer) {
    let root = tempdir("devref");
    let path = build_pack(
        &root,
        "dev-reference",
        "fixture-1",
        devref_fixture_tables(),
        Some(DEVREF_CATALOG),
    );
    let packs = packs::load_packs(&[path]).unwrap();
    (root, McpServer::new_with_packs(0, packs))
}

/// One JSON-RPC round trip through the real stdio handler.
fn call(server: &McpServer, line: &str) -> Value {
    let resp = server.handle(line).expect("response expected");
    json::parse(&resp).expect("response is JSON")
}

fn tool_call(server: &McpServer, id: u32, tool: &str, args: Value) -> Value {
    let req = json::obj(vec![
        ("jsonrpc", Value::Str("2.0".into())),
        ("id", json::num(id as f64)),
        ("method", Value::Str("tools/call".into())),
        (
            "params",
            json::obj(vec![
                ("name", Value::Str(tool.to_string())),
                ("arguments", args),
            ]),
        ),
    ]);
    call(server, &json::stringify(&req))
}

fn structured(resp: &Value) -> Value {
    resp.get("result")
        .and_then(|r| r.get("structuredContent"))
        .cloned()
        .expect("structuredContent")
}

// ---------------------------------------------------------------------
// Happy path + parity gate.
// ---------------------------------------------------------------------

#[test]
fn pack_loads_and_serves_search_execute() {
    let (_root, server) = devref_server();

    // tools/list still exposes exactly the two meta-tools.
    let list = call(&server, r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#);
    let tools = list
        .get("result")
        .unwrap()
        .get("tools")
        .unwrap()
        .as_arr()
        .unwrap();
    assert_eq!(tools.len(), 2);

    // search finds the pack's operations: the generated lookup
    // and the catalog-declared op (as a served_by entry).
    let s = tool_call(
        &server,
        2,
        "rulite.search",
        json::obj(vec![("query", Value::Str("mime".into()))]),
    );
    let sc = structured(&s);
    let names: Vec<String> = sc
        .get("results")
        .unwrap()
        .as_arr()
        .unwrap()
        .iter()
        .filter_map(|r| r.get("name").and_then(Value::as_str).map(str::to_string))
        .collect();
    assert!(
        names.iter().any(|n| n == "dev-reference.lookup"),
        "search must surface the pack lookup: {names:?}"
    );
    let doc = sc
        .get("results")
        .unwrap()
        .as_arr()
        .unwrap()
        .iter()
        .find(|r| r.get("name").and_then(Value::as_str) == Some("lookup_mime_type"))
        .expect("catalog-declared op is discoverable")
        .clone();
    assert_eq!(
        doc.get("served_by").and_then(Value::as_str),
        Some("dev-reference.lookup")
    );
    assert_eq!(
        doc.get("snapshot").and_then(Value::as_str),
        Some("dev-reference")
    );

    // describe via execute: catalog metadata level + WHY.
    let d = tool_call(
        &server,
        3,
        "rulite.execute",
        json::obj(vec![
            ("op", Value::Str("dev-reference.describe".into())),
            ("arguments", json::obj(vec![])),
        ]),
    );
    let sc = structured(&d);
    assert_eq!(sc.get("version").and_then(Value::as_str), Some("fixture-1"));
    assert_eq!(
        sc.get("metadata_level").and_then(Value::as_str),
        Some("catalog")
    );
    let tables = sc.get("tables").unwrap().as_arr().unwrap();
    let mime = tables
        .iter()
        .find(|t| t.get("name").and_then(Value::as_str) == Some("mime_types"))
        .unwrap();
    assert_eq!(
        mime.get("why").and_then(Value::as_str),
        Some("Offline replacement for mime-db lookups.")
    );

    // the acceptance lookup: application/json -> json,map.
    let r = tool_call(
        &server,
        4,
        "rulite.execute",
        json::obj(vec![
            ("op", Value::Str("dev-reference.lookup".into())),
            (
                "arguments",
                json::obj(vec![
                    ("table", Value::Str("mime_types".into())),
                    ("column", Value::Str("mime_type".into())),
                    ("value", Value::Str("application/json".into())),
                    ("version", Value::Str("fixture-1".into())),
                ]),
            ),
        ]),
    );
    let sc = structured(&r);
    assert_eq!(sc.get("count").and_then(Value::as_f64), Some(1.0));
    assert_eq!(sc.get("version").and_then(Value::as_str), Some("fixture-1"));
    let row = &sc.get("rows").unwrap().as_arr().unwrap()[0];
    assert_eq!(
        row.get("extensions").and_then(Value::as_str),
        Some("json,map")
    );
    assert_eq!(row.get("charset").and_then(Value::as_str), Some("UTF-8"));

    // PSL wildcard + exception rows resolve exactly.
    for (suffix, kind) in [("*.ck", "wildcard"), ("!www.ck", "exception")] {
        let r = tool_call(
            &server,
            5,
            "rulite.execute",
            json::obj(vec![
                ("op", Value::Str("dev-reference.lookup".into())),
                (
                    "arguments",
                    json::obj(vec![
                        ("table", Value::Str("public_suffixes".into())),
                        ("column", Value::Str("suffix".into())),
                        ("value", Value::Str(suffix.into())),
                    ]),
                ),
            ]),
        );
        let sc = structured(&r);
        assert_eq!(
            sc.get("count").and_then(Value::as_f64),
            Some(1.0),
            "{suffix}"
        );
        assert_eq!(
            sc.get("rows").unwrap().as_arr().unwrap()[0]
                .get("kind")
                .and_then(Value::as_str),
            Some(kind)
        );
    }

    // executing a catalog-declared op directly: clean guidance
    // error naming the serving op, not a fabricated result.
    let r = tool_call(
        &server,
        6,
        "rulite.execute",
        json::obj(vec![
            ("op", Value::Str("lookup_mime_type".into())),
            (
                "arguments",
                json::obj(vec![("mime_type", Value::Str("application/json".into()))]),
            ),
        ]),
    );
    assert_eq!(
        r.get("result").unwrap().get("isError"),
        Some(&Value::Bool(true))
    );
    let text = r
        .get("result")
        .unwrap()
        .get("content")
        .unwrap()
        .as_arr()
        .unwrap()[0]
        .get("text")
        .and_then(Value::as_str)
        .unwrap()
        .to_string();
    assert!(text.contains("dev-reference.lookup"), "{text}");
}

#[test]
fn parity_gate_mcp_lookup_equals_direct_store_read() {
    let root = tempdir("parity");
    let path = build_pack(
        &root,
        "dev-reference",
        "fixture-1",
        devref_fixture_tables(),
        None,
    );
    let packs = packs::load_packs(&[path]).unwrap();
    let server = McpServer::new_with_packs(0, packs);

    // Direct read: open the same store through rulite-store
    // and scan the pinned table ourselves.
    let store = Store::open(&root.join("store")).unwrap();
    let reader = store.reader();
    let mut direct: BTreeMap<String, BTreeMap<String, Vec<BTreeMap<String, String>>>> =
        BTreeMap::new();
    for id in store.table_ids() {
        let t = reader.table(id).unwrap();
        let mut by_first_col: BTreeMap<String, Vec<BTreeMap<String, String>>> = BTreeMap::new();
        for ri in 0..t.rows() {
            let mut row = BTreeMap::new();
            for (def, col) in t.defs.iter().zip(t.columns.iter()) {
                let v = match col {
                    Column::Text(tc) => tc.value_at(ri).to_string(),
                    Column::F64(vals) => format!("{}", vals[ri]),
                    Column::Vector(_) => continue,
                };
                row.insert(def.name.clone(), v);
            }
            let key = row[t.defs[0].name.as_str()].clone();
            by_first_col.entry(key).or_default().push(row);
        }
        direct.insert(t.name.clone(), by_first_col);
    }

    // Every distinct first-column value of every table, via
    // MCP, must equal the direct scan — field by field.
    for (tname, probes) in &direct {
        let first_col = if tname == "mime_types" {
            "mime_type"
        } else {
            "suffix"
        };
        for (probe, want_rows) in probes {
            let r = tool_call(
                &server,
                9,
                "rulite.execute",
                json::obj(vec![
                    ("op", Value::Str("dev-reference.lookup".into())),
                    (
                        "arguments",
                        json::obj(vec![
                            ("table", Value::Str(tname.clone())),
                            ("column", Value::Str(first_col.into())),
                            ("value", Value::Str(probe.clone())),
                        ]),
                    ),
                ]),
            );
            let sc = structured(&r);
            assert_eq!(
                sc.get("count").and_then(Value::as_f64),
                Some(want_rows.len() as f64),
                "{tname} {probe}"
            );
            let got_rows = sc.get("rows").unwrap().as_arr().unwrap();
            for (got, want) in got_rows.iter().zip(want_rows.iter()) {
                for (col, want_v) in want {
                    assert_eq!(
                        got.get(col).and_then(Value::as_str),
                        Some(want_v.as_str()),
                        "{tname} {probe} column {col}"
                    );
                }
            }
        }
    }

    // A miss is an exact zero, not an error.
    let r = tool_call(
        &server,
        10,
        "rulite.execute",
        json::obj(vec![
            ("op", Value::Str("dev-reference.lookup".into())),
            (
                "arguments",
                json::obj(vec![
                    ("table", Value::Str("mime_types".into())),
                    ("column", Value::Str("mime_type".into())),
                    ("value", Value::Str("application/nope".into())),
                ]),
            ),
        ]),
    );
    let sc = structured(&r);
    assert_eq!(sc.get("count").and_then(Value::as_f64), Some(0.0));
}

// ---------------------------------------------------------------------
// Refusals + namespacing + demo compatibility.
// ---------------------------------------------------------------------

#[test]
fn refusals_are_loud() {
    // sha256 mismatch: flip the pinned digest.
    let root = tempdir("badsha");
    let path = build_pack(&root, "p", "1", devref_fixture_tables(), None);
    let raw = std::fs::read_to_string(&path).unwrap();
    let sha = sha256_hex(&std::fs::read(root.join("store/MANIFEST")).unwrap());
    let bad = format!(
        "{}{}",
        if sha.starts_with('a') { "b" } else { "a" },
        &sha[1..]
    );
    std::fs::write(&path, raw.replace(&sha, &bad)).unwrap();
    let err = packs::load_pack(&path).err().expect("load must refuse");
    assert!(err.contains("REFUSED"), "{err}");

    // row-count mismatch.
    let root = tempdir("badrows");
    let path = build_pack(&root, "p", "1", devref_fixture_tables(), None);
    let raw = std::fs::read_to_string(&path).unwrap();
    std::fs::write(
        &path,
        raw.replace("\"mime_types\": 4", "\"mime_types\": 999"),
    )
    .unwrap();
    let err = packs::load_pack(&path).err().expect("load must refuse");
    assert!(err.contains("row count mismatch"), "{err}");

    // missing store: the path must NOT be silently created.
    let root = tempdir("missing");
    let path = root.join("pack.json");
    std::fs::write(
        &path,
        r#"{"name":"p","version":"1","source":"x","license":"MIT","store":"nope","manifest_sha256":"0000000000000000000000000000000000000000000000000000000000000000","tables":{}}"#,
    )
    .unwrap();
    let err = packs::load_pack(&path).err().expect("load must refuse");
    assert!(err.contains("no rulite-store MANIFEST"), "{err}");
    assert!(
        !root.join("nope").exists(),
        "loader must not create the store dir"
    );

    // duplicate snapshot names in one server.
    let root = tempdir("dup");
    let p1 = build_pack(&root.join("a"), "same", "1", devref_fixture_tables(), None);
    let p2 = build_pack(&root.join("b"), "same", "1", devref_fixture_tables(), None);
    let err = packs::load_packs(&[p1, p2])
        .err()
        .expect("load must refuse");
    assert!(err.contains("duplicate snapshot name"), "{err}");
}

#[test]
fn multiple_packs_are_namespaced_and_demo_is_untouched() {
    // Second pack: an f64+text table (NHTSA-flavoured).
    let root_a = tempdir("multi-a");
    let pa = build_pack(
        &root_a,
        "dev-reference",
        "fixture-1",
        devref_fixture_tables(),
        Some(DEVREF_CATALOG),
    );
    let root_b = tempdir("multi-b");
    let pb = build_pack(
        &root_b,
        "nhtsa-mini",
        "2026_11",
        vec![FixtureTable {
            name: "makes".to_string(),
            defs: vec![f64_col("make_id"), text_col("name")],
            batches: vec![
                ColumnBatch::F64(vec![474.0, 515.0]),
                text_batch(&["Honda", "Tesla"]),
            ],
            rows: 2,
        }],
        None,
    );
    let packs = packs::load_packs(&[pa, pb]).unwrap();
    let server = McpServer::new_with_packs(0, packs);

    // f64 column lookup: value parses as a number, exact match.
    let r = tool_call(
        &server,
        1,
        "rulite.execute",
        json::obj(vec![
            ("op", Value::Str("nhtsa-mini.lookup".into())),
            (
                "arguments",
                json::obj(vec![
                    ("table", Value::Str("makes".into())),
                    ("column", Value::Str("make_id".into())),
                    ("value", Value::Str("474".into())),
                ]),
            ),
        ]),
    );
    let sc = structured(&r);
    assert_eq!(sc.get("count").and_then(Value::as_f64), Some(1.0));
    assert_eq!(
        sc.get("rows").unwrap().as_arr().unwrap()[0]
            .get("name")
            .and_then(Value::as_str),
        Some("Honda")
    );
    // schema-derived metadata level (no catalog for this pack).
    let d = tool_call(
        &server,
        2,
        "rulite.execute",
        json::obj(vec![
            ("op", Value::Str("nhtsa-mini.describe".into())),
            ("arguments", json::obj(vec![])),
        ]),
    );
    assert_eq!(
        structured(&d).get("metadata_level").and_then(Value::as_str),
        Some("schema")
    );
    // built-in describe lists both external snapshots.
    let d = tool_call(
        &server,
        3,
        "rulite.execute",
        json::obj(vec![
            ("op", Value::Str("describe".into())),
            ("arguments", json::obj(vec![])),
        ]),
    );
    let dsc = structured(&d);
    let snaps = dsc.get("external_snapshots").unwrap().as_arr().unwrap();
    assert_eq!(snaps.len(), 2);

    // Demo-only server: no pack surface at all.
    let demo = McpServer::new(1_000);
    let s = tool_call(
        &demo,
        4,
        "rulite.search",
        json::obj(vec![("query", Value::Str("dev-reference".into()))]),
    );
    assert_eq!(
        structured(&s).get("count").and_then(Value::as_f64),
        Some(0.0)
    );
    let d = tool_call(
        &demo,
        5,
        "rulite.execute",
        json::obj(vec![
            ("op", Value::Str("describe".into())),
            ("arguments", json::obj(vec![])),
        ]),
    );
    assert!(structured(&d).get("external_snapshots").is_none());
}

// ---------------------------------------------------------------------
// Acceptance against the real dev-reference canonical data
// (env-gated; see the module docs).
// ---------------------------------------------------------------------

fn unesc(field: &str) -> String {
    // Canonical TSV backslash-escaping (trio-probe esc/unesc):
    // \t \n \r \\ inside fields.
    let mut out = String::with_capacity(field.len());
    let mut chars = field.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('t') => out.push('\t'),
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn read_tsv(path: &Path) -> Vec<Vec<String>> {
    let raw = std::fs::read_to_string(path).unwrap();
    raw.lines()
        .filter(|l| !l.is_empty())
        .map(|l| l.split('\t').map(unesc).collect())
        .collect()
}

#[test]
fn devref_acceptance_from_canonical_tsv() {
    let Ok(dir) = std::env::var("RULITE_MCP_DEVREF_DIR") else {
        eprintln!("RULITE_MCP_DEVREF_DIR unset — acceptance test skipped");
        return;
    };
    let dir = PathBuf::from(dir);
    let t_start = std::time::Instant::now();
    let mime_rows = read_tsv(&dir.join("data/mime-db/canonical.tsv"));
    let psl_rows = read_tsv(&dir.join("data/public-suffix-list/canonical.tsv"));
    assert_eq!(mime_rows.len(), 2601, "mime-db canonical row count");
    assert_eq!(psl_rows.len(), 10590, "PSL canonical row count");

    // Build the rulite-store fixture from the canonical TSVs —
    // the same conversion the pack's release step performs.
    let col = |rows: &[Vec<String>], i: usize| -> ColumnBatch {
        ColumnBatch::Text(rows.iter().map(|r| r[i].clone()).collect())
    };
    let root = tempdir("acceptance");
    let catalog = std::fs::read_to_string(dir.join("catalog.json")).unwrap();
    let pack_path = build_pack(
        &root,
        "dev-reference",
        "1.54.0+2026-12-11",
        vec![
            FixtureTable {
                name: "mime_types".to_string(),
                defs: vec![
                    text_col("mime_type"),
                    text_col("source"),
                    text_col("charset"),
                    text_col("compressible"),
                    text_col("extensions"),
                ],
                batches: (0..5).map(|i| col(&mime_rows, i)).collect(),
                rows: mime_rows.len(),
            },
            FixtureTable {
                name: "public_suffixes".to_string(),
                defs: vec![text_col("suffix"), text_col("section"), text_col("kind")],
                batches: (0..3).map(|i| col(&psl_rows, i)).collect(),
                rows: psl_rows.len(),
            },
        ],
        Some(&catalog),
    );
    let t_load = std::time::Instant::now();
    let packs = packs::load_packs(&[pack_path]).unwrap();
    let load_ms = t_load.elapsed().as_secs_f64() * 1000.0;
    let server = McpServer::new_with_packs(0, packs);

    // search must surface the pack (acceptance: registration).
    let s = tool_call(
        &server,
        1,
        "rulite.search",
        json::obj(vec![("query", Value::Str("mime".into()))]),
    );
    let names: Vec<String> = structured(&s)
        .get("results")
        .unwrap()
        .as_arr()
        .unwrap()
        .iter()
        .filter_map(|r| r.get("name").and_then(Value::as_str).map(str::to_string))
        .collect();
    assert!(
        names.iter().any(|n| n == "dev-reference.lookup"),
        "{names:?}"
    );

    let lookup = |table: &str, column: &str, value: &str| -> Value {
        let r = tool_call(
            &server,
            2,
            "rulite.execute",
            json::obj(vec![
                ("op", Value::Str("dev-reference.lookup".into())),
                (
                    "arguments",
                    json::obj(vec![
                        ("table", Value::Str(table.into())),
                        ("column", Value::Str(column.into())),
                        ("value", Value::Str(value.into())),
                    ]),
                ),
            ]),
        );
        structured(&r)
    };
    let check_row = |got: &Value, want: &[String], cols: &[&str], ctx: &str| {
        for (i, c) in cols.iter().enumerate() {
            assert_eq!(
                got.get(c).and_then(Value::as_str),
                Some(want[i].as_str()),
                "{ctx} column {c}"
            );
        }
    };

    // Full parity over ALL mime-db rows (probe = mime_type).
    let mime_cols = [
        "mime_type",
        "source",
        "charset",
        "compressible",
        "extensions",
    ];
    let t_mime = std::time::Instant::now();
    for row in &mime_rows {
        let sc = lookup("mime_types", "mime_type", &row[0]);
        assert_eq!(
            sc.get("count").and_then(Value::as_f64),
            Some(1.0),
            "{}",
            row[0]
        );
        check_row(
            &sc.get("rows").unwrap().as_arr().unwrap()[0],
            row,
            &mime_cols,
            &row[0],
        );
    }
    let mime_ms = t_mime.elapsed().as_secs_f64() * 1000.0;

    // PSL parity across every canonical row.
    let t_psl = std::time::Instant::now();
    let mut checked = 0usize;
    for row in &psl_rows {
        let sc = lookup("public_suffixes", "suffix", &row[0]);
        assert!(
            sc.get("count").and_then(Value::as_f64) >= Some(1.0),
            "{}",
            row[0]
        );
        let rows = sc.get("rows").unwrap().as_arr().unwrap();
        assert!(
            rows.iter().any(
                |g| g.get("kind").and_then(Value::as_str) == Some(row[2].as_str())
                    && g.get("section").and_then(Value::as_str) == Some(row[1].as_str())
            ),
            "PSL {} -> {:?}",
            row[0],
            rows
        );
        checked += 1;
    }
    let psl_ms = t_psl.elapsed().as_secs_f64() * 1000.0;
    eprintln!(
        "acceptance: load+verify {load_ms:.1} ms; mime full parity 2601 lookups {mime_ms:.1} ms; \
         PSL parity {checked} lookups {psl_ms:.1} ms; total {:?}",
        t_start.elapsed()
    );
}

#[test]
fn refuses_stale_snapshot_version() {
    let (_root, server) = devref_server();
    let args = json::parse(r#"{"op":"dev-reference.lookup","arguments":{"table":"mime_types","column":"mime_type","value":"application/json","version":"older"}}"#).unwrap();
    let response = tool_call(&server, 1, "rulite.execute", args);
    let body = json::stringify(&response);
    assert!(body.contains("snapshot version mismatch"), "{body}");
}
