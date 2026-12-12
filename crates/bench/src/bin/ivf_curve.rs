//! Fixed-seed IVF build and paired top-ten recall/latency against exact search.
use rulite_columns::{gen_embeddings, EMBED_SEED};
use rulite_engine::{nearest_k, IvfIndex, IvfParams, NearestK, VectorMetric};
use std::time::Instant;

fn main() {
    let queries = gen_embeddings(32, 128, EMBED_SEED ^ 0x51EED);
    for n in [100_000usize, 1_000_000] {
        let col = gen_embeddings(n, 128, EMBED_SEED);
        let start = Instant::now();
        let idx = IvfIndex::build(
            &col,
            IvfParams {
                nlist: 128,
                seed: 0x1BF0_5EED,
                max_iters: 12,
                train_sample: 16_384,
            },
        )
        .unwrap();
        println!(r#"{{"n":{n},"build_ns":{}}}"#, start.elapsed().as_nanos());
        for filtered in [false, true] {
            let cases: Vec<_> = (0..32)
                .map(|i| NearestK {
                    vector_col: 0,
                    query: queries.row(i).to_vec(),
                    k: 10,
                    metric: VectorMetric::L2Squared,
                    filter: filtered.then(|| (7..n as u32).step_by(16).collect()),
                })
                .collect();
            let exact: Vec<_> = cases.iter().map(|q| nearest_k(&col, q).unwrap()).collect();
            let probes = [0usize, 1, 4, 16, 64, 128];
            let mut observed = Vec::new();
            for k in probes {
                let mut hits = 0;
                let mut signature = 0xcbf29ce484222325u64;
                let mut results = Vec::new();
                for (q, want) in cases.iter().zip(&exact) {
                    let got = if k == 0 {
                        nearest_k(&col, q).unwrap()
                    } else {
                        idx.search(&col, q, k).unwrap()
                    };
                    if k == 0 || k == 128 {
                        assert_eq!(&got, want);
                    }
                    assert_eq!(want.len(), 10);
                    for (i, h) in got.iter().enumerate() {
                        assert!(!got[..i].iter().any(|x| x.row == h.row));
                        assert!(!filtered || h.row % 16 == 7);
                        hits += usize::from(want.iter().any(|x| x.row == h.row));
                        signature = (signature ^ h.row as u64).wrapping_mul(0x100000001b3);
                    }
                    results.push(got);
                }
                observed.push((hits, signature, results, Vec::new()));
            }
            for i in 0..21 {
                for j in 0..probes.len() {
                    let slot = (j + i) % probes.len();
                    let k = probes[slot];
                    let q = &cases[i];
                    let t = Instant::now();
                    let found = if k == 0 {
                        nearest_k(&col, q).unwrap()
                    } else {
                        idx.search(&col, q, k).unwrap()
                    };
                    let time = t.elapsed().as_nanos();
                    assert_eq!(found, observed[slot].2[i]);
                    observed[slot].3.push(time);
                }
            }
            for (k, (hits, signature, _, times)) in probes.into_iter().zip(observed) {
                println!(
                    r#"{{"n":{n},"filtered":{filtered},"probe":{k},"hits":{hits},"row_hash":"{signature:016x}","ns":{times:?}}}"#
                );
            }
        }
    }
}
