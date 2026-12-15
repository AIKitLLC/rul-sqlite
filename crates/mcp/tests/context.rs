use rulite_mcp::{
    catalog,
    json::{self, Value},
    McpServer,
};
use std::process::Command;

#[test]
fn budget_preserves_complete_bfs_prefixes() {
    let server = McpServer::new(8);
    let source = include_str!("../SKILL.md")
        .split_once("```rul\n")
        .unwrap()
        .1
        .split_once("```")
        .unwrap()
        .0;
    let source = source
        .replace(
            "node $sum",
            "node $y = Add f64x8 fg=1 pol=simd a=$x b=$x\nnode $sum",
        )
        .replace("a=$x b=0", "a=$y b=0");
    for program in [None, Some(source.as_str())] {
        let read = |budget| {
            let mut args = vec![("budget", json::num(budget as f64))];
            if let Some(s) = program {
                args.push(("source", Value::Str(s.into())));
            }
            let catalog::Dispatch::Payload(v) =
                catalog::execute(&server, "context", &json::obj(args)).unwrap()
            else {
                panic!()
            };
            (
                v.get("digest").unwrap().as_str().unwrap().to_owned(),
                v.get("truncated") == Some(&Value::Bool(true)),
            )
        };
        let full = read(65536).0;
        if program.is_some() {
            assert_eq!(
                full,
                "2 ReduceSum <- 1\n1 Add <- 0 0\n0 ArenaInput arena=0 rows=8\n"
            );
        } else {
            assert!(full.contains("amount f64"));
        }
        for n in 0..=full.len() + 1 {
            let (s, cut) = read(n);
            assert!(s.len() <= n && full.starts_with(&s) && (s.is_empty() || s.ends_with('\n')));
            assert_eq!(cut, n < full.len());
        }
    }
}
#[test]
fn cli_and_mcp_have_the_same_results() {
    let server = McpServer::new(8);
    let search = r#"{"query":"context"}"#;
    let exec = r#"{"op":"context","arguments":{"budget":32}}"#;
    let out = Command::new(env!("CARGO_BIN_EXE_rulite-mcp"))
        .env_remove("RULITE_MCP_PACKS")
        .args([
            "--rows", "8", "search", search, "execute", exec, "context", "--budget", "32",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    let lines: Vec<_> = std::str::from_utf8(&out.stdout).unwrap().lines().collect();
    assert_eq!(lines.len(), 3);
    assert_eq!(lines[1], lines[2]);
    for (i, (tool, args)) in [("rulite.search", search), ("rulite.execute", exec)]
        .iter()
        .enumerate()
    {
        let params = json::obj(vec![
            ("name", Value::Str(tool.to_string())),
            ("arguments", json::parse(args).unwrap()),
        ]);
        assert_eq!(
            json::parse(lines[i]).unwrap(),
            server.tools_call(Some(&params)).unwrap()
        );
    }
    for op in catalog::catalog() {
        assert!(include_str!("../README.md").contains(op.name));
    }
}
