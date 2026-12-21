//! Fast exact-equality & crash-recovery gates for `#102` Slice 2
//! (delta segment, tombstones, upsert/delete, atomic compaction, and
//! `MmapVecStore` parity).

use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Command, Stdio};

use rulite_vec::{gen_row, splitmix_vector, Hit, MetaFilter, Metric, Predicate, VecStore};

fn test_dir(tag: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/vec-tests")
        .join(format!("mut-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[derive(Clone)]
struct OracleRow {
    id: u64,
    v: Vec<f32>,
    meta: Vec<f64>,
    pos: usize,
}

fn dist(metric: Metric, a: &[f32], b: &[f32]) -> f64 {
    match metric {
        Metric::L2Squared => a
            .iter()
            .zip(b.iter())
            .map(|(&x, &y)| {
                let d = x as f64 - y as f64;
                d * d
            })
            .sum(),
        Metric::Cosine => {
            let (mut dot, mut na, mut nb) = (0.0f64, 0.0f64, 0.0f64);
            for i in 0..a.len() {
                let (x, y) = (a[i] as f64, b[i] as f64);
                dot += x * y;
                na += x * x;
                nb += y * y;
            }
            if na == 0.0 || nb == 0.0 {
                1.0
            } else {
                1.0 - dot / (na.sqrt() * nb.sqrt())
            }
        }
    }
}

/// Independent naive reference oracle over the live row map.
fn oracle_search(
    live: &HashMap<u64, OracleRow>,
    query: &[f32],
    metric: Metric,
    k: usize,
    filter: Option<&[MetaFilter]>,
    meta_names: &[&str],
) -> Vec<Hit> {
    let mut scored: Vec<(usize, u64, f64)> = live
        .values()
        .filter(|r| match filter {
            None | Some([]) => true,
            Some(preds) => preds.iter().all(|p| {
                let ord = meta_names.iter().position(|m| m == &p.column).unwrap();
                p.pred.apply(r.meta[ord], p.threshold)
            }),
        })
        .map(|r| (r.pos, r.id, dist(metric, &r.v, query)))
        .collect();
    scored.sort_by(|a, b| a.2.total_cmp(&b.2).then(a.0.cmp(&b.0)));
    scored.truncate(k);
    scored
        .into_iter()
        .map(|(_, id, d)| Hit { id, distance: d })
        .collect()
}

fn assert_hits_bit_exact(got: &[Hit], want: &[Hit], ctx: &str) {
    assert_eq!(got.len(), want.len(), "{ctx}: hit count mismatch");
    for (i, (g, w)) in got.iter().zip(want.iter()).enumerate() {
        assert_eq!(g.id, w.id, "{ctx}: id mismatch at rank {i}");
        assert_eq!(
            g.distance.to_bits(),
            w.distance.to_bits(),
            "{ctx}: distance bits mismatch at rank {i} (got {}, want {})",
            g.distance,
            w.distance
        );
    }
}

#[test]
fn slice2_upsert_delete_reinsert_compact_and_mmap_exact_both_metrics() {
    let dim = 32usize;
    let meta_names = &["cat", "score"];
    let query = splitmix_vector(0xCAFE_BABE, dim);

    for metric in [Metric::L2Squared, Metric::Cosine] {
        let tag = match metric {
            Metric::L2Squared => "l2",
            Metric::Cosine => "cos",
        };
        let dir = test_dir(tag);
        let mut store = VecStore::open(&dir).unwrap();
        let col = store
            .create_collection("items", dim, metric, meta_names)
            .unwrap();

        let mut oracle: HashMap<u64, OracleRow> = HashMap::new();
        let mut next_pos = 0usize;

        // 1. Initial bulk base: 1,200 rows including high-bit u64 ids.
        let special_ids = [u64::MAX, (1u64 << 53) + 12_345, (1u64 << 53) + 99_999];
        for i in 0..1_200u64 {
            let id = if (i as usize) < special_ids.len() {
                special_ids[i as usize]
            } else {
                i * 17 + 10
            };
            let v = splitmix_vector(0x1000 + i, dim);
            let m = vec![(i % 5) as f64, (i % 100) as f64];
            col.insert(id, &v, &m).unwrap();
            oracle.insert(
                id,
                OracleRow {
                    id,
                    v,
                    meta: m,
                    pos: next_pos,
                },
            );
            next_pos += 1;
        }
        col.flush().unwrap();
        assert_eq!(col.len(), 1_200);
        assert_eq!(col.base_len(), 1_200);
        assert_eq!(col.delta_len(), 0);
        assert_eq!(col.tombstone_len(), 0);

        // 2. Small-tombstone mutation batch (exercises pigeonhole overscan path):
        //    - delete 30 base rows (including u64::MAX)
        //    - delete nonexistent id -> Ok(false)
        //    - upsert 25 existing base rows (including 2^53+12345), one upserted TWICE in same batch
        //    - insert 40 brand-new rows, one deleted while still staged!
        assert!(!col.delete(999_999_999).unwrap());
        let mut base_ids: Vec<u64> = oracle.keys().copied().collect();
        base_ids.sort_unstable();
        for &id in base_ids.iter().take(29) {
            assert!(col.delete(id).unwrap());
            assert!(!col.delete(id).unwrap(), "double delete returns false");
            oracle.remove(&id);
        }
        assert!(col.delete(u64::MAX).unwrap());
        oracle.remove(&u64::MAX);

        // Upsert 25 base rows; overwrite the first one twice in staging.
        for (idx, &id) in base_ids.iter().skip(30).take(25).enumerate() {
            let v1 = splitmix_vector(0x2000 + idx as u64, dim);
            let m1 = vec![((idx + 1) % 5) as f64, 75.0 + (idx % 20) as f64];
            col.upsert(id, &v1, &m1).unwrap();
            if idx == 0 {
                let v2 = splitmix_vector(0x2999, dim);
                let m2 = vec![4.0, 99.0];
                col.upsert(id, &v2, &m2).unwrap();
                oracle.insert(
                    id,
                    OracleRow {
                        id,
                        v: v2,
                        meta: m2,
                        pos: next_pos,
                    },
                );
            } else {
                oracle.insert(
                    id,
                    OracleRow {
                        id,
                        v: v1,
                        meta: m1,
                        pos: next_pos,
                    },
                );
            }
            next_pos += 1;
        }
        // Also upsert (1<<53)+12345
        let hi_id = (1u64 << 53) + 12_345;
        let v_hi = splitmix_vector(0x3333, dim);
        let m_hi = vec![2.0, 88.0];
        col.upsert(hi_id, &v_hi, &m_hi).unwrap();
        oracle.insert(
            hi_id,
            OracleRow {
                id: hi_id,
                v: v_hi,
                meta: m_hi,
                pos: next_pos,
            },
        );
        next_pos += 1;

        // Insert 40 new rows, delete one while staged.
        for j in 0..40u64 {
            let id = 500_000 + j;
            let v = splitmix_vector(0x4000 + j, dim);
            let m = vec![(j % 5) as f64, 60.0 + j as f64];
            col.insert(id, &v, &m).unwrap();
            if j == 13 {
                assert!(col.delete(id).unwrap());
            } else {
                oracle.insert(
                    id,
                    OracleRow {
                        id,
                        v,
                        meta: m,
                        pos: next_pos,
                    },
                );
                next_pos += 1;
            }
        }
        // Staged mutations are NOT yet visible before flush!
        assert_eq!(col.len(), 1_200);
        col.flush().unwrap();

        // Base untouched (1,200); tombstones = 30 deleted + 26 upserted base ids; delta = 26 + 39 = 65.
        assert_eq!(col.base_len(), 1_200);
        assert_eq!(col.len(), oracle.len());
        assert_eq!(col.delta_len(), 65);
        assert_eq!(col.tombstone_len(), 56);

        // Re-insert previously deleted u64::MAX (allowed because deleted!) and delete a delta row.
        let v_re = splitmix_vector(0x5555, dim);
        let m_re = vec![3.0, 95.0];
        col.insert(u64::MAX, &v_re, &m_re).unwrap();
        oracle.insert(
            u64::MAX,
            OracleRow {
                id: u64::MAX,
                v: v_re,
                meta: m_re,
                pos: next_pos,
            },
        );
        next_pos += 1;
        assert!(col.delete(500_005).unwrap()); // delta-only row deletion
        oracle.remove(&500_005);
        col.flush().unwrap();
        assert_eq!(col.len(), oracle.len());

        let filter = vec![
            MetaFilter {
                column: "cat".into(),
                pred: Predicate::Ge,
                threshold: 2.0,
            },
            MetaFilter {
                column: "score".into(),
                pred: Predicate::Gt,
                threshold: 50.0,
            },
        ];

        // Verify pre-compaction exactness against oracle (unfiltered + filtered).
        let want_plain = oracle_search(&oracle, &query, metric, 25, None, meta_names);
        let want_filt = oracle_search(&oracle, &query, metric, 25, Some(&filter), meta_names);
        let got_plain_pre = col.search(&query, 25, None).unwrap();
        let got_filt_pre = col.search(&query, 25, Some(&filter)).unwrap();
        assert_hits_bit_exact(&got_plain_pre, &want_plain, "pre-compact plain");
        assert_hits_bit_exact(&got_filt_pre, &want_filt, "pre-compact filtered");

        // Verify MmapVecStore parity BEFORE compaction (delta + tombstones live on disk!).
        let mmap_pre = VecStore::open_mmap(&dir).unwrap();
        let mcol_pre = mmap_pre.collection("items").unwrap();
        assert_eq!(mcol_pre.len(), oracle.len());
        assert_hits_bit_exact(
            &mcol_pre.search(&query, 25, None).unwrap(),
            &want_plain,
            "mmap pre-compact plain",
        );
        assert_hits_bit_exact(
            &mcol_pre.search(&query, 25, Some(&filter)).unwrap(),
            &want_filt,
            "mmap pre-compact filtered",
        );

        // Stage one uncommitted mutation BEFORE calling compact() to verify compact preserves staged state!
        let v_staged = splitmix_vector(0x6666, dim);
        col.insert(888_888, &v_staged, &[1.0, 77.0]).unwrap();
        col.compact().unwrap();
        assert_eq!(col.base_len(), oracle.len());
        assert_eq!(col.delta_len(), 0);
        assert_eq!(col.tombstone_len(), 0);
        assert_eq!(col.staged_len(), 1);
        assert_hits_bit_exact(
            &col.search(&query, 25, None).unwrap(),
            &want_plain,
            "post-compact plain",
        );
        assert_hits_bit_exact(
            &col.search(&query, 25, Some(&filter)).unwrap(),
            &want_filt,
            "post-compact filtered",
        );

        // Flush the staged row that survived compact(), reopen from disk, verify both open & open_mmap!
        oracle.insert(
            888_888,
            OracleRow {
                id: 888_888,
                v: v_staged,
                meta: vec![1.0, 77.0],
                pos: next_pos,
            },
        );
        col.flush().unwrap();
        drop(store);

        let reopened = VecStore::open(&dir).unwrap();
        let rcol = reopened.collection("items").unwrap();
        let want_final = oracle_search(&oracle, &query, metric, 25, None, meta_names);
        let want_final_f = oracle_search(&oracle, &query, metric, 25, Some(&filter), meta_names);
        assert_eq!(rcol.len(), oracle.len());
        assert_hits_bit_exact(
            &rcol.search(&query, 25, None).unwrap(),
            &want_final,
            "reopen plain",
        );
        assert_hits_bit_exact(
            &rcol.search(&query, 25, Some(&filter)).unwrap(),
            &want_final_f,
            "reopen filtered",
        );

        // Adversarial fallback test for adaptive pigeonhole overscan: delete the
        // exact top-30 nearest neighbors of `query` (while keeping tombstone ratio
        // small) so the first `k_try = k + max(k, 16)` pass finds 0 live rows and
        // MUST fall back to exact live-row gather!
        let adv_top30 = oracle_search(&oracle, &query, metric, 30, None, meta_names);
        for h in &adv_top30 {
            assert!(rcol.delete(h.id).unwrap());
            oracle.remove(&h.id);
        }
        rcol.flush().unwrap();
        let want_adv = oracle_search(&oracle, &query, metric, 10, None, meta_names);
        assert_hits_bit_exact(
            &rcol.search(&query, 10, None).unwrap(),
            &want_adv,
            "adversarial deleted-top30 fallback plain",
        );
        let mmap_adv = VecStore::open_mmap(&dir).unwrap();
        assert_hits_bit_exact(
            &mmap_adv
                .collection("items")
                .unwrap()
                .search(&query, 10, None)
                .unwrap(),
            &want_adv,
            "mmap adversarial deleted-top30 fallback plain",
        );

        // 3. High-tombstone ratio (>60% deleted, exercises live-gather branch) + 100% deleted!
        let mut all_ids: Vec<u64> = oracle.keys().copied().collect();
        all_ids.sort_unstable();
        for &id in all_ids.iter().take(all_ids.len() * 2 / 3) {
            assert!(rcol.delete(id).unwrap());
            oracle.remove(&id);
        }
        rcol.flush().unwrap();
        let want_hi_tomb = oracle_search(&oracle, &query, metric, 20, None, meta_names);
        assert_hits_bit_exact(
            &rcol.search(&query, 20, None).unwrap(),
            &want_hi_tomb,
            "high-tombstone plain",
        );
        let mmap_hi = VecStore::open_mmap(&dir).unwrap();
        assert_hits_bit_exact(
            &mmap_hi
                .collection("items")
                .unwrap()
                .search(&query, 20, None)
                .unwrap(),
            &want_hi_tomb,
            "mmap high-tombstone plain",
        );

        // Delete remaining rows -> 0 live rows -> empty search result, then compact to 0.
        for &id in oracle.keys() {
            assert!(rcol.delete(id).unwrap());
        }
        rcol.flush().unwrap();
        assert_eq!(rcol.len(), 0);
        assert!(rcol.search(&query, 10, None).unwrap().is_empty());
        assert!(rcol.search(&query, 10, Some(&filter)).unwrap().is_empty());
        rcol.compact().unwrap();
        assert_eq!(rcol.base_len(), 0);
        assert_eq!(rcol.tombstone_len(), 0);
        assert_eq!(rcol.delta_len(), 0);

        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn kill9_mid_mutation_and_compaction_reopens_cleanly() {
    let dir = test_dir("kill9-mutate");
    let worker = env!("CARGO_BIN_EXE_vec_flush_worker");
    let n_base: u64 = 15_000;
    let rounds: u64 = 8;
    let dim: usize = 64;

    let mut child = Command::new(worker)
        .args([
            "--mutate",
            dir.to_str().unwrap(),
            &n_base.to_string(),
            &rounds.to_string(),
            &dim.to_string(),
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn mutation kill worker");

    let stdout = child.stdout.take().unwrap();
    let mut lines = BufReader::new(stdout).lines();
    let mut stages_seen = 0usize;
    while stages_seen < 3 {
        let line = lines
            .next()
            .expect("worker closed early")
            .expect("read stage line");
        if line.starts_with("STAGE ") {
            stages_seen += 1;
        }
    }
    // SIGKILL right after stage 1 compact (while stage 2 flush/compact is in flight).
    child.kill().expect("SIGKILL mutation worker");
    child.wait().expect("reap worker");

    // Reopen via BOTH materialized VecStore and zero-copy MmapVecStore!
    let store = VecStore::open(&dir).expect("VecStore::open must survive SIGKILL");
    let col = store
        .collection("mutkill")
        .expect("mutkill collection must survive");
    let mmap_store = VecStore::open_mmap(&dir).expect("VecStore::open_mmap must survive SIGKILL");
    mmap_store
        .verify_checksums()
        .expect("all committed checksums must verify after SIGKILL");
    let mcol = mmap_store.collection("mutkill").unwrap();

    assert_eq!(col.len(), mcol.len());
    assert!(
        col.len() >= (n_base as usize) - 500,
        "at least stage 0 + round 1 committed, got len={}",
        col.len()
    );
    // Invariant check: materialized and mmap search are 100% bit-exact after SIGKILL.
    let query = splitmix_vector(0xDEAD_BEEF, dim);
    let filt = vec![MetaFilter {
        column: "m0".into(),
        pred: Predicate::Eq,
        threshold: 3.0,
    }];
    assert_hits_bit_exact(
        &col.search(&query, 15, None).unwrap(),
        &mcol.search(&query, 15, None).unwrap(),
        "post-kill9 plain mat vs mmap",
    );
    assert_hits_bit_exact(
        &col.search(&query, 15, Some(&filt)).unwrap(),
        &mcol.search(&query, 15, Some(&filt)).unwrap(),
        "post-kill9 filtered mat vs mmap",
    );

    // Also verify against deterministic replay of whichever committed stage survived.
    let epoch = store.epoch();
    // epoch 1 = create_table, epoch 2 = stage 0 base, epoch 3 = r1 flush, epoch 4 = r1 compact, ...
    let mut oracle: HashMap<u64, OracleRow> = HashMap::new();
    let mut next_pos = 0usize;
    for g in 0..n_base {
        let (id, v, m) = gen_row(g, dim);
        oracle.insert(
            id,
            OracleRow {
                id,
                v,
                meta: vec![m],
                pos: next_pos,
            },
        );
        next_pos += 1;
    }
    let completed_flushes = (epoch.saturating_sub(2)).div_ceil(2);
    for r in 1..=completed_flushes {
        let del_start = (r - 1) * 500;
        for j in 0..500u64 {
            let id = (del_start + j) % n_base + 1;
            oracle.remove(&id);
        }
        for j in 0..500u64 {
            let id = if j < 250 {
                (del_start + 1_000 + j) % n_base + 1
            } else {
                n_base + (r - 1) * 250 + (j - 250) + 1
            };
            let seed = 0xA000_0000u64.wrapping_add(r * 100_000 + id);
            let v = splitmix_vector(seed, dim);
            let m = ((id + r) % 7) as f64;
            oracle.insert(
                id,
                OracleRow {
                    id,
                    v,
                    meta: vec![m],
                    pos: next_pos,
                },
            );
            next_pos += 1;
        }
    }
    assert_eq!(
        col.len(),
        oracle.len(),
        "surviving epoch {epoch} live count"
    );
    let want_plain = oracle_search(&oracle, &query, Metric::L2Squared, 15, None, &["m0"]);
    let want_filt = oracle_search(&oracle, &query, Metric::L2Squared, 15, Some(&filt), &["m0"]);
    assert_hits_bit_exact(
        &col.search(&query, 15, None).unwrap(),
        &want_plain,
        "post-kill9 vs deterministic oracle plain",
    );
    assert_hits_bit_exact(
        &col.search(&query, 15, Some(&filt)).unwrap(),
        &want_filt,
        "post-kill9 vs deterministic oracle filtered",
    );

    let _ = std::fs::remove_dir_all(&dir);
}
