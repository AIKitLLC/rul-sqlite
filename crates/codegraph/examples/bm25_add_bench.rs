//! Issue #173: Compare fused multi-column Rul BM25 accumulation (2, 4, 8, 16 terms)
//! against baseline pairwise (`add`) and 4-input (`add4`) batches, measuring verified
//! execution vs gather/scatter host time, exact `f64` bit parity, compile cost, and
//! heap allocation counts.

use rulite_rul::VerifiedHandle;
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

const BLOCK: usize = 1024;
const ADD2: &str = include_str!("../rul/bm25_add.rl");
const ADD4: &str = include_str!("../rul/bm25_add4.rl");
const ADD8: &str = include_str!("../rul/bm25_add8.rl");
const ADD16: &str = include_str!("../rul/bm25_add16.rl");

struct CountingAlloc;
static ALLOC_COUNT: AtomicUsize = AtomicUsize::new(0);
static ALLOC_BYTES: AtomicUsize = AtomicUsize::new(0);

#[allow(unsafe_code)]
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
        ALLOC_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
        // SAFETY: delegates directly to System allocator with unchanged layout.
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: matches System::alloc above.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

fn pct(samples: &mut [f64], p: f64) -> f64 {
    samples.sort_by(f64::total_cmp);
    let idx = ((samples.len() - 1) as f64 * p).round() as usize;
    samples[idx]
}

fn assemble(src: &str) -> (VerifiedHandle, f64) {
    let t0 = Instant::now();
    let h = VerifiedHandle::assemble(&src.replace("__N__", &BLOCK.to_string())).unwrap();
    (h, t0.elapsed().as_secs_f64() * 1000.0)
}

fn make_columns(terms: usize) -> Vec<Vec<f64>> {
    let mut state = 0x9E37_79B9_7F4A_7C15u64;
    let mut next = || {
        state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        (z >> 11) as f64 * (1.0 / (1u64 << 53) as f64)
    };
    (0..terms)
        .map(|_| (0..BLOCK).map(|_| next() * 3.0).collect())
        .collect()
}

fn run_strategy(
    name: &str,
    cols: &[Vec<f64>],
    reference: &[f64],
    iters: usize,
    mut step: impl FnMut(&[Vec<f64>], &mut [f64]) -> (f64, f64, usize),
) {
    let mut sum = vec![0.0; BLOCK];
    let mut exec_us = Vec::with_capacity(iters);
    let mut gather_us = Vec::with_capacity(iters);
    let mut total_us = Vec::with_capacity(iters);
    let mut calls = 0usize;

    // Warmup + bit-exact check
    step(cols, &mut sum);
    for i in 0..BLOCK {
        assert_eq!(
            sum[i].to_bits(),
            reference[i].to_bits(),
            "{name} diverged at lane {i}: got {} expected {}",
            sum[i],
            reference[i]
        );
    }

    ALLOC_COUNT.store(0, Ordering::Relaxed);
    ALLOC_BYTES.store(0, Ordering::Relaxed);
    for _ in 0..iters {
        let t0 = Instant::now();
        let (e, g, c) = step(cols, &mut sum);
        total_us.push(t0.elapsed().as_secs_f64() * 1e6);
        exec_us.push(e);
        gather_us.push(g);
        calls = c;
    }
    let allocs = ALLOC_COUNT.load(Ordering::Relaxed) as f64 / iters as f64;
    let abytes = ALLOC_BYTES.load(Ordering::Relaxed) as f64 / iters as f64;
    println!(
        "{name:16} calls={calls:2}  total p50={:6.2} p95={:6.2} us | rul={:6.2} gather={:5.2} us | allocs={allocs:4.1} ({abytes:7.0} B)",
        pct(&mut total_us, 0.50),
        pct(&mut total_us, 0.95),
        pct(&mut exec_us, 0.50),
        pct(&mut gather_us, 0.50),
    );
}

fn main() {
    let (add2, c2) = assemble(ADD2);
    let (add4, c4) = assemble(ADD4);
    let (add8, c8) = assemble(ADD8);
    let (add16, c16) = assemble(ADD16);
    println!(
        "Compile (assemble + verify, ms): add2={c2:.3}  add4={c4:.3}  add8={c8:.3}  add16={c16:.3}"
    );
    let iters = 400;

    for terms in [2usize, 4, 8, 16] {
        let cols = make_columns(terms);
        let mut reference = cols[0].clone();
        for c in &cols[1..] {
            for (dst, &src) in reference.iter_mut().zip(c) {
                *dst += src;
            }
        }
        println!("\n=== {terms} terms (BLOCK={BLOCK}, exact f64 bit-parity verified) ===");
        let mut scratch = vec![0.0; BLOCK * 15];

        // 1. Pairwise add2 baseline
        run_strategy("add2_only", &cols, &reference, iters, |cols, sum| {
            let tg = Instant::now();
            sum.copy_from_slice(&cols[0]);
            let mut g_us = tg.elapsed().as_secs_f64() * 1e6;
            let mut e_us = 0.0;
            let mut calls = 0;
            for c in &cols[1..] {
                let tg = Instant::now();
                scratch[..BLOCK].copy_from_slice(c);
                g_us += tg.elapsed().as_secs_f64() * 1e6;
                let te = Instant::now();
                let out = add2.execute_column(&[sum, &scratch[..BLOCK]]).unwrap();
                e_us += te.elapsed().as_secs_f64() * 1e6;
                let tg = Instant::now();
                sum.copy_from_slice(&out);
                g_us += tg.elapsed().as_secs_f64() * 1e6;
                calls += 1;
            }
            (e_us, g_us, calls)
        });

        // 2. Current FrozenBm25 add4 + add2 tail
        run_strategy("add4+add2", &cols, &reference, iters, |cols, sum| {
            let tg = Instant::now();
            sum.copy_from_slice(&cols[0]);
            let mut g_us = tg.elapsed().as_secs_f64() * 1e6;
            let mut e_us = 0.0;
            let mut calls = 0;
            let mut rest = &cols[1..];
            while rest.len() >= 3 {
                let tg = Instant::now();
                for j in 0..3 {
                    scratch[j * BLOCK..(j + 1) * BLOCK].copy_from_slice(&rest[j]);
                }
                g_us += tg.elapsed().as_secs_f64() * 1e6;
                let te = Instant::now();
                let out = add4
                    .execute_column(&[
                        sum,
                        &scratch[..BLOCK],
                        &scratch[BLOCK..2 * BLOCK],
                        &scratch[2 * BLOCK..3 * BLOCK],
                    ])
                    .unwrap();
                e_us += te.elapsed().as_secs_f64() * 1e6;
                let tg = Instant::now();
                sum.copy_from_slice(&out);
                g_us += tg.elapsed().as_secs_f64() * 1e6;
                calls += 1;
                rest = &rest[3..];
            }
            for c in rest {
                let tg = Instant::now();
                scratch[..BLOCK].copy_from_slice(c);
                g_us += tg.elapsed().as_secs_f64() * 1e6;
                let te = Instant::now();
                let out = add2.execute_column(&[sum, &scratch[..BLOCK]]).unwrap();
                e_us += te.elapsed().as_secs_f64() * 1e6;
                let tg = Instant::now();
                sum.copy_from_slice(&out);
                g_us += tg.elapsed().as_secs_f64() * 1e6;
                calls += 1;
            }
            (e_us, g_us, calls)
        });

        // 3. Fused add16 / add8 / add4 / add2
        run_strategy("fused_2/4/8/16", &cols, &reference, iters, |cols, sum| {
            let tg = Instant::now();
            sum.copy_from_slice(&cols[0]);
            let mut g_us = tg.elapsed().as_secs_f64() * 1e6;
            let mut e_us = 0.0;
            let mut calls = 0;
            let mut rest = &cols[1..];
            while !rest.is_empty() {
                let (h, take) = if rest.len() >= 15 {
                    (&add16, 15)
                } else if rest.len() >= 7 {
                    (&add8, 7)
                } else if rest.len() >= 3 {
                    (&add4, 3)
                } else {
                    (&add2, 1)
                };
                let tg = Instant::now();
                for j in 0..take {
                    scratch[j * BLOCK..(j + 1) * BLOCK].copy_from_slice(&rest[j]);
                }
                g_us += tg.elapsed().as_secs_f64() * 1e6;
                let mut inputs: [&[f64]; 16] = [&[]; 16];
                inputs[0] = &*sum;
                for (j, slot) in inputs[1..=take].iter_mut().enumerate() {
                    *slot = &scratch[j * BLOCK..(j + 1) * BLOCK];
                }
                let te = Instant::now();
                let out = h.execute_column(&inputs[..=take]).unwrap();
                e_us += te.elapsed().as_secs_f64() * 1e6;
                let tg = Instant::now();
                sum.copy_from_slice(&out);
                g_us += tg.elapsed().as_secs_f64() * 1e6;
                calls += 1;
                rest = &rest[take..];
            }
            (e_us, g_us, calls)
        });
    }
}
