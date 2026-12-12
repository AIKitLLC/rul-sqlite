//! Run each operation in its own process to measure peak RSS externally.
//! Usage: vector_io commit|open DIR ROWS. Commit requires a new directory.
use rulite_columns::{gen_embeddings, EMBED_SEED};
use rulite_store::{ColKind, Column, ColumnDef, Store, TableData};
use std::{path::Path, time::Instant};

fn main() {
    let args: Vec<_> = std::env::args().collect();
    let path = Path::new(&args[2]);
    let rows: usize = args[3].parse().unwrap();
    let dim = 768;
    let (store, elapsed) = match args[1].as_str() {
        "commit" => {
            std::fs::create_dir(path).unwrap();
            let store = Store::open(path).unwrap();
            let table = TableData {
                id: 1,
                name: "vectors".into(),
                defs: vec![ColumnDef {
                    name: "embedding".into(),
                    kind: ColKind::Vector(dim as u32),
                }],
                fks: vec![],
                columns: vec![Column::Vector(gen_embeddings(rows, dim, EMBED_SEED))],
                aggs: vec![],
            };
            let start = Instant::now();
            store.commit_tables(vec![table]).unwrap();
            (store, start.elapsed())
        }
        "open" => {
            assert!(path.join("MANIFEST").is_file());
            let start = Instant::now();
            let store = Store::open(path).unwrap();
            (store, start.elapsed())
        }
        _ => panic!("expected commit or open"),
    };
    let table = store.reader().table(1).unwrap();
    let col = table.columns[0].as_vector().unwrap();
    assert_eq!((col.len(), col.dim()), (rows, dim));
    // Same deterministic fingerprint across processes, outside the timer.
    println!("{} {}", elapsed.as_nanos(), table.checksum());
}
