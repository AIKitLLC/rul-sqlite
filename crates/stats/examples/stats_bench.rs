//! Benchmark harness for `rulite-stats`: BEFORE (naive Welford/Pébay) vs AFTER (Sterbenz-shift).
//!
//! `CountingAlloc` is confined strictly to this example; `crates/stats/src/` and
//! `crates/stats/tests/parity_100k.rs` both enforce `#![forbid(unsafe_code)]`.

use rulite_stats::Moments;
use std::alloc::{GlobalAlloc, Layout, System};
use std::env;
use std::hint::black_box;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

struct CountingAlloc;

static ALLOC_COUNT: AtomicU64 = AtomicU64::new(0);
static ALLOC_BYTES: AtomicU64 = AtomicU64::new(0);

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
        ALLOC_BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
        ALLOC_BYTES.fetch_add(new_size as u64, Ordering::Relaxed);
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

fn reset_alloc() {
    ALLOC_COUNT.store(0, Ordering::Relaxed);
    ALLOC_BYTES.store(0, Ordering::Relaxed);
}

fn alloc_snapshot() -> (u64, u64) {
    (
        ALLOC_COUNT.load(Ordering::Relaxed),
        ALLOC_BYTES.load(Ordering::Relaxed),
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Naive,
    Sterbenz,
}

#[derive(Clone, Copy)]
struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn uniform_f64(&mut self, lo: f64, hi: f64) -> f64 {
        let u = ((self.next_u64() >> 11) as f64) * (1.0 / ((1u64 << 53) as f64));
        lo + u * (hi - lo)
    }
}

#[inline(never)]
fn naive_welford_f64(values: &[f64]) -> Option<Moments> {
    if values.is_empty() {
        return None;
    }
    let mut k = 2.0_f64;
    let mut mu = values[0];
    let mut s2 = 0.0_f64;
    let mut s3 = 0.0_f64;
    let mut s4 = 0.0_f64;
    for &x in &values[1..] {
        let d = x - mu;
        let u = d / k;
        let u2 = u * u;
        let w = (d * u) * (k - 1.0);
        s4 += w * u2 * (k * (k - 3.0) + 3.0) + (6.0 * u2 * s2 - 4.0 * u * s3);
        s3 += u * (w * (k - 2.0) - 3.0 * s2);
        s2 += w;
        mu += u;
        k += 1.0;
    }
    if mu.is_finite()
        && s2.is_finite()
        && s3.is_finite()
        && s4.is_finite()
        && s2 >= 0.0
        && s4 >= 0.0
    {
        Some(Moments {
            count: values.len() as u64,
            mean: mu,
            m2: s2,
            m3: s3,
            m4: s4,
        })
    } else {
        None
    }
}

#[inline(never)]
fn naive_welford_f64_validity(values: &[f64], bitmap: &[u64]) -> Option<Moments> {
    let mut count = 0u64;
    let mut k = 2.0_f64;
    let mut mu = 0.0_f64;
    let mut s2 = 0.0_f64;
    let mut s3 = 0.0_f64;
    let mut s4 = 0.0_f64;
    for (i, &x) in values.iter().enumerate() {
        if ((bitmap[i >> 6] >> (i & 63)) & 1) == 0 {
            continue;
        }
        if count == 0 {
            mu = x;
            count = 1;
            continue;
        }
        let d = x - mu;
        let u = d / k;
        let u2 = u * u;
        let w = (d * u) * (k - 1.0);
        s4 += w * u2 * (k * (k - 3.0) + 3.0) + (6.0 * u2 * s2 - 4.0 * u * s3);
        s3 += u * (w * (k - 2.0) - 3.0 * s2);
        s2 += w;
        mu += u;
        k += 1.0;
        count += 1;
    }
    if count > 0
        && mu.is_finite()
        && s2.is_finite()
        && s3.is_finite()
        && s4.is_finite()
        && s2 >= 0.0
        && s4 >= 0.0
    {
        Some(Moments {
            count,
            mean: mu,
            m2: s2,
            m3: s3,
            m4: s4,
        })
    } else {
        None
    }
}

#[inline(never)]
fn naive_welford_f32(values: &[f32]) -> Option<Moments> {
    if values.is_empty() {
        return None;
    }
    let mut k = 2.0_f64;
    let mut mu = f64::from(values[0]);
    let mut s2 = 0.0_f64;
    let mut s3 = 0.0_f64;
    let mut s4 = 0.0_f64;
    for &raw in &values[1..] {
        let x = f64::from(raw);
        let d = x - mu;
        let u = d / k;
        let u2 = u * u;
        let w = (d * u) * (k - 1.0);
        s4 += w * u2 * (k * (k - 3.0) + 3.0) + (6.0 * u2 * s2 - 4.0 * u * s3);
        s3 += u * (w * (k - 2.0) - 3.0 * s2);
        s2 += w;
        mu += u;
        k += 1.0;
    }
    if mu.is_finite()
        && s2.is_finite()
        && s3.is_finite()
        && s4.is_finite()
        && s2 >= 0.0
        && s4 >= 0.0
    {
        Some(Moments {
            count: values.len() as u64,
            mean: mu,
            m2: s2,
            m3: s3,
            m4: s4,
        })
    } else {
        None
    }
}

fn ref_two_pass(values: &[f64]) -> Option<(f64, f64, f64)> {
    if values.is_empty() {
        return None;
    }
    let n = values.len() as f64;
    let mean = values.iter().sum::<f64>() / n;
    let mut m2 = 0.0;
    let mut m3 = 0.0;
    for &x in values {
        let d = x - mean;
        let d2 = d * d;
        m2 += d2;
        m3 += d2 * d;
    }
    let skew = if values.len() >= 3 && m2 > 0.0 {
        ((m3 / m2) / m2.sqrt()) * n.sqrt()
    } else {
        0.0
    };
    Some((mean, m2, skew))
}

fn summarize_ns(samples: &mut [f64]) -> (f64, f64, f64, f64) {
    samples.sort_by(|a, b| a.total_cmp(b));
    let n = samples.len();
    let min = samples[0];
    let max = samples[n - 1];
    let med = if n % 2 == 1 {
        samples[n / 2]
    } else {
        0.5 * (samples[n / 2 - 1] + samples[n / 2])
    };
    let p95_idx = ((n - 1) as f64 * 0.95).round() as usize;
    let p95 = samples[p95_idx.min(n - 1)];
    (med, min, p95, max)
}

fn iters_for_size(size: usize) -> usize {
    match size {
        0..=16 => 20_000,
        17..=1_024 => 2_000,
        1_025..=65_536 => 200,
        _ => 12,
    }
}

struct WorkloadData {
    f64_data: Vec<f64>,
    f32_data: Vec<f32>,
    bitmap: Vec<u64>,
    ref_m2: f64,
    ref_skew: f64,
}

fn run_bench_case(mode: Mode, workload: &str, size: usize, reps: usize, data: &WorkloadData) {
    let iters = iters_for_size(size);
    let f64_data = &data.f64_data;
    let f32_data = &data.f32_data;
    let bitmap = &data.bitmap;
    let ref_m2 = data.ref_m2;
    let ref_skew = data.ref_skew;
    // Warmup
    let warmup = match (mode, workload) {
        (Mode::Naive, "f32") => naive_welford_f32(black_box(f32_data)),
        (Mode::Sterbenz, "f32") => Moments::from_f32_shifted(black_box(f32_data)).ok(),
        (Mode::Naive, "null_4th") => {
            naive_welford_f64_validity(black_box(f64_data), black_box(bitmap))
        }
        (Mode::Sterbenz, "null_4th") => {
            Moments::from_f64_validity(black_box(f64_data), Some(black_box(bitmap))).ok()
        }
        (Mode::Naive, _) => naive_welford_f64(black_box(f64_data)),
        (Mode::Sterbenz, _) => Moments::from_f64_shifted(black_box(f64_data)).ok(),
    };

    reset_alloc();
    let mut samples = Vec::with_capacity(reps);
    // Reset after Vec allocation so we measure strictly the stats call!
    reset_alloc();
    let mut total_alloc_c = 0u64;
    let mut total_alloc_b = 0u64;
    for _ in 0..reps {
        reset_alloc();
        let t0 = Instant::now();
        for _ in 0..iters {
            let res = match (mode, workload) {
                (Mode::Naive, "f32") => naive_welford_f32(black_box(f32_data)),
                (Mode::Sterbenz, "f32") => Moments::from_f32_shifted(black_box(f32_data)).ok(),
                (Mode::Naive, "null_4th") => {
                    naive_welford_f64_validity(black_box(f64_data), black_box(bitmap))
                }
                (Mode::Sterbenz, "null_4th") => {
                    Moments::from_f64_validity(black_box(f64_data), Some(black_box(bitmap))).ok()
                }
                (Mode::Naive, _) => naive_welford_f64(black_box(f64_data)),
                (Mode::Sterbenz, _) => Moments::from_f64_shifted(black_box(f64_data)).ok(),
            };
            black_box(res);
        }
        let elapsed_ns = t0.elapsed().as_nanos() as f64 / iters as f64;
        let (ac, ab) = alloc_snapshot();
        samples.push(elapsed_ns);
        total_alloc_c += ac;
        total_alloc_b += ab;
    }

    let (med, min, p95, max) = summarize_ns(&mut samples);
    let (m2_rel_err, skew_err) = match warmup {
        Some(m) if ref_m2 > 0.0 => {
            let e2 = (m.m2 - ref_m2).abs() / ref_m2;
            let es = if m.count >= 3 && m.m2 > 0.0 {
                (m.skewness().unwrap_or(f64::NAN) - ref_skew).abs()
            } else {
                0.0
            };
            (e2, es)
        }
        _ => (0.0, 0.0),
    };
    let mode_s = match mode {
        Mode::Naive => "naive",
        Mode::Sterbenz => "sterbenz",
    };
    println!(
        "{mode_s},{workload},{size},{med:.2},{min:.2},{p95:.2},{max:.2},{m2_rel_err:.3e},{skew_err:.3e},{total_alloc_c},{total_alloc_b}"
    );
}

fn build_workload(workload: &str, size: usize) -> WorkloadData {
    let mut rng = Rng(0x2026_1230_0487_0001 ^ (size as u64));
    let (f64_data, f32_data, bitmap, ref_m2, ref_skew) = match workload {
        "random" => {
            let data: Vec<f64> = (0..size).map(|_| rng.uniform_f64(-100.0, 100.0)).collect();
            let (_, m2, skew) = ref_two_pass(&data).unwrap_or((0.0, 0.0, 0.0));
            (data, Vec::new(), Vec::new(), m2, skew)
        }
        "offset_1e16" => {
            let unshifted: Vec<f64> = (0..size)
                .map(|i| (2 * ((i * 7919 + 123) % 500)) as f64)
                .collect();
            let data: Vec<f64> = unshifted.iter().map(|&v| 1e16 + v).collect();
            let (_, m2, skew) = ref_two_pass(&unshifted).unwrap_or((0.0, 0.0, 0.0));
            (data, Vec::new(), Vec::new(), m2, skew)
        }
        "neg_offset_1e16" => {
            let unshifted: Vec<f64> = (0..size)
                .map(|i| -((2 * ((i * 7919 + 123) % 500)) as f64))
                .collect();
            let data: Vec<f64> = unshifted.iter().map(|&v| -1e16 + v).collect();
            let (_, m2, skew) = ref_two_pass(&unshifted).unwrap_or((0.0, 0.0, 0.0));
            (data, Vec::new(), Vec::new(), m2, skew)
        }
        "null_4th" => {
            let mut data = Vec::with_capacity(size);
            let mut valid_unshifted = Vec::with_capacity(size);
            let mut bitmap = vec![0u64; size.div_ceil(64)];
            for i in 0..size {
                if i % 4 == 3 {
                    data.push(f64::NAN);
                } else {
                    let u = (2 * ((i * 7919 + 123) % 500)) as f64;
                    data.push(1e16 + u);
                    valid_unshifted.push(u);
                    bitmap[i >> 6] |= 1u64 << (i & 63);
                }
            }
            let (_, m2, skew) = ref_two_pass(&valid_unshifted).unwrap_or((0.0, 0.0, 0.0));
            (data, Vec::new(), bitmap, m2, skew)
        }
        "f32" => {
            let unshifted: Vec<f64> = (0..size).map(|i| ((i * 7919 + 123) % 500) as f64).collect();
            let data32: Vec<f32> = unshifted.iter().map(|&v| (1.0e6 + v) as f32).collect();
            let (_, m2, skew) = ref_two_pass(&unshifted).unwrap_or((0.0, 0.0, 0.0));
            (Vec::new(), data32, Vec::new(), m2, skew)
        }
        other => panic!("unknown workload: {other}"),
    };
    WorkloadData {
        f64_data,
        f32_data,
        bitmap,
        ref_m2,
        ref_skew,
    }
}

fn main() {
    let mut mode = Mode::Sterbenz;
    let mut reps = 7usize;
    let mut single_workload: Option<String> = None;
    let mut single_size: Option<usize> = None;
    let args: Vec<String> = env::args().collect();
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--mode" => {
                i += 1;
                mode = match args.get(i).map(String::as_str) {
                    Some("naive") => Mode::Naive,
                    Some("sterbenz") => Mode::Sterbenz,
                    other => panic!("invalid --mode: {other:?}"),
                };
            }
            "--reps" => {
                i += 1;
                reps = args[i].parse().expect("valid --reps");
            }
            "--workload" => {
                i += 1;
                single_workload = Some(args[i].clone());
            }
            "--size" => {
                i += 1;
                single_size = Some(args[i].parse().expect("valid --size"));
            }
            other => panic!("unknown arg: {other}"),
        }
        i += 1;
    }

    println!("mode,workload,size,med_ns,min_ns,p95_ns,max_ns,m2_rel_err,skew_err,alloc_count,alloc_bytes");
    let default_workloads = [
        "random",
        "offset_1e16",
        "neg_offset_1e16",
        "null_4th",
        "f32",
    ];
    let default_sizes = [0usize, 1, 15, 16, 64, 1_024, 65_536, 1_000_000];
    let workloads: Vec<&str> = match &single_workload {
        Some(w) => vec![w.as_str()],
        None => default_workloads.to_vec(),
    };
    let sizes: Vec<usize> = match single_size {
        Some(s) => vec![s],
        None => default_sizes.to_vec(),
    };

    for &workload in &workloads {
        for &size in &sizes {
            let data = build_workload(workload, size);
            run_bench_case(mode, workload, size, reps, &data);
        }
    }
}
