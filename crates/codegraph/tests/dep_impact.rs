//! `dep_impact` end to end on a real on-disk fixture: direct lines are
//! exact, dependents come only through incoming edges, unrelated files
//! stay out, and the result is identical across runs.

use std::fs;
use std::path::{Path, PathBuf};

use rulite_codegraph::dep_impact::dep_impact;
use rulite_codegraph::ingest_dir;

fn unique_tmp(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rulite-cg-dep-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_file(root: &Path, rel: &str, body: &str) {
    let full = root.join(rel);
    fs::create_dir_all(full.parent().unwrap()).unwrap();
    fs::write(full, body).unwrap();
}

#[test]
fn direct_lines_and_upstream_dependents() {
    let root = unique_tmp("e2e");
    write_file(
        &root,
        "store/src/lib.rs",
        "use rusqlite::Connection;\n\npub fn open_db() -> Connection {\n    rusqlite::Connection::open_in_memory().unwrap()\n}\n",
    );
    write_file(
        &root,
        "api/src/lib.rs",
        "pub fn handler() {\n    let _c = store::open_db();\n}\n",
    );
    write_file(
        &root,
        "util/src/lib.rs",
        "pub fn unrelated() -> u32 {\n    7\n}\n",
    );

    let g = ingest_dir(&root).unwrap();
    let r = dep_impact(&g, &root, "rusqlite", 2);

    let lines: Vec<(&str, u32)> = r.direct.iter().map(|d| (d.path.as_str(), d.line)).collect();
    assert_eq!(
        lines,
        vec![("store/src/lib.rs", 1), ("store/src/lib.rs", 4)]
    );
    assert_eq!(r.direct_files, vec!["store/src/lib.rs".to_string()]);

    let deps: Vec<&str> = r.dependents.iter().map(|d| d.path.as_str()).collect();
    assert!(
        deps.contains(&"api/src/lib.rs"),
        "caller must be a dependent: {deps:?}"
    );
    assert!(
        !deps.contains(&"util/src/lib.rs"),
        "unrelated file leaked: {deps:?}"
    );
    assert_eq!(r.files_scanned, 3);
    assert_eq!(r.files_unreadable, 0);

    // hops = 0 → direct only.
    let r0 = dep_impact(&g, &root, "rusqlite", 0);
    assert!(r0.dependents.is_empty());
    assert_eq!(r0.direct, r.direct);

    // Deterministic across runs.
    assert_eq!(dep_impact(&g, &root, "rusqlite", 2), r);
    let _ = fs::remove_dir_all(&root);
}
