//! Adversarial integration tests for `rulite_kernels::spill` (#425).
//!
//! Exercises disk-spilling HashAgg (`spill_group_by_sum_count`,
//! `spill_group_by_i64_sum_count`) and Grace Hash Join (`spill_hash_join_pairs`)
//! against in-memory oracles across:
//! - `-0.0` vs `+0.0` canonical collapsing (both agg and join, both build sides)
//! - special IEEE 754 floats (distinct quiet/negative/signaling NaN payloads,
//!   `±INFINITY`, `±MIN_POSITIVE`, subnormals, `f64::MIN`, `f64::MAX`)
//! - extreme single-key skew (`MemoryBudgetExceeded`) and exact 16-level
//!   hash-chain adversaries (`MaxRecursionDepthExceeded` at `MAX_RECURSION_DEPTH`)
//!   with strict temp-directory cleanup verification on every error path
//! - budgets smaller than one entry, exact 1-entry boundaries, invalid configs,
//!   and `max_partitions > 64` (on-demand file handle opening path)
//! - empty, single-row, disjoint join, and `200 × 200` Cartesian duplicate keys
//! - multi-seed deterministic `xorshift64` fuzz sweeps (20k–50k rows) across
//!   tight spill budgets forcing multi-level recursion

#![cfg(not(target_arch = "wasm32"))]

use std::collections::HashMap;
use std::error::Error;
use std::fs;
use std::path::Path;

use rulite_kernels::spill::{
    DEFAULT_MAX_PARTITIONS, DEFAULT_MEMORY_LIMIT_BYTES, MAX_RECURSION_DEPTH,
};
use rulite_kernels::{
    hash_join_pairs, spill_group_by_i64_sum_count, spill_group_by_sum_count, spill_hash_join_pairs,
    SpillConfig, SpillError, TempSpillDir,
};

/// Mirrors `crates/kernels/src/spill.rs::canon_bits` (`-0.0` -> `+0.0`).
#[inline]
fn oracle_canon_bits(v: f64) -> u64 {
    if v == 0.0 {
        0.0f64.to_bits()
    } else {
        v.to_bits()
    }
}

/// Mirrors `crates/kernels/src/spill.rs::hash_key_for_depth` so tests can
/// deterministically construct exact `MAX_RECURSION_DEPTH` collision chains.
/// If the production hash changes, the `max_recursion_depth_*` tests fail
/// loudly rather than silently passing.
#[inline]
fn mirror_hash_key_for_depth(bits: u64, depth: usize) -> u64 {
    let salt = (depth as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    let mut z = bits.wrapping_add(salt);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// Deterministic `xorshift64` PRNG for reproducible fuzz sweeps.
struct XorShift64(u64);

impl XorShift64 {
    fn new(seed: u64) -> Self {
        assert_ne!(seed, 0, "xorshift64 seed must be non-zero");
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn gen_range(&mut self, upper: u64) -> u64 {
        self.next_u64() % upper
    }
}

fn oracle_group_by_f64(keys: &[f64], values: &[f64]) -> Vec<(f64, i64, f64)> {
    let mut map: HashMap<u64, (i64, f64)> = HashMap::new();
    for (&k, &v) in keys.iter().zip(values.iter()) {
        // Initialize with `(1, v)` (matching `spill.rs`) rather than `(0, 0.0) + v`
        // so single-row `-0.0` and signaling NaN payloads are preserved verbatim.
        map.entry(oracle_canon_bits(k))
            .and_modify(|entry| {
                entry.0 += 1;
                entry.1 += v;
            })
            .or_insert((1, v));
    }
    let mut out: Vec<(f64, i64, f64)> = map
        .into_iter()
        .map(|(bits, (cnt, sum))| (f64::from_bits(bits), cnt, sum))
        .collect();
    out.sort_by(|a, b| a.0.total_cmp(&b.0));
    out
}

fn oracle_group_by_i64(keys: &[i64], values: &[f64]) -> Vec<(i64, i64, f64)> {
    let mut map: HashMap<i64, (i64, f64)> = HashMap::new();
    for (&k, &v) in keys.iter().zip(values.iter()) {
        map.entry(k)
            .and_modify(|entry| {
                entry.0 += 1;
                entry.1 += v;
            })
            .or_insert((1, v));
    }
    let mut out: Vec<(i64, i64, f64)> = map.into_iter().map(|(k, (c, s))| (k, c, s)).collect();
    out.sort_unstable_by_key(|r| r.0);
    out
}

fn oracle_join(left: &[f64], right: &[f64]) -> Vec<(u32, u32)> {
    let pairs = hash_join_pairs(left, right);
    let mut out: Vec<(u32, u32)> = pairs.left.into_iter().zip(pairs.right).collect();
    out.sort_unstable();
    out
}

fn assert_agg_bits_eq(got: &[(f64, i64, f64)], want: &[(f64, i64, f64)], ctx: &str) {
    assert_eq!(got.len(), want.len(), "len mismatch: {ctx}");
    for (i, (g, w)) in got.iter().zip(want.iter()).enumerate() {
        assert_eq!(g.0.to_bits(), w.0.to_bits(), "key bits at row {i}: {ctx}");
        assert_eq!(g.1, w.1, "count at row {i}: {ctx}");
        assert_eq!(g.2.to_bits(), w.2.to_bits(), "sum bits at row {i}: {ctx}");
        if i > 0 {
            assert!(
                got[i - 1].0.total_cmp(&g.0).is_lt(),
                "output not strictly sorted by total_cmp at row {i}: {ctx}"
            );
        }
    }
}

fn assert_dir_empty(path: &Path, ctx: &str) {
    let entries: Vec<_> = fs::read_dir(path)
        .expect("read spill parent dir")
        .collect::<Result<Vec<_>, _>>()
        .expect("read dir entry");
    assert!(
        entries.is_empty(),
        "leaked spill files/dirs ({ctx}): {entries:?}"
    );
}

fn special_floats() -> Vec<f64> {
    vec![
        f64::from_bits(0xFFF8_0000_0000_0042), // negative quiet NaN w/ payload
        f64::from_bits(0xFFF8_0000_0000_0000), // negative canonical quiet NaN
        f64::from_bits(0xFFF0_0000_0000_0001), // negative signaling NaN
        f64::NEG_INFINITY,
        f64::MIN,
        -1.0e100,
        -1.0,
        -f64::MIN_POSITIVE,
        f64::from_bits(0x800F_FFFF_FFFF_FFFF), // largest-magnitude negative subnormal
        f64::from_bits(0x8000_0000_0000_0001), // smallest-magnitude negative subnormal
        -0.0,
        0.0,
        f64::from_bits(1), // smallest-magnitude positive subnormal
        f64::from_bits(0x000F_FFFF_FFFF_FFFF), // largest-magnitude positive subnormal
        f64::MIN_POSITIVE,
        1.0,
        1.0e100,
        f64::MAX,
        f64::INFINITY,
        f64::from_bits(0x7FF0_0000_0000_0001), // positive signaling NaN
        f64::NAN,                              // canonical quiet NaN (0x7FF8_0000_0000_0000)
        f64::from_bits(0x7FF8_0000_0000_0001), // quiet NaN payload 1
        f64::from_bits(0x7FF8_0000_0000_0002), // quiet NaN payload 2
    ]
}

/// Finds a key `u64` whose `mirror_hash_key_for_depth(k, d) % 2` matches
/// `base` for all `d` in `match_depths` and differs at `diff_depth` (if `Some`).
fn find_hash_chain_key(
    base: u64,
    match_depths: std::ops::RangeInclusive<usize>,
    diff_depth: Option<usize>,
    start_hint: u64,
) -> u64 {
    let base_bits: Vec<(usize, u64)> = match_depths
        .map(|d| (d, mirror_hash_key_for_depth(base, d) & 1))
        .collect();
    let diff_target = diff_depth.map(|d| (d, (mirror_hash_key_for_depth(base, d) & 1) ^ 1));

    let mut cand = start_hint;
    loop {
        if cand != base
            && base_bits
                .iter()
                .all(|&(d, b)| (mirror_hash_key_for_depth(cand, d) & 1) == b)
            && diff_target.is_none_or(|(d, b)| (mirror_hash_key_for_depth(cand, d) & 1) == b)
        {
            return cand;
        }
        cand = cand.wrapping_add(1);
        assert!(
            cand != start_hint,
            "exhausted search space for hash chain key"
        );
    }
}

#[test]
fn neg_zero_collapses_to_pos_zero_agg_and_join() {
    let parent = TempSpillDir::create(None).unwrap();
    let mut keys = Vec::with_capacity(600);
    let mut vals = Vec::with_capacity(600);
    for i in 0..300 {
        keys.push(if i % 2 == 0 { -0.0 } else { 0.0 });
        vals.push((i % 13 + 1) as f64);
    }
    for i in 1..=300 {
        keys.push(if i % 3 == 0 { -(i as f64) } else { i as f64 });
        vals.push((i % 7 + 1) as f64);
    }
    let want_agg = oracle_group_by_f64(&keys, &vals);
    let zero_row = want_agg
        .iter()
        .find(|r| r.0 == 0.0)
        .expect("zero group present");
    assert_eq!(zero_row.0.to_bits(), 0.0f64.to_bits());
    assert_eq!(zero_row.1, 300);

    // Exercise tight spilling budgets (forcing disk partitioning & recursion)
    // and the in-memory fast path.
    for budget in [512usize, 2048, DEFAULT_MEMORY_LIMIT_BYTES] {
        for max_partitions in [2usize, 3, 8] {
            let cfg = SpillConfig {
                memory_limit_bytes: budget,
                max_partitions,
                spill_dir: Some(parent.path().to_path_buf()),
            };
            let got = spill_group_by_sum_count(&keys, &vals, cfg).unwrap();
            assert_agg_bits_eq(
                &got,
                &want_agg,
                &format!("agg neg_zero budget={budget} p={max_partitions}"),
            );
            assert_dir_empty(parent.path(), "agg neg_zero");
        }
    }

    // Join: mix -0.0 and +0.0 on both sides with extra keys forcing spill.
    let mut left = Vec::with_capacity(220);
    let mut right = Vec::with_capacity(220);
    for i in 0..20 {
        left.push(if i % 2 == 0 { -0.0 } else { 0.0 });
        right.push(if i % 2 == 0 { 0.0 } else { -0.0 });
    }
    for i in 1..=200 {
        left.push(i as f64);
        right.push((i + 50) as f64);
    }
    let want_join = oracle_join(&left, &right);
    let mut want_swapped: Vec<(u32, u32)> = want_join.iter().map(|&(l, r)| (r, l)).collect();
    want_swapped.sort_unstable();

    // 20 duplicates of key 0 require ~48 + 32*4 = 176 B. Use budgets large enough
    // that distinct keys don't hit the single-depth `non_empty_build <= 1` limit
    // under `max_partitions = 2` (tested separately in
    // `single_depth_collision_at_1_entry_budget_documented_and_clean`).
    for budget in [512usize, 2048, DEFAULT_MEMORY_LIMIT_BYTES] {
        for max_partitions in [2usize, 3, 8] {
            let cfg = SpillConfig {
                memory_limit_bytes: budget,
                max_partitions,
                spill_dir: Some(parent.path().to_path_buf()),
            };
            let got = spill_hash_join_pairs(&left, &right, cfg.clone()).unwrap();
            assert_eq!(
                got, want_join,
                "join neg_zero budget={budget} p={max_partitions}"
            );
            assert_dir_empty(parent.path(), "join neg_zero");

            let got_swapped = spill_hash_join_pairs(&right, &left, cfg).unwrap();
            assert_eq!(
                got_swapped, want_swapped,
                "join neg_zero swapped budget={budget} p={max_partitions}"
            );
            assert_dir_empty(parent.path(), "join neg_zero swapped");
        }
    }
}

#[test]
fn special_floats_nan_inf_subnormals_extremes_parity() {
    let parent = TempSpillDir::create(None).unwrap();
    let specials = special_floats();

    // Build repeated keys covering every special float bit pattern + integer values.
    let mut keys = Vec::new();
    let mut vals = Vec::new();
    for round in 0..8 {
        for (idx, &sf) in specials.iter().enumerate() {
            keys.push(sf);
            vals.push(((round * 31 + idx * 7) % 100 + 1) as f64);
        }
    }
    let want_agg = oracle_group_by_f64(&keys, &vals);
    // All entries except -0.0 (collapsed into +0.0) remain distinct.
    assert_eq!(want_agg.len(), specials.len() - 1);

    for budget in [256usize, 512, 1024, DEFAULT_MEMORY_LIMIT_BYTES] {
        for max_partitions in [4usize, 8, 16] {
            let cfg = SpillConfig {
                memory_limit_bytes: budget,
                max_partitions,
                spill_dir: Some(parent.path().to_path_buf()),
            };
            let got = spill_group_by_sum_count(&keys, &vals, cfg).unwrap();
            assert_agg_bits_eq(
                &got,
                &want_agg,
                &format!("special floats agg budget={budget} p={max_partitions}"),
            );
            assert_dir_empty(parent.path(), "special floats agg");
        }
    }

    // Special float values as *values* (1 row per distinct key -> order-independent bits).
    let one_each_keys: Vec<f64> = (0..specials.len()).map(|i| i as f64).collect();
    let want_vals = oracle_group_by_f64(&one_each_keys, &specials);
    let got_vals = spill_group_by_sum_count(
        &one_each_keys,
        &specials,
        SpillConfig {
            memory_limit_bytes: 256,
            max_partitions: 8,
            spill_dir: Some(parent.path().to_path_buf()),
        },
    )
    .unwrap();
    assert_agg_bits_eq(&got_vals, &want_vals, "special float values agg");
    assert_dir_empty(parent.path(), "special float values agg");

    // i64 agg boundary keys (i64::MIN, i64::MAX, -1, 0, 1) with special float values.
    let i64_keys = vec![i64::MAX, i64::MIN, -1, 0, 1, -42, 42, i64::MIN + 1];
    let i64_vals = vec![
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::from_bits(1),
        -0.0,
        f64::MIN_POSITIVE,
        f64::MIN,
        f64::MAX,
        f64::from_bits(0x7FF8_0000_0000_0005),
    ];
    let want_i64 = oracle_group_by_i64(&i64_keys, &i64_vals);
    let got_i64 = spill_group_by_i64_sum_count(
        &i64_keys,
        &i64_vals,
        SpillConfig {
            memory_limit_bytes: 192,
            max_partitions: 4,
            spill_dir: Some(parent.path().to_path_buf()),
        },
    )
    .unwrap();
    assert_eq!(got_i64.len(), want_i64.len());
    for (g, w) in got_i64.iter().zip(want_i64.iter()) {
        assert_eq!(g.0, w.0);
        assert_eq!(g.1, w.1);
        assert_eq!(g.2.to_bits(), w.2.to_bits());
    }
    assert_dir_empty(parent.path(), "i64 special values");

    // Join over special floats with duplicates, reversed order, and tight budgets.
    let mut left = Vec::new();
    let mut right = Vec::new();
    for _ in 0..3 {
        left.extend_from_slice(&specials);
    }
    for &sf in specials.iter().rev() {
        right.push(sf);
    }
    // Add an unmatched NaN payload so non-matching NaN payloads stay disjoint.
    right.push(f64::from_bits(0x7FF8_0000_0000_9999));
    let want_join = oracle_join(&left, &right);

    for budget in [256usize, 512, 1024, DEFAULT_MEMORY_LIMIT_BYTES] {
        for max_partitions in [4usize, 8, 16] {
            let cfg = SpillConfig {
                memory_limit_bytes: budget,
                max_partitions,
                spill_dir: Some(parent.path().to_path_buf()),
            };
            let got = spill_hash_join_pairs(&left, &right, cfg).unwrap();
            assert_eq!(
                got, want_join,
                "special floats join budget={budget} p={max_partitions}"
            );
            assert_dir_empty(parent.path(), "special floats join");
        }
    }
}

#[test]
fn single_depth_collision_at_1_entry_budget_documented_and_clean() {
    // Known limitation in `spill.rs` (lines ~718 and ~1118): when two distinct
    // keys collide into the same bucket at depth 0 AND depth 1 under a 1-entry
    // budget (`max_partitions = 2`), `non_empty.len() <= 1` fails immediately
    // with `MemoryBudgetExceeded` at depth 1 instead of re-salting to depth 2+.
    // Record this behavior explicitly and verify zero leaked temp dirs.
    let parent = TempSpillDir::create(None).unwrap();
    let a = 1.0f64.to_bits();
    let b = find_hash_chain_key(a, 0..=1, None, 2);

    let agg_res = spill_group_by_sum_count(
        &[f64::from_bits(a), f64::from_bits(b)],
        &[1.0, 2.0],
        SpillConfig {
            memory_limit_bytes: 48,
            max_partitions: 2,
            spill_dir: Some(parent.path().to_path_buf()),
        },
    );
    assert!(
        matches!(
            agg_res,
            Err(SpillError::MemoryBudgetExceeded { depth: 1, .. })
        ),
        "expected MemoryBudgetExceeded at depth 1 on 2-key collision, got {agg_res:?}"
    );
    assert_dir_empty(parent.path(), "agg 1-entry depth-1 collision");

    let join_res = spill_hash_join_pairs(
        &[f64::from_bits(a), f64::from_bits(b)],
        &[f64::from_bits(a), f64::from_bits(b)],
        SpillConfig {
            memory_limit_bytes: 64,
            max_partitions: 2,
            spill_dir: Some(parent.path().to_path_buf()),
        },
    );
    assert!(
        matches!(
            join_res,
            Err(SpillError::MemoryBudgetExceeded { depth: 1, .. })
        ),
        "expected MemoryBudgetExceeded at depth 1 on 2-key join collision, got {join_res:?}"
    );
    assert_dir_empty(parent.path(), "join 1-entry depth-1 collision");
}

#[test]
fn extreme_single_key_skew_and_cleanup() {
    let parent = TempSpillDir::create(None).unwrap();

    // Agg collapses identical keys into a single 48 B entry even at minimum budget.
    let agg_keys = vec![7.0; 20_000];
    let agg_vals = vec![1.0; 20_000];
    let got_agg = spill_group_by_sum_count(
        &agg_keys,
        &agg_vals,
        SpillConfig {
            memory_limit_bytes: 48,
            max_partitions: 2,
            spill_dir: Some(parent.path().to_path_buf()),
        },
    )
    .unwrap();
    assert_agg_bits_eq(&got_agg, &[(7.0, 20_000, 20_000.0)], "single-key agg");
    assert_dir_empty(parent.path(), "single-key agg");

    // Join cannot split a single duplicated key exceeding memory_limit_bytes:
    // fails immediately with MemoryBudgetExceeded at depth 1 and cleans temp dir.
    let join_left = vec![7.0; 2_000];
    let join_right = vec![7.0; 2_000];
    for max_partitions in [2usize, 4, DEFAULT_MAX_PARTITIONS] {
        let res = spill_hash_join_pairs(
            &join_left,
            &join_right,
            SpillConfig {
                memory_limit_bytes: 4 * 1024,
                max_partitions,
                spill_dir: Some(parent.path().to_path_buf()),
            },
        );
        match res {
            Err(SpillError::MemoryBudgetExceeded { depth, .. }) => {
                assert_eq!(depth, 1, "unsplittable single key should stop at depth 1");
            }
            other => panic!("expected MemoryBudgetExceeded, got {other:?}"),
        }
        assert_dir_empty(
            parent.path(),
            &format!("single-key join p={max_partitions}"),
        );
    }
}

#[test]
fn max_recursion_depth_triggered_and_temp_dir_deleted() {
    let parent = TempSpillDir::create(None).unwrap();
    let base = 0.0f64.to_bits();

    // Build keys C_1..C_{MAX_RECURSION_DEPTH-1} that stay in base's bucket for
    // depths 0..d and split into the sibling bucket at depth d so non_empty == 2
    // at every recursive level 1..MAX_RECURSION_DEPTH.
    let mut split_chain = Vec::with_capacity(MAX_RECURSION_DEPTH);
    for d in 1..MAX_RECURSION_DEPTH {
        let k = find_hash_chain_key(base, 0..=(d - 1), Some(d), (d as u64 + 1) * 1_000_003);
        split_chain.push(k);
    }

    // 1. Grace Hash Join: 1,200 copies of base exceed 4 KiB budget at depth 16.
    let mut join_left = vec![f64::from_bits(base); 1_200];
    let mut join_right = vec![f64::from_bits(base); 1_200];
    for &c in &split_chain {
        // Use finite, non-NaN f64 representations (or arbitrary bit patterns).
        // `canon_bits` preserves every non-zero bit pattern verbatim.
        join_left.push(f64::from_bits(c));
        join_right.push(f64::from_bits(c));
    }
    let join_res = spill_hash_join_pairs(
        &join_left,
        &join_right,
        SpillConfig {
            memory_limit_bytes: 4 * 1024,
            max_partitions: 2,
            spill_dir: Some(parent.path().to_path_buf()),
        },
    );
    match join_res {
        Err(SpillError::MaxRecursionDepthExceeded {
            depth,
            max_depth,
            partition_bytes,
            memory_limit_bytes,
        }) => {
            assert_eq!(depth, MAX_RECURSION_DEPTH);
            assert_eq!(max_depth, MAX_RECURSION_DEPTH);
            assert!(partition_bytes > memory_limit_bytes);
        }
        other => panic!("expected join MaxRecursionDepthExceeded, got {other:?}"),
    }
    assert_dir_empty(parent.path(), "join max recursion depth");

    // 2. HashAgg (f64 & i64): pair `base` with `twin` colliding on all depths
    //    0..MAX_RECURSION_DEPTH so budget=48 (1 entry) overflows at depth 16.
    let twin = find_hash_chain_key(base, 0..=MAX_RECURSION_DEPTH, None, 0x10_0000);
    let mut agg_bits = vec![base, twin];
    agg_bits.extend_from_slice(&split_chain);
    let agg_f64_keys: Vec<f64> = agg_bits.iter().map(|&b| f64::from_bits(b)).collect();
    let agg_vals = vec![1.0; agg_bits.len()];

    let agg_res = spill_group_by_sum_count(
        &agg_f64_keys,
        &agg_vals,
        SpillConfig {
            memory_limit_bytes: 48,
            max_partitions: 2,
            spill_dir: Some(parent.path().to_path_buf()),
        },
    );
    match &agg_res {
        Err(SpillError::MaxRecursionDepthExceeded {
            depth, max_depth, ..
        }) => {
            assert_eq!(*depth, MAX_RECURSION_DEPTH);
            assert_eq!(*max_depth, MAX_RECURSION_DEPTH);
            assert!(agg_res.as_ref().unwrap_err().source().is_none());
            assert!(agg_res
                .as_ref()
                .unwrap_err()
                .to_string()
                .contains("max recursion depth"));
        }
        other => panic!("expected agg MaxRecursionDepthExceeded, got {other:?}"),
    }
    assert_dir_empty(parent.path(), "agg f64 max recursion depth");

    let agg_i64_keys: Vec<i64> = agg_bits.iter().map(|&b| b as i64).collect();
    let agg_i64_res = spill_group_by_i64_sum_count(
        &agg_i64_keys,
        &agg_vals,
        SpillConfig {
            memory_limit_bytes: 48,
            max_partitions: 2,
            spill_dir: Some(parent.path().to_path_buf()),
        },
    );
    assert!(
        matches!(
            agg_i64_res,
            Err(SpillError::MaxRecursionDepthExceeded { depth, max_depth, .. })
                if depth == MAX_RECURSION_DEPTH && max_depth == MAX_RECURSION_DEPTH
        ),
        "expected i64 agg MaxRecursionDepthExceeded, got {agg_i64_res:?}"
    );
    assert_dir_empty(parent.path(), "agg i64 max recursion depth");
}

#[test]
fn budgets_smaller_than_one_entry_and_invalid_configs_clean() {
    let parent = TempSpillDir::create(None).unwrap();

    for budget in [1usize, 7, 12, 23, 24, 47] {
        let cfg = SpillConfig {
            memory_limit_bytes: budget,
            max_partitions: 4,
            spill_dir: Some(parent.path().to_path_buf()),
        };
        assert!(matches!(
            spill_group_by_sum_count(&[1.0], &[2.0], cfg.clone()),
            Err(SpillError::MemoryBudgetExceeded { depth: 0, .. })
        ));
        assert!(matches!(
            spill_group_by_i64_sum_count(&[1], &[2.0], cfg),
            Err(SpillError::MemoryBudgetExceeded { depth: 0, .. })
        ));
        assert_dir_empty(parent.path(), &format!("agg tiny budget={budget}"));
    }

    for budget in [1usize, 11, 12, 47, 48, 63] {
        let cfg = SpillConfig {
            memory_limit_bytes: budget,
            max_partitions: 4,
            spill_dir: Some(parent.path().to_path_buf()),
        };
        assert!(matches!(
            spill_hash_join_pairs(&[1.0], &[1.0], cfg),
            Err(SpillError::MemoryBudgetExceeded { depth: 0, .. })
        ));
        assert_dir_empty(parent.path(), &format!("join tiny budget={budget}"));
    }

    // Invalid configs fail cleanly with zero leaked temp dirs.
    for max_partitions in [0usize, 1] {
        let cfg = SpillConfig {
            memory_limit_bytes: 1024,
            max_partitions,
            spill_dir: Some(parent.path().to_path_buf()),
        };
        assert!(matches!(
            spill_group_by_sum_count(&[], &[], cfg.clone()),
            Err(SpillError::InvalidConfig { .. })
        ));
        assert!(matches!(
            spill_hash_join_pairs(&[], &[], cfg),
            Err(SpillError::InvalidConfig { .. })
        ));
        assert_dir_empty(parent.path(), "invalid max_partitions");
    }

    let zero_mem = SpillConfig {
        memory_limit_bytes: 0,
        max_partitions: 4,
        spill_dir: Some(parent.path().to_path_buf()),
    };
    assert!(matches!(
        spill_group_by_sum_count(&[], &[], zero_mem.clone()),
        Err(SpillError::InvalidConfig { .. })
    ));
    assert!(matches!(
        spill_hash_join_pairs(&[], &[], zero_mem),
        Err(SpillError::InvalidConfig { .. })
    ));
    assert_dir_empty(parent.path(), "zero memory_limit_bytes");

    // Length mismatch and nonexistent spill parent directory error cleanly.
    assert!(matches!(
        spill_group_by_i64_sum_count(&[1, 2], &[1.0], SpillConfig::default()),
        Err(SpillError::LengthMismatch { .. })
    ));
    let missing_parent = parent.path().join("does-not-exist-subdir");
    let keys: Vec<f64> = (0..500).map(|i| i as f64).collect();
    let vals = vec![1.0; 500];
    let io_err = spill_group_by_sum_count(
        &keys,
        &vals,
        SpillConfig {
            memory_limit_bytes: 256,
            max_partitions: 4,
            spill_dir: Some(missing_parent),
        },
    )
    .expect_err("nonexistent spill_dir must fail");
    assert!(matches!(io_err, SpillError::Io(_)));
    assert!(io_err.source().is_some());
    assert_dir_empty(parent.path(), "missing parent error");
}

#[test]
fn empty_single_disjoint_and_cartesian_200x200() {
    let parent = TempSpillDir::create(None).unwrap();

    // Empty succeeds even when budget is smaller than one entry (zero rows allocated).
    let tiny_ok = SpillConfig {
        memory_limit_bytes: 1,
        max_partitions: 2,
        spill_dir: Some(parent.path().to_path_buf()),
    };
    assert!(spill_group_by_sum_count(&[], &[], tiny_ok.clone())
        .unwrap()
        .is_empty());
    assert!(spill_group_by_i64_sum_count(&[], &[], tiny_ok.clone())
        .unwrap()
        .is_empty());
    assert!(spill_hash_join_pairs(&[], &[1.0, 2.0], tiny_ok.clone())
        .unwrap()
        .is_empty());
    assert!(spill_hash_join_pairs(&[1.0, 2.0], &[], tiny_ok)
        .unwrap()
        .is_empty());
    assert_dir_empty(parent.path(), "empty inputs");

    // Exact 1-entry boundary (48 B agg, 64 B join) on single-row inputs.
    assert_agg_bits_eq(
        &spill_group_by_sum_count(
            &[-99.5],
            &[12.25],
            SpillConfig {
                memory_limit_bytes: 48,
                max_partitions: 2,
                spill_dir: Some(parent.path().to_path_buf()),
            },
        )
        .unwrap(),
        &[(-99.5, 1, 12.25)],
        "single-row agg",
    );
    assert_eq!(
        spill_hash_join_pairs(
            &[9.0],
            &[9.0],
            SpillConfig {
                memory_limit_bytes: 64,
                max_partitions: 2,
                spill_dir: Some(parent.path().to_path_buf()),
            },
        )
        .unwrap(),
        vec![(0, 0)]
    );
    assert!(spill_hash_join_pairs(
        &[9.0],
        &[10.0],
        SpillConfig {
            memory_limit_bytes: 64,
            max_partitions: 2,
            spill_dir: Some(parent.path().to_path_buf()),
        },
    )
    .unwrap()
    .is_empty());
    assert_dir_empty(parent.path(), "single-row inputs");

    // Large disjoint join forcing disk spill + dropping unmatched partitions.
    let left_disjoint: Vec<f64> = (0..5_000).map(|i| (i * 2) as f64).collect();
    let right_disjoint: Vec<f64> = (0..5_000).map(|i| (i * 2 + 1) as f64).collect();
    assert!(spill_hash_join_pairs(
        &left_disjoint,
        &right_disjoint,
        SpillConfig {
            memory_limit_bytes: 4 * 1024,
            max_partitions: 4,
            spill_dir: Some(parent.path().to_path_buf()),
        },
    )
    .unwrap()
    .is_empty());
    assert_dir_empty(parent.path(), "disjoint join");

    // 200 x 200 all-matching Cartesian key (40,000 pairs).
    let left_cart = vec![42.0; 200];
    let right_cart = vec![42.0; 200];
    let want_cart = oracle_join(&left_cart, &right_cart);
    assert_eq!(want_cart.len(), 40_000);

    // Budget 2048 fits 200 duplicated rows (48 + 256*4 = 1072 B estimate).
    let got_cart = spill_hash_join_pairs(
        &left_cart,
        &right_cart,
        SpillConfig {
            memory_limit_bytes: 2 * 1024,
            max_partitions: 4,
            spill_dir: Some(parent.path().to_path_buf()),
        },
    )
    .unwrap();
    assert_eq!(got_cart, want_cart);
    assert_dir_empty(parent.path(), "cartesian 200x200 in-mem");

    // Budget 512 cannot hold 200 duplicated rows -> fails cleanly with empty spill dir.
    assert!(matches!(
        spill_hash_join_pairs(
            &left_cart,
            &right_cart,
            SpillConfig {
                memory_limit_bytes: 512,
                max_partitions: 4,
                spill_dir: Some(parent.path().to_path_buf()),
            },
        ),
        Err(SpillError::MemoryBudgetExceeded { .. })
    ));
    assert_dir_empty(parent.path(), "cartesian 200x200 over budget");

    // 200 x 200 hot key PLUS 500 distinct keys forcing disk spill & recursion,
    // while keeping the hot key's partition inside the 1200 B budget.
    let mut left_mixed = left_cart;
    let mut right_mixed = right_cart;
    for i in 1..=500 {
        left_mixed.push(1000.0 + i as f64);
        right_mixed.push(1000.0 + i as f64);
    }
    let want_mixed = oracle_join(&left_mixed, &right_mixed);
    assert_eq!(want_mixed.len(), 40_500);
    let got_mixed = spill_hash_join_pairs(
        &left_mixed,
        &right_mixed,
        SpillConfig {
            memory_limit_bytes: 1_200,
            max_partitions: 4,
            spill_dir: Some(parent.path().to_path_buf()),
        },
    )
    .unwrap();
    assert_eq!(got_mixed, want_mixed);
    assert_dir_empty(parent.path(), "cartesian 200x200 spilled");
}

#[test]
fn high_fanout_uncached_partition_files_parity() {
    // Exercises `max_partitions > MAX_CACHED_OPEN_FILES (64)` (on-demand open/write).
    let parent = TempSpillDir::create(None).unwrap();
    let n = 6_000usize;
    let keys: Vec<f64> = (0..n).map(|i| ((i * 37 + 11) % 3_000) as f64).collect();
    let vals: Vec<f64> = (0..n).map(|i| ((i * 13) % 500 + 1) as f64).collect();
    let want_agg = oracle_group_by_f64(&keys, &vals);
    let cfg = SpillConfig {
        memory_limit_bytes: 8 * 1024,
        max_partitions: 128,
        spill_dir: Some(parent.path().to_path_buf()),
    };
    let got_agg = spill_group_by_sum_count(&keys, &vals, cfg.clone()).unwrap();
    assert_agg_bits_eq(&got_agg, &want_agg, "uncached fanout agg");
    assert_dir_empty(parent.path(), "uncached fanout agg");

    let left: Vec<f64> = (0..2_000).map(|i| ((i * 29) % 1_500) as f64).collect();
    let right: Vec<f64> = (0..2_000).map(|i| ((i * 31) % 1_500) as f64).collect();
    let want_join = oracle_join(&left, &right);
    let got_join = spill_hash_join_pairs(&left, &right, cfg).unwrap();
    assert_eq!(got_join, want_join);
    assert_dir_empty(parent.path(), "uncached fanout join");
}

#[test]
fn xorshift64_fuzz_sweep_agg_and_join_parity_and_cleanup() {
    let parent = TempSpillDir::create(None).unwrap();
    let specials = special_floats();

    // Multi-seed HashAgg fuzz: 20k, 30k, and 50k rows across tight budgets forcing
    // multi-level recursion and bit-exact integer-valued f64 sums.
    let agg_cases = [
        (0xA11C_E001_u64, 20_000usize, 8_000u64, 4_096usize, 2usize),
        (0xB0BB_0002_u64, 30_000usize, 12_000u64, 4_096usize, 3usize),
        (0xCAFE_0003_u64, 50_000usize, 18_000u64, 8_192usize, 7usize),
    ];
    for &(seed, n, card, budget, max_partitions) in &agg_cases {
        let mut rng = XorShift64::new(seed);
        let mut keys = Vec::with_capacity(n);
        let mut vals = Vec::with_capacity(n);
        let mut i64_keys = Vec::with_capacity(n);
        for _ in 0..n {
            let pick = rng.gen_range(100);
            let k = if pick < 5 {
                // Inject -0.0, +0.0, NaN payloads, ±inf, subnormals, MIN/MAX.
                specials[rng.gen_range(specials.len() as u64) as usize]
            } else if pick < 20 {
                // Moderate hot-key skew.
                rng.gen_range(16) as f64
            } else {
                rng.gen_range(card) as f64
            };
            let v = (rng.gen_range(10_000) as f64) - 5_000.0;
            keys.push(k);
            vals.push(v);
            i64_keys.push(oracle_canon_bits(k) as i64);
        }

        let want_f64 = oracle_group_by_f64(&keys, &vals);
        let cfg = SpillConfig {
            memory_limit_bytes: budget,
            max_partitions,
            spill_dir: Some(parent.path().to_path_buf()),
        };
        let got_f64 = spill_group_by_sum_count(&keys, &vals, cfg.clone()).unwrap();
        assert_agg_bits_eq(
            &got_f64,
            &want_f64,
            &format!("fuzz agg f64 seed={seed:#x} n={n} budget={budget} p={max_partitions}"),
        );
        assert_dir_empty(parent.path(), &format!("fuzz agg f64 seed={seed:#x}"));

        let want_i64 = oracle_group_by_i64(&i64_keys, &vals);
        let got_i64 = spill_group_by_i64_sum_count(&i64_keys, &vals, cfg).unwrap();
        assert_eq!(got_i64.len(), want_i64.len());
        for (i, (g, w)) in got_i64.iter().zip(want_i64.iter()).enumerate() {
            assert_eq!(g.0, w.0, "i64 key mismatch seed={seed:#x} row={i}");
            assert_eq!(g.1, w.1, "i64 count mismatch seed={seed:#x} row={i}");
            assert_eq!(
                g.2.to_bits(),
                w.2.to_bits(),
                "i64 sum bits mismatch seed={seed:#x} row={i}"
            );
        }
        assert_dir_empty(parent.path(), &format!("fuzz agg i64 seed={seed:#x}"));
    }

    // Multi-seed Grace Hash Join fuzz: 20k–30k rows per side with high cardinality
    // so output stays linear-ish while forcing deep disk spilling & recursion.
    let join_cases = [
        (
            0xD00D_1001_u64,
            20_000usize,
            18_000usize,
            4_096usize,
            2usize,
        ),
        (
            0xFEED_1002_u64,
            20_000usize,
            25_000usize,
            4_096usize,
            5usize,
        ),
        (
            0x1234_1003_u64,
            30_000usize,
            22_000usize,
            8_192usize,
            64usize,
        ),
    ];
    for &(seed, n_left, n_right, budget, max_partitions) in &join_cases {
        let mut rng = XorShift64::new(seed);
        let card = (n_left.max(n_right) as u64) * 2;
        let gen_side = |rng: &mut XorShift64, len: usize| -> Vec<f64> {
            let mut out = Vec::with_capacity(len);
            for _ in 0..len {
                let p = rng.gen_range(200);
                let k = if p < 2 {
                    specials[rng.gen_range(specials.len() as u64) as usize]
                } else {
                    rng.gen_range(card) as f64
                };
                out.push(k);
            }
            out
        };
        let left = gen_side(&mut rng, n_left);
        let right = gen_side(&mut rng, n_right);
        let want = oracle_join(&left, &right);
        let cfg = SpillConfig {
            memory_limit_bytes: budget,
            max_partitions,
            spill_dir: Some(parent.path().to_path_buf()),
        };
        let got = spill_hash_join_pairs(&left, &right, cfg).unwrap();
        assert_eq!(
            got, want,
            "fuzz join seed={seed:#x} l={n_left} r={n_right} budget={budget} p={max_partitions}"
        );
        assert_dir_empty(parent.path(), &format!("fuzz join seed={seed:#x}"));
    }
}
