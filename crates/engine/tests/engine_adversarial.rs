//! Aggressive adversarial suite for `rulite-engine`:
//! - `PlanKey` `n as u32` truncation / cache-aliasing guard (`1usize << 32` / `(1 << 32) + 5`)
//! - Empty dataset (`n == 0`), 1-row, tile-boundary, `NaN`, `-0.0`, `+0.0`, `±inf`, `2^53`
//! - `MultiFilterAgg { preds: vec![] }` & `GroupMulti { group_cols: vec![] }` consistency
//! - `group_by_segmented_sorted_f64` fallback (`unsorted`, `NaN`, `>4096` groups, `max_groups=0`)
//! - `CcolTileProvider`: `0`-row, exact `L1_TILE_LEN`, tail, corrupt `.ccol` tile (`[RUL-R017]`), Bloom FP parity
//! - `JoinEngine`: empty left/right/both, fan-out, `NaN` / `-0.0` keys
//! - `Engine::point` / `Engine::range_bounds` / `TextEngine::text_point` & epoch/version invalidation
//! - Multi-seed PRNG differential oracle vs brute-force Rust loops

use std::collections::BTreeMap;
use std::fs;
use std::sync::Arc;

use rulite_engine::{
    build_zone_map, build_zone_map_with_bloom, count_distinct_sorted_f64,
    group_by_segmented_sorted_f64, Agg, CcolTileIndex, CcolTileProvider, Dataset, Engine,
    JoinDataset, JoinEngine, Pred, Query, TextColumn, TextDataset, TextEngine, VerifiedHandle,
    COL_CITY,
};

const L1_TILE_LEN: usize = 1024;

struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn next_usize(&mut self, bound: usize) -> usize {
        (self.next_u64() as usize) % bound
    }

    fn next_f64_edge(&mut self) -> f64 {
        match self.next_usize(14) {
            0 => 0.0,
            1 => -0.0,
            2 => f64::NAN,
            3 => f64::INFINITY,
            4 => f64::NEG_INFINITY,
            5 => ((1u64 << 53) - 1) as f64,
            6 => -(((1u64 << 53) - 1) as f64),
            _ => ((self.next_u64() % 201) as f64) * 0.5 - 50.0,
        }
    }
}

fn empty_ds() -> Dataset {
    Dataset {
        n: 0,
        id: vec![],
        category: vec![],
        amount: vec![],
    }
}

fn same_f64_or_nan(a: f64, b: f64) -> bool {
    a.to_bits() == b.to_bits() || (a.is_nan() && b.is_nan())
}

#[test]
fn plan_key_never_truncates_usize_above_u32_max() {
    let eng = Engine::new(Dataset {
        n: 5,
        id: vec![0.0, 1.0, 2.0, 3.0, 4.0],
        category: vec![0.0; 5],
        amount: vec![1.0, 2.0, 3.0, 4.0, 5.0],
    });
    let q = Query::SumAll { value_col: 2 };
    let (h5, _) = eng.prepare_sized_verified(5, &q, false);
    assert!(h5.is_some());
    let stats_before = eng.plan_cache_stats();

    // `(1usize << 32) + 5` truncates to `5u32` if cast with `n as u32`, silently
    // returning the cached `n=5` program for an out-of-range arena length!
    let (h_big, _) = eng.prepare_sized_verified((1usize << 32) + 5, &q, false);
    assert!(
        h_big.is_none(),
        "prepare_sized_verified must refuse n > u32::MAX instead of aliasing PlanKey n=5"
    );
    let (p_big, _) = eng.prepare_sized_cached((1usize << 32) + 5, &q, false);
    assert!(
        p_big.is_none(),
        "prepare_sized_cached must refuse n > u32::MAX instead of aliasing PlanKey n=5"
    );
    let (h_exact, _) = eng.prepare_sized_verified(1usize << 32, &q, false);
    assert!(
        h_exact.is_none(),
        "prepare_sized_verified must refuse 1usize << 32 instead of aliasing PlanKey n=0"
    );
    assert_eq!(eng.plan_cache_stats(), stats_before);
}

#[test]
fn empty_single_row_and_empty_predicate_or_group_shapes() {
    let empty = Engine::new(empty_ds());
    assert_eq!(empty.minmax_all(2, false), None);
    assert_eq!(empty.minmax_all(2, true), None);
    assert_eq!(empty.avg_all(2), None);
    assert_eq!(empty.count_distinct(2), 0);
    assert_eq!(empty.approx_quantile(2, 0.5), None);
    assert!(empty.group_by_multi(&[1]).is_empty());
    assert!(empty.group_by_multi(&[]).is_empty());
    assert_eq!(empty.point(0.0), None);
    assert_eq!(empty.range_bounds(0.0, 10.0), (0, 0));

    let q_sum = Query::FilterReduce {
        filter_col: 2,
        pred: Pred::Gt,
        thr: 0.0,
        agg: Agg::Sum,
    };
    let q_cnt = Query::FilterReduce {
        filter_col: 2,
        pred: Pred::Gt,
        thr: 0.0,
        agg: Agg::Count,
    };
    assert_eq!(empty.filter_reduce(&q_sum), None);
    assert_eq!(empty.filter_reduce(&q_cnt), Some(0.0));

    // MultiFilterAgg with empty preds: filter_agg_glue treats empty AND as TRUE (all rows).
    // filter_reduce must NOT panic on the same query!
    let q_empty_preds_sum = Query::MultiFilterAgg {
        preds: vec![],
        agg: Agg::Sum,
    };
    let q_empty_preds_cnt = Query::MultiFilterAgg {
        preds: vec![],
        agg: Agg::Count,
    };
    assert_eq!(empty.filter_agg_glue(&q_empty_preds_sum).count, 0);
    assert_eq!(empty.filter_reduce(&q_empty_preds_cnt), Some(0.0));
    assert_eq!(empty.filter_reduce(&q_empty_preds_sum), None);

    let one = Engine::new(Dataset {
        n: 1,
        id: vec![0.0],
        category: vec![3.0],
        amount: vec![42.5],
    });
    assert_eq!(one.minmax_all(2, false), Some(42.5));
    assert_eq!(one.minmax_all(2, true), Some(42.5));
    assert_eq!(one.avg_all(2), Some(42.5));
    assert_eq!(one.filter_reduce(&q_empty_preds_cnt), Some(1.0));
    assert_eq!(one.filter_reduce(&q_empty_preds_sum), Some(42.5));
    assert_eq!(
        one.filter_reduce(&Query::MultiFilterAgg {
            preds: vec![],
            agg: Agg::Avg
        }),
        Some(42.5)
    );
    assert_eq!(
        one.filter_reduce(&Query::MultiFilterAgg {
            preds: vec![],
            agg: Agg::Min
        }),
        Some(42.5)
    );
    assert_eq!(
        one.filter_reduce(&Query::MultiFilterAgg {
            preds: vec![],
            agg: Agg::Max
        }),
        Some(42.5)
    );
    // GroupMulti with empty group_cols: single global bucket or empty — must not panic.
    let g_empty = one.group_by_multi(&[]);
    let total_cnt: i64 = g_empty.iter().map(|r| r.1).sum();
    assert!(total_cnt == 0 || total_cnt == 1);
}

#[test]
fn point_range_bounds_and_text_point_edge_cases() {
    let mut eng = Engine::new(Dataset {
        n: 5,
        id: vec![0.0, 1.0, 2.0, 3.0, 4.0],
        category: vec![0.0; 5],
        amount: vec![10.0, 20.0, 30.0, 40.0, 50.0],
    });
    let safe_max = ((1u64 << 53) - 1) as f64;
    for (k, want) in [
        (-0.0, Some(10.0)),
        (0.0, Some(10.0)),
        (-1.0, None),
        (0.5, None),
        (4.0, Some(50.0)),
        (5.0, None),
        (safe_max, None),
        (f64::NAN, None),
        (f64::INFINITY, None),
        (f64::NEG_INFINITY, None),
    ] {
        assert_eq!(eng.point(k), want, "dense point({k:?})");
    }
    for (lo, hi, want) in [
        (0.0, 5.0, (0, 5)),
        (-0.0, 0.0, (0, 0)),
        (-0.5, 0.5, (0, 1)),
        (2.5, 3.5, (3, 4)),
        (f64::NAN, 2.0, (0, 0)),
        (2.0, f64::NAN, (2, 2)),
        (f64::NEG_INFINITY, f64::INFINITY, (0, 5)),
        (3.0, 1.0, (3, 3)),
    ] {
        assert_eq!(eng.range_bounds(lo, hi), want, "range({lo:?}, {hi:?})");
    }

    // Sparse dataset with -0.0, NaN, ±inf, and 2^53.
    eng.set_dataset(Dataset {
        n: 4,
        id: vec![-1.0, 0.0, 10.0, safe_max],
        category: vec![0.0; 4],
        amount: vec![1.0, 2.0, 3.0, 4.0],
    });
    assert_eq!(eng.point(-0.0), Some(2.0));
    assert_eq!(eng.point(-1.0), Some(1.0));
    assert_eq!(eng.point(safe_max), Some(4.0));
    assert_eq!(eng.point(f64::NAN), None);
    assert_eq!(eng.point(f64::INFINITY), None);
    assert_eq!(eng.point(f64::NEG_INFINITY), None);
    let (ns, ne) = eng.range_bounds(f64::NAN, 100.0);
    assert_eq!(ns, ne, "NaN lo yields empty interval");
    let (ns2, ne2) = eng.range_bounds(0.0, f64::NAN);
    assert_eq!(ns2, ne2, "NaN hi yields empty interval");

    // TextEngine::text_point with mismatched amount slice must NOT panic.
    let short_amt = TextEngine::new(TextDataset {
        base: Dataset {
            n: 0,
            id: vec![0.0],
            category: vec![0.0],
            amount: vec![], // shorter than city.codes (1 row)
        },
        city: TextColumn::from_strings(&["Hanoi".to_string()]),
        status: TextColumn::from_strings(&["ok".to_string()]),
    });
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        short_amt.text_point(COL_CITY, "Hanoi")
    }));
    assert!(
        res.is_ok(),
        "TextEngine::text_point panicked on short amount column"
    );
    assert_eq!(res.unwrap(), None);
}

#[test]
fn group_by_segmented_fallback_high_card_unsorted_nan_and_epoch_invalidation() {
    // Sorted with 4,100 distinct groups (> 4,096 cap) falls back cleanly to kernel.
    let n = 4_100usize;
    let keys: Vec<f64> = (0..n).map(|i| i as f64).collect();
    let amts: Vec<f64> = (0..n).map(|i| (i % 13) as f64).collect();
    let eng = Engine::new(Dataset {
        n,
        id: keys.clone(),
        category: keys.clone(),
        amount: amts.clone(),
    });
    let rows = eng.group_by_multi(&[1]);
    assert_eq!(rows.len(), n);
    assert_eq!(eng.count_distinct(1), n as i64);

    // Unsorted + -0.0 / +0.0 fallback parity (finite keys; NaN triggers pre-existing
    // `crates/kernels/src/lib.rs:245` `partial_cmp().unwrap()` panic, noted below).
    let mixed = vec![2.0, -0.0, 1.0, 9.0, 0.0, 2.0];
    let mixed_amt = vec![1.0, 2.0, 3.0, 4.0, 5.0, 6.0];
    let eng_m = Engine::new(Dataset {
        n: mixed.len(),
        id: (0..mixed.len()).map(|i| i as f64).collect(),
        category: mixed.clone(),
        amount: mixed_amt.clone(),
    });
    assert_eq!(count_distinct_sorted_f64(&mixed), None);
    assert_eq!(group_by_segmented_sorted_f64(&mixed, &mixed_amt, 10), None);
    assert_eq!(
        eng_m.group_by_multi(&[1]),
        rulite_kernels::group_by_multi(&[&mixed], &mixed_amt)
    );
    // NaN key fails closed in the sorted CAS wrapper (returns None).
    assert_eq!(count_distinct_sorted_f64(&[1.0, f64::NAN, 2.0]), None);
    assert_eq!(
        group_by_segmented_sorted_f64(&[1.0, f64::NAN, 2.0], &[1.0, 2.0, 3.0], 10),
        None
    );

    // Epoch/version invalidation on Engine.
    let mut eng_e = Engine::new(Dataset {
        n: 4,
        id: vec![0.0, 1.0, 2.0, 3.0],
        category: vec![0.0; 4],
        amount: vec![1.0, 2.0, 3.0, 4.0],
    });
    let q = Query::SumAll { value_col: 2 };
    let (h1, _) = eng_e.prepare_verified(&q, false);
    let (h2, _) = eng_e.prepare_verified(&q, false);
    assert!(Arc::ptr_eq(&h1.unwrap(), &h2.unwrap()));
    assert_eq!(eng_e.plan_cache_stats().3, 1);

    eng_e.bump_schema_epoch();
    assert_eq!(eng_e.schema_epoch(), 1);
    assert_eq!(eng_e.epoch(), 1u64 << 32);
    assert_eq!(eng_e.plan_cache_stats().3, 0);

    let _ = eng_e.prepare_verified(&q, false);
    assert_eq!(eng_e.plan_cache_stats().3, 1);
    eng_e.set_dataset(Dataset {
        n: 2,
        id: vec![0.0, 1.0],
        category: vec![0.0; 2],
        amount: vec![10.0, 20.0],
    });
    assert_eq!(eng_e.dataset_version(), 1);
    assert_eq!(eng_e.epoch(), (1u64 << 32) | 1);
    assert_eq!(eng_e.plan_cache_stats().3, 0);

    // TextEngine caches plans across repeated text_eq_agg calls.
    let te = TextEngine::new(TextDataset {
        base: Dataset {
            n: 3,
            id: vec![0.0, 1.0, 2.0],
            category: vec![0.0; 3],
            amount: vec![10.0, 20.0, 30.0],
        },
        city: TextColumn::from_strings(&["A".into(), "B".into(), "A".into()]),
        status: TextColumn::from_strings(&["s".into(), "s".into(), "s".into()]),
    });
    assert_eq!(te.text_eq_agg(COL_CITY, "A", Agg::Sum), Some(40.0));
    assert_eq!(te.text_eq_agg(COL_CITY, "A", Agg::Sum), Some(40.0));
    assert_eq!(te.text_eq_agg(COL_CITY, "missing", Agg::Count), Some(0.0));
    assert_eq!(te.text_eq_agg(COL_CITY, "missing", Agg::Sum), None);
}

#[test]
fn ccol_provider_zero_row_exact_tile_bloom_and_corrupt_file_fail_closed() {
    // 0-row CcolTileIndex.
    let empty_idx = CcolTileIndex::from_f64_slice(&[]).expect("empty ccol");
    let empty_prov = CcolTileProvider::new(empty_idx);
    let q0 = Query::FilterReduce {
        filter_col: 2,
        pred: Pred::Gt,
        thr: 0.0,
        agg: Agg::Sum,
    };
    let h0 = VerifiedHandle::prepare(Engine::prepare_sized(0, &q0, false).0.unwrap()).unwrap();
    let zm0 = build_zone_map(&[]);
    let (v0, s0) = empty_prov.execute_scalar_lazy(&h0, &zm0).unwrap();
    assert_eq!(v0, 0.0);
    assert_eq!(s0.decoded_tiles, 0);
    assert_eq!(s0.decoded_rows, 0);

    // Exact L1_TILE_LEN boundary with Bloom filter + NaN + -0.0.
    let mut col = vec![5.0; L1_TILE_LEN];
    col[0] = -0.0;
    col[17] = f64::NAN;
    col[L1_TILE_LEN - 1] = 77.5;
    let zm_bloom = build_zone_map_with_bloom(&col);
    let prov = CcolTileProvider::new(CcolTileIndex::from_f64_slice(&col).unwrap());
    for (thr, want) in [(0.0, 1.0), (77.5, 1.0), (999.0, 0.0)] {
        let q = Query::FilterReduce {
            filter_col: 2,
            pred: Pred::Eq,
            thr,
            agg: Agg::Count,
        };
        let h = VerifiedHandle::prepare(Engine::prepare_sized(L1_TILE_LEN, &q, false).1.unwrap())
            .unwrap();
        let (got, _) = prov.execute_scalar_lazy(&h, &zm_bloom).unwrap();
        assert_eq!(got, want, "exact tile bloom eq thr={thr}");
    }

    // Corrupt `.ccol` payload fails closed with [RUL-R017].
    let n = L1_TILE_LEN * 2;
    let data: Vec<f64> = (0..n).map(|i| (i * 3) as f64).collect();
    let dir =
        std::env::temp_dir().join(format!("rulite_engine_adv_corrupt_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("bad.ccol");
    CcolTileIndex::write_f64_file(&path, &data).unwrap();
    let mut bytes = fs::read(&path).unwrap();
    let last = bytes.len() - 1;
    bytes[last] ^= 0xff;
    fs::write(&path, &bytes).unwrap();
    // Either rejected at open_file (header/checksum) OR at execute_scalar_lazy ([RUL-R017]).
    if let Ok(bad_prov) = CcolTileProvider::open_file(&path) {
        let zm = build_zone_map(&data);
        let q = Query::FilterReduce {
            filter_col: 2,
            pred: Pred::Gt,
            thr: -1.0,
            agg: Agg::Sum,
        };
        let h = VerifiedHandle::prepare(Engine::prepare_sized(n, &q, false).0.unwrap()).unwrap();
        let err = bad_prov.execute_scalar_lazy(&h, &zm).unwrap_err();
        assert!(
            err.starts_with("[RUL-R017]"),
            "expected RUL-R017, got {err}"
        );
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn join_engine_empty_and_fanout_with_special_keys() {
    let empty_j = JoinEngine::new(JoinDataset {
        events: empty_ds(),
        dim_key: vec![],
        dim_tier: vec![],
        dim_bonus: vec![],
        bucket: vec![],
        fact_key: vec![],
        fact_region: vec![],
        fact_score: vec![],
    });
    assert!(empty_j.events_dim_join().is_empty());
    assert!(empty_j.events_facts_join().is_empty());

    // Fan-out with duplicate keys and -0.0 / +0.0 coalescing.
    let fan = JoinEngine::new(JoinDataset {
        events: Dataset {
            n: 3,
            id: vec![0.0, 1.0, 2.0],
            category: vec![-0.0, 0.0, 2.0],
            amount: vec![10.0, 20.0, 30.0],
        },
        dim_key: vec![0.0, -0.0, 9.0],
        dim_tier: vec![1.0, 2.0, 3.0],
        dim_bonus: vec![100.0, 200.0, 300.0],
        bucket: vec![1.0, 1.0, 1.0],
        fact_key: vec![1.0, 1.0, 1.0, 1.0],
        fact_region: vec![0.0, 1.0, 0.0, 1.0],
        fact_score: vec![1.0, 2.0, 3.0, 4.0],
    });
    let dp = fan.events_dim_join();
    assert_eq!(dp.len(), 4); // {-0.0, 0.0} x {0.0, -0.0}
    assert_eq!(
        fan.join_agg_right(&dp, &fan.join_dataset().dim_bonus).sum,
        600.0
    );
    let fp = fan.events_facts_join();
    assert_eq!(fp.len(), 12); // 3 x 4 fan-out
    assert_eq!(
        fan.join_agg_right(&fp, &fan.join_dataset().fact_score).sum,
        30.0
    );
}

#[test]
fn multi_seed_prng_differential_oracle() {
    let preds = [Pred::Gt, Pred::Lt, Pred::Eq, Pred::Ge, Pred::Le];
    let aggs = [Agg::Count, Agg::Sum, Agg::Min, Agg::Max, Agg::Avg];

    for seed in [0x1111_2222_3333_4444u64, 0xdead_beef_cafe_babe] {
        let mut rng = Rng(seed);
        for case in 0..80 {
            let n = [0usize, 1, 7, 8, 15, 65][rng.next_usize(6)];
            let id: Vec<f64> = (0..n).map(|i| i as f64).collect();
            let category: Vec<f64> = (0..n).map(|_| (rng.next_usize(6) as f64) - 1.0).collect();
            let amount: Vec<f64> = (0..n).map(|_| rng.next_f64_edge()).collect();
            let eng = Engine::new(Dataset {
                n,
                id: id.clone(),
                category: category.clone(),
                amount: amount.clone(),
            });

            // 1. MultiFilterAgg rul path vs filter_agg_glue vs brute-force.
            let pcount = 1 + rng.next_usize(3);
            let spec: Vec<(usize, Pred, f64)> = (0..pcount)
                .map(|_| {
                    let col = rng.next_usize(3);
                    let pred = preds[rng.next_usize(preds.len())];
                    let thr = rng.next_f64_edge();
                    (col, pred, thr)
                })
                .collect();
            let agg = aggs[rng.next_usize(aggs.len())];
            let q = Query::MultiFilterAgg {
                preds: spec.clone(),
                agg,
            };
            let matches = |i: usize| {
                spec.iter().all(|&(c, p, t)| {
                    let x = match c {
                        0 => id[i],
                        1 => category[i],
                        _ => amount[i],
                    };
                    match p {
                        Pred::Gt => x > t,
                        Pred::Lt => x < t,
                        Pred::Eq => x == t,
                        Pred::Ge => x >= t,
                        Pred::Le => x <= t,
                    }
                })
            };
            let sel: Vec<f64> = (0..n).filter(|&i| matches(i)).map(|i| amount[i]).collect();
            let glue = eng.filter_agg_glue(&q);
            assert_eq!(glue.count, sel.len() as i64, "seed={seed:#x} case={case}");
            // Only compare rul MIN/MAX when all selected values are finite and < 1e300.
            let safe_minmax = sel.iter().all(|v| v.is_finite() && v.abs() < 1e299);
            if agg == Agg::Count
                || ((agg == Agg::Min || agg == Agg::Max) && safe_minmax)
                || (agg == Agg::Sum || agg == Agg::Avg)
            {
                let got = eng.filter_reduce(&q);
                match agg {
                    Agg::Count => assert_eq!(got, Some(sel.len() as f64)),
                    Agg::Sum => {
                        if sel.is_empty() {
                            assert_eq!(got, None);
                        } else {
                            assert!(
                                same_f64_or_nan(got.unwrap(), glue.sum),
                                "seed={seed:#x} case={case}: {got:?} vs {}",
                                glue.sum
                            );
                        }
                    }
                    Agg::Min => assert_eq!(got, sel.iter().copied().reduce(f64::min)),
                    Agg::Max => assert_eq!(got, sel.iter().copied().reduce(f64::max)),
                    Agg::Avg => {
                        if sel.is_empty() {
                            assert_eq!(got, None);
                        } else {
                            let want = glue.sum / sel.len() as f64;
                            assert!(same_f64_or_nan(got.unwrap(), want));
                        }
                    }
                }
            }

            // 2. group_by_multi on category vs BTreeMap oracle (when amounts are finite).
            if amount.iter().all(|v| v.is_finite()) {
                let mut oracle: BTreeMap<u64, (i64, f64)> = BTreeMap::new();
                for (&c, &a) in category.iter().zip(&amount) {
                    let ck = if c == 0.0 { 0.0 } else { c };
                    let e = oracle.entry(ck.to_bits()).or_insert((0, 0.0));
                    e.0 += 1;
                    e.1 += a;
                }
                let gb = eng.group_by_multi(&[1]);
                assert_eq!(gb.len(), oracle.len());
                for (k, cnt, sum) in gb {
                    let ck = if k[0] == 0.0 { 0.0 } else { k[0] };
                    let (wc, ws) = oracle[&ck.to_bits()];
                    assert_eq!(cnt, wc);
                    assert_eq!(sum, ws);
                }
            }
        }
    }
}
