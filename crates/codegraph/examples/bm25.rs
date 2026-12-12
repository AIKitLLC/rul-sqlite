//! Run with a directory of UTF-8 Rust files followed by one or more quoted queries.
use rulite_codegraph::bm25::Bm25Index;
use std::{fs, path::PathBuf, time::Instant};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let root = PathBuf::from(args.next().ok_or("expected source directory")?);
    let start = Instant::now();
    let mut dirs = vec![root.clone()];
    let mut files = vec![];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(dir)? {
            let e = entry?;
            let ty = e.file_type()?;
            let path = e.path();
            if ty.is_dir()
                && e.file_name() != "target"
                && !e.file_name().to_string_lossy().starts_with('.')
            {
                dirs.push(path);
            } else if ty.is_file() && path.extension().is_some_and(|ext| ext == "rs") {
                files.push(
                    path.strip_prefix(&root)?
                        .to_str()
                        .ok_or("non UTF-8 path")?
                        .replace('\\', "/"),
                );
            }
        }
    }
    files.sort();
    let mut index = Bm25Index::new()?;
    for path in &files {
        index.push(path, &fs::read_to_string(root.join(path))?)?;
    }
    println!(
        "{} documents indexed in {:.6} s",
        files.len(),
        start.elapsed().as_secs_f64()
    );
    for query in args {
        let expected = index.search(&query, 10)?;
        let mut samples = Vec::new();
        for i in 0..22 {
            let start = Instant::now();
            let hits = index.search(&query, 10)?;
            let ms = start.elapsed().as_secs_f64() * 1000.;
            assert_eq!(hits, expected);
            if i >= 2 {
                samples.push(ms);
            }
        }
        println!(
            "{}\t{:?}\t{:?}",
            query,
            samples,
            expected
                .iter()
                .map(|(i, _)| &files[*i as usize])
                .collect::<Vec<_>>()
        );
    }
    Ok(())
}
