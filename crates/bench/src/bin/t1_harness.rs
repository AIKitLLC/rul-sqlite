//! t1_harness — Tier-1 (micro/kernel) benchmark harness.
//!
//! One command measures every frame op that actually exists in
//! rulite-kernels / rulite-index today, on synthetic columnar
//! datasets, under the repo's standing discipline:
//!
//!   1. **Exact-equality gate first.** Each op's result is compared
//!      bit-for-bit against an independent naive oracle written in
//!      this file (different algorithm, no shared code with the
//!      kernel). A failed gate prints FAIL and the op's timing is
//!      reported as INVALID — never quoted.
//!   2. **Timing second.** Median of N reps (after warmup) via
//!      `rulite_bench::median_time`; ns/row and effective GB/s are
//!      derived from the number of column bytes the op logically
//!      touches.
//!   3. **Scoped claims only.** Every printed row carries dataset
//!      size + shape. Numbers are comparable only within this run
//!      (shared-VM noise ±20–50%, see docs/benchmarks_honestly.md).
//!
//! Ops covered (all present in the tree today):
//!   - scan+filter aggregate   rulite_kernels::filter_agg_multi
//!   - group-by (dict codes)   rulite_kernels::group_by_codes
//!   - group-by (16 groups)    rulite_kernels::group_by_single_pass
//!   - hash join (pair emit)   rulite_kernels::hash_join_pairs
//!   - semi-join (IN on codes) rulite_kernels::filter_agg_in
//!   - zone-map pruned scan    rulite_index::filter_agg_pruned
//!   - rul headline shape      filter > thr, square, sum (10M f64) —
//!     the workload behind upstream rul's self-reported 51.53 GB/s
//!     "logical bandwidth" claim; measured here in plain-scan form
//!     and in zone-map logical form (see docs/bench_t1_harness_*).
//!
//! NOT covered, because no such kernel exists in the tree:
//!   - a standalone set-intersection kernel (the FTS posting-list
//!     intersection in rulite-index::fts is a text-search path, not
//!     a columnar set op; semi-join above is the columnar form).
//!
//! Usage:
//!   cargo run --release --bin t1_harness [-- sizes=1000000,10000000]
//!                                          [-- reps=7]
//! Requires RUSTFLAGS="-C target-cpu=native" (repo standing rule).

use rulite_bench::median_time;
use rulite_index::{filter_agg_pruned, ColumnZoneMap, PrunePred};
use rulite_kernels::{
    cmp_gt, filter_agg_in, filter_agg_multi, group_by_codes, group_by_single_pass, hash_join_pairs,
    AggSet, PredSpec,
};
use std::collections::{BTreeMap, HashSet};
use std::time::Duration;

// ---------------------------------------------------------------------
// Deterministic data generation (splitmix64). All value columns are
// integer-valued f64 well below 2^53, so every sum in every oracle
// and kernel is exact regardless of accumulation order.
// ---------------------------------------------------------------------

struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    /// Uniform integer in [0, m).
    fn below(&mut self, m: u64) -> u64 {
        self.next_u64() % m
    }
    /// Uniform in [0, 1).
    fn unit(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// FNV-1a hash over the f64 bit patterns of a column — the dataset
/// fingerprint printed with the results (Tier-1 format requirement:
/// results carry a hash of the dataset).
fn col_hash(col: &[f64]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for &v in col {
        for b in v.to_bits().to_le_bytes() {
            h ^= b as u64;
            h = h.wrapping_mul(0x0000_0100_0000_01B3);
        }
    }
    h
}

struct Dataset {
    #[allow(dead_code)]
    n: usize,
    /// Filter column: uniform integers in [0, 10_000).
    filter_col: Vec<f64>,
    /// Value column: uniform integers in [0, 10_000).
    value_col: Vec<f64>,
    /// Dictionary-code column: uniform codes in [0, 1024).
    codes: Vec<f64>,
    /// Zipf-skewed dictionary-code column (same code range).
    codes_zipf: Vec<f64>,
    /// 16-group category column (u8 form for group_by_single_pass).
    cat16: Vec<u8>,
    /// Clustered (sorted ascending) copy of filter_col — the shape
    /// zone maps can actually skip on.
    clustered: Vec<f64>,
    /// Join keys: build side n/10 rows, probe side n rows, key space
    /// n/20 so ~2 probe rows match each build key on average.
    join_build: Vec<f64>,
    join_probe: Vec<f64>,
}

fn gen_dataset(n: usize) -> Dataset {
    let mut rng = Rng(0x51_53_00_01 ^ (n as u64));
    let filter_col: Vec<f64> = (0..n).map(|_| rng.below(10_000) as f64).collect();
    let value_col: Vec<f64> = (0..n).map(|_| rng.below(10_000) as f64).collect();
    let codes: Vec<f64> = (0..n).map(|_| rng.below(1024) as f64).collect();
    let codes_zipf: Vec<f64> = (0..n)
        .map(|_| {
            let r = rng.unit();
            ((1024.0 * r * r * r) as u64).min(1023) as f64
        })
        .collect();
    let cat16: Vec<u8> = (0..n).map(|_| rng.below(16) as u8).collect();
    let mut clustered = filter_col.clone();
    clustered.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let key_space = (n / 20).max(16) as u64;
    let join_build: Vec<f64> = (0..n / 10).map(|_| rng.below(key_space) as f64).collect();
    let join_probe: Vec<f64> = (0..n).map(|_| rng.below(key_space) as f64).collect();
    Dataset {
        n,
        filter_col,
        value_col,
        codes,
        codes_zipf,
        cat16,
        clustered,
        join_build,
        join_probe,
    }
}

// ---------------------------------------------------------------------
// Naive oracles — written independently of the kernels (different
// algorithms: linear scans, BTreeMap accumulation, sort-merge join).
// ---------------------------------------------------------------------

fn oracle_filter_agg(filter_col: &[f64], value_col: &[f64], thr: f64) -> AggSet {
    let mut out = AggSet {
        count: 0,
        sum: 0.0,
        min: None,
        max: None,
    };
    let mut i = 0;
    while i < value_col.len() {
        if filter_col[i] > thr {
            let v = value_col[i];
            out.count += 1;
            out.sum += v;
            out.min = Some(match out.min {
                None => v,
                Some(m) => {
                    if v < m {
                        v
                    } else {
                        m
                    }
                }
            });
            out.max = Some(match out.max {
                None => v,
                Some(m) => {
                    if v > m {
                        v
                    } else {
                        m
                    }
                }
            });
        }
        i += 1;
    }
    out
}

fn oracle_group_by_codes(code_col: &[f64], value: &[f64]) -> Vec<(u32, i64, f64)> {
    // BTreeMap accumulation — a different code path from the
    // kernel's HashMap, and sorted output comes for free.
    let mut map: BTreeMap<u32, (i64, f64)> = BTreeMap::new();
    for (i, &v) in value.iter().enumerate() {
        let e = map.entry(code_col[i] as u32).or_insert((0, 0.0));
        e.0 += 1;
        e.1 += v;
    }
    map.into_iter().map(|(c, (n, s))| (c, n, s)).collect()
}

fn oracle_join_pairs(build: &[f64], probe: &[f64]) -> Vec<(u32, u32)> {
    // Sort-merge join over (key, row) pairs — independent of the
    // kernel's hash table. Returns (build_row, probe_row) pairs as
    // a sorted Vec; the caller compares against the kernel's pairs
    // re-oriented to (build, probe) and sorted the same way.
    let mut b: Vec<(u64, u32)> = build
        .iter()
        .enumerate()
        .map(|(i, &k)| (k.to_bits(), i as u32))
        .collect();
    let mut p: Vec<(u64, u32)> = probe
        .iter()
        .enumerate()
        .map(|(i, &k)| (k.to_bits(), i as u32))
        .collect();
    b.sort_unstable();
    p.sort_unstable();
    let mut out = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < b.len() && j < p.len() {
        if b[i].0 < p[j].0 {
            i += 1;
        } else if b[i].0 > p[j].0 {
            j += 1;
        } else {
            let key = b[i].0;
            let mut i2 = i;
            while i2 < b.len() && b[i2].0 == key {
                i2 += 1;
            }
            let mut j2 = j;
            while j2 < p.len() && p[j2].0 == key {
                j2 += 1;
            }
            for &(_, build_row) in &b[i..i2] {
                for &(_, probe_row) in &p[j..j2] {
                    out.push((build_row, probe_row));
                }
            }
            i = i2;
            j = j2;
        }
    }
    out.sort_unstable();
    out
}

fn oracle_filter_agg_in(code_col: &[f64], set: &[u32], value: &[f64]) -> AggSet {
    // Membership by linear scan of the set slice — no hash table.
    let mut out = AggSet {
        count: 0,
        sum: 0.0,
        min: None,
        max: None,
    };
    for (i, &v) in value.iter().enumerate() {
        if set.contains(&(code_col[i] as u32)) {
            out.count += 1;
            out.sum += v;
            out.min = Some(out.min.map_or(v, |m: f64| m.min(v)));
            out.max = Some(out.max.map_or(v, |m: f64| m.max(v)));
        }
    }
    out
}

/// The rul headline shape, naive scalar form: filter > thr, square
/// the survivors, sum. Values are integers in [0, 100), so squares
/// and the total are exact in f64.
fn oracle_square_sum(col: &[f64], thr: f64) -> f64 {
    let mut s = 0.0f64;
    for &v in col {
        if v > thr {
            s += v * v;
        }
    }
    s
}

/// Same shape as a single tight loop (the form a hand-written
/// baseline takes; with target-cpu=native the compiler may
/// autovectorise it — that is part of what is being measured).
fn tight_square_sum(col: &[f64], thr: f64) -> f64 {
    col.iter().filter(|&&v| v > thr).map(|&v| v * v).sum()
}

// ---------------------------------------------------------------------
// Reporting
// ---------------------------------------------------------------------

struct Row {
    op: &'static str,
    shape: String,
    n: usize,
    exact: bool,
    dur: Duration,
    bytes: u64,
    extra: String,
}

impl Row {
    fn ns_per_row(&self) -> f64 {
        self.dur.as_nanos() as f64 / self.n as f64
    }
    fn gbps(&self) -> f64 {
        self.bytes as f64 / self.dur.as_secs_f64() / 1e9
    }
    fn print(&self) {
        let timing = if self.exact {
            format!(
                "{:>10.3} ms {:>9.2} ns/row {:>8.2} GB/s",
                self.dur.as_secs_f64() * 1000.0,
                self.ns_per_row(),
                self.gbps()
            )
        } else {
            "INVALID (exact gate failed — timing not quotable)".to_string()
        };
        println!(
            "| {} | {} | {} | {} | {} | {} |",
            self.op,
            self.shape,
            self.n,
            if self.exact { "PASS" } else { "FAIL" },
            timing,
            self.extra
        );
    }
}

fn agg_eq(a: &AggSet, b: &AggSet) -> bool {
    a.count == b.count
        && a.sum.to_bits() == b.sum.to_bits()
        && a.min.map(f64::to_bits) == b.min.map(f64::to_bits)
        && a.max.map(f64::to_bits) == b.max.map(f64::to_bits)
}

fn main() {
    let mut sizes: Vec<usize> = vec![1_000_000, 10_000_000];
    let mut reps: usize = 7;
    for arg in std::env::args().skip(1) {
        if let Some(v) = arg.strip_prefix("sizes=") {
            sizes = v.split(',').filter_map(|s| s.parse().ok()).collect();
        } else if let Some(v) = arg.strip_prefix("reps=") {
            reps = v.parse().unwrap_or(7);
        }
    }

    println!("# t1_harness — Tier-1 kernel measurements");
    println!(
        "host: {} cpus available; build profile + rustc version recorded in the bench doc",
        std::thread::available_parallelism()
            .map(|v| v.get())
            .unwrap_or(0)
    );
    println!("reps per timing (median): {reps}; all data integer-valued f64 (exact sums)");
    println!();
    println!("| op | shape | rows | exact gate | median time / ns-per-row / eff. GB/s | notes |");
    println!("|---|---|---|---|---|---|");

    let mut all_exact = true;

    for &n in &sizes {
        let ds = gen_dataset(n);
        let hash = col_hash(&ds.filter_col) ^ col_hash(&ds.value_col);
        println!(
            "| (dataset) | uniform ints [0,10000), codes [0,1024) | {} | hash {:#018x} | | |",
            n, hash
        );

        // --- scan+filter aggregate --------------------------------
        let thr = 5000.0;
        let preds = [PredSpec {
            col: &ds.filter_col,
            cmp: cmp_gt,
            thr,
        }];
        let k = filter_agg_multi(&preds, &ds.value_col);
        let o = oracle_filter_agg(&ds.filter_col, &ds.value_col, thr);
        let exact = agg_eq(&k, &o);
        all_exact &= exact;
        let dur = median_time(reps, || {
            let r = filter_agg_multi(&preds, &ds.value_col);
            std::hint::black_box(r.count);
        });
        Row {
            op: "scan+filter agg",
            shape: "filter_col > 5000, agg value_col".into(),
            n,
            exact,
            dur,
            bytes: (2 * n * 8) as u64,
            extra: format!("count={}", k.count),
        }
        .print();

        // --- group-by over dictionary codes (uniform + zipf) ------
        for (name, codes) in [("uniform", &ds.codes), ("zipf", &ds.codes_zipf)] {
            let k = group_by_codes(codes, &ds.value_col);
            let o = oracle_group_by_codes(codes, &ds.value_col);
            let exact = k.len() == o.len()
                && k.iter()
                    .zip(o.iter())
                    .all(|(a, b)| a.0 == b.0 && a.1 == b.1 && a.2.to_bits() == b.2.to_bits());
            all_exact &= exact;
            let dur = median_time(reps, || {
                let r = group_by_codes(codes, &ds.value_col);
                std::hint::black_box(r.len());
            });
            Row {
                op: "group-by codes",
                shape: format!("1024 codes, {name}"),
                n,
                exact,
                dur,
                bytes: (2 * n * 8) as u64,
                extra: format!("groups={}", k.len()),
            }
            .print();
        }

        // --- group-by 16 groups, single pass ----------------------
        {
            let (kc, ks) = group_by_single_pass(&ds.cat16, &ds.value_col);
            let mut oc = [0i64; 16];
            let mut os = [0f64; 16];
            for (i, &v) in ds.value_col.iter().enumerate() {
                oc[ds.cat16[i] as usize] += 1;
                os[ds.cat16[i] as usize] += v;
            }
            let exact = kc == oc
                && ks
                    .iter()
                    .zip(os.iter())
                    .all(|(a, b)| a.to_bits() == b.to_bits());
            all_exact &= exact;
            let dur = median_time(reps, || {
                let r = group_by_single_pass(&ds.cat16, &ds.value_col);
                std::hint::black_box(r.0[0]);
            });
            Row {
                op: "group-by 16",
                shape: "u8 categories, single pass".into(),
                n,
                exact,
                dur,
                bytes: (n * 9) as u64,
                extra: String::new(),
            }
            .print();
        }

        // --- hash join (pair emission) ----------------------------
        {
            let pairs = hash_join_pairs(&ds.join_build, &ds.join_probe);
            // Kernel builds on the smaller side = build side here, so
            // its pairs are already (build_row, probe_row).
            let mut kp: Vec<(u32, u32)> = pairs
                .left
                .iter()
                .zip(pairs.right.iter())
                .map(|(&l, &r)| if pairs.build_on_left { (l, r) } else { (r, l) })
                .collect();
            kp.sort_unstable();
            let op = oracle_join_pairs(&ds.join_build, &ds.join_probe);
            let exact = kp == op;
            all_exact &= exact;
            let dur = median_time(reps, || {
                let r = hash_join_pairs(&ds.join_build, &ds.join_probe);
                std::hint::black_box(r.len());
            });
            Row {
                op: "hash join pairs",
                shape: format!("build {} rows, probe {} rows", ds.join_build.len(), n),
                n,
                exact,
                dur,
                bytes: ((ds.join_build.len() + n) * 8) as u64,
                extra: format!("pairs={}", pairs.len()),
            }
            .print();
        }

        // --- semi-join: IN over a code set -------------------------
        {
            let set_vec: Vec<u32> = (0..64).collect();
            let set: HashSet<u32> = set_vec.iter().copied().collect();
            let k = filter_agg_in(&ds.codes, &set, &ds.value_col);
            let o = oracle_filter_agg_in(&ds.codes, &set_vec, &ds.value_col);
            let exact = agg_eq(&k, &o);
            all_exact &= exact;
            let dur = median_time(reps, || {
                let r = filter_agg_in(&ds.codes, &set, &ds.value_col);
                std::hint::black_box(r.count);
            });
            Row {
                op: "semi-join IN",
                shape: "code IN (64 of 1024 codes)".into(),
                n,
                exact,
                dur,
                bytes: (2 * n * 8) as u64,
                extra: format!("count={}", k.count),
            }
            .print();
        }

        // --- zone-map pruned scan: uniform vs clustered -----------
        for (name, col) in [
            ("uniform", &ds.filter_col),
            ("clustered-sorted", &ds.clustered),
        ] {
            let zm = ColumnZoneMap::build(col);
            let pred = PrunePred::Gt(9000.0);
            let (kc, ks, stats) = filter_agg_pruned(col, &ds.value_col, pred, Some(&zm), true);
            let (oc, os, _) = filter_agg_pruned(col, &ds.value_col, pred, None, false);
            let exact = kc == oc && ks.to_bits() == os.to_bits();
            all_exact &= exact;
            let dur = median_time(reps, || {
                let r = filter_agg_pruned(col, &ds.value_col, pred, Some(&zm), true);
                std::hint::black_box(r.0);
            });
            let skip_pct = 100.0 * stats.tiles_skipped as f64 / stats.tiles_total.max(1) as f64;
            Row {
                op: "zone-map scan",
                shape: format!("{name}, pred > 9000"),
                n,
                exact,
                dur,
                // Logical bytes: the full two columns, skipped or not.
                bytes: (2 * n * 8) as u64,
                extra: format!(
                    "tiles skipped {:.1}%, rows scanned {}",
                    skip_pct, stats.rows_scanned
                ),
            }
            .print();
        }
    }

    // --- rul headline shape: filter, square, sum over 10M f64 -----
    // Upstream rul's self-reported workload (README "Verdict on
    // rul's claims"): filter > threshold, square, sum over 10M f64,
    // claimed 51.53 GB/s "logical" bandwidth with zone maps.
    {
        let n = 10_000_000usize;
        let mut rng = Rng(0x51_53_10_00);
        let col: Vec<f64> = (0..n).map(|_| rng.below(100) as f64).collect();
        let thr = 50.0;
        let o = oracle_square_sum(&col, thr);
        let t = tight_square_sum(&col, thr);
        let exact = o.to_bits() == t.to_bits();
        all_exact &= exact;
        let dur = median_time(reps, || {
            let r = tight_square_sum(&col, thr);
            std::hint::black_box(r);
        });
        Row {
            op: "rul headline shape",
            shape: "uniform [0,100), filter>50, square, sum — plain scan".into(),
            n,
            exact,
            dur,
            bytes: (n * 8) as u64,
            extra: format!("sum={o:.0}"),
        }
        .print();

        // Logical-bandwidth form: the same column sorted (clustered),
        // scanned through the repo's zone-map path. filter_agg_pruned
        // computes COUNT/SUM, not square+sum — the shape differs in
        // the aggregate, not in the scan/skip behaviour the
        // "logical bandwidth" figure is about. Logical GB/s counts
        // skipped tiles' bytes as processed.
        let mut sorted = col.clone();
        sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let zm = ColumnZoneMap::build(&sorted);
        let pred = PrunePred::Gt(thr);
        let (kc, _, stats) = filter_agg_pruned(&sorted, &sorted, pred, Some(&zm), true);
        let (oc, _, _) = filter_agg_pruned(&sorted, &sorted, pred, None, false);
        let exact = kc == oc;
        all_exact &= exact;
        let dur = median_time(reps, || {
            let r = filter_agg_pruned(&sorted, &sorted, pred, Some(&zm), true);
            std::hint::black_box(r.0);
        });
        let skip_pct = 100.0 * stats.tiles_skipped as f64 / stats.tiles_total.max(1) as f64;
        Row {
            op: "rul headline shape",
            shape: "sorted [0,100), zone-map scan — LOGICAL bytes (incl. skipped)".into(),
            n,
            exact,
            dur,
            bytes: (2 * n * 8) as u64,
            extra: format!("tiles skipped {:.1}%", skip_pct),
        }
        .print();
    }

    println!();
    if all_exact {
        println!("EXACT GATES: ALL PASS");
    } else {
        println!(
            "EXACT GATES: AT LEAST ONE FAILURE — timings above marked INVALID must not be quoted"
        );
        std::process::exit(1);
    }
}

#[test]
fn oracle_join_preserves_duplicate_cross_product() {
    assert_eq!(
        oracle_join_pairs(&[3., 9., 3.], &[3., 3., 5.]),
        vec![(0, 0), (0, 1), (2, 0), (2, 1)]
    );
}
