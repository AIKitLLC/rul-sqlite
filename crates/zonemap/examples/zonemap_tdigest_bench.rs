#![allow(clippy::neg_cmp_op_on_partial_ord)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::hint::black_box;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use rulite_zonemap::{
    tdigest::td_capacity, TDigest, ZoneMap, FLAG_ALL_NOT_NULL, FLAG_ASC, FLAG_DESC, FLAG_HAS_NAN,
    FLAG_HAS_NEG_INF, FLAG_HAS_NEG_ZERO, FLAG_HAS_POS_INF,
};

struct CountingAlloc;

static ALLOC_COUNT: AtomicUsize = AtomicUsize::new(0);
static REALLOC_COUNT: AtomicUsize = AtomicUsize::new(0);
static ALLOC_BYTES: AtomicUsize = AtomicUsize::new(0);
static LIVE_BYTES: AtomicUsize = AtomicUsize::new(0);
static PEAK_LIVE_BYTES: AtomicUsize = AtomicUsize::new(0);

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
    peak_live: usize,
}

fn reset_alloc_counters() {
    ALLOC_COUNT.store(0, Ordering::SeqCst);
    REALLOC_COUNT.store(0, Ordering::SeqCst);
    ALLOC_BYTES.store(0, Ordering::SeqCst);
    let cur = LIVE_BYTES.load(Ordering::SeqCst);
    PEAK_LIVE_BYTES.store(cur, Ordering::SeqCst);
}

fn read_alloc_counters() -> AllocSnap {
    AllocSnap {
        allocs: ALLOC_COUNT.load(Ordering::SeqCst),
        reallocs: REALLOC_COUNT.load(Ordering::SeqCst),
        bytes: ALLOC_BYTES.load(Ordering::SeqCst),
        peak_live: PEAK_LIVE_BYTES.load(Ordering::SeqCst),
    }
}

struct Rng(u64);
impl Rng {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
}

// ============================================================================
// Naive BEFORE references (3-way total-order per-lane `seen`-flag ZoneMap,
// and copy-per-add T-Digest)
// ============================================================================

#[inline(never)]
fn naive_total_cmp(a: f64, b: f64) -> i8 {
    let a_nan = a.is_nan();
    let b_nan = b.is_nan();
    if a_nan && b_nan {
        0
    } else if a_nan {
        1
    } else if b_nan {
        -1
    } else {
        let ca = if a == 0.0 { 0.0 } else { a };
        let cb = if b == 0.0 { 0.0 } else { b };
        if ca < cb {
            -1
        } else if ca > cb {
            1
        } else {
            0
        }
    }
}

fn naive_zone_f64(values: &[f64], bitmap: Option<&[u64]>) -> ZoneMap {
    let mut mn = f64::INFINITY;
    let mut mx = f64::NEG_INFINITY;
    let mut finite_count = 0u64;
    let mut null_count = 0u64;
    let mut nan_count = 0u64;
    let mut inf_count = 0u64;
    let mut flags = 0u8;
    let mut seen = false;
    let mut prev = 0.0f64;
    let mut asc = true;
    let mut desc = true;

    for (i, &raw) in values.iter().enumerate() {
        if let Some(bm) = bitmap {
            if (bm[i >> 6] >> (i & 63)) & 1 == 0 {
                null_count += 1;
                asc = false;
                desc = false;
                continue;
            }
        }
        if raw.to_bits() == 0x8000_0000_0000_0000 {
            flags |= FLAG_HAS_NEG_ZERO;
        }
        let cx = if raw == 0.0 { 0.0 } else { raw };
        if seen {
            asc = asc && naive_total_cmp(prev, cx) <= 0;
            desc = desc && naive_total_cmp(prev, cx) >= 0;
        }
        if cx.is_nan() {
            nan_count += 1;
            flags |= FLAG_HAS_NAN;
        } else if !cx.is_finite() {
            inf_count += 1;
            flags |= if cx > 0.0 {
                FLAG_HAS_POS_INF
            } else {
                FLAG_HAS_NEG_INF
            };
        } else {
            if finite_count == 0 {
                mn = cx;
                mx = cx;
            } else {
                if cx < mn {
                    mn = cx;
                }
                if cx > mx {
                    mx = cx;
                }
            }
            finite_count += 1;
        }
        seen = true;
        prev = cx;
    }

    if null_count == 0 {
        flags |= FLAG_ALL_NOT_NULL;
        if asc {
            flags |= FLAG_ASC;
        }
        if desc {
            flags |= FLAG_DESC;
        }
    }
    ZoneMap {
        min: mn,
        max: mx,
        finite_count,
        null_count,
        nan_count,
        inf_count,
        flags,
    }
}

fn naive_zone_f32(values: &[f32], bitmap: Option<&[u64]>) -> ZoneMap {
    // Matches pre-`12e71eda` F32 staging overhead (allocating widened f64 buffer before scanning).
    let widened: Vec<f64> = values.iter().map(|&v| v as f64).collect();
    naive_zone_f64(&widened, bitmap)
}

#[derive(Clone)]
struct NaiveTD {
    compression: usize,
    cap: usize,
    finite_n: u64,
    neg_inf: u64,
    pos_inf: u64,
    min: f64,
    max: f64,
    points: Vec<(f64, f64)>,
}

fn ref_mass(w: f64) -> f64 {
    if w < 0.0 {
        -w
    } else {
        w
    }
}

fn ref_interp(a: f64, b: f64, t: f64) -> f64 {
    if !(t > 0.0) {
        a
    } else if !(t < 1.0) {
        b
    } else if a < 0.0 && b > 0.0 {
        a * (1.0 - t) + b * t
    } else {
        let x = a + (b - a) * t;
        if x < a {
            a
        } else if x > b {
            b
        } else {
            x
        }
    }
}

fn ref_log(mut x: f64) -> f64 {
    let mut e = 0i64;
    while x < 0.75 {
        x *= 2.0;
        e -= 1;
    }
    while !(x < 1.5) {
        x *= 0.5;
        e += 1;
    }
    let r = (x - 1.0) / (x + 1.0);
    let r2 = r * r;
    let mut term = r;
    let mut sum = 0.0;
    let mut i = 1i64;
    while i <= 25 {
        sum += term / (i as f64);
        term *= r2;
        i += 2;
    }
    2.0 * sum + (e as f64) * std::f64::consts::LN_2
}

fn ref_cluster(xs: &[(f64, f64)], total: f64, norm: f64, protect: f64) -> Vec<(f64, f64)> {
    if xs.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let (mut x, mut weight) = xs[0];
    let mut before = 0.0;
    for &(mean, next_w) in &xs[1..] {
        let w = ref_mass(weight);
        let mass = ref_mass(next_w);
        let combined = w + mass;
        let q0 = before / total;
        let q1 = (before + combined) / total;
        let limit_a = norm * (q0 * (1.0 - q0));
        let limit_b = norm * (q1 * (1.0 - q1));
        let ratio = combined / total;
        let atom_w = weight > 1.0 && !(weight < protect);
        let atom_n = next_w > 1.0 && !(next_w < protect);
        if x == mean {
            weight = if weight < 0.0 || next_w < 0.0 {
                -combined
            } else {
                combined
            };
        } else if !atom_w && !atom_n && !(ratio > limit_a) && !(ratio > limit_b) {
            x = ref_interp(x, mean, mass / combined);
            weight = -combined;
        } else {
            out.push((x, weight));
            x = mean;
            weight = next_w;
            before += w;
        }
    }
    out.push((x, weight));
    out
}

fn ref_compress(mut xs: Vec<(f64, f64)>, total: f64, compression: usize) -> Vec<(f64, f64)> {
    let cap = td_capacity(compression);
    xs.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap());
    let grouped = ref_cluster(&xs, total, 0.0, 0.0);
    if grouped.len() <= cap && grouped.iter().all(|c| c.1 > 0.0) {
        return grouped;
    }
    let c = compression as f64;
    let r = total / c;
    let norm = (24.0 + 4.0 * if r > 1.0 { ref_log(r) } else { 0.0 }) / c;
    let protected = ref_cluster(&grouped, total, norm, r * 0.25);
    if protected.len() <= cap {
        return protected;
    }
    let mut unprotected = ref_cluster(&grouped, total, norm, f64::INFINITY);
    while unprotected.len() > cap {
        let mut coalesced = Vec::with_capacity(unprotected.len() / 2 + 2);
        coalesced.push(unprotected[0]);
        let mut idx = 1;
        let mut rem = unprotected.len() - 1;
        while rem > 2 {
            let a = unprotected[idx];
            let b = unprotected[idx + 1];
            let wb = ref_mass(b.1);
            let weight = ref_mass(a.1) + wb;
            coalesced.push((ref_interp(a.0, b.0, wb / weight), -weight));
            idx += 2;
            rem -= 2;
        }
        coalesced.extend_from_slice(&unprotected[idx..]);
        unprotected = coalesced;
    }
    unprotected
}

fn naive_td_build(values: &[f64], compression: usize) -> NaiveTD {
    let cap = td_capacity(compression);
    let mut td = NaiveTD {
        compression,
        cap,
        finite_n: 0,
        neg_inf: 0,
        pos_inf: 0,
        min: 0.0,
        max: 0.0,
        points: Vec::with_capacity(cap),
    };
    for &raw in values {
        let mut next = td.clone(); // full sketch copy per add (pre-ba4a9b1f)
        if !raw.is_finite() {
            if raw < 0.0 {
                next.neg_inf += 1;
            } else {
                next.pos_inf += 1;
            }
            td = next;
            continue;
        }
        let x = if raw == 0.0 { 0.0 } else { raw };
        let total = next.finite_n + 1;
        if next.points.is_empty() || x < next.min {
            next.min = x;
        }
        if next.points.is_empty() || x > next.max {
            next.max = x;
        }
        next.finite_n = total;
        if next.points.len() < next.cap {
            next.points.push((x, 1.0));
        } else {
            let mut combined = Vec::with_capacity(next.points.len() + 1);
            combined.push((x, 1.0));
            combined.extend_from_slice(&next.points);
            next.points = ref_compress(combined, total as f64, next.compression);
        }
        td = next;
    }
    td
}

#[derive(Clone, Copy)]
struct Stats {
    median_ns: f64,
    min_ns: f64,
    max_ns: f64,
    p95_ns: f64,
}

fn stats(samples: &mut [f64]) -> Stats {
    samples.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let n = samples.len();
    let median_ns = if n % 2 == 1 {
        samples[n / 2]
    } else {
        0.5 * (samples[n / 2 - 1] + samples[n / 2])
    };
    let p95_idx = ((n - 1) as f64 * 0.95).round() as usize;
    Stats {
        median_ns,
        min_ns: samples[0],
        max_ns: samples[n - 1],
        p95_ns: samples[p95_idx],
    }
}

fn zone_eq(a: ZoneMap, b: ZoneMap) -> bool {
    a.min.to_bits() == b.min.to_bits()
        && a.max.to_bits() == b.max.to_bits()
        && a.finite_count == b.finite_count
        && a.null_count == b.null_count
        && a.nan_count == b.nan_count
        && a.inf_count == b.inf_count
        && a.flags == b.flags
}

fn make_zm_data(n: usize, layout: &str) -> (Vec<f64>, Vec<f32>, Option<Vec<u64>>) {
    let mut rng = Rng(0x1234_5678_9abc_def0 ^ (n as u64));
    let mut v64 = Vec::with_capacity(n);
    let mut v32 = Vec::with_capacity(n);
    let mut bm = None;

    match layout {
        "random" => {
            for _ in 0..n {
                let x = ((rng.next_u64() as i64) as f64) * 1e-9;
                v64.push(x);
                v32.push(x as f32);
            }
        }
        "ascending" => {
            for i in 0..n {
                let x = i as f64;
                v64.push(x);
                v32.push(x as f32);
            }
        }
        "nan_8th" => {
            for i in 0..n {
                let x = if i % 8 == 7 {
                    f64::NAN
                } else if i % 2 == 0 {
                    -(i as f64)
                } else {
                    i as f64
                };
                v64.push(x);
                v32.push(x as f32);
            }
        }
        "null_4th" => {
            let mut words = vec![u64::MAX; n.div_ceil(64)];
            for i in 0..n {
                let x = ((rng.next_u64() % 100_000) as f64) - 50_000.0;
                v64.push(x);
                v32.push(x as f32);
                if i % 4 == 3 {
                    words[i >> 6] &= !(1u64 << (i & 63));
                }
            }
            bm = Some(words);
        }
        _ => unreachable!(),
    }
    (v64, v32, bm)
}

fn make_td_data(n: usize, layout: &str) -> Vec<f64> {
    let mut rng = Rng(0xcafe_babe_dead_beef ^ (n as u64));
    match layout {
        "shuffled" => (0..n)
            .map(|_| ((rng.next_u64() % 1_000_000) as f64) * 0.001)
            .collect(),
        "sorted" => (0..n).map(|i| i as f64).collect(),
        "constant" => vec![42.0; n],
        _ => unreachable!(),
    }
}

fn bench_ab<A, B>(
    rounds: usize,
    iters: usize,
    mut f_before: A,
    mut f_after: B,
) -> (Stats, Stats, AllocSnap, AllocSnap)
where
    A: FnMut(),
    B: FnMut(),
{
    // Warmup
    f_before();
    f_after();

    // Measure single-call allocation footprint cleanly outside timing loop.
    reset_alloc_counters();
    f_before();
    let alloc_b = read_alloc_counters();

    reset_alloc_counters();
    f_after();
    let alloc_a = read_alloc_counters();

    let mut before_ns = Vec::with_capacity(rounds);
    let mut after_ns = Vec::with_capacity(rounds);
    for r in 0..rounds {
        if r % 2 == 0 {
            let t0 = Instant::now();
            for _ in 0..iters {
                f_before();
            }
            before_ns.push(t0.elapsed().as_nanos() as f64 / iters as f64);

            let t1 = Instant::now();
            for _ in 0..iters {
                f_after();
            }
            after_ns.push(t1.elapsed().as_nanos() as f64 / iters as f64);
        } else {
            let t0 = Instant::now();
            for _ in 0..iters {
                f_after();
            }
            after_ns.push(t0.elapsed().as_nanos() as f64 / iters as f64);

            let t1 = Instant::now();
            for _ in 0..iters {
                f_before();
            }
            before_ns.push(t1.elapsed().as_nanos() as f64 / iters as f64);
        }
    }
    (
        stats(&mut before_ns),
        stats(&mut after_ns),
        alloc_b,
        alloc_a,
    )
}

fn run_interleaved() {
    println!("ZoneMap struct_bytes={}", std::mem::size_of::<ZoneMap>());
    println!(
        "TDigest struct_bytes={} (buf bytes: c=10 -> {}, c=100 -> {}, c=256 -> {})",
        TDigest::struct_bytes(),
        td_capacity(10) * 16,
        td_capacity(100) * 16,
        td_capacity(256) * 16
    );
    println!();
    println!("## ZoneMap AB/BA (ns/call; interleaved 9 rounds)");
    println!("type,layout,n,before_med_ns,before_min_ns,before_max_ns,before_p95_ns,after_med_ns,after_min_ns,after_max_ns,after_p95_ns,speedup,b_allocs,b_bytes,a_allocs,a_bytes");

    let zm_sizes = [0usize, 1, 7, 64, 2_048, 65_536, 1_000_000];
    let zm_layouts = ["random", "ascending", "nan_8th", "null_4th"];
    for &layout in &zm_layouts {
        for &n in &zm_sizes {
            let (v64, v32, bm) = make_zm_data(n, layout);
            let bm_ref = bm.as_deref();
            let exp64 = naive_zone_f64(&v64, bm_ref);
            let got64 = ZoneMap::from_f64_validity(&v64, bm_ref).unwrap();
            assert!(
                zone_eq(got64, exp64),
                "zm f64 mismatch layout={layout} n={n}"
            );

            let exp32 = naive_zone_f32(&v32, bm_ref);
            let got32 = ZoneMap::from_f32_validity(&v32, bm_ref).unwrap();
            assert!(
                zone_eq(got32, exp32),
                "zm f32 mismatch layout={layout} n={n}"
            );

            let iters = if n <= 64 {
                4_000
            } else if n <= 2_048 {
                400
            } else if n <= 65_536 {
                40
            } else {
                3
            };

            let (b64, a64, ab64, aa64) = bench_ab(
                9,
                iters,
                || {
                    black_box(naive_zone_f64(black_box(&v64), black_box(bm_ref)));
                },
                || {
                    black_box(
                        ZoneMap::from_f64_validity(black_box(&v64), black_box(bm_ref)).unwrap(),
                    );
                },
            );
            println!(
                "F64,{layout},{n},{:.1},{:.1},{:.1},{:.1},{:.1},{:.1},{:.1},{:.1},{:.2}x,{},{},{},{}",
                b64.median_ns, b64.min_ns, b64.max_ns, b64.p95_ns,
                a64.median_ns, a64.min_ns, a64.max_ns, a64.p95_ns,
                b64.median_ns / a64.median_ns,
                ab64.allocs, ab64.bytes, aa64.allocs, aa64.bytes
            );

            let (b32, a32, ab32, aa32) = bench_ab(
                9,
                iters,
                || {
                    black_box(naive_zone_f32(black_box(&v32), black_box(bm_ref)));
                },
                || {
                    black_box(
                        ZoneMap::from_f32_validity(black_box(&v32), black_box(bm_ref)).unwrap(),
                    );
                },
            );
            println!(
                "F32,{layout},{n},{:.1},{:.1},{:.1},{:.1},{:.1},{:.1},{:.1},{:.1},{:.2}x,{},{},{},{}",
                b32.median_ns, b32.min_ns, b32.max_ns, b32.p95_ns,
                a32.median_ns, a32.min_ns, a32.max_ns, a32.p95_ns,
                b32.median_ns / a32.median_ns,
                ab32.allocs, ab32.bytes, aa32.allocs, aa32.bytes
            );
        }
    }

    println!();
    println!("## T-Digest AB/BA (ns/call; interleaved 7 rounds)");
    println!("layout,c,n,before_med_ns,before_min_ns,before_max_ns,before_p95_ns,after_med_ns,after_min_ns,after_max_ns,after_p95_ns,speedup,b_allocs,b_reallocs,b_bytes,b_peak_live,a_allocs,a_reallocs,a_bytes,a_peak_live");

    let td_cases: &[(&str, usize, usize, usize)] = &[
        ("shuffled", 10, 16, 400),
        ("shuffled", 10, 100, 100),
        ("shuffled", 10, 5_000, 5),
        ("shuffled", 10, 20_000, 3),
        ("shuffled", 100, 16, 200),
        ("shuffled", 100, 100, 40),
        ("shuffled", 100, 5_000, 3),
        ("shuffled", 100, 20_000, 1),
        ("shuffled", 256, 16, 100),
        ("shuffled", 256, 100, 20),
        ("shuffled", 256, 5_000, 2),
        ("shuffled", 256, 20_000, 1),
        ("sorted", 100, 5_000, 3),
        ("constant", 100, 5_000, 3),
    ];

    for &(layout, c, n, iters) in td_cases {
        let vals = make_td_data(n, layout);
        let exp = naive_td_build(&vals, c);
        let got = TDigest::from_f64(&vals, c).unwrap();
        assert_eq!(got.finite_count(), exp.finite_n);
        assert_eq!(got.centroids().len(), exp.points.len());
        for (i, (g, e)) in got.centroids().iter().zip(&exp.points).enumerate() {
            assert_eq!(
                g.mean.to_bits(),
                e.0.to_bits(),
                "td mismatch {layout} c={c} n={n} i={i}"
            );
            assert_eq!(
                g.weight.to_bits(),
                e.1.to_bits(),
                "td weight mismatch {layout} c={c} n={n} i={i}"
            );
        }

        let (b, a, ab, aa) = bench_ab(
            7,
            iters,
            || {
                black_box(naive_td_build(black_box(&vals), black_box(c)));
            },
            || {
                black_box(TDigest::from_f64(black_box(&vals), black_box(c)).unwrap());
            },
        );
        println!(
            "{layout},{c},{n},{:.1},{:.1},{:.1},{:.1},{:.1},{:.1},{:.1},{:.1},{:.2}x,{},{},{},{},{},{},{},{}",
            b.median_ns, b.min_ns, b.max_ns, b.p95_ns,
            a.median_ns, a.min_ns, a.max_ns, a.p95_ns,
            b.median_ns / a.median_ns,
            ab.allocs, ab.reallocs, ab.bytes, ab.peak_live,
            aa.allocs, aa.reallocs, aa.bytes, aa.peak_live
        );
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mode = args.get(1).map(|s| s.as_str()).unwrap_or("--interleaved");
    match mode {
        "--interleaved" => run_interleaved(),
        "--rss-zm-f64-before" => {
            let mut rng = Rng(0x1234_5678_9abc_def0 ^ 1_000_000);
            let v64: Vec<f64> = (0..1_000_000)
                .map(|_| ((rng.next_u64() as i64) as f64) * 1e-9)
                .collect();
            black_box(naive_zone_f64(&v64, None));
        }
        "--rss-zm-f64-after" => {
            let mut rng = Rng(0x1234_5678_9abc_def0 ^ 1_000_000);
            let v64: Vec<f64> = (0..1_000_000)
                .map(|_| ((rng.next_u64() as i64) as f64) * 1e-9)
                .collect();
            black_box(ZoneMap::from_f64(&v64));
        }
        "--rss-zm-f32-before" => {
            let mut rng = Rng(0x1234_5678_9abc_def0 ^ 1_000_000);
            let v32: Vec<f32> = (0..1_000_000)
                .map(|_| (((rng.next_u64() as i64) as f64) * 1e-9) as f32)
                .collect();
            black_box(naive_zone_f32(&v32, None));
        }
        "--rss-zm-f32-after" => {
            let mut rng = Rng(0x1234_5678_9abc_def0 ^ 1_000_000);
            let v32: Vec<f32> = (0..1_000_000)
                .map(|_| (((rng.next_u64() as i64) as f64) * 1e-9) as f32)
                .collect();
            black_box(ZoneMap::from_f32(&v32));
        }
        "--rss-td-before" => {
            let vals = make_td_data(20_000, "shuffled");
            black_box(naive_td_build(&vals, 256));
        }
        "--rss-td-after" => {
            let vals = make_td_data(20_000, "shuffled");
            black_box(TDigest::from_f64(&vals, 256).unwrap());
        }
        other => panic!("unknown mode: {other}"),
    }
}
