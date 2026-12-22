//! Issue #370 benchmark: dictionary `u32` `String` / `UUID` / multi-value `Tag`
//! pre-filter overhead vs `f64` metadata on `100,000 × 128` at `12.5%` selectivity.
//!
//! Run with:
//! `RUSTFLAGS="-C target-cpu=native" cargo run --release -p rulite-vec --example hybrid_dict_bench`

use std::path::PathBuf;
use std::time::Instant;

use rulite_vec::{
    splitmix_vector, DictFilter, DictMetaSpec, Hit, MetaFilter, Metric, MmapVecStore, Predicate,
    QuantBuildMode, QuantCodec, QuantScratch, VecStore,
};

const N: usize = 100_000;
const DIM: usize = 128;
const K: usize = 10;
const RERANK_K: usize = 64;
const QUERIES: usize = 50;

fn bench_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/hybrid-dict-bench-100k")
}

fn median_us(mut v: Vec<f64>) -> f64 {
    v.sort_by(|a, b| a.total_cmp(b));
    v[v.len() / 2]
}

fn p99_us(mut v: Vec<f64>) -> f64 {
    v.sort_by(|a, b| a.total_cmp(b));
    v[(v.len() - 1) * 99 / 100]
}

fn main() {
    let dir = bench_dir();
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let orgs: [&str; 8] = [
        "org-0001", "org-0002", "org-0003", "org-0004", "org-0005", "org-0006", "org-0007",
        "org-0008",
    ];
    let uuids: [&str; 8] = [
        "550e8400-e29b-41d4-a716-446655440000",
        "550e8400-e29b-41d4-a716-446655440001",
        "550e8400-e29b-41d4-a716-446655440002",
        "550e8400-e29b-41d4-a716-446655440003",
        "550e8400-e29b-41d4-a716-446655440004",
        "550e8400-e29b-41d4-a716-446655440005",
        "550e8400-e29b-41d4-a716-446655440006",
        "550e8400-e29b-41d4-a716-446655440007",
    ];
    let bucket_tags: [&str; 8] = ["t0", "t1", "t2", "t3", "t4", "t5", "t6", "t7"];

    // Build 100k x 128 collection with BOTH `f64` (`seg`) and dictionary String/UUID/Tag metadata
    // aligned so EVERY filter selects the exact same 12,500 rows (12.5% selectivity)!
    let t_build = Instant::now();
    {
        let mut store = VecStore::open(&dir).unwrap();
        let col = store
            .create_collection_with_dict(
                "bench",
                DIM,
                Metric::L2Squared,
                &["seg"],
                &[
                    DictMetaSpec::string("org_id"),
                    DictMetaSpec::uuid("agent_id"),
                    DictMetaSpec::tag("tags"),
                ],
            )
            .unwrap();
        for i in 0..N {
            let b = i % 8;
            let vec = splitmix_vector(0x10_0000 + i as u64, DIM);
            let tags = [
                bucket_tags[b],
                if b % 2 == 0 { "even" } else { "odd" },
                "prod",
            ];
            col.insert_with_dict(
                i as u64 + 1,
                &vec,
                &[b as f64],
                &[orgs[b], uuids[b]],
                &[&tags],
            )
            .unwrap();
        }
        col.flush().unwrap();
    }
    let ingest_ms = t_build.elapsed().as_secs_f64() * 1e3;

    let mstore = MmapVecStore::open(&dir).unwrap();
    let mc = mstore.collection("bench").unwrap();
    mc.persist_ann(QuantBuildMode::Sq8Only).unwrap();
    let t_cache = Instant::now();
    let dict_cache_bytes = mc.load_dict_cache().unwrap();
    let cache_build_ms = t_cache.elapsed().as_secs_f64() * 1e3;

    let queries: Vec<Vec<f32>> = (0..QUERIES)
        .map(|qi| splitmix_vector(0x99_0000 + qi as u64, DIM))
        .collect();

    let f64_flt = [MetaFilter {
        column: "seg".into(),
        pred: Predicate::Eq,
        threshold: 2.0,
    }];
    let str_flt = [DictFilter::eq("org_id", orgs[2])];
    let uuid_flt = [DictFilter::eq("agent_id", uuids[2])];
    let tag_one_flt = [DictFilter::has_tag("tags", "t2")];
    let tag_all_flt = [DictFilter::has_all_tags("tags", ["t2", "even", "prod"])];
    let combo_flt = [
        DictFilter::eq("org_id", orgs[2]),
        DictFilter::eq("agent_id", uuids[2]),
        DictFilter::has_all_tags("tags", ["t2", "prod"]),
    ];

    let mut rows_buf = Vec::with_capacity(N);
    let mut dict_scratch = Vec::with_capacity(N);
    let mut scratch = QuantScratch::with_capacity_and_rows(DIM, RERANK_K, N);
    let mut out_nbs = Vec::with_capacity(K);
    let mut out_hits: Vec<Hit> = Vec::with_capacity(K);

    // Reference outputs from `f64` `search_hot_filtered_with_scratch`.
    let mut ref_hits: Vec<Vec<Hit>> = Vec::with_capacity(QUERIES);
    for q in &queries {
        mc.search_hot_filtered_with_scratch(
            q,
            K,
            QuantCodec::Sq8,
            RERANK_K,
            Some(&f64_flt),
            &mut rows_buf,
            &mut scratch,
            &mut out_nbs,
            &mut out_hits,
        )
        .unwrap();
        assert_eq!(rows_buf.len(), 12_500);
        ref_hits.push(out_hits.clone());
    }

    let cap0 = (
        rows_buf.capacity(),
        dict_scratch.capacity(),
        scratch.capacity_bytes(),
        out_nbs.capacity(),
        out_hits.capacity(),
    );

    // Helper to time one filter mode (median/p99 over 50 queries × 10 reps = 500 runs).
    let reps = 10usize;
    let mut measure = |label: &str,
                       use_f64: bool,
                       df: Option<&[DictFilter]>,
                       with_f64_combo: bool|
     -> (f64, f64) {
        // Warmup + exact parity check.
        for (qi, q) in queries.iter().enumerate() {
            if use_f64 {
                mc.search_hot_filtered_with_scratch(
                    q,
                    K,
                    QuantCodec::Sq8,
                    RERANK_K,
                    Some(&f64_flt),
                    &mut rows_buf,
                    &mut scratch,
                    &mut out_nbs,
                    &mut out_hits,
                )
                .unwrap();
            } else {
                let mf = with_f64_combo.then_some(f64_flt.as_slice());
                mc.search_hot_dict_filtered_with_scratch(
                    q,
                    K,
                    QuantCodec::Sq8,
                    RERANK_K,
                    mf,
                    df,
                    &mut rows_buf,
                    &mut dict_scratch,
                    &mut scratch,
                    &mut out_nbs,
                    &mut out_hits,
                )
                .unwrap();
            }
            assert_eq!(rows_buf.len(), 12_500, "{label}: selectivity drift");
            assert_eq!(out_hits.len(), ref_hits[qi].len(), "{label}: hit count");
            for (a, b) in out_hits.iter().zip(ref_hits[qi].iter()) {
                assert_eq!(a.id, b.id, "{label}: id mismatch");
                assert_eq!(
                    a.distance.to_bits(),
                    b.distance.to_bits(),
                    "{label}: distance bit mismatch"
                );
            }
        }
        let mut samples = Vec::with_capacity(QUERIES * reps);
        for _ in 0..reps {
            for q in &queries {
                let t0 = Instant::now();
                if use_f64 {
                    mc.search_hot_filtered_with_scratch(
                        q,
                        K,
                        QuantCodec::Sq8,
                        RERANK_K,
                        Some(&f64_flt),
                        &mut rows_buf,
                        &mut scratch,
                        &mut out_nbs,
                        &mut out_hits,
                    )
                    .unwrap();
                } else {
                    let mf = with_f64_combo.then_some(f64_flt.as_slice());
                    mc.search_hot_dict_filtered_with_scratch(
                        q,
                        K,
                        QuantCodec::Sq8,
                        RERANK_K,
                        mf,
                        df,
                        &mut rows_buf,
                        &mut dict_scratch,
                        &mut scratch,
                        &mut out_nbs,
                        &mut out_hits,
                    )
                    .unwrap();
                }
                samples.push(t0.elapsed().as_secs_f64() * 1e6);
            }
        }
        let med = median_us(samples.clone());
        let p99 = p99_us(samples);
        (med, p99)
    };

    let (f64_med, f64_p99) = measure("f64", true, None, false);
    let (str_med, str_p99) = measure("dict_string_eq", false, Some(&str_flt), false);
    let (uuid_med, uuid_p99) = measure("dict_uuid_eq", false, Some(&uuid_flt), false);
    let (tag1_med, tag1_p99) = measure("dict_tag_single", false, Some(&tag_one_flt), false);
    let (tag3_med, tag3_p99) = measure("dict_tag_all3", false, Some(&tag_all_flt), false);
    let (combo_med, combo_p99) = measure("dict_str+uuid+tag+f64", false, Some(&combo_flt), true);

    let cap1 = (
        rows_buf.capacity(),
        dict_scratch.capacity(),
        scratch.capacity_bytes(),
        out_nbs.capacity(),
        out_hits.capacity(),
    );
    assert_eq!(cap0, cap1, "hot-path buffers must not grow");

    println!("dataset: {N} x {DIM} L2Squared, selectivity=12.5% (12500 rows), k={K}, rerank_k={RERANK_K}, Sq8 mmap");
    println!("ingest_flush_ms: {ingest_ms:.2}, dict_cache_build_ms: {cache_build_ms:.2}, dict_cache_bytes: {dict_cache_bytes}");
    println!("steady_state_buffer_growth_bytes: 0");
    println!("| mode | p50 (µs) | p99 (µs) | delta vs f64 p50 | parity |");
    println!("|---|---:|---:|---:|---|");
    for (name, med, p99) in [
        ("f64 MetaFilter (`seg == 2.0`)", f64_med, f64_p99),
        ("dict `u32` String (`org_id`)", str_med, str_p99),
        ("dict `u32` UUID (`agent_id`)", uuid_med, uuid_p99),
        ("dict `u32` Tag (`HasTag`)", tag1_med, tag1_p99),
        ("dict `u32` Tag (`HasAllTags` ×3)", tag3_med, tag3_p99),
        ("combo (String + UUID + Tag×2 + f64)", combo_med, combo_p99),
    ] {
        let pct = (med - f64_med) / f64_med * 100.0;
        println!("| {name} | {med:.1} | {p99:.1} | {pct:+.1}% | bit-exact |");
    }

    let _ = std::fs::remove_dir_all(&dir);
}
