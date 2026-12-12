use rulite_codegraph::{ingest_dir, ingest_dir_with_policy, DecodePolicy::SkipInvalidUtf8};
use std::{fs, io::ErrorKind};
#[test]
fn decode_policy() {
    let root = std::env::temp_dir().join(format!(
        "rulite-decode-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let load = || ingest_dir_with_policy(&root, SkipInvalidUtf8).unwrap();
    assert_eq!(
        ingest_dir_with_policy(&root, SkipInvalidUtf8)
            .err()
            .unwrap()
            .kind(),
        ErrorKind::NotFound
    );
    fs::create_dir(&root).unwrap();
    fs::write(root.join("bad.rs"), [65, 255]).unwrap();
    let empty = load();
    assert!(!empty.is_complete());
    assert_eq!(empty.graph.node_count(), 0);
    fs::write(root.join("a.rs"), "fn start() {\n finish();\n}").unwrap();
    fs::write(root.join("b.rs"), "fn finish() {}").unwrap();
    let e = ingest_dir(&root).err().unwrap();
    assert_eq!(e.kind(), ErrorKind::InvalidData);
    assert!(e.to_string().contains("bad.rs"));
    let r = load();
    assert_eq!(r.files_seen, 3);
    assert_eq!(r.skipped, load().skipped);
    assert_eq!(r.skipped[0].valid_up_to, 1);
    assert!(r
        .graph
        .edges
        .iter()
        .any(|e| r.graph.name_of(e.src) == "start" && r.graph.name_of(e.dst) == "finish"));
    fs::remove_file(root.join("bad.rs")).unwrap();
    assert!(r.graph == ingest_dir(&root).unwrap());
    fs::write(root.join("bad.rs"), "fn fixed() {}").unwrap();
    assert!(load().is_complete());
    fs::remove_dir_all(root).unwrap();
}
