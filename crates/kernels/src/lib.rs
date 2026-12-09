//! rulite-kernels — glue compute kernels over raw slices.
//!
//! These are the parts of rul-sqlite that are NOT rul programs: rul's
//! columnar DAG has no group-by node and returns one scalar per
//! program, so group-by is orchestrated here in glue. Kernels operate
//! on plain slices only — this crate depends on nothing, not even the
//! column storage types.
//!
//! Exactness premise: sums here are integer-valued f64 (< 2^53), so
//! accumulation order (single-pass, chunked, parallel) never changes
//! the result. That is what makes the threaded variant below exact,
//! not approximate.

/// The group-by category column as u8 codes, built once by the caller
/// (outside timing). Group keys must be integer-valued in 0..16.
pub fn categories_u8(category: &[f64]) -> Vec<u8> {
    category.iter().map(|&v| v as u8).collect()
}

/// v3 (audit DO NOW #1): single-pass group-by. v1/v2 ran 32 rul
/// programs = 32 full passes over the category+amount columns
/// (~37–78 ms measured). This reads each row exactly once, accumulating
/// count+sum for all 16 groups in one pass over a u8 category array
/// plus the f64 amount column: 2.31 ms with f64 categories and 1.46 ms
/// with u8 categories in the audit's harness. The rul 32-pass path is
/// kept in the benchmark as the comparison row.
pub fn group_by_single_pass(cat_u8: &[u8], amount: &[f64]) -> ([i64; 16], [f64; 16]) {
    let mut counts = [0i64; 16];
    let mut sums = [0f64; 16];
    for (i, &a) in amount.iter().enumerate() {
        let g = cat_u8[i] as usize;
        counts[g] += 1;
        sums[g] += a;
    }
    (counts, sums)
}

/// Chunked std::thread variant of [`group_by_single_pass`]: split both
/// columns into `threads` contiguous chunks, each thread accumulates
/// private [16] count/sum arrays, then merge. Measured in
/// docs/parallel_and_wasm_2026-12-09.md as the reliable parallel win
/// (2.95× at 16M rows, 4 threads, on the benchmark VM).
pub fn group_by_parallel(cat_u8: &[u8], amount: &[f64], threads: usize) -> ([i64; 16], [f64; 16]) {
    let n = amount.len();
    let threads = threads.max(1);
    let chunk = n.div_ceil(threads);
    let partials: Vec<([i64; 16], [f64; 16])> = std::thread::scope(|s| {
        let mut handles = Vec::new();
        for t in 0..threads {
            let lo = t * chunk;
            if lo >= n {
                break;
            }
            let hi = ((t + 1) * chunk).min(n);
            let c = &cat_u8[lo..hi];
            let a = &amount[lo..hi];
            handles.push(s.spawn(move || group_by_single_pass(c, a)));
        }
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    let mut counts = [0i64; 16];
    let mut sums = [0f64; 16];
    for (pc, ps) in partials {
        for g in 0..16 {
            counts[g] += pc[g];
            sums[g] += ps[g];
        }
    }
    (counts, sums)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(n: usize) -> (Vec<u8>, Vec<f64>) {
        // deterministic pseudo-data, integer-valued amounts
        let cat: Vec<u8> = (0..n).map(|i| ((i * 7 + 3) % 16) as u8).collect();
        let amt: Vec<f64> = (0..n).map(|i| ((i * 13) % 10_000 + 1) as f64).collect();
        (cat, amt)
    }

    fn brute_force(cat_u8: &[u8], amount: &[f64]) -> ([i64; 16], [f64; 16]) {
        let mut counts = [0i64; 16];
        let mut sums = [0f64; 16];
        for g in 0..16usize {
            for i in 0..amount.len() {
                if cat_u8[i] as usize == g {
                    counts[g] += 1;
                    sums[g] += amount[i];
                }
            }
        }
        (counts, sums)
    }

    #[test]
    fn single_pass_matches_brute_force() {
        let (cat, amt) = sample(10_001);
        assert_eq!(group_by_single_pass(&cat, &amt), brute_force(&cat, &amt));
    }

    #[test]
    fn parallel_matches_single_pass_for_ragged_chunks() {
        let (cat, amt) = sample(10_001); // not divisible by any thread count below
        let want = group_by_single_pass(&cat, &amt);
        for threads in [1, 2, 3, 4, 7, 16] {
            assert_eq!(group_by_parallel(&cat, &amt, threads), want, "threads={threads}");
        }
    }

    #[test]
    fn categories_u8_roundtrip() {
        let f: Vec<f64> = (0..16).map(|i| i as f64).collect();
        assert_eq!(categories_u8(&f), (0..16u8).collect::<Vec<_>>());
    }
}
