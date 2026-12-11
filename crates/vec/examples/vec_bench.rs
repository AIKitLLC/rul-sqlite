//! Issue #102 Slice 1 bench: the product-surface overhead of
//! rulite-vec vs the raw NearestK frame path.
//!
//! BEFORE = what exists without this crate: `rulite_index::
//! nearest_k` directly over an in-RAM `VectorColumn`; for the
//! filtered path, the composition the index crate documents —
//! `rulite_kernels::select_indices` for the selection, then
//! `nearest_k` with that selection as its filter.
//!
//! AFTER = `rulite_vec` search over the same data in a store
//! snapshot: unfiltered straight to the kernel; filtered through
//! the Rul mask program (cached program, per-search run) +
//! gather + kernel.
//!
//! Dataset: N = 1,000,000 rows, `gen_embeddings` (splitmix64,
//! EMBED_SEED) at dims 128 and 768; query = row 0 of a
//! differently-seeded generation. Metadata: `cat` = row % 16,
//! `score` = a second splitmix stream in [0, 1000). The filtered
//! path selects `cat == 3` (62,500 rows). k = 10, metric L2Squared
//! (plus Cosine at dim 128). Timings are medians of 11 rounds
//! after 2 warmups; every AFTER result is asserted bit-exact
//! against its BEFORE result before any timing is accepted.
//!
//! Modes (the split exists for memory reasons — see the Slice 1
//! bench doc: on this shared VM a 1M×768 store OPEN peaks at ~2×
//! the column bytes inside rulite-store's read path, so BEFORE
//! and AFTER run in separate processes at dim 768 and the BEFORE
//! reference results travel through a small text file):
//!
//! - `vec_bench all <dim>` — both phases in one process (dim 128)
//! - `vec_bench before <dim>` — BEFORE phase; writes the ref file
//! - `vec_bench after <dim>` — AFTER phase; reads the ref file,
//!   asserts bit-exactness, prints the combined table
//!
//! Stores are prebuilt: dim 128 by `vec_ingest` (the product
//! insert/flush path), dim 768 by `vec_materialize` (streaming
//! writer for the store's own formats — the product flush OOMs
//! this VM inside the store's commit serialisation; both facts
//! are documented in the bench doc).

use std::path::{Path, PathBuf};
use std::time::Instant;

use rulite_columns::{gen_embeddings, VectorColumn, EMBED_SEED};
use rulite_index::{nearest_k, NearestK, Neighbor, VectorMetric};
use rulite_kernels::{cmp_eq, select_indices, PredSpec};
use rulite_vec::{MetaFilter, Predicate, VecStore};

const N: usize = 1_000_000;
const K: usize = 10;
const ROUNDS: usize = 11;

fn median_ms(mut times: Vec<f64>) -> f64 {
    times.sort_by(|a, b| a.total_cmp(b));
    times[times.len() / 2]
}

fn time_rounds<T: PartialEq + std::fmt::Debug>(
    rounds: usize,
    mut f: impl FnMut() -> T,
    expect: &T,
) -> f64 {
    for _ in 0..2 {
        assert_eq!(&f(), expect, "warmup result diverged");
    }
    let mut times = Vec::with_capacity(rounds);
    for _ in 0..rounds {
        let t = Instant::now();
        let out = f();
        times.push(t.elapsed().as_secs_f64() * 1e3);
        assert_eq!(&out, expect, "timed result diverged");
    }
    median_ms(times)
}

fn dir_size(dir: &Path) -> u64 {
    let mut total = 0;
    for e in std::fs::read_dir(dir).unwrap() {
        total += e.unwrap().metadata().unwrap().len();
    }
    total
}

fn fmt_qps(ms: f64) -> String {
    format!("{:.2}", 1e3 / ms)
}

fn bench_dir(dim: usize, n: usize) -> PathBuf {
    let suffix = if n == N {
        String::new()
    } else {
        format!("-{n}")
    };
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(format!("../../target/vec-bench-{dim}{suffix}"))
}

fn ref_path(dim: usize, n: usize) -> PathBuf {
    let suffix = if n == N {
        String::new()
    } else {
        format!("-{n}")
    };
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join(format!("../../target/vec-bench-{dim}{suffix}-ref.txt"))
}

/// BEFORE results + reference neighbour lists, serialised as
/// text: one `key value` per line; neighbour lists are
/// comma-separated `row:distance_bits` pairs.
struct BeforeData {
    plain_ms: f64,
    filt_ms: f64,
    cos_ms: Option<f64>,
    plain: Vec<(u32, u64)>,
    filt: Vec<(u32, u64)>,
    cos: Option<Vec<(u32, u64)>>,
}

fn pairs(ns: &[Neighbor]) -> Vec<(u32, u64)> {
    ns.iter().map(|n| (n.row, n.distance.to_bits())).collect()
}

fn fmt_pairs(p: &[(u32, u64)]) -> String {
    p.iter()
        .map(|(r, b)| format!("{r}:{b}"))
        .collect::<Vec<_>>()
        .join(",")
}

fn parse_pairs(s: &str) -> Vec<(u32, u64)> {
    s.split(',')
        .filter(|t| !t.is_empty())
        .map(|t| {
            let (r, b) = t.split_once(':').unwrap();
            (r.parse().unwrap(), b.parse().unwrap())
        })
        .collect()
}

impl BeforeData {
    fn save(&self, dim: usize, n: usize) {
        let mut s = format!(
            "plain_ms {}\nfilt_ms {}\nplain {}\nfilt {}\n",
            self.plain_ms,
            self.filt_ms,
            fmt_pairs(&self.plain),
            fmt_pairs(&self.filt)
        );
        if let (Some(ms), Some(p)) = (self.cos_ms, &self.cos) {
            s.push_str(&format!("cos_ms {ms}\ncos {}\n", fmt_pairs(p)));
        }
        std::fs::write(ref_path(dim, n), s).unwrap();
    }
    fn load(dim: usize, n: usize) -> BeforeData {
        let text = std::fs::read_to_string(ref_path(dim, n))
            .expect("ref file missing — run `before` first");
        let mut d = BeforeData {
            plain_ms: 0.0,
            filt_ms: 0.0,
            cos_ms: None,
            plain: vec![],
            filt: vec![],
            cos: None,
        };
        for line in text.lines() {
            let (k, v) = line.split_once(' ').unwrap();
            match k {
                "plain_ms" => d.plain_ms = v.parse().unwrap(),
                "filt_ms" => d.filt_ms = v.parse().unwrap(),
                "cos_ms" => d.cos_ms = Some(v.parse().unwrap()),
                "plain" => d.plain = parse_pairs(v),
                "filt" => d.filt = parse_pairs(v),
                "cos" => d.cos = Some(parse_pairs(v)),
                _ => panic!("bad ref line {line}"),
            }
        }
        d
    }
}

fn before_phase(dim: usize, n: usize, with_cosine: bool) -> BeforeData {
    let query = gen_embeddings(1, dim, EMBED_SEED ^ 0x51EED).row(0).to_vec();
    let cat: Vec<f64> = (0..n).map(|i| (i % 16) as f64).collect();
    let col: VectorColumn = gen_embeddings(n, dim, EMBED_SEED);
    let frame = |metric: VectorMetric, filter: Option<Vec<u32>>| NearestK {
        vector_col: 0,
        query: query.clone(),
        k: K,
        metric,
        filter,
    };
    let plain_ref = nearest_k(&col, &frame(VectorMetric::L2Squared, None)).unwrap();
    let plain_ms = time_rounds(
        ROUNDS,
        || nearest_k(&col, &frame(VectorMetric::L2Squared, None)).unwrap(),
        &plain_ref,
    );
    let sel = select_indices(
        &[PredSpec {
            col: &cat,
            cmp: cmp_eq,
            thr: 3.0,
        }],
        n,
    );
    assert_eq!(sel.len(), n / 16);
    let filt_ref = nearest_k(&col, &frame(VectorMetric::L2Squared, Some(sel.clone()))).unwrap();
    let filt_ms = time_rounds(
        ROUNDS,
        || {
            let s = select_indices(
                &[PredSpec {
                    col: &cat,
                    cmp: cmp_eq,
                    thr: 3.0,
                }],
                n,
            );
            nearest_k(&col, &frame(VectorMetric::L2Squared, Some(s))).unwrap()
        },
        &filt_ref,
    );
    let (cos_ms, cos) = if with_cosine {
        let r = nearest_k(&col, &frame(VectorMetric::Cosine, None)).unwrap();
        (
            Some(time_rounds(
                ROUNDS,
                || nearest_k(&col, &frame(VectorMetric::Cosine, None)).unwrap(),
                &r,
            )),
            Some(pairs(&r)),
        )
    } else {
        (None, None)
    };
    BeforeData {
        plain_ms,
        filt_ms,
        cos_ms,
        plain: pairs(&plain_ref),
        filt: pairs(&filt_ref),
        cos,
    }
}

fn after_phase(dim: usize, n: usize, with_cosine: bool, before: &BeforeData) {
    let query = gen_embeddings(1, dim, EMBED_SEED ^ 0x51EED).row(0).to_vec();
    let dir = bench_dir(dim, n);
    assert!(dir.exists(), "bench store missing at {}", dir.display());
    let store = VecStore::open(&dir).unwrap();
    let coll = store.collection("bench").expect("bench collection");
    assert_eq!(coll.len(), n, "bench store row count");
    let coll_cos = if with_cosine {
        Some(store.collection("bench_cos").expect("bench_cos collection"))
    } else {
        None
    };
    let bytes = dir_size(&dir);

    // AFTER external id = BEFORE row + 1 by construction of both
    // store builders; distances must match bit-for-bit.
    let expect = |p: &[(u32, u64)]| -> Vec<(u64, u64)> {
        p.iter().map(|&(r, b)| (r as u64 + 1, b)).collect()
    };
    let as_pairs = |hits: &[rulite_vec::Hit]| -> Vec<(u64, u64)> {
        hits.iter().map(|h| (h.id, h.distance.to_bits())).collect()
    };

    let expect_plain = expect(&before.plain);
    assert_eq!(
        as_pairs(&coll.search(&query, K, None).unwrap()),
        expect_plain,
        "AFTER unfiltered != BEFORE"
    );
    let after_plain = time_rounds(
        ROUNDS,
        || as_pairs(&coll.search(&query, K, None).unwrap()),
        &expect_plain,
    );

    let filter = [MetaFilter {
        column: "cat".into(),
        pred: Predicate::Eq,
        threshold: 3.0,
    }];
    let expect_filt = expect(&before.filt);
    assert_eq!(
        as_pairs(&coll.search(&query, K, Some(&filter)).unwrap()),
        expect_filt,
        "AFTER filtered != BEFORE"
    );
    let after_filt = time_rounds(
        ROUNDS,
        || as_pairs(&coll.search(&query, K, Some(&filter)).unwrap()),
        &expect_filt,
    );

    let after_cos = coll_cos.as_ref().map(|c| {
        let expect_cos = expect(before.cos.as_ref().unwrap());
        assert_eq!(
            as_pairs(&c.search(&query, K, None).unwrap()),
            expect_cos,
            "AFTER cosine != BEFORE"
        );
        time_rounds(
            ROUNDS,
            || as_pairs(&c.search(&query, K, None).unwrap()),
            &expect_cos,
        )
    });

    drop(coll);
    drop(coll_cos);
    drop(store);
    let t_open = Instant::now();
    let store2 = VecStore::open(&dir).unwrap();
    let open_s = t_open.elapsed().as_secs_f64();
    let coll2 = store2.collection("bench").unwrap();
    assert_eq!(
        as_pairs(&coll2.search(&query, K, None).unwrap()),
        expect_plain,
        "post-reopen search diverged"
    );
    drop(store2);

    let ovh = |b: f64, a: f64| format!("{:+.1}%", (a / b - 1.0) * 100.0);
    println!("\n## dim {dim} (N = {n}, k = {K})");
    println!("| path | BEFORE ms | BEFORE q/s | AFTER ms | AFTER q/s | overhead |");
    println!("|---|---:|---:|---:|---:|---:|");
    println!(
        "| L2 unfiltered | {:.3} | {} | {after_plain:.3} | {} | {} |",
        before.plain_ms,
        fmt_qps(before.plain_ms),
        fmt_qps(after_plain),
        ovh(before.plain_ms, after_plain)
    );
    println!(
        "| L2 filtered (cat=3, {} rows) | {:.3} | {} | {after_filt:.3} | {} | {} |",
        n / 16,
        before.filt_ms,
        fmt_qps(before.filt_ms),
        fmt_qps(after_filt),
        ovh(before.filt_ms, after_filt)
    );
    if let (Some(b), Some(a)) = (before.cos_ms, after_cos) {
        println!(
            "| Cosine unfiltered | {b:.3} | {} | {a:.3} | {} | {} |",
            fmt_qps(b),
            fmt_qps(a),
            ovh(b, a)
        );
    }
    println!("store on disk: {bytes} bytes · reopen (verify + load): {open_s:.2} s");
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mode = args.get(1).map(|s| s.as_str()).unwrap_or("all");
    let dim: usize = args.get(2).map(|s| s.parse().expect("dim")).unwrap_or(128);
    let n: usize = args.get(3).map(|s| s.parse().expect("n")).unwrap_or(N);
    let with_cosine = dim == 128;
    println!("# rulite-vec Slice 1 bench — BEFORE (raw NearestK frame) vs AFTER (rulite-vec)");
    println!(
        "medians of {ROUNDS} rounds after 2 warmups; AFTER asserted bit-exact vs BEFORE per round"
    );
    match mode {
        "before" => {
            let d = before_phase(dim, n, with_cosine);
            d.save(dim, n);
            println!(
                "BEFORE dim {dim}: plain {:.3} ms · filtered {:.3} ms · cosine {} · ref saved",
                d.plain_ms,
                d.filt_ms,
                d.cos_ms
                    .map(|m| format!("{m:.3} ms"))
                    .unwrap_or_else(|| "n/a".into())
            );
        }
        "after" => {
            let d = BeforeData::load(dim, n);
            after_phase(dim, n, with_cosine, &d);
        }
        "all" => {
            let d = before_phase(dim, n, with_cosine);
            after_phase(dim, n, with_cosine, &d);
        }
        _ => panic!("mode must be all|before|after"),
    }
}
