use std::process::Command;

fn offline(args: &[&str]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_rulite-mcp"))
        .args(args)
        .env("RULITE_MCP_PACKS", "missing-pack.json")
        .output()
        .unwrap();
    assert!(out.status.success());
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn skill_matches_source_toolchain_and_runtime() {
    let prompt = offline(&["skill", "--full"]);
    assert_eq!(prompt, include_str!("../SKILL.md"));
    let lock = include_str!("../../../Cargo.lock")
        .split_once("name = \"rul\"\n")
        .unwrap()
        .1;
    let version = lock.split('"').nth(1).unwrap();
    let rev = lock
        .lines()
        .nth(1)
        .unwrap()
        .split_once('#')
        .unwrap()
        .1
        .trim_end_matches('"');
    assert!(prompt.contains(&format!("Schema 1 | Rul {version} | {rev}")));
    let list = offline(&["skills"]);
    assert_eq!(list, "snapshot\nprogram\nverify\n");
    for topic in list.lines() {
        let slice = offline(&["skill", topic]);
        assert!(!slice.is_empty() && prompt.contains(&slice));
    }
    let source = prompt
        .split_once("```rls\n")
        .unwrap()
        .1
        .split_once("```")
        .unwrap()
        .0;
    let p = rulite_engine::assemble_rul(source).unwrap();
    assert_eq!(
        rulite_engine::run_assembled(&p, &[&[1., 2., 3., 4., 5., 6., 7., 8.]]).unwrap(),
        36.
    );
}
