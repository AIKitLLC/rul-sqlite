//! Aggressive edge-case, corruption, determinism, and perf-parity suite for
//! `rulite-vec` (Wave 2 hardening).

use std::collections::{BTreeSet, HashSet};
use std::path::PathBuf;
use std::time::Instant;

use rulite_columns::{SplitMix64, TextColumn};
use rulite_index::MatchMode;
use rulite_vec::{
    canonicalize_uuid, exact_vector_distance, normalize_tags, AnnPolicy, DictCodeIndex, DictFilter,
    DictMetaSpec, Hit, HybridHit, HybridQuery, HybridTextIndex, MetaFilter, Metric, Predicate,
    QuantBuildMode, TagPostingIndex, VecStore,
};

fn fresh_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rulite-vec-hardening-{tag}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn unit_vec(rng: &mut SplitMix64, dim: usize) -> Vec<f32> {
    (0..dim)
        .map(|_| ((rng.next_u64() >> 40) as f32) / 16_777_216.0 * 2.0 - 1.0)
        .collect()
}

fn digest_u32s(vals: &[u32]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &v in vals {
        for b in v.to_le_bytes() {
            h ^= b as u64;
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
    }
    h
}

fn digest_hybrid(hits: &[HybridHit]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mix = |h: &mut u64, bytes: &[u8]| {
        for &b in bytes {
            *h ^= b as u64;
            *h = h.wrapping_mul(0x0100_0000_01b3);
        }
    };
    mix(&mut h, &(hits.len() as u64).to_le_bytes());
    for hit in hits {
        mix(&mut h, &hit.id.to_le_bytes());
        mix(&mut h, &hit.rrf_score.to_bits().to_le_bytes());
        mix(&mut h, &hit.vector_distance.to_bits().to_le_bytes());
        mix(&mut h, &hit.bm25_score.to_bits().to_le_bytes());
        mix(&mut h, &[hit.fts_matched as u8]);
        mix(&mut h, &hit.vector_rank.unwrap_or(usize::MAX).to_le_bytes());
        mix(&mut h, &hit.bm25_rank.unwrap_or(usize::MAX).to_le_bytes());
        mix(&mut h, &hit.fts_rank.unwrap_or(usize::MAX).to_le_bytes());
    }
    h
}

fn digest_bm25(scores: &[(u64, f64)]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &(id, s) in scores {
        for b in id.to_le_bytes() {
            h ^= b as u64;
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        for b in s.to_bits().to_le_bytes() {
            h ^= b as u64;
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
    }
    h
}

#[test]
fn corrupt_dict_code_f64_never_aliases_entry_zero_or_panics() {
    let mut dict = rulite_columns::Dictionary::new();
    let c0 = dict.intern("secret_tenant");
    let c1 = dict.intern("public_tenant");
    assert_eq!(c0, 0);
    assert_eq!(c1, 1);

    let codes = [
        -0.0f64, // valid 0
        1.0,     // valid 1
        f64::NAN,
        -1.0,
        1.5,
        f64::INFINITY,
        f64::NEG_INFINITY,
        1e20,
        (u32::MAX as f64) + 1.0,
    ];
    let idx = DictCodeIndex::from_parts(&dict, &codes);
    assert_eq!(idx.value_at(0), Some("secret_tenant"));
    assert_eq!(idx.value_at(1), Some("public_tenant"));
    for (corrupt_row, &code) in codes.iter().enumerate().skip(2) {
        assert_eq!(
            idx.value_at(corrupt_row),
            None,
            "corrupt code at row {corrupt_row} ({code}) must not alias a dict entry"
        );
    }
    let mut out = Vec::new();
    idx.eval_eq_into(0, None, &mut out);
    assert_eq!(out, vec![0], "corrupt codes must never match tenant 0");
    idx.eval_in_into(&[0, 1, u32::MAX], None, &mut out);
    assert_eq!(out, vec![0, 1]);
}

#[test]
fn meta_dict_in_bitset_stack_heap_and_tag_oracle_parity() {
    let mut rng = SplitMix64(0xB175_E700_0000_0001);
    for &cardinality in &[0usize, 1, 63, 64, 65, 1024, 1025, 2048] {
        let dict_vals: Vec<String> = (0..cardinality).map(|i| format!("org_{i}")).collect();
        let n_rows: usize = if cardinality == 0 { 0 } else { 256 };
        let rows: Vec<String> = (0..n_rows)
            .map(|_| dict_vals[(rng.next_u64() as usize) % cardinality].clone())
            .collect();
        let tc = TextColumn::from_strings(&rows);
        let idx = DictCodeIndex::from_text_column(&tc);

        // Tombstone every 7th row.
        let mut tomb = vec![0u64; n_rows.div_ceil(64)];
        for r in (0..n_rows).step_by(7) {
            tomb[r >> 6] |= 1u64 << (r & 63);
        }

        let mut out = Vec::new();
        for &target_len in &[0usize, 1, 8, 9, 32, 500] {
            if cardinality == 0 && target_len > 0 {
                continue;
            }
            let mut targets = Vec::with_capacity(target_len + 2);
            for _ in 0..target_len {
                targets.push((rng.next_u64() as u32) % (cardinality as u32));
            }
            // Inject out-of-range & sentinel codes; must never match or panic.
            targets.push(cardinality as u32);
            targets.push(u32::MAX);

            idx.eval_in_into(&targets, Some(&tomb), &mut out);
            let target_set: HashSet<u32> = targets.iter().copied().collect();
            let want: Vec<u32> = (0..n_rows as u32)
                .filter(|&r| {
                    let ri = r as usize;
                    let dead = (tomb[ri >> 6] >> (ri & 63)) & 1 != 0;
                    !dead && target_set.contains(&idx.codes_u32()[ri])
                })
                .collect();
            assert_eq!(
                out, want,
                "eval_in_into mismatch card={cardinality} tlen={target_len}"
            );

            let mut cand: Vec<u32> = (0..n_rows as u32)
                .filter(|&r| {
                    let ri = r as usize;
                    (tomb[ri >> 6] >> (ri & 63)) & 1 == 0
                })
                .collect();
            idx.eval_in_retain(&targets, &mut cand);
            assert_eq!(
                cand, want,
                "eval_in_retain mismatch card={cardinality} tlen={target_len}"
            );
        }
    }

    // TagPostingIndex adversarial oracle (0, 1, 2, 3, 10 tags, missing tags, out-of-range row).
    let n_rows = 180usize;
    let mut pairs = Vec::new();
    let mut oracle_rows: Vec<BTreeSet<String>> = vec![BTreeSet::new(); n_rows];
    for (r, oracle_row) in oracle_rows.iter_mut().enumerate().take(n_rows) {
        for t in 0..12 {
            if rng.next_u64().is_multiple_of(3) {
                let tag = format!("tag_{t}");
                pairs.push((r as u32, tag.clone()));
                oracle_row.insert(tag);
            }
        }
    }
    // Out-of-range row must be silently ignored.
    pairs.push((n_rows as u32 + 5, "ghost".to_string()));
    pairs.push((u32::MAX, "ghost".to_string()));
    let tag_idx = TagPostingIndex::from_pairs(n_rows, pairs);
    assert_eq!(tag_idx.tag_code("ghost"), None);

    let mut tomb = vec![0u64; n_rows.div_ceil(64)];
    for r in (0..n_rows).step_by(5) {
        tomb[r >> 6] |= 1u64 << (r & 63);
    }
    let live = |r: usize| (tomb[r >> 6] >> (r & 63)) & 1 == 0;
    let mut out = Vec::new();
    let mut scratch = Vec::new();

    for query_tags in [
        vec![],
        vec!["tag_0".to_string()],
        vec!["missing".to_string()],
        vec!["tag_0".to_string(), "tag_1".to_string()],
        vec![
            "tag_0".to_string(),
            "tag_0".to_string(),
            "tag_2".to_string(),
        ],
        vec![
            "tag_1".to_string(),
            "missing".to_string(),
            "tag_3".to_string(),
            "tag_4".to_string(),
        ],
        (0..10).map(|t| format!("tag_{t}")).collect(),
    ] {
        tag_idx.eval_has_all_into(&query_tags, Some(&tomb), &mut out);
        let want_all: Vec<u32> = (0..n_rows)
            .filter(|&r| live(r) && query_tags.iter().all(|t| oracle_rows[r].contains(t)))
            .map(|r| r as u32)
            .collect();
        assert_eq!(out, want_all, "has_all mismatch for {query_tags:?}");

        let mut cand_all: Vec<u32> = (0..n_rows).filter(|&r| live(r)).map(|r| r as u32).collect();
        tag_idx.retain_has_all(&query_tags, &mut cand_all);
        assert_eq!(
            cand_all, want_all,
            "retain_has_all mismatch for {query_tags:?}"
        );

        tag_idx.eval_has_any_into(&query_tags, Some(&tomb), &mut out, &mut scratch);
        let want_any: Vec<u32> = (0..n_rows)
            .filter(|&r| live(r) && query_tags.iter().any(|t| oracle_rows[r].contains(t)))
            .map(|r| r as u32)
            .collect();
        assert_eq!(out, want_any, "has_any mismatch for {query_tags:?}");

        let mut cand_any: Vec<u32> = (0..n_rows).filter(|&r| live(r)).map(|r| r as u32).collect();
        tag_idx.retain_has_any(&query_tags, &mut cand_any, &mut scratch);
        assert_eq!(
            cand_any, want_any,
            "retain_has_any mismatch for {query_tags:?}"
        );
    }
}

#[test]
fn uuid_utf8_and_tags_adversarial_matrix() {
    assert_eq!(
        canonicalize_uuid("00000000-0000-0000-0000-000000000000").unwrap(),
        "00000000-0000-0000-0000-000000000000"
    );
    assert_eq!(
        canonicalize_uuid("FFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFF").unwrap(),
        "ffffffff-ffff-ffff-ffff-ffffffffffff"
    );
    for bad in [
        "",
        "a",
        "éééééééééééééééé",   // 32 bytes UTF-8
        "éééééééééééééééééé", // 36 bytes UTF-8
        "550e8400-e29b-41d4-a716-44665544000\0",
        "550e8400-e29b-41d4-a716-44665544000-",
        "550e8400e29b41d4a7164466554400000",
        "550e8400-e29b-41d4-a716-446655440000 ",
    ] {
        assert!(canonicalize_uuid(bad).is_err(), "expected Err for {bad:?}");
    }
    assert!(normalize_tags(&["".to_string()]).is_err());
    assert_eq!(
        normalize_tags(&["🚀".into(), "alpha".into(), "🚀".into(), "Đà Nẵng".into()]).unwrap(),
        vec!["alpha", "Đà Nẵng", "🚀"]
    );
}

#[test]
fn hybrid_text_index_edges_unicode_dup_terms_and_fuzz() {
    let empty = HybridTextIndex::build(&[]);
    assert!(empty.is_empty());
    assert!(empty.score_bm25("hello", None).is_empty());
    assert!(empty.fts_match("hello", MatchMode::All, None).is_empty());

    let punct = HybridTextIndex::build(&[(1, "!!! ... ---"), (2, "")]);
    assert!(punct.score_bm25("hello", None).is_empty());
    assert!(punct.score_bm25("!!!", None).is_empty());

    let idx = HybridTextIndex::build(&[
        (10, "alpha beta gamma"),
        (10, ""), // overwrite with empty must remove old tokens
        (20, "alpha alpha beta 🚀 日本語"),
        (30, "beta delta delta"),
    ]);
    assert_eq!(idx.len(), 3);
    assert!(idx.score_bm25("gamma", None).is_empty());
    let no_allowed: HashSet<u64> = HashSet::new();
    assert!(idx.score_bm25("alpha", Some(&no_allowed)).is_empty());
    assert!(idx
        .fts_match("alpha", MatchMode::Any, Some(&no_allowed))
        .is_empty());

    // Duplicate query terms must produce bit-identical BM25 scores to deduplicated terms.
    let s1 = idx.score_bm25("alpha beta", None);
    let s2 = idx.score_bm25("beta alpha alpha beta", None);
    assert_eq!(digest_bm25(&s1), digest_bm25(&s2));
    assert_eq!(s1, s2);
}

#[test]
fn collection_and_mmap_u64_id_bounds_k_edges_and_tombstone_chains() {
    let ids = [
        0u64,
        1,
        (1u64 << 32) - 1,
        1u64 << 32,
        1u64 << 63,
        u64::MAX - 1,
        u64::MAX,
    ];
    for &metric in &[Metric::L2Squared, Metric::Cosine] {
        let dir = fresh_dir(if metric == Metric::L2Squared {
            "edges-l2"
        } else {
            "edges-cos"
        });
        let mut store = VecStore::open(&dir).unwrap();
        let col = store
            .create_collection_with_dict(
                "c",
                4,
                metric,
                &["score"],
                &[
                    DictMetaSpec::string("org"),
                    DictMetaSpec::uuid("agent"),
                    DictMetaSpec::tag("tags"),
                ],
            )
            .unwrap();

        // Empty collection validation & k edges.
        let q = [1.0f32, 0.0, 0.0, 0.0];
        assert!(col.search(&[1.0, 0.0], 1, None).is_err());
        assert!(col.search(&[f32::NAN, 0.0, 0.0, 0.0], 0, None).is_err());
        assert!(col
            .search(&[f32::INFINITY, 0.0, 0.0, 0.0], 0, None)
            .is_err());
        assert!(col
            .search(&[f32::NEG_INFINITY, 0.0, 0.0, 0.0], 0, None)
            .is_err());
        assert!(col.search(&q, 0, None).unwrap().is_empty());
        assert!(col.search(&q, usize::MAX, None).unwrap().is_empty());
        assert!(col
            .hybrid_search(&HybridQuery::new(&q, 0, metric), 0)
            .unwrap()
            .hits
            .is_empty());
        assert!(col
            .hybrid_search(&HybridQuery::new(&q, 10, metric), 10)
            .unwrap()
            .hits
            .is_empty());

        // Insert boundary u64 ids + zero-norm + -0.0 + subnormal + finite huge vector.
        let vecs: [[f32; 4]; 7] = [
            [0.0, 0.0, 0.0, 0.0],
            [-0.0, 0.0, -0.0, 0.0],
            [f32::MIN_POSITIVE, 0.0, 0.0, 0.0],
            [1e10, 0.0, 0.0, 0.0],
            [1.0, 0.0, 0.0, 0.0],
            [1.0, 0.0, 0.0, 0.0], // exact tie with ids[4]
            [0.0, 1.0, 0.0, 0.0],
        ];
        for (i, &id) in ids.iter().enumerate() {
            col.insert_with_dict(
                id,
                &vecs[i],
                &[i as f64],
                &["acme", "550E8400E29B41D4A716446655440001"],
                &[&["prod"]],
            )
            .unwrap();
        }
        assert!(col
            .insert_with_dict(
                u64::MAX,
                &vecs[0],
                &[0.0],
                &["acme", "550e8400-e29b-41d4-a716-446655440001"],
                &[&["prod"]],
            )
            .is_err());
        col.flush().unwrap();

        // Delta tombstone + delete + revive cycle on u64::MAX and 0.
        assert!(col.delete(0).unwrap());
        assert!(!col.delete(0).unwrap());
        col.upsert_with_dict(
            u64::MAX,
            &[0.5, 0.5, 0.0, 0.0],
            &[9.0],
            &["acme", "550e8400-e29b-41d4-a716-446655440001"],
            &[&["canary"]],
        )
        .unwrap();
        col.flush().unwrap();
        assert_eq!(col.len(), 6);

        // Revive 0 in delta.
        col.insert_with_dict(
            0,
            &[0.0, 0.0, 1.0, 0.0],
            &[10.0],
            &["acme", "550e8400-e29b-41d4-a716-446655440001"],
            &[&["prod"]],
        )
        .unwrap();
        col.flush().unwrap();
        assert_eq!(col.len(), 7);

        // k=0, k=1, k=n, k=n+100, k=usize::MAX.
        assert!(col.search(&q, 0, None).unwrap().is_empty());
        assert_eq!(col.search(&q, 1, None).unwrap().len(), 1);
        assert_eq!(col.search(&q, 7, None).unwrap().len(), 7);
        assert_eq!(col.search(&q, 100, None).unwrap().len(), 7);
        assert_eq!(col.search(&q, usize::MAX, None).unwrap().len(), 7);

        let docs: Vec<(u64, &str)> = ids.iter().map(|&id| (id, "liquidity crunch")).collect();
        col.set_text_documents(&docs);
        let mut hq = HybridQuery::new(&q, 10, metric);
        hq.text_query = Some("liquidity");
        assert!(col.hybrid_search(&hq, 0).unwrap().hits.is_empty());
        let pre_compact = col.hybrid_search(&hq, 10).unwrap();
        assert_eq!(pre_compact.hits.len(), 7);
        let pre_ids: HashSet<u64> = pre_compact.hits.iter().map(|h| h.id).collect();
        for &id in &ids {
            assert!(pre_ids.contains(&id), "missing boundary id {id}");
        }

        // Exact tie-breaking and post-compact parity across Collection and MmapCollection.
        let pre_search: Vec<Hit> = col.search(&q, 10, None).unwrap();
        col.compact().unwrap();
        let post_search: Vec<Hit> = col.search(&q, 10, None).unwrap();
        assert_eq!(pre_search.len(), post_search.len());
        for (a, b) in pre_search.iter().zip(&post_search) {
            assert_eq!(a.id, b.id);
            assert_eq!(a.distance.to_bits(), b.distance.to_bits());
        }

        // Reopen mmap and verify parity + exact_vector_distance sanity on finite extreme.
        let mmap_store = VecStore::open_mmap(&dir).unwrap();
        let mcol = mmap_store.collection("c").unwrap();
        mcol.set_text_documents(&docs);
        assert_eq!(mcol.search(&q, 10, None).unwrap(), post_search);
        assert!(mcol.hybrid_search(&hq, 0).unwrap().hits.is_empty());
        let mh = mcol.hybrid_search(&hq, 10).unwrap();
        assert_eq!(mh.hits.len(), 7);
        let d_extreme = exact_vector_distance(
            Metric::L2Squared,
            &[f32::MAX, 0.0, 0.0, 0.0],
            &[0.0, 0.0, 0.0, 0.0],
        );
        assert!(d_extreme.is_finite());

        // Corrupt persisted sidecars must fail closed.
        let _ = mcol.persist_ann(QuantBuildMode::Sq8Only).unwrap();
        let p8 = mcol.sidecar_path(rulite_vec::QuantCodec::Sq8);
        let mut raw = std::fs::read(&p8).unwrap();
        raw[0] ^= 0xff;
        std::fs::write(&p8, &raw).unwrap();
        let mmap_store2 = VecStore::open_mmap(&dir).unwrap();
        let mcol2 = mmap_store2.collection("c").unwrap();
        assert!(mcol2.load_persisted_ann(QuantBuildMode::Sq8Only).is_err());
        std::fs::write(&p8, &raw[..4]).unwrap();
        assert!(mcol2.load_persisted_ann(QuantBuildMode::Sq8Only).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn vec_hot_path_perf_and_bit_exact_digest() {
    let dir = fresh_dir("perf-10k");
    let mut rng = SplitMix64(0x9E37_79B9_7F4A_7C15);
    const N: usize = 5_000;
    const DIM: usize = 32;
    let mut store = VecStore::open(&dir).unwrap();
    let col = store
        .create_collection_with_dict(
            "docs",
            DIM,
            Metric::Cosine,
            &["risk"],
            &[DictMetaSpec::string("org"), DictMetaSpec::tag("tags")],
        )
        .unwrap();

    let orgs: Vec<String> = (0..512).map(|i| format!("org_{i}")).collect();
    let tag_pool: Vec<String> = (0..32).map(|i| format!("t_{i}")).collect();
    let mut texts = Vec::with_capacity(N);
    let vocab = [
        "liquidity",
        "crunch",
        "equity",
        "bond",
        "alpha",
        "margin",
        "risk",
        "desk",
        "hedge",
        "swap",
    ];
    for i in 0..N {
        let v = unit_vec(&mut rng, DIM);
        let org = &orgs[i % orgs.len()];
        let t1 = &tag_pool[i % 32];
        let t2 = &tag_pool[(i * 7 + 3) % 32];
        col.insert_with_dict(
            i as u64 + 1,
            &v,
            &[(i % 100) as f64 / 100.0],
            &[org.as_str()],
            &[&[t1.as_str(), t2.as_str()]],
        )
        .unwrap();
        let w1 = vocab[i % vocab.len()];
        let w2 = vocab[(i * 3 + 1) % vocab.len()];
        let w3 = vocab[(i * 5 + 2) % vocab.len()];
        texts.push((i as u64 + 1, format!("{w1} {w2} {w3} report")));
    }
    col.flush().unwrap();
    // Create delta + tombstone so hybrid_search exercises full multi-segment path.
    for i in 0..50usize {
        col.delete(i as u64 + 1).unwrap();
    }
    for i in 0..100usize {
        let v = unit_vec(&mut rng, DIM);
        col.insert_with_dict(
            (N + i + 1) as u64,
            &v,
            &[0.2],
            &[orgs[i % 10].as_str()],
            &[&["t_0", "t_1"]],
        )
        .unwrap();
    }
    col.flush().unwrap();

    let mut doc_refs: Vec<(u64, &str)> = texts.iter().map(|(id, s)| (*id, s.as_str())).collect();
    for i in 0..100usize {
        doc_refs.push(((N + i + 1) as u64, "liquidity crunch margin risk"));
    }
    let text_idx = std::sync::Arc::new(HybridTextIndex::build(&doc_refs));
    col.set_text_index(text_idx.clone());

    let query_vec = unit_vec(&mut rng, DIM);
    let org_subset: Vec<String> = (0..32).map(|i| format!("org_{i}")).collect();
    let dict_filter = [
        DictFilter::in_set("org", org_subset.iter().map(String::as_str)),
        DictFilter::has_any_tags("tags", ["t_0", "t_1"]),
    ];
    let meta_filter = [MetaFilter {
        column: "risk".to_string(),
        pred: Predicate::Le,
        threshold: 0.6,
    }];

    let profile = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };

    // 1. DictCodeIndex IN benchmark (cardinality 512 and 2048).
    let tc512 =
        TextColumn::from_strings(&(0..N).map(|i| orgs[i % 512].clone()).collect::<Vec<_>>());
    let d512 = DictCodeIndex::from_text_column(&tc512);
    let codes512: Vec<u32> = (0..32).collect();
    let mut out = Vec::with_capacity(N);
    let t_in = Instant::now();
    for _ in 0..200 {
        d512.eval_in_into(&codes512, None, &mut out);
    }
    let in512_ms = t_in.elapsed().as_secs_f64() * 1000.0;
    let in512_digest = digest_u32s(&out);

    // 2. BM25 benchmark (duplicate query terms).
    let mut bm_last = Vec::new();
    let t_bm = Instant::now();
    for _ in 0..50 {
        bm_last = text_idx.score_bm25("liquidity crunch margin liquidity risk crunch", None);
    }
    let bm25_ms = t_bm.elapsed().as_secs_f64() * 1000.0;
    let bm25_digest = digest_bm25(&bm_last);

    // 3. Collection hybrid_search (unfiltered + filtered).
    let mut hq_unfiltered = HybridQuery::new(&query_vec, 10, Metric::Cosine);
    hq_unfiltered.text_query = Some("liquidity crunch");
    hq_unfiltered.policy = AnnPolicy::exact();
    let t_hyb_u = Instant::now();
    let mut hu_last = col.hybrid_search(&hq_unfiltered, 10).unwrap();
    for _ in 0..19 {
        hu_last = col.hybrid_search(&hq_unfiltered, 10).unwrap();
    }
    let hyb_u_ms = t_hyb_u.elapsed().as_secs_f64() * 1000.0;
    let hu_digest = digest_hybrid(&hu_last.hits);

    let mut hq_filtered = HybridQuery::new(&query_vec, 10, Metric::Cosine);
    hq_filtered.text_query = Some("liquidity crunch");
    hq_filtered.meta_filter = Some(&meta_filter);
    hq_filtered.dict_filter = Some(&dict_filter);
    hq_filtered.policy = AnnPolicy::exact();
    let t_hyb_f = Instant::now();
    let mut hf_last = col.hybrid_search(&hq_filtered, 10).unwrap();
    for _ in 0..19 {
        hf_last = col.hybrid_search(&hq_filtered, 10).unwrap();
    }
    let hyb_f_ms = t_hyb_f.elapsed().as_secs_f64() * 1000.0;
    let hf_digest = digest_hybrid(&hf_last.hits);

    // 4. MmapCollection hybrid_search parity + timing.
    let mmap_store = VecStore::open_mmap(&dir).unwrap();
    let mcol = mmap_store.collection("docs").unwrap();
    mcol.set_text_index(text_idx);
    let _ = mcol.load_dict_cache().unwrap();
    let t_mhyb = Instant::now();
    let mut mh_last = mcol.hybrid_search(&hq_unfiltered, 10).unwrap();
    for _ in 0..19 {
        mh_last = mcol.hybrid_search(&hq_unfiltered, 10).unwrap();
    }
    let mhyb_ms = t_mhyb.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(digest_hybrid(&mh_last.hits), hu_digest);
    let mhf = mcol.hybrid_search(&hq_filtered, 10).unwrap();
    assert_eq!(digest_hybrid(&mhf.hits), hf_digest);

    println!(
        "vec_perf [{profile}] in512_200x_ms={in512_ms:.2} (d={in512_digest:#018x}) bm25_50x_ms={bm25_ms:.2} (d={bm25_digest:#018x}) hyb_unfilt_20x_ms={hyb_u_ms:.2} (d={hu_digest:#018x}) hyb_filt_20x_ms={hyb_f_ms:.2} (d={hf_digest:#018x}) mmap_hyb_unfilt_20x_ms={mhyb_ms:.2}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
