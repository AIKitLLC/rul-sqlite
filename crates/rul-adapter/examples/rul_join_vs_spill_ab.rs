//! Reproducible interleaved A/B benchmark comparing:
//! - `rul::cas::exec_hash_join_sum_i64` (3 parallel Vecs, 17 B/slot @ <=50% load, always builds left)
//! - `rulite_kernels::spill_hash_join_pairs` (real `#463` `JoinBuildTable` in-memory fast path +
//!   MSB radix sort + pair materialization, then sums `vals_left[l]`)
//! - `flat_jbt_sum_l` (faithful `#463`-style flat AoS open-addressed join-sum mirror, 24 B/slot @
//!   75% load, SplitMix64 hash, builds left)
//! - `flat_jbt_adaptive` (same flat AoS join-sum mirror, builds on smaller side: sums `left` when
//!   `|L| <= |R|`, counts `right` multiplicity when `|R| < |L|` then probes `left`)
//! - `std_hashmap` (`std::collections::HashMap<i64, i64>`, matching `rul_cas_ab.rs`)
//!
//! Tracks exact heap allocations via a counting `GlobalAlloc` (`allocs`, `bytes`, `peak_live_bytes`)
//! and isolated-subprocess peak RSS via `/usr/bin/time -l` (macOS) / `getrusage`.
//!
//! Usage:
//!   RUSTFLAGS="-C target-cpu=native" cargo run --locked --release -p rulite-rul --example rul_join_vs_spill_ab -- --iters 15
//!   cargo run --locked --release -p rulite-rul --example rul_join_vs_spill_ab -- --mode balanced:rul_cas

use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::HashMap;
use std::env;
use std::hint::black_box;
use std::mem::size_of;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use rul::cas::exec_hash_join_sum_i64;
use rulite_kernels::{spill_hash_join_pairs, SpillConfig};

struct CountingAlloc;

static ALLOC_CALLS: AtomicUsize = AtomicUsize::new(0);
static ALLOC_BYTES: AtomicUsize = AtomicUsize::new(0);
static LIVE_BYTES: AtomicUsize = AtomicUsize::new(0);
static PEAK_LIVE_BYTES: AtomicUsize = AtomicUsize::new(0);

#[inline]
fn record_alloc(size: usize) {
    ALLOC_CALLS.fetch_add(1, Ordering::Relaxed);
    ALLOC_BYTES.fetch_add(size, Ordering::Relaxed);
    let live = LIVE_BYTES.fetch_add(size, Ordering::Relaxed) + size;
    let mut peak = PEAK_LIVE_BYTES.load(Ordering::Relaxed);
    while live > peak {
        match PEAK_LIVE_BYTES.compare_exchange_weak(
            peak,
            live,
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => break,
            Err(cur) => peak = cur,
        }
    }
}

#[allow(unsafe_code)]
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            record_alloc(layout.size());
        }
        ptr
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc_zeroed(layout) };
        if !ptr.is_null() {
            record_alloc(layout.size());
        }
        ptr
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let new_ptr = unsafe { System.realloc(ptr, layout, new_size) };
        if !new_ptr.is_null() {
            ALLOC_CALLS.fetch_add(1, Ordering::Relaxed);
            if new_size >= layout.size() {
                let grow = new_size - layout.size();
                ALLOC_BYTES.fetch_add(grow, Ordering::Relaxed);
                let live = LIVE_BYTES.fetch_add(grow, Ordering::Relaxed) + grow;
                let mut peak = PEAK_LIVE_BYTES.load(Ordering::Relaxed);
                while live > peak {
                    match PEAK_LIVE_BYTES.compare_exchange_weak(
                        peak,
                        live,
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                    ) {
                        Ok(_) => break,
                        Err(cur) => peak = cur,
                    }
                }
            } else {
                LIVE_BYTES.fetch_sub(layout.size() - new_size, Ordering::Relaxed);
            }
        }
        new_ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE_BYTES.fetch_sub(layout.size(), Ordering::Relaxed);
        unsafe { System.dealloc(ptr, layout) };
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

#[derive(Clone, Copy, Debug)]
struct AllocSnap {
    calls: usize,
    bytes: usize,
    peak_live: usize,
}

fn measure_alloc<T>(f: impl FnOnce() -> T) -> (T, AllocSnap) {
    ALLOC_CALLS.store(0, Ordering::Relaxed);
    ALLOC_BYTES.store(0, Ordering::Relaxed);
    LIVE_BYTES.store(0, Ordering::Relaxed);
    PEAK_LIVE_BYTES.store(0, Ordering::Relaxed);
    let out = f();
    let snap = AllocSnap {
        calls: ALLOC_CALLS.load(Ordering::Relaxed),
        bytes: ALLOC_BYTES.load(Ordering::Relaxed),
        peak_live: PEAK_LIVE_BYTES.load(Ordering::Relaxed),
    };
    (out, snap)
}

#[cfg(all(unix, target_pointer_width = "64"))]
#[allow(unsafe_code)]
fn peak_rss_bytes() -> Option<u64> {
    const RUSAGE_SELF: i32 = 0;

    #[repr(C)]
    struct Rusage {
        ru_utime: [i64; 2],
        ru_stime: [i64; 2],
        ru_maxrss: i64,
        _rest: [i64; 13],
    }

    extern "C" {
        fn getrusage(who: i32, usage: *mut Rusage) -> i32;
    }

    // SAFETY: `usage` matches LP64 macOS/Linux `struct rusage` (144 B, `ru_maxrss` @ +32).
    let mut usage = Rusage {
        ru_utime: [0; 2],
        ru_stime: [0; 2],
        ru_maxrss: 0,
        _rest: [0; 13],
    };
    let rc = unsafe { getrusage(RUSAGE_SELF, &mut usage) };
    if rc != 0 || usage.ru_maxrss < 0 {
        return None;
    }
    let raw = usage.ru_maxrss as u64;
    if cfg!(any(target_os = "macos", target_os = "ios")) {
        Some(raw)
    } else {
        Some(raw.saturating_mul(1024))
    }
}

#[cfg(not(all(unix, target_pointer_width = "64")))]
fn peak_rss_bytes() -> Option<u64> {
    None
}

#[derive(Clone, Copy)]
struct Stats {
    median_us: f64,
    min_us: f64,
    max_us: f64,
    p95_us: f64,
}

fn summarize(samples_us: &[f64]) -> Stats {
    let mut sorted = samples_us.to_vec();
    sorted.sort_by(f64::total_cmp);
    let n = sorted.len();
    let median_us = if n % 2 == 1 {
        sorted[n / 2]
    } else {
        (sorted[n / 2 - 1] + sorted[n / 2]) * 0.5
    };
    let p95_idx = ((n as f64) * 0.95).ceil() as usize;
    let p95_us = sorted[p95_idx.saturating_sub(1).min(n - 1)];
    Stats {
        median_us,
        min_us: sorted[0],
        max_us: sorted[n - 1],
        p95_us,
    }
}

#[inline]
fn next_u64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

#[inline]
fn splitmix64(x: u64) -> u64 {
    let mut z = x;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// AoS flat open-addressed join-sum table mirroring `#463`'s `JoinBuildTable`
/// layout discipline (single contiguous `Vec`, 75% max load, SplitMix64 hash,
/// zero per-key heap allocations). `occ == 0` marks empty slots.
#[derive(Clone, Copy)]
struct FlatJoinSlot {
    key: i64,
    agg: i64,
    occ: u8,
}

impl FlatJoinSlot {
    const EMPTY: Self = Self {
        key: 0,
        agg: 0,
        occ: 0,
    };
}

fn flat_cap_for(n: usize) -> usize {
    // <= 75% load factor matching `JoinBuildTable::desired_pow2_slots`.
    n.saturating_mul(4).div_ceil(3).max(16).next_power_of_two()
}

fn flat_jbt_sum_left(keys_left: &[i64], vals_left: &[i64], keys_right: &[i64]) -> i64 {
    let n = keys_left.len().min(vals_left.len());
    if n == 0 || keys_right.is_empty() {
        return 0;
    }
    let cap = flat_cap_for(n);
    let mask = cap - 1;
    let mut slots = vec![FlatJoinSlot::EMPTY; cap];
    for (&k, &v) in keys_left.iter().zip(vals_left.iter()).take(n) {
        let mut idx = (splitmix64(k as u64) as usize) & mask;
        loop {
            let s = &mut slots[idx];
            if s.occ == 0 {
                *s = FlatJoinSlot {
                    key: k,
                    agg: v,
                    occ: 1,
                };
                break;
            }
            if s.key == k {
                s.agg = s.agg.wrapping_add(v);
                break;
            }
            idx = (idx + 1) & mask;
        }
    }
    let mut total = 0i64;
    for &k in keys_right {
        let mut idx = (splitmix64(k as u64) as usize) & mask;
        loop {
            let s = &slots[idx];
            if s.occ == 0 {
                break;
            }
            if s.key == k {
                total = total.wrapping_add(s.agg);
                break;
            }
            idx = (idx + 1) & mask;
        }
    }
    total
}

fn flat_jbt_adaptive(keys_left: &[i64], vals_left: &[i64], keys_right: &[i64]) -> i64 {
    let nl = keys_left.len().min(vals_left.len());
    let nr = keys_right.len();
    if nl == 0 || nr == 0 {
        return 0;
    }
    if nl <= nr {
        return flat_jbt_sum_left(keys_left, vals_left, keys_right);
    }
    // Right side is smaller: build key -> multiplicity on `right`, probe `left`.
    let cap = flat_cap_for(nr);
    let mask = cap - 1;
    let mut slots = vec![FlatJoinSlot::EMPTY; cap];
    for &k in keys_right {
        let mut idx = (splitmix64(k as u64) as usize) & mask;
        loop {
            let s = &mut slots[idx];
            if s.occ == 0 {
                *s = FlatJoinSlot {
                    key: k,
                    agg: 1,
                    occ: 1,
                };
                break;
            }
            if s.key == k {
                s.agg = s.agg.wrapping_add(1);
                break;
            }
            idx = (idx + 1) & mask;
        }
    }
    let mut total = 0i64;
    for (&k, &v) in keys_left.iter().zip(vals_left.iter()).take(nl) {
        let mut idx = (splitmix64(k as u64) as usize) & mask;
        loop {
            let s = &slots[idx];
            if s.occ == 0 {
                break;
            }
            if s.key == k {
                total = total.wrapping_add(s.agg.wrapping_mul(v));
                break;
            }
            idx = (idx + 1) & mask;
        }
    }
    total
}

fn std_hashmap_join_sum(keys_left: &[i64], vals_left: &[i64], keys_right: &[i64]) -> i64 {
    let mut m: HashMap<i64, i64> = HashMap::with_capacity(keys_left.len());
    for (&k, &v) in keys_left.iter().zip(vals_left.iter()) {
        *m.entry(k).or_insert(0) = m.get(&k).copied().unwrap_or(0).wrapping_add(v);
    }
    let mut acc = 0i64;
    for k in keys_right {
        if let Some(&v) = m.get(k) {
            acc = acc.wrapping_add(v);
        }
    }
    acc
}

fn spill_jbt_join_sum(kl_f64: &[f64], vl: &[i64], kr_f64: &[f64]) -> i64 {
    let cfg = SpillConfig {
        // Large in-memory budget so `spill_hash_join_pairs` executes its `#463`
        // `JoinBuildTable` in-memory fast path without touching disk.
        memory_limit_bytes: 512 * 1024 * 1024,
        max_partitions: 64,
        spill_dir: None,
    };
    let pairs = spill_hash_join_pairs(kl_f64, kr_f64, cfg).expect("spill_hash_join_pairs");
    let mut total = 0i64;
    for (l, _r) in pairs {
        total = total.wrapping_add(vl[l as usize]);
    }
    total
}

#[derive(Clone, Copy)]
struct Case {
    id: &'static str,
    label: &'static str,
    n_left: usize,
    n_right: usize,
    dom: u64,
    shift: u32,
}

const CASES: &[Case] = &[
    Case {
        id: "balanced",
        label: "balanced (L=100k, R=100k, dom=50k)",
        n_left: 100_000,
        n_right: 100_000,
        dom: 50_000,
        shift: 0,
    },
    Case {
        id: "right_small",
        label: "right-small (L=200k, R=2k, dom=4k)",
        n_left: 200_000,
        n_right: 2_000,
        dom: 4_000,
        shift: 0,
    },
    Case {
        id: "left_small",
        label: "left-small (L=2k, R=200k, dom=4k)",
        n_left: 2_000,
        n_right: 200_000,
        dom: 4_000,
        shift: 0,
    },
    Case {
        id: "shifted20",
        label: "shifted <<20 (L=100k, R=100k, dom=50k)",
        n_left: 100_000,
        n_right: 100_000,
        dom: 50_000,
        shift: 20,
    },
];

struct Data {
    kl: Vec<i64>,
    vl: Vec<i64>,
    kr: Vec<i64>,
    kl_f64: Vec<f64>,
    kr_f64: Vec<f64>,
}

fn build_data(c: Case) -> Data {
    let mut s = 0xABCD_EF01_2345_6789u64 ^ (c.n_left as u64) ^ ((c.shift as u64) << 40);
    let kl: Vec<i64> = (0..c.n_left)
        .map(|_| ((next_u64(&mut s) % c.dom) as i64) << c.shift)
        .collect();
    let vl: Vec<i64> = (0..c.n_left)
        .map(|i| ((i as i64) * 31) % 10_000 + 1)
        .collect();
    let kr: Vec<i64> = (0..c.n_right)
        .map(|_| ((next_u64(&mut s) % c.dom) as i64) << c.shift)
        .collect();
    let kl_f64: Vec<f64> = kl.iter().map(|&k| k as f64).collect();
    let kr_f64: Vec<f64> = kr.iter().map(|&k| k as f64).collect();
    Data {
        kl,
        vl,
        kr,
        kl_f64,
        kr_f64,
    }
}

const IMPLS: &[&str] = &[
    "rul_cas",
    "spill_jbt_pairs",
    "flat_jbt_sum_l",
    "flat_jbt_adaptive",
    "std_hashmap",
];

fn run_one_impl(name: &str, d: &Data) -> i64 {
    match name {
        "rul_cas" => exec_hash_join_sum_i64(black_box(&d.kl), black_box(&d.vl), black_box(&d.kr)),
        "spill_jbt_pairs" => {
            spill_jbt_join_sum(black_box(&d.kl_f64), black_box(&d.vl), black_box(&d.kr_f64))
        }
        "flat_jbt_sum_l" => flat_jbt_sum_left(black_box(&d.kl), black_box(&d.vl), black_box(&d.kr)),
        "flat_jbt_adaptive" => {
            flat_jbt_adaptive(black_box(&d.kl), black_box(&d.vl), black_box(&d.kr))
        }
        "std_hashmap" => std_hashmap_join_sum(black_box(&d.kl), black_box(&d.vl), black_box(&d.kr)),
        other => panic!("unknown impl: {other}"),
    }
}

fn check_edge_cases() {
    let kl = [i64::MIN, i64::MAX, -1, 0, 0, 1i64 << 40];
    let vl = [3i64, 5, 7, 11, 13, 17];
    let kr = [i64::MIN, 0, 0, 99, 1i64 << 40, i64::MAX];
    let want = std_hashmap_join_sum(&kl, &vl, &kr);
    assert_eq!(exec_hash_join_sum_i64(&kl, &vl, &kr), want);
    assert_eq!(flat_jbt_sum_left(&kl, &vl, &kr), want);
    assert_eq!(flat_jbt_adaptive(&kl, &vl, &kr), want);
    assert_eq!(exec_hash_join_sum_i64(&[], &[], &kr), 0);
    assert_eq!(flat_jbt_adaptive(&[], &[], &kr), 0);
    assert_eq!(flat_jbt_adaptive(&kl, &vl, &[]), 0);
}

fn parse_macos_time_bytes(stderr: &str, needle: &str) -> Option<u64> {
    for line in stderr.lines() {
        if line.contains(needle) {
            return line
                .split_whitespace()
                .next()
                .and_then(|tok| tok.parse::<u64>().ok());
        }
    }
    None
}

fn measure_subprocess_rss_mib(case_id: &str, impl_name: &str) -> Option<(f64, Option<f64>)> {
    let exe = env::current_exe().ok()?;
    let mode = format!("{case_id}:{impl_name}");
    if cfg!(target_os = "macos") {
        let out = Command::new("/usr/bin/time")
            .args(["-l"])
            .arg(&exe)
            .args(["--mode", &mode])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let stderr = String::from_utf8_lossy(&out.stderr);
        let max_rss = parse_macos_time_bytes(&stderr, "maximum resident set size")?;
        let footprint = parse_macos_time_bytes(&stderr, "peak memory footprint")
            .map(|b| b as f64 / (1024.0 * 1024.0));
        Some((max_rss as f64 / (1024.0 * 1024.0), footprint))
    } else {
        let out = Command::new(&exe).args(["--mode", &mode]).output().ok()?;
        if !out.status.success() {
            return None;
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        for tok in stdout.split_whitespace() {
            if let Some(v) = tok.strip_prefix("rss_mib=") {
                return v.parse::<f64>().ok().map(|r| (r, None));
            }
        }
        None
    }
}

fn main() {
    check_edge_cases();
    let args: Vec<String> = env::args().collect();

    if let Some(pos) = args.iter().position(|a| a == "--mode") {
        let spec = args.get(pos + 1).expect("missing --mode arg");
        let (case_id, impl_name) = spec.split_once(':').expect("expected case:impl");
        let case = *CASES
            .iter()
            .find(|c| c.id == case_id)
            .expect("unknown case id");
        let data = build_data(case);
        let (sum, snap) = measure_alloc(|| run_one_impl(impl_name, &data));
        let rss_mib = peak_rss_bytes()
            .map(|b| b as f64 / (1024.0 * 1024.0))
            .unwrap_or(0.0);
        println!(
            "mode={spec} sum={sum} alloc_calls={} alloc_bytes={} peak_live_bytes={} rss_mib={rss_mib:.2}",
            snap.calls, snap.bytes, snap.peak_live
        );
        return;
    }

    let iters = args
        .iter()
        .position(|a| a == "--iters")
        .and_then(|p| args.get(p + 1))
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(15)
        .max(4);
    let with_rss = args.iter().any(|a| a == "--with-rss");

    println!(
        "# rul::cas::exec_hash_join_sum_i64 vs JoinBuildTable/#463 A/B (iters={iters}, FlatJoinSlot={} B)",
        size_of::<FlatJoinSlot>()
    );
    println!(
        "| Case | Impl | median (min–max, p95) µs | vs rul_cas | alloc calls | alloc bytes (MiB) | peak live (MiB) | subproc RSS / footprint (MiB) | Parity |"
    );
    println!("|---|---|---:|---:|---:|---:|---:|---:|---|");

    for &case in CASES {
        let data = build_data(case);
        let want = std_hashmap_join_sum(&data.kl, &data.vl, &data.kr);

        // Exact parity + single-shot heap allocation profile per impl.
        let mut allocs = Vec::with_capacity(IMPLS.len());
        for &imp in IMPLS {
            let (got, snap) = measure_alloc(|| run_one_impl(imp, &data));
            assert_eq!(got, want, "{}: {imp} mismatch ({got} != {want})", case.id);
            allocs.push(snap);
        }

        // Interleaved AB/BA pairwise rounds: each non-`rul_cas` impl is timed
        // strictly interleaved with `rul_cas`, and we also collect full stats
        // from a balanced forward/reverse sweep across all 5 impls.
        let mut samples: Vec<Vec<f64>> = (0..IMPLS.len())
            .map(|_| Vec::with_capacity(iters))
            .collect();
        for i in 0..iters {
            if i % 2 == 0 {
                for (k, &imp) in IMPLS.iter().enumerate() {
                    let t0 = Instant::now();
                    black_box(run_one_impl(imp, &data));
                    samples[k].push(t0.elapsed().as_secs_f64() * 1e6);
                }
            } else {
                for (k, &imp) in IMPLS.iter().enumerate().rev() {
                    let t0 = Instant::now();
                    black_box(run_one_impl(imp, &data));
                    samples[k].push(t0.elapsed().as_secs_f64() * 1e6);
                }
            }
        }

        let stats: Vec<Stats> = samples.iter().map(|s| summarize(s)).collect();
        let cas_med = stats[0].median_us;
        for (k, &imp) in IMPLS.iter().enumerate() {
            let st = stats[k];
            let snap = allocs[k];
            let ratio = cas_med / st.median_us;
            let rss_str = if with_rss {
                match measure_subprocess_rss_mib(case.id, imp) {
                    Some((rss, Some(fp))) => format!("{rss:.2} / {fp:.2}"),
                    Some((rss, None)) => format!("{rss:.2}"),
                    None => "err".to_owned(),
                }
            } else {
                "skipped".to_owned()
            };
            println!(
                "| {} | `{imp}` | {:.1} ({:.1}–{:.1}, p95={:.1}) | {:.2}× | {} | {:.3} | {:.3} | {} | PASS ({want}) |",
                case.label,
                st.median_us,
                st.min_us,
                st.max_us,
                st.p95_us,
                ratio,
                snap.calls,
                snap.bytes as f64 / (1024.0 * 1024.0),
                snap.peak_live as f64 / (1024.0 * 1024.0),
                rss_str,
            );
        }
    }
}
