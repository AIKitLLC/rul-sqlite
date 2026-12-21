//! P5 dogfood (#108): the FULL MCP flow driven as an
//! EXTERNAL stdio client against the real server binary —
//! initialize → tools/list (the two meta-tools) → search the
//! catalog → ingest this very repo → vector_search →
//! blast_radius → arcade_report → ingest a second worktree
//! at an older commit → arcade_delta between the two real
//! commits. Every operation goes through `rulite.execute`
//! (the search/execute surface of PR #105) and every result
//! is asserted exact-equal to calling the direct crate APIs
//! on the same data.
//!
//! The server is spawned as a subprocess and spoken to in
//! raw JSON-RPC lines: nothing in this test touches the
//! server's internals.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use rulite_codegraph::delta::delta_json;
use rulite_codegraph::dep_impact::dep_impact;
use rulite_codegraph::rul_host::{report_json_rul, semantic_blast_radius_rul, RulHost};
use rulite_codegraph::{build_report, ingest_dir, CodeGraph};
use rulite_mcp::json::{self, Value};

struct Client {
    child: Child,
    stdin: ChildStdin,
    out: BufReader<ChildStdout>,
    next_id: u64,
}

impl Client {
    fn spawn() -> Client {
        let bin = env!("CARGO_BIN_EXE_rulite-mcp");
        let mut child = Command::new(bin)
            .arg("--rows")
            .arg("1000")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn rulite-mcp server");
        let stdin = child.stdin.take().expect("stdin");
        let stdout = child.stdout.take().expect("stdout");
        Client {
            child,
            stdin,
            out: BufReader::new(stdout),
            next_id: 0,
        }
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let req = json::obj(vec![
            ("jsonrpc", Value::Str("2.0".into())),
            ("id", json::num(self.next_id as f64)),
            ("method", Value::Str(method.into())),
            ("params", params),
        ]);
        let line = json::stringify(&req);
        writeln!(self.stdin, "{line}").expect("write request");
        self.stdin.flush().expect("flush");
        let mut resp = String::new();
        self.out.read_line(&mut resp).expect("read response");
        assert!(!resp.is_empty(), "server closed stdout on {method}");
        let v = json::parse(&resp).expect("parse response");
        assert!(v.get("error").is_none(), "{method} returned error: {resp}");
        v.get("result").cloned().expect("result field")
    }

    /// Run one catalog operation through the `rulite.execute`
    /// meta-tool, as an external client of the search/execute
    /// surface must.
    fn tool(&mut self, op: &str, args: Value) -> Value {
        let r = self.call(
            "tools/call",
            json::obj(vec![
                ("name", Value::Str("rulite.execute".into())),
                (
                    "arguments",
                    json::obj(vec![("op", Value::Str(op.into())), ("arguments", args)]),
                ),
            ]),
        );
        assert_eq!(
            r.get("isError"),
            Some(&Value::Bool(false)),
            "op {op} reported an error: {}",
            json::stringify(&r)
        );
        r
    }

    /// Search the catalog through the `rulite.search` meta-tool.
    fn search(&mut self, query: &str) -> Value {
        let r = self.call(
            "tools/call",
            json::obj(vec![
                ("name", Value::Str("rulite.search".into())),
                (
                    "arguments",
                    json::obj(vec![("query", Value::Str(query.into()))]),
                ),
            ]),
        );
        assert_eq!(
            r.get("isError"),
            Some(&Value::Bool(false)),
            "search {query:?} reported an error: {}",
            json::stringify(&r)
        );
        r
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn structured(r: &Value) -> &Value {
    r.get("structuredContent").expect("structuredContent")
}

fn text_content(r: &Value) -> String {
    r.get("content")
        .and_then(|c| c.as_arr())
        .and_then(|a| a.first())
        .and_then(|t| t.get("text"))
        .and_then(|t| t.as_str())
        .expect("text content")
        .to_string()
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("repo root")
}

fn git(root: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .expect("git command");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

#[test]
fn full_mcp_flow_on_this_repo() {
    let root = repo_root();
    let mut c = Client::spawn();

    // initialize + tool inventory
    let init = c.call(
        "initialize",
        json::obj(vec![("protocolVersion", Value::Str("2024-11-05".into()))]),
    );
    assert!(init.get("serverInfo").is_some());
    let tools = c.call("tools/list", json::obj(vec![]));
    let names: Vec<&str> = tools
        .get("tools")
        .and_then(|t| t.as_arr())
        .expect("tools array")
        .iter()
        .filter_map(|t| t.get("name").and_then(|n| n.as_str()))
        .collect();
    assert_eq!(
        names,
        ["rulite.search", "rulite.execute"],
        "exactly the two meta-tools: {names:?}"
    );
    // the catalog behind the meta-tools: empty search returns
    // every built-in operation
    let cat = c.search("");
    let ops: Vec<&str> = structured(&cat)
        .get("results")
        .and_then(|t| t.as_arr())
        .expect("results array")
        .iter()
        .filter_map(|t| t.get("name").and_then(|n| n.as_str()))
        .collect();
    assert_eq!(ops.len(), 27, "full catalog: {ops:?}");
    for op in [
        "context",
        "describe",
        "run_frame",
        "run_rul",
        "sql_query",
        "vector_search",
        "graph_ingest",
        "graph_federate",
        "graph_save",
        "graph_load",
        "graph_hotspots",
        "graph_explore",
        "graph_lookup",
        "graph_expand",
        "graph_blast_radius",
        "graph_dep_impact",
        "arcade_report",
        "arcade_delta",
        "arcade_analyze",
        "arcade_guard",
        "arcade_context",
        "arcade_changelog",
        "doc_ingest",
        "doc_search",
        "bp_search",
        "bp_upsert",
        "bp_template",
    ] {
        assert!(ops.contains(&op), "catalog missing {op}: {ops:?}");
    }

    // ingest THIS repo (the dogfood tree) + direct oracle
    let res = c.tool(
        "graph_ingest",
        json::obj(vec![(
            "path",
            Value::Str(root.to_string_lossy().into_owned()),
        )]),
    );
    let sc = structured(&res);
    let handle = sc
        .get("handle")
        .and_then(|h| h.as_str())
        .expect("handle")
        .to_string();
    let direct = ingest_dir(&root).expect("direct ingest");
    assert_eq!(
        sc.get("nodes").and_then(|n| n.as_f64()) as Option<f64>,
        Some(direct.node_count() as f64),
        "ingest node count must match the direct ingest"
    );

    // vector_search vs direct nearest (rows + order)
    let vs = c.tool(
        "vector_search",
        json::obj(vec![
            ("handle", Value::Str(handle.clone())),
            ("query_text", Value::Str("graph traversal expansion".into())),
            ("k", json::num(5.0)),
        ]),
    );
    let q = CodeGraph::embed_text("graph traversal expansion");
    let want = direct.nearest(&q, 5, None).expect("direct nearest");
    let got_rows: Vec<u32> = structured(&vs)
        .get("neighbors")
        .and_then(|n| n.as_arr())
        .expect("neighbors")
        .iter()
        .map(|n| n.get("id").and_then(|i| i.as_f64()).expect("neighbor id") as u32)
        .collect();
    let want_rows: Vec<u32> = want.iter().map(|n| n.row).collect();
    assert_eq!(
        got_rows, want_rows,
        "vector_search rows must equal direct nearest"
    );

    // blast_radius vs the direct Rul path
    let br = c.tool(
        "graph_blast_radius",
        json::obj(vec![
            ("handle", Value::Str(handle.clone())),
            ("query_text", Value::Str("graph traversal expansion".into())),
            ("k", json::num(3.0)),
            ("hops", json::num(1.0)),
        ]),
    );
    let mut host = RulHost::new();
    let want_br = semantic_blast_radius_rul(&mut host, &direct, &q, 3, 1).expect("direct blast");
    let got_nodes: Vec<u32> = structured(&br)
        .get("nodes")
        .and_then(|n| n.as_arr())
        .expect("blast nodes")
        .iter()
        .map(|n| n.as_f64().expect("node id") as u32)
        .collect();
    assert_eq!(
        got_nodes, want_br.nodes,
        "blast_radius nodes must equal the direct Rul path"
    );

    // dep_impact: exact-equal to the direct crate API, and it finds the
    // real rusqlite users of this repo (ground truth: the bench harness).
    let di = c.tool(
        "graph_dep_impact",
        json::obj(vec![
            ("handle", Value::Str(handle.clone())),
            ("name", Value::Str("rusqlite".into())),
            ("hops", json::num(1.0)),
        ]),
    );
    let want_di = dep_impact(&direct, &root, "rusqlite", 1);
    let dsc = structured(&di);
    let got_files: Vec<String> = dsc
        .get("direct_files")
        .and_then(|f| f.as_arr())
        .expect("direct_files")
        .iter()
        .map(|f| f.as_str().expect("path").to_string())
        .collect();
    assert_eq!(
        got_files, want_di.direct_files,
        "dep_impact files == direct"
    );
    assert_eq!(
        dsc.get("direct_line_count").and_then(Value::as_f64),
        Some(want_di.direct.len() as f64)
    );
    assert!(
        got_files.contains(&"crates/bench/src/bin/rul-sqlite.rs".to_string()),
        "rusqlite user missing: {got_files:?}"
    );

    // arcade_report: byte-equal to the direct report
    let ar = c.tool(
        "arcade_report",
        json::obj(vec![("handle", Value::Str(handle.clone()))]),
    );
    let mut host = RulHost::new();
    let want_report = report_json_rul(&mut host, &direct).expect("direct report");
    assert_eq!(
        text_content(&ar),
        want_report,
        "arcade_report must byte-equal the direct report"
    );

    // arcade_delta between two REAL commits of this repo
    let sha_head = git(&root, &["rev-parse", "HEAD"]);
    let sha_old = git(&root, &["rev-parse", "HEAD~6"]);
    let pid = std::process::id();
    let wt_old = std::env::temp_dir().join(format!("rulite-dogfood-old-{pid}"));
    let wt_head = std::env::temp_dir().join(format!("rulite-dogfood-head-{pid}"));
    git(
        &root,
        &[
            "worktree",
            "add",
            "--detach",
            wt_old.to_str().unwrap(),
            &sha_old,
        ],
    );
    git(
        &root,
        &[
            "worktree",
            "add",
            "--detach",
            wt_head.to_str().unwrap(),
            &sha_head,
        ],
    );

    let ingest_at = |c: &mut Client, p: &Path| -> String {
        let r = c.tool(
            "graph_ingest",
            json::obj(vec![("path", Value::Str(p.to_string_lossy().into_owned()))]),
        );
        structured(&r)
            .get("handle")
            .and_then(|h| h.as_str())
            .expect("handle")
            .to_string()
    };
    let h_old = ingest_at(&mut c, &wt_old);
    let h_head = ingest_at(&mut c, &wt_head);
    let delta = c.tool(
        "arcade_delta",
        json::obj(vec![
            ("base", Value::Str(h_old)),
            ("head", Value::Str(h_head)),
        ]),
    );
    let want_delta = delta_json(
        &build_report(&ingest_dir(&wt_old).expect("ingest old")),
        &build_report(&ingest_dir(&wt_head).expect("ingest head")),
    );
    assert_eq!(
        text_content(&delta),
        want_delta,
        "arcade_delta must byte-equal the direct delta"
    );

    git(
        &root,
        &["worktree", "remove", "--force", wt_old.to_str().unwrap()],
    );
    git(
        &root,
        &["worktree", "remove", "--force", wt_head.to_str().unwrap()],
    );
}

#[test]
fn doc_and_jvm_graph_stdio_roundtrip() {
    let mut c = Client::spawn();
    let _ = c.call(
        "initialize",
        json::obj(vec![("protocolVersion", Value::Str("2024-11-05".into()))]),
    );

    let ing = c.tool(
        "doc_ingest",
        json::obj(vec![(
            "docs",
            Value::Arr(vec![
                json::obj(vec![
                    ("id", Value::Str("pr:42".into())),
                    ("kind", Value::Str("fork_pr".into())),
                    (
                        "title",
                        Value::Str("Preserve embeddingCost in snapshot store".into()),
                    ),
                    (
                        "body",
                        Value::Str("Fix JdbcAgentProcessSnapshotStore dropping token usage".into()),
                    ),
                ]),
                json::obj(vec![
                    ("id", Value::Str("issue:99".into())),
                    ("kind", Value::Str("issue".into())),
                    ("title", Value::Str("Unrelated docs typo in README".into())),
                ]),
            ]),
        )]),
    );
    let doc_handle = structured(&ing)
        .get("handle")
        .and_then(Value::as_str)
        .expect("doc handle")
        .to_string();

    let hit = c.tool(
        "doc_search",
        json::obj(vec![
            ("handle", Value::Str(doc_handle)),
            (
                "query",
                Value::Str("JdbcAgentProcessSnapshotStore drops embeddingCost".into()),
            ),
            ("mode", Value::Str("hybrid".into())),
            ("kind", Value::Arr(vec![Value::Str("fork_pr".into())])),
        ]),
    );
    let hits = structured(&hit)
        .get("hits")
        .and_then(Value::as_arr)
        .expect("hits");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].get("id").and_then(Value::as_str), Some("pr:42"));

    let tmp_jvm = std::env::temp_dir().join(format!("rulite-stdio-jvm-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_jvm);
    std::fs::create_dir_all(&tmp_jvm).unwrap();
    std::fs::write(
        tmp_jvm.join("Sample.kt"),
        "class Sample { fun runCheck(): Int { return helperFn() }\n fun helperFn(): Int = 1 }",
    )
    .unwrap();

    let ging = c.tool(
        "graph_ingest",
        json::obj(vec![
            ("path", Value::Str(tmp_jvm.to_string_lossy().into_owned())),
            ("lang", Value::Str("jvm".into())),
        ]),
    );
    let ghandle = structured(&ging)
        .get("handle")
        .and_then(Value::as_str)
        .expect("jvm graph handle")
        .to_string();
    let gbr = c.tool(
        "graph_blast_radius",
        json::obj(vec![
            ("handle", Value::Str(ghandle)),
            ("query_text", Value::Str("runCheck helperFn".into())),
            ("k", json::num(2.0)),
            ("hops", json::num(1.0)),
        ]),
    );
    assert!(
        structured(&gbr)
            .get("node_count")
            .and_then(Value::as_f64)
            .unwrap()
            >= 2.0
    );
    let _ = std::fs::remove_dir_all(&tmp_jvm);
}

#[test]
fn polyglot_languages_and_full_arcade_suite_stdio_roundtrip() {
    let mut c = Client::spawn();
    let _ = c.call(
        "initialize",
        json::obj(vec![
            ("protocolVersion", Value::Str("2025-03-26".into())),
            ("capabilities", json::obj(vec![])),
            (
                "clientInfo",
                json::obj(vec![
                    ("name", Value::Str("dogfood-polyglot".into())),
                    ("version", Value::Str("1".into())),
                ]),
            ),
        ]),
    );

    let tmp = std::env::temp_dir().join(format!("rulite-stdio-polyglot-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(tmp.join("py_svc")).unwrap();
    std::fs::create_dir_all(tmp.join("go_svc")).unwrap();
    std::fs::create_dir_all(tmp.join("cpp_core")).unwrap();
    std::fs::write(
        tmp.join("py_svc/app.py"),
        "class Api:\n    def handle(self):\n        return run_job()\ndef run_job():\n    return 1\n",
    )
    .unwrap();
    std::fs::write(
        tmp.join("go_svc/worker.go"),
        "package worker\nfunc Start() {\n    tick()\n}\nfunc tick() {}\n",
    )
    .unwrap();
    std::fs::write(
        tmp.join("cpp_core/calc.cpp"),
        "int add(int a, int b) {\n    return a + b;\n}\nint main_calc() {\n    return add(1, 2);\n}\n",
    )
    .unwrap();

    // Test python, go, cpp, and auto polyglot frontends over real stdio JSON-RPC.
    let mut auto_handle = String::new();
    for lang in ["python", "go", "cpp", "auto"] {
        let res = c.tool(
            "graph_ingest",
            json::obj(vec![
                ("path", Value::Str(tmp.to_string_lossy().into_owned())),
                ("lang", Value::Str(lang.into())),
            ]),
        );
        let sc = structured(&res);
        let nodes = sc.get("nodes").and_then(Value::as_f64).unwrap_or(0.0);
        assert!(nodes >= 3.0, "lang={lang} expected >= 3 nodes, got {nodes}");
        if lang == "auto" {
            auto_handle = sc
                .get("handle")
                .and_then(Value::as_str)
                .unwrap()
                .to_string();
        }
    }

    // Full ARCADE Agent analysis across recovery algorithms.
    for alg in ["pkg", "wca", "acdc", "arc", "limbo"] {
        let res = c.tool(
            "arcade_analyze",
            json::obj(vec![
                ("handle", Value::Str(auto_handle.clone())),
                ("algorithm", Value::Str(alg.into())),
            ]),
        );
        let txt = text_content(&res);
        assert!(
            txt.contains("\"BalancedArchitectureScore\""),
            "arcade_analyze({alg}) missing BalancedArchitectureScore: {txt}"
        );
    }

    // Pre-edit guardrails (init_spec + check + preview_impact + propose_placement + remediate).
    let guard_check = c.tool(
        "arcade_guard",
        json::obj(vec![
            ("handle", Value::Str(auto_handle.clone())),
            ("action", Value::Str("check".into())),
            ("style", Value::Str("layered".into())),
        ]),
    );
    assert!(text_content(&guard_check).contains("\"status\""));

    // Task-shaped context + Mermaid export.
    let export_res = c.tool(
        "arcade_context",
        json::obj(vec![
            ("handle", Value::Str(auto_handle.clone())),
            ("action", Value::Str("export".into())),
            ("format", Value::Str("mermaid".into())),
        ]),
    );
    assert!(text_content(&export_res).starts_with("flowchart LR"));

    let task_res = c.tool(
        "arcade_context",
        json::obj(vec![
            ("handle", Value::Str(auto_handle.clone())),
            ("action", Value::Str("context_for_task".into())),
            ("query_text", Value::Str("worker tick handle".into())),
            ("max_files", json::num(5.0)),
        ]),
    );
    assert!(text_content(&task_res).contains("\"files\""));

    // Architectural changelog.
    let cl_res = c.tool(
        "arcade_changelog",
        json::obj(vec![
            ("base", Value::Str(auto_handle.clone())),
            ("head", Value::Str(auto_handle)),
        ]),
    );
    assert!(text_content(&cl_res).contains("\"metrics_delta\""));

    let _ = std::fs::remove_dir_all(&tmp);
}

/// A line that is not UTF-8 gets a parse error; the server (and every graph
/// handle it holds) stays up.
#[test]
fn invalid_utf8_line_is_a_parse_error_not_a_shutdown() {
    let mut c = Client::spawn();
    c.stdin
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"\xff\"}\n")
        .expect("write");
    let mut resp = String::new();
    c.out.read_line(&mut resp).expect("read response");
    let v = json::parse(&resp).unwrap_or_else(|e| panic!("no reply to bad line: {e}"));
    assert_eq!(
        v.get("error")
            .and_then(|e| e.get("code"))
            .and_then(Value::as_f64),
        Some(-32700.0),
        "{resp}"
    );
    c.call("ping", json::obj(vec![]));
}
