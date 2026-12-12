//! Compare IVF with exact top ten on lexical embeddings of real source.
//! Pass an immutable source directory to use the same corpus across revisions.
use rulite_codegraph::{ingest_dir, CodeGraph};
use rulite_index::{nearest_k, IvfIndex, IvfParams, NearestK, VectorMetric};
use std::{path::Path, time::Instant};

fn main() {
    let root = std::env::args().nth(1).expect("source directory");
    let graph = ingest_dir(Path::new(&root)).unwrap();
    let col = &graph.embeddings;
    assert!(col.len() >= 128);
    let queries = [
        "read snapshot",
        "restore model",
        "parse query",
        "index vector",
        "hash join",
        "column dictionary",
        "group by",
        "compile program",
        "execute frame",
        "verify input",
        "count distinct",
        "fetch rows",
        "scan filter",
        "graph edges",
        "cache plan",
        "write batch",
        "decode column",
        "node id",
        "get value",
        "point lookup",
        "compute score",
        "string token",
        "apply delta",
        "cosine search",
        "nearest neighbor",
        "merge sort",
        "block size",
        "match phrase",
        "open file",
        "graph report",
        "sum aggregate",
        "data store",
    ];
    let t = Instant::now();
    let ivf = IvfIndex::build(
        col,
        IvfParams {
            nlist: 64,
            ..Default::default()
        },
    )
    .unwrap();
    println!(
        "rows={} cells={} build_us={}",
        col.len(),
        ivf.nlist(),
        t.elapsed().as_micros()
    );
    for text in queries {
        let q = NearestK {
            query: CodeGraph::embed_text(text),
            metric: VectorMetric::Cosine,
            vector_col: 0,
            k: 10,
            filter: None,
        };
        let expected = nearest_k(col, &q).unwrap();
        assert_eq!(expected.len(), 10);
        assert_eq!(ivf.search(col, &q, ivf.nlist()).unwrap(), expected);
        for probes in [1, 4, 16, 32] {
            let approx = ivf.search(col, &q, probes).unwrap();
            let hits = expected.iter().filter(|x| approx.contains(x)).count();
            let mut times = [Vec::new(), Vec::new()];
            for i in 0..12 {
                for mode in [i % 2, 1 - i % 2] {
                    let t = Instant::now();
                    let got = if mode == 0 {
                        nearest_k(col, &q)
                    } else {
                        ivf.search(col, &q, probes)
                    }
                    .unwrap();
                    let ns = t.elapsed().as_nanos();
                    assert_eq!(&got, if mode == 0 { &expected } else { &approx });
                    if i >= 2 {
                        times[mode].push(ns);
                    }
                }
            }
            println!("{text}\t{probes}\t{hits}\t{times:?}");
        }
    }
}
