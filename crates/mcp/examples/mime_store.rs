//! Assemble a self-contained external snapshot for the fresh-process check.
use rulite_mcp::{
    json::{parse, Value},
    sha256::sha256_hex,
};
use rulite_store::{ColKind, ColumnBatch, ColumnDef, Store};
use std::{env, fs, path::PathBuf};

fn main() {
    let mut args = env::args_os().skip(1);
    let bytes = fs::read(args.next().unwrap()).unwrap();
    assert_eq!(
        sha256_hex(&bytes),
        "96b8a5746867c832ab56743c05e46e73c9facb04879677df0b356f20496cb6cd"
    );
    let out = PathBuf::from(args.next().unwrap());
    fs::create_dir(&out).unwrap();
    let Value::Obj(types) = parse(std::str::from_utf8(&bytes).unwrap()).unwrap() else {
        panic!("expected object")
    };
    let mut names = Vec::new();
    let mut extensions = Vec::new();
    for (name, spec) in types {
        let exts = spec
            .get("extensions")
            .and_then(Value::as_arr)
            .unwrap_or(&[]);
        extensions.push(
            exts.iter()
                .map(|v| v.as_str().unwrap())
                .collect::<Vec<_>>()
                .join(","),
        );
        names.push(name);
    }
    assert_eq!(names.len(), 2522);
    let db = Store::open_compressed(&out.join("store")).unwrap();
    db.create_table_with_batch(
        1,
        "types",
        ["name", "extensions"]
            .map(|s| ColumnDef {
                name: s.into(),
                kind: ColKind::Text,
            })
            .to_vec(),
        vec![ColumnBatch::Text(names), ColumnBatch::Text(extensions)],
    )
    .unwrap();
    let sha = sha256_hex(&fs::read(out.join("store/MANIFEST")).unwrap());
    fs::write(out.join("pack.json"),format!(r#"{{"name":"mime","version":"1.54.0","source":"mime-db 1.54.0","license":"MIT","store":"store","manifest_sha256":"{sha}","tables":{{"types":2522}}}}"#)).unwrap();
}
