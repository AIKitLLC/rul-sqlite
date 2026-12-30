//! Reproducible benchmark harness for `ColumnZoneMap::build` (1M `f64`),
//! `IvfIndex::search`, and `vector::{nearest_k, nearest_k_with_schedule, nearest_k_le_bytes}`.
//!
//! Uses only the public API of `rulite-index` and `rulite-columns` so the exact
//! same binary source compiles against both BEFORE (`3e0ae84`) and AFTER revisions.
//!
//! Usage:
//!   RUSTFLAGS="-C target-cpu=native" CARGO_TARGET_DIR=... cargo run --release \
//!     -p rulite-index --example pruning_topk_bench -- [case] [iters]
//!
//! Cases:
//!   all (default), zonemap-all, zm-random, zm-ascending, zm-nan-sparse,
//!   zm-all-nan, zm-neg-zero, zm-pos-neg-inf,
//!   topk-all, vec-1t-k10-l2, vec-1t-k10-cos, vec-1t-k16k-l2, vec-1t-k16k-cos,
//!   vec-1t-k32k-l2, vec-1t-k64k-l2, vec-mt-k10-l2, vec-mt-k16k-l2,
//!   vec-mt-k16k-cos, vec-le-k10-l2, vec-le-k16k-l2,
//!   ivf-all, ivf-p1-k10, ivf-p1-k16k, ivf-p4-k16k, ivf-p4-k10-filt, ivf-p16-k10

use std::alloc::{GlobalAlloc, Layout, System};
use std::hint::black_box;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use rulite_columns::{gen_embeddings, SplitMix64, VectorColumn, EMBED_SEED};
use rulite_index::vector::nearest_k_with_schedule;
use rulite_index::{
    nearest_k, nearest_k_le_bytes, ColumnZoneMap, IvfIndex, IvfParams, NearestK, Neighbor,
    VectorMetric,
};

struct CountingAlloc;

static ALLOC_COUNT: AtomicUsize = AtomicUsize::new(0);
static REALLOC_COUNT: AtomicUsize = AtomicUsize::new(0);
static ALLOC_BYTES: AtomicUsize = AtomicUsize::new(0);
static LIVE_BYTES: AtomicUsize = AtomicUsize::new(0);
static PEAK_LIVE_BYTES: AtomicUsize = AtomicUsize::new(0);
static BASE_LIVE_BYTES: AtomicUsize = AtomicUsize::new(0);

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

fn update_peak(now: usize) {
    let mut prev = PEAK_LIVE_BYTES.load(Ordering::Relaxed);
    while now > prev {
        match PEAK_LIVE_BYTES.compare_exchange_weak(prev, now, Ordering::Relaxed, Ordering::Relaxed)
        {
            Ok(_) => break,
            Err(x) => prev = x,
        }
    }
}

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
        ALLOC_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
        let now = LIVE_BYTES.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
        update_peak(now);
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE_BYTES.fetch_sub(layout.size(), Ordering::Relaxed);
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        REALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
        if new_size >= layout.size() {
            let delta = new_size - layout.size();
            ALLOC_BYTES.fetch_add(delta, Ordering::Relaxed);
            let now = LIVE_BYTES.fetch_add(delta, Ordering::Relaxed) + delta;
            update_peak(now);
        } else {
            LIVE_BYTES.fetch_sub(layout.size() - new_size, Ordering::Relaxed);
        }
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[derive(Clone, Copy, Debug)]
struct AllocSnap {
    allocs: usize,
    reallocs: usize,
    bytes: usize,
    peak_delta: usize,
}

fn reset_alloc() {
    ALLOC_COUNT.store(0, Ordering::SeqCst);
    REALLOC_COUNT.store(0, Ordering::SeqCst);
    ALLOC_BYTES.store(0, Ordering::SeqCst);
    let cur = LIVE_BYTES.load(Ordering::SeqCst);
    BASE_LIVE_BYTES.store(cur, Ordering::SeqCst);
    PEAK_LIVE_BYTES.store(cur, Ordering::SeqCst);
}

fn read_alloc() -> AllocSnap {
    let base = BASE_LIVE_BYTES.load(Ordering::SeqCst);
    let peak = PEAK_LIVE_BYTES.load(Ordering::SeqCst);
    AllocSnap {
        allocs: ALLOC_COUNT.load(Ordering::SeqCst),
        reallocs: REALLOC_COUNT.load(Ordering::SeqCst),
        bytes: ALLOC_BYTES.load(Ordering::SeqCst),
        peak_delta: peak.saturating_sub(base),
    }
}

#[derive(Clone, Copy)]
struct Stats {
    min_us: f64,
    med_us: f64,
    p95_us: f64,
    max_us: f64,
}

fn summarize(mut samples_us: Vec<f64>) -> Stats {
    samples_us.sort_by(f64::total_cmp);
    let n = samples_us.len();
    let med_us = if n % 2 == 1 {
        samples_us[n / 2]
    } else {
        0.5 * (samples_us[n / 2 - 1] + samples_us[n / 2])
    };
    let p95_idx = ((n - 1) * 95) / 100;
    Stats {
        min_us: samples_us[0],
        med_us,
        p95_us: samples_us[p95_idx],
        max_us: samples_us[n - 1],
    }
}

fn fnv_u64(mut h: u64, v: u64) -> u64 {
    for b in v.to_le_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

fn hash_zm(zm: &ColumnZoneMap) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    h = fnv_u64(h, zm.n as u64);
    for (&mn, &mx) in zm.mins.iter().zip(zm.maxs.iter()) {
        // Canonicalize NaN payloads to a single bit pattern.
        let mn_b = if mn.is_nan() {
            f64::NAN.to_bits()
        } else {
            mn.to_bits()
        };
        let mx_b = if mx.is_nan() {
            f64::NAN.to_bits()
        } else {
            mx.to_bits()
        };
        h = fnv_u64(h, mn_b);
        h = fnv_u64(h, mx_b);
    }
    h
}

fn hash_neighbors(out: &[Neighbor]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    h = fnv_u64(h, out.len() as u64);
    for nb in out {
        h = fnv_u64(h, u64::from(nb.row));
        h = fnv_u64(h, nb.distance.to_bits());
    }
    h
}

fn print_row(name: &str, st: Stats, al: AllocSnap, extra: usize, hash: u64) {
    println!(
        "{name:<22} med={:>9.2}us min={:>9.2}us p95={:>9.2}us max={:>9.2}us allocs={:>4} reallocs={:>3} bytes={:>10} peak={:>10} len={:>6} fnv={hash:#018x}",
        st.med_us, st.min_us, st.p95_us, st.max_us, al.allocs, al.reallocs, al.bytes, al.peak_delta, extra
    );
}

fn bench_zonemap(name: &str, col: &[f64], iters: usize) {
    // Warmup + allocation measurement (one cold-counter pass).
    let warm = ColumnZoneMap::build(black_box(col));
    black_box(&warm);
    drop(warm);

    reset_alloc();
    let probe = ColumnZoneMap::build(black_box(col));
    let al = read_alloc();
    let hash = hash_zm(&probe);
    let tiles = probe.tiles();
    drop(probe);

    let mut samples = Vec::with_capacity(iters);
    for _ in 0..iters {
        let t0 = Instant::now();
        let zm = ColumnZoneMap::build(black_box(col));
        let dt = t0.elapsed().as_secs_f64() * 1_000_000.0;
        black_box(zm.tiles());
        samples.push(dt);
    }
    print_row(name, summarize(samples), al, tiles, hash);
}

fn make_zm_col(kind: &str, n: usize) -> Vec<f64> {
    match kind {
        "random" => {
            let mut rng = SplitMix64(0x5EED_0488_0001);
            (0..n)
                .map(|_| ((rng.next_u64() as i64) as f64) * 1e-12)
                .collect()
        }
        "ascending" => (0..n).map(|i| i as f64 * 0.25).collect(),
        "nan-sparse" => {
            let mut v: Vec<f64> = (0..n).map(|i| (i % 10_000) as f64).collect();
            for i in (500..n).step_by(1024) {
                v[i] = f64::NAN;
            }
            v
        }
        "all-nan" => vec![f64::NAN; n],
        "neg-zero" => (0..n)
            .map(|i| {
                if i % 3 == 0 {
                    -0.0
                } else if i % 3 == 1 {
                    0.0
                } else {
                    (i % 17) as f64 - 8.0
                }
            })
            .collect(),
        "pos-neg-inf" => (0..n)
            .map(|i| match i % 257 {
                0 => f64::NEG_INFINITY,
                128 => f64::INFINITY,
                _ => (i as f64) - 500_000.0,
            })
            .collect(),
        _ => panic!("unknown zonemap kind: {kind}"),
    }
}

fn pack_le_bytes(col: &VectorColumn) -> Vec<u8> {
    let mut raw = Vec::with_capacity(col.len() * col.dim() * 4);
    for r in 0..col.len() {
        for &v in col.row(r) {
            raw.extend_from_slice(&v.to_le_bytes());
        }
    }
    raw
}

fn bench_fn<F>(name: &str, iters: usize, mut f: F)
where
    F: FnMut() -> Vec<Neighbor>,
{
    let warm = f();
    black_box(&warm);
    drop(warm);

    reset_alloc();
    let probe = f();
    let al = read_alloc();
    let hash = hash_neighbors(&probe);
    let len = probe.len();
    drop(probe);

    let mut samples = Vec::with_capacity(iters);
    for _ in 0..iters {
        let t0 = Instant::now();
        let out = f();
        let dt = t0.elapsed().as_secs_f64() * 1_000_000.0;
        black_box(out.len());
        samples.push(dt);
    }
    print_row(name, summarize(samples), al, len, hash);
}

fn run_zm_case(case: &str, iters: usize) {
    let n = 1_000_000;
    let kinds: &[&str] = match case {
        "zonemap-all" => &[
            "random",
            "ascending",
            "nan-sparse",
            "all-nan",
            "neg-zero",
            "pos-neg-inf",
        ],
        "zm-random" => &["random"],
        "zm-ascending" => &["ascending"],
        "zm-nan-sparse" => &["nan-sparse"],
        "zm-all-nan" => &["all-nan"],
        "zm-neg-zero" => &["neg-zero"],
        "zm-pos-neg-inf" => &["pos-neg-inf"],
        _ => return,
    };
    for &kind in kinds {
        let col = make_zm_col(kind, n);
        let label = format!("zm-{kind}");
        bench_zonemap(&label, &col, iters);
    }
}

fn run_vec_case(case: &str, iters: usize) {
    let n = 32_000;
    let dim = 64;
    let col = gen_embeddings(n, dim, EMBED_SEED);
    let query = gen_embeddings(1, dim, EMBED_SEED ^ 0x51EED).row(0).to_vec();
    let run_all = case == "topk-all";

    let raw = if run_all || case.starts_with("vec-le-") {
        Some(pack_le_bytes(&col))
    } else {
        None
    };

    let mk_q = |k: usize, metric: VectorMetric| NearestK {
        vector_col: 0,
        query: query.clone(),
        k,
        metric,
        filter: None,
    };

    if run_all || case == "vec-1t-k10-l2" {
        let q = mk_q(10, VectorMetric::L2Squared);
        bench_fn("vec-1t-k10-l2", iters, || {
            nearest_k_with_schedule(black_box(&col), black_box(&q), 1, n).unwrap()
        });
    }
    if run_all || case == "vec-1t-k10-cos" {
        let q = mk_q(10, VectorMetric::Cosine);
        bench_fn("vec-1t-k10-cos", iters, || {
            nearest_k_with_schedule(black_box(&col), black_box(&q), 1, n).unwrap()
        });
    }
    if run_all || case == "vec-1t-k16k-l2" {
        let q = mk_q(16_000, VectorMetric::L2Squared);
        bench_fn("vec-1t-k16k-l2", iters, || {
            nearest_k_with_schedule(black_box(&col), black_box(&q), 1, n).unwrap()
        });
    }
    if run_all || case == "vec-1t-k16k-cos" {
        let q = mk_q(16_000, VectorMetric::Cosine);
        bench_fn("vec-1t-k16k-cos", iters, || {
            nearest_k_with_schedule(black_box(&col), black_box(&q), 1, n).unwrap()
        });
    }
    if run_all || case == "vec-1t-k32k-l2" {
        let q = mk_q(32_000, VectorMetric::L2Squared);
        bench_fn("vec-1t-k32k-l2", iters, || {
            nearest_k_with_schedule(black_box(&col), black_box(&q), 1, n).unwrap()
        });
    }
    if run_all || case == "vec-1t-k64k-l2" {
        let q = mk_q(64_000, VectorMetric::L2Squared);
        bench_fn("vec-1t-k64k-l2", iters, || {
            nearest_k_with_schedule(black_box(&col), black_box(&q), 1, n).unwrap()
        });
    }
    if run_all || case == "vec-mt-k10-l2" {
        let q = mk_q(10, VectorMetric::L2Squared);
        bench_fn("vec-mt-k10-l2", iters, || {
            nearest_k(black_box(&col), black_box(&q)).unwrap()
        });
    }
    if run_all || case == "vec-mt-k16k-l2" {
        let q = mk_q(16_000, VectorMetric::L2Squared);
        bench_fn("vec-mt-k16k-l2", iters, || {
            nearest_k(black_box(&col), black_box(&q)).unwrap()
        });
    }
    if run_all || case == "vec-mt-k16k-cos" {
        let q = mk_q(16_000, VectorMetric::Cosine);
        bench_fn("vec-mt-k16k-cos", iters, || {
            nearest_k(black_box(&col), black_box(&q)).unwrap()
        });
    }
    if run_all || case == "vec-le-k10-l2" {
        let q = mk_q(10, VectorMetric::L2Squared);
        let bytes = raw.as_ref().unwrap();
        bench_fn("vec-le-k10-l2", iters, || {
            nearest_k_le_bytes(n, dim, black_box(bytes), black_box(&q)).unwrap()
        });
    }
    if run_all || case == "vec-le-k16k-l2" {
        let q = mk_q(16_000, VectorMetric::L2Squared);
        let bytes = raw.as_ref().unwrap();
        bench_fn("vec-le-k16k-l2", iters, || {
            nearest_k_le_bytes(n, dim, black_box(bytes), black_box(&q)).unwrap()
        });
    }
}

fn run_ivf_case(case: &str, iters: usize) {
    let n = 32_000;
    let dim = 64;
    let col = gen_embeddings(n, dim, EMBED_SEED);
    let query = gen_embeddings(1, dim, EMBED_SEED ^ 0x51EED).row(0).to_vec();
    let idx = IvfIndex::build(
        &col,
        IvfParams {
            nlist: 64,
            seed: 42,
            max_iters: 10,
            train_sample: 4_096,
        },
    )
    .unwrap();
    let run_all = case == "ivf-all";
    let filt: Vec<u32> = (0..n as u32).step_by(10).collect();

    if run_all || case == "ivf-p1-k10" {
        let q = NearestK {
            vector_col: 0,
            query: query.clone(),
            k: 10,
            metric: VectorMetric::L2Squared,
            filter: None,
        };
        bench_fn("ivf-p1-k10", iters, || {
            idx.search(black_box(&col), black_box(&q), 1).unwrap()
        });
    }
    if run_all || case == "ivf-p1-k16k" {
        let q = NearestK {
            vector_col: 0,
            query: query.clone(),
            k: 16_000,
            metric: VectorMetric::L2Squared,
            filter: None,
        };
        bench_fn("ivf-p1-k16k", iters, || {
            idx.search(black_box(&col), black_box(&q), 1).unwrap()
        });
    }
    if run_all || case == "ivf-p4-k16k" {
        let q = NearestK {
            vector_col: 0,
            query: query.clone(),
            k: 16_000,
            metric: VectorMetric::L2Squared,
            filter: None,
        };
        bench_fn("ivf-p4-k16k", iters, || {
            idx.search(black_box(&col), black_box(&q), 4).unwrap()
        });
    }
    if run_all || case == "ivf-p4-k10-filt" {
        let q = NearestK {
            vector_col: 0,
            query: query.clone(),
            k: 10,
            metric: VectorMetric::L2Squared,
            filter: Some(filt.clone()),
        };
        bench_fn("ivf-p4-k10-filt", iters, || {
            idx.search(black_box(&col), black_box(&q), 4).unwrap()
        });
    }
    if run_all || case == "ivf-p16-k10" {
        let q = NearestK {
            vector_col: 0,
            query: query.clone(),
            k: 10,
            metric: VectorMetric::L2Squared,
            filter: None,
        };
        bench_fn("ivf-p16-k10", iters, || {
            idx.search(black_box(&col), black_box(&q), 16).unwrap()
        });
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let case = args.get(1).map(String::as_str).unwrap_or("all");
    let iters: usize = args
        .get(2)
        .and_then(|s| s.parse().ok())
        .unwrap_or(11)
        .max(1);

    println!("case={case} iters={iters}");
    match case {
        "all" => {
            run_zm_case("zonemap-all", iters);
            run_vec_case("topk-all", iters);
            run_ivf_case("ivf-all", iters);
        }
        c if c == "zonemap-all" || c.starts_with("zm-") => run_zm_case(c, iters),
        c if c == "topk-all" || c.starts_with("vec-") => run_vec_case(c, iters),
        c if c == "ivf-all" || c.starts_with("ivf-") => run_ivf_case(c, iters),
        other => panic!("unknown case: {other}"),
    }
}
