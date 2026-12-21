//! MCP output-contract conformance test for issue #314:
//! verifies `graph_lookup`, `graph_blast_radius`, `graph_explore`, `arcade_report`,
//! and `arcade_delta` expose canonical `(module, fqn)` on every entry.

use std::fs;

use rulite_mcp::json::{self, Value};
use rulite_mcp::McpServer;

fn assert_mod_fqn(v: &Value, ctx: &str) {
    let m = v
        .get("module")
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("{ctx}: missing module in {v:?}"));
    let f = v
        .get("fqn")
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("{ctx}: missing fqn in {v:?}"));
    assert!(!m.is_empty(), "{ctx}: empty module");
    assert!(f.contains("::"), "{ctx}: unqualified fqn {f:?}");
}

#[test]
fn issue314_mcp_surfaces_emit_module_and_fqn() {
    let pid = std::process::id();
    let base_dir = std::env::temp_dir().join(format!("rulite-mcp-314-base-{pid}"));
    let head_dir = std::env::temp_dir().join(format!("rulite-mcp-314-head-{pid}"));
    for d in [&base_dir, &head_dir] {
        let _ = fs::remove_dir_all(d);
        fs::create_dir_all(d.join("crates/alpha/src")).unwrap();
    }
    fs::write(
        base_dir.join("crates/alpha/src/svc.rs"),
        "pub struct A;\nimpl A { pub fn sample(&self) {} }\n\
         pub struct B;\nimpl B { pub fn sample(&self) {} }\n",
    )
    .unwrap();
    fs::write(
        head_dir.join("crates/alpha/src/svc.rs"),
        "pub struct A;\n\
         impl A {\n\
             pub fn sample(&self) { self.sample(); }\n\
             pub fn run(&self) { self.sample(); }\n\
             pub fn ping(&self) { self.pong(); }\n\
             pub fn pong(&self) { self.ping(); }\n\
         }\n\
         pub struct B;\n\
         impl B {\n\
             pub fn sample(&self) { if true { self.reset(); } }\n\
             pub fn reset(&self) {}\n\
         }\n",
    )
    .unwrap();

    let s = McpServer::new(8);
    let base_h = s
        .graph_ingest(base_dir.to_str().unwrap(), "rust")
        .unwrap()
        .get("handle")
        .and_then(Value::as_str)
        .unwrap()
        .to_string();
    let head_h = s
        .graph_ingest(head_dir.to_str().unwrap(), "rust")
        .unwrap()
        .get("handle")
        .and_then(Value::as_str)
        .unwrap()
        .to_string();

    // 1. graph_lookup
    let lk = s.graph_lookup(&head_h, Some("sample"), true, None).unwrap();
    let lk_nodes = lk.get("nodes").and_then(Value::as_arr).unwrap();
    assert_eq!(lk_nodes.len(), 2);
    for (i, n) in lk_nodes.iter().enumerate() {
        assert_mod_fqn(n, &format!("graph_lookup.nodes[{i}]"));
    }

    // 2. graph_blast_radius
    let br = s.graph_blast_radius(&head_h, "sample", 2, 1).unwrap();
    for (i, sd) in br
        .get("seeds")
        .and_then(Value::as_arr)
        .unwrap()
        .iter()
        .enumerate()
    {
        assert_mod_fqn(sd, &format!("graph_blast_radius.seeds[{i}]"));
    }
    let ns = br.get("node_symbols").and_then(Value::as_arr).unwrap();
    let ids = br.get("nodes").and_then(Value::as_arr).unwrap();
    assert_eq!(ns.len(), ids.len());
    for (i, sym) in ns.iter().enumerate() {
        assert_mod_fqn(sym, &format!("graph_blast_radius.node_symbols[{i}]"));
    }

    // 3. graph_explore
    let (ex_text, _) = s
        .graph_explore(&head_h, "sample", 2, 5, 8, 8192, None)
        .unwrap();
    let ex = json::parse(&ex_text).unwrap();
    for (i, m) in ex
        .get("matches")
        .and_then(Value::as_arr)
        .unwrap()
        .iter()
        .enumerate()
    {
        assert_mod_fqn(m, &format!("graph_explore.matches[{i}]"));
    }

    // 4. arcade_report
    let rep = json::parse(&s.arcade_report(&head_h).unwrap()).unwrap();
    for key in ["node_fans", "perf_hotspots", "self_loop_symbols"] {
        for (i, item) in rep
            .get(key)
            .and_then(Value::as_arr)
            .unwrap()
            .iter()
            .enumerate()
        {
            assert_mod_fqn(item, &format!("arcade_report.{key}[{i}]"));
        }
    }
    for (si, scc) in rep
        .get("sccs")
        .and_then(Value::as_arr)
        .unwrap()
        .iter()
        .enumerate()
    {
        for (mi, mem) in scc
            .get("members")
            .and_then(Value::as_arr)
            .unwrap()
            .iter()
            .enumerate()
        {
            assert_mod_fqn(mem, &format!("arcade_report.sccs[{si}].members[{mi}]"));
        }
    }

    // 5. arcade_delta
    let delta = json::parse(&s.arcade_delta(&base_h, &head_h).unwrap()).unwrap();
    for (i, sym) in delta
        .get("nodes")
        .unwrap()
        .get("added_symbols")
        .and_then(Value::as_arr)
        .unwrap()
        .iter()
        .enumerate()
    {
        assert_mod_fqn(sym, &format!("arcade_delta.nodes.added_symbols[{i}]"));
    }
    for (i, m) in delta
        .get("fan_movers")
        .and_then(Value::as_arr)
        .unwrap()
        .iter()
        .enumerate()
    {
        assert_mod_fqn(m, &format!("arcade_delta.fan_movers[{i}]"));
    }
    for (i, scc) in delta
        .get("sccs")
        .unwrap()
        .get("added_symbols")
        .and_then(Value::as_arr)
        .unwrap()
        .iter()
        .enumerate()
    {
        for (j, sym) in scc.as_arr().unwrap().iter().enumerate() {
            assert_mod_fqn(sym, &format!("arcade_delta.sccs.added_symbols[{i}][{j}]"));
        }
    }
    for (i, sym) in delta
        .get("self_loops")
        .unwrap()
        .get("added_symbols")
        .and_then(Value::as_arr)
        .unwrap()
        .iter()
        .enumerate()
    {
        assert_mod_fqn(sym, &format!("arcade_delta.self_loops.added_symbols[{i}]"));
    }

    let _ = fs::remove_dir_all(&base_dir);
    let _ = fs::remove_dir_all(&head_dir);
}
