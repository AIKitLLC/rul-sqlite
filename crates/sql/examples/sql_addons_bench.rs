//! Benchmark harness for #498 `rulite-sql` add-ons:
//! BEFORE (naive unshifted Welford / sort-based quantile) vs
//! AFTER (`rulite-sql` executing `rulite-stats` Moments / `rulite-zonemap::TDigest` / `EXPLAIN`).
//!
//! `CountingAlloc` is confined strictly to this example; `crates/sql/src/`
//! has zero `unsafe` code.

use rulite_sql::{ExecResult, SqlDb, Value};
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
    Before,
    After,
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
fn before_naive_welford(values: &[f64]) -> (f64, f64, f64, f64) {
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
    let n = values.len() as f64;
    let var_pop = s2 / n;
    let std_samp = (s2 / (n - 1.0)).sqrt();
    let skew = ((s3 / s2) / s2.sqrt()) * n.sqrt();
    let kurt = (n * (s4 / s2)) / s2 - 3.0;
    (var_pop, std_samp, skew, kurt)
}

#[inline(never)]
fn before_sort_quantile(values: &[f64], q: f64) -> f64 {
    let mut buf = values.to_vec();
    buf.sort_unstable_by(f64::total_cmp);
    let rank = q * ((buf.len() - 1) as f64);
    let lo = rank.floor() as usize;
    let hi = rank.ceil() as usize;
    if lo == hi {
        buf[lo]
    } else {
        buf[lo] + (buf[hi] - buf[lo]) * (rank - (lo as f64))
    }
}

fn exact_ref_moments(values: &[f64]) -> (f64, f64, f64) {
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
    let var_pop = m2 / n;
    let skew = ((m3 / m2) / m2.sqrt()) * n.sqrt();
    (mean, var_pop, skew)
}

fn summarize_ns(samples: &mut [f64]) -> (f64, f64, f64, f64) {
    samples.sort_by(f64::total_cmp);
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

fn iters_for_size(workload: &str, size: usize) -> usize {
    if workload == "explain" {
        return 2_000;
    }
    match size {
        0..=1_024 => 200,
        1_025..=65_536 => 20,
        _ => 3,
    }
}

fn num_at(res: &ExecResult, idx: usize) -> f64 {
    match res {
        ExecResult::Rows(r) => match r[0][idx] {
            Value::Num(v) => v,
            ref other => panic!("expected Num, got {other:?}"),
        },
        other => panic!("expected Rows, got {other:?}"),
    }
}

fn main() {
    let mut mode = Mode::After;
    let mut reps = 5usize;
    let mut single_workload: Option<String> = None;
    let mut single_size: Option<usize> = None;
    let args: Vec<String> = env::args().collect();
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--mode" => {
                i += 1;
                mode = match args.get(i).map(String::as_str) {
                    Some("before") => Mode::Before,
                    Some("after") => Mode::After,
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

    println!("mode,workload,size,med_ns,min_ns,p95_ns,max_ns,err_primary,err_secondary,alloc_count,alloc_bytes");
    let default_workloads = ["stats_1e16", "quantile_p95", "explain"];
    let default_sizes = [1_000usize, 10_000, 100_000, 1_000_000];
    let workloads: Vec<&str> = match &single_workload {
        Some(w) => vec![w.as_str()],
        None => default_workloads.to_vec(),
    };
    let sizes: Vec<usize> = match single_size {
        Some(s) => vec![s],
        None => default_sizes.to_vec(),
    };

    for &workload in &workloads {
        let wl_sizes: &[usize] = if workload == "explain" && single_size.is_none() {
            &[1_000]
        } else {
            &sizes
        };
        for &size in wl_sizes {
            let mut rng = Rng(0x2026_1230_0498_0002 ^ (size as u64));
            let unshifted: Vec<f64> = (0..size)
                .map(|j| (2 * ((j * 7919 + 123) % 500)) as f64)
                .collect();
            let offset_data: Vec<f64> = unshifted.iter().map(|&v| 1e16 + v).collect();
            let rand_data: Vec<f64> = (0..size).map(|_| rng.uniform_f64(0.0, 10_000.0)).collect();
            let (_, ref_var_pop, ref_skew) = exact_ref_moments(&unshifted);
            let ref_p95 = if workload == "quantile_p95" {
                before_sort_quantile(&rand_data, 0.95)
            } else {
                0.0
            };

            let mut db = SqlDb::new();
            db.load_table_f64("t", &[("x", &offset_data), ("r", &rand_data)])
                .unwrap();
            let stats_sql = "SELECT VAR_POP(x), STDDEV_SAMP(x), SKEWNESS(x), KURTOSIS(x) FROM t";
            let quant_sql = "SELECT APPROX_QUANTILE(r, 0.95) FROM t";
            let explain_sql =
                "EXPLAIN SELECT VAR_POP(x), APPROX_QUANTILE(r, 0.95) FROM t WHERE r >= 100 ORDER BY 1 LIMIT 10";

            // Warmup (also populates AST cache for AFTER SQL).
            let (err1, err2) = match (mode, workload) {
                (Mode::Before, "stats_1e16") => {
                    let (vp, _, sk, _) = before_naive_welford(black_box(&offset_data));
                    (
                        (vp - ref_var_pop).abs() / ref_var_pop,
                        (sk - ref_skew).abs(),
                    )
                }
                (Mode::After, "stats_1e16") => {
                    let res = db.execute(stats_sql).unwrap();
                    let vp = num_at(&res, 0);
                    let sk = num_at(&res, 2);
                    (
                        (vp - ref_var_pop).abs() / ref_var_pop,
                        (sk - ref_skew).abs(),
                    )
                }
                (Mode::Before, "quantile_p95") => {
                    let q = before_sort_quantile(black_box(&rand_data), 0.95);
                    ((q - ref_p95).abs() / 10_000.0, 0.0)
                }
                (Mode::After, "quantile_p95") => {
                    let res = db.execute(quant_sql).unwrap();
                    let q = num_at(&res, 0);
                    ((q - ref_p95).abs() / 10_000.0, 0.0)
                }
                (Mode::Before, "explain") => (0.0, 0.0),
                (Mode::After, "explain") => {
                    let res = db.execute(explain_sql).unwrap();
                    black_box(res);
                    (0.0, 0.0)
                }
                _ => unreachable!(),
            };

            let iters = iters_for_size(workload, size);
            let mut samples = Vec::with_capacity(reps);
            let mut last_ac = 0u64;
            let mut last_ab = 0u64;
            for _ in 0..reps {
                reset_alloc();
                let t0 = Instant::now();
                for _ in 0..iters {
                    match (mode, workload) {
                        (Mode::Before, "stats_1e16") => {
                            black_box(before_naive_welford(black_box(&offset_data)));
                        }
                        (Mode::After, "stats_1e16") => {
                            black_box(db.execute(stats_sql).unwrap());
                        }
                        (Mode::Before, "quantile_p95") => {
                            black_box(before_sort_quantile(black_box(&rand_data), 0.95));
                        }
                        (Mode::After, "quantile_p95") => {
                            black_box(db.execute(quant_sql).unwrap());
                        }
                        (Mode::Before, "explain") => {
                            // No EXPLAIN existed before #498; measure empty baseline.
                            black_box(0usize);
                        }
                        (Mode::After, "explain") => {
                            black_box(db.execute(explain_sql).unwrap());
                        }
                        _ => unreachable!(),
                    }
                }
                let elapsed_ns = t0.elapsed().as_nanos() as f64 / iters as f64;
                let (ac, ab) = alloc_snapshot();
                last_ac = ac / iters as u64;
                last_ab = ab / iters as u64;
                samples.push(elapsed_ns);
            }
            let (med, min, p95, max) = summarize_ns(&mut samples);
            let mode_s = match mode {
                Mode::Before => "before",
                Mode::After => "after",
            };
            println!(
                "{mode_s},{workload},{size},{med:.2},{min:.2},{p95:.2},{max:.2},{err1:.3e},{err2:.3e},{last_ac},{last_ab}"
            );
        }
    }
}
