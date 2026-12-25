//! Aggressive adversarial, bit-flip, wide-frame, determinism, and fuzz tests
//! for `rulite-frames`.
//!
//! Complements `src/lib.rs` inline tests and `tests/frames_edge_tests.rs` by
//! covering:
//! 1. Blocking regression tests for every bug found in the Wave 2 audit.
//! 2. Exhaustive 1-bit flip matrix across all 17 `Query` wire shapes.
//! 3. Boundary lengths, wide/empty/null/invalid-UTF-8/`NaN`/`±0.0`/`i64` extremes.
//! 4. Encode -> wire -> decode -> re-encode byte-for-byte idempotency.
//! 5. Multi-seed deterministic PRNG fuzz verifying decode/re-encode/layout/arena
//!    invariants with zero panics.
//! 6. Late-corruption, sentinel-mixing, and overflow/checked-encode guards.

use rulite_frames::{
    arena_of, layout, Agg, Frame, Pred, Query, COL_AMOUNT, COL_CATEGORY, COL_CITY, COL_ID,
    COL_STATUS, KIND_APPROX_COUNT_DISTINCT, KIND_APPROX_QUANTILE, KIND_AVG, KIND_COUNT_DISTINCT,
    KIND_FILTER, KIND_FILTER_REDUCE, KIND_GROUP, KIND_GROUP_MULTI, KIND_MINMAX, KIND_MULTI_FILTER,
    KIND_POINT, KIND_RANGE, KIND_SUM, KIND_TEXT_EQ, KIND_TEXT_GROUP, KIND_TEXT_IN, KIND_TEXT_POINT,
};

const ALL_PREDS: [Pred; 5] = [Pred::Gt, Pred::Lt, Pred::Eq, Pred::Ge, Pred::Le];
const ALL_AGGS: [Agg; 5] = [Agg::Count, Agg::Sum, Agg::Min, Agg::Max, Agg::Avg];

const SPECIAL_F64S: [f64; 18] = [
    0.0,
    -0.0,
    f64::from_bits(1),
    f64::from_bits(0x000F_FFFF_FFFF_FFFF),
    f64::MIN_POSITIVE,
    f64::EPSILON,
    1.0,
    -1.0,
    i64::MIN as f64,
    i64::MAX as f64,
    -((1i64 << 53) as f64),
    (1i64 << 53) as f64,
    u64::MAX as f64,
    f64::MIN,
    f64::MAX,
    f64::INFINITY,
    f64::NEG_INFINITY,
    f64::from_bits(0x7FF8_0000_1234_5678),
];

const SPECIAL_F32S: [f32; 12] = [
    0.0,
    -0.0,
    1.0,
    2.0,
    3.0,
    4.0,
    -1.0,
    0.5,
    f32::MIN_POSITIVE,
    f32::INFINITY,
    f32::NEG_INFINITY,
    f32::from_bits(0x7FC0_0042),
];

#[derive(Clone)]
struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn next_u8(&mut self) -> u8 {
        self.next_u64() as u8
    }

    fn next_usize(&mut self, bound: usize) -> usize {
        (self.next_u64() as usize) % bound
    }
}

fn wire_bytes_of(frames: &[Frame]) -> Vec<[u8; 16]> {
    frames.iter().map(Frame::to_bytes).collect()
}

fn ref_dedup_layout(cols_iter: impl IntoIterator<Item = usize>) -> Vec<usize> {
    let mut out = Vec::new();
    for c in cols_iter {
        if !out.contains(&c) {
            out.push(c);
        }
    }
    if !out.contains(&COL_AMOUNT) {
        out.push(COL_AMOUNT);
    }
    out
}

fn assert_layout_and_arena_invariants(q: &Query) {
    let lay = layout(q);
    assert!(!lay.is_empty(), "layout must be non-empty for {q:?}");
    for (i, &c) in lay.iter().enumerate() {
        assert!(
            !lay[..i].contains(&c),
            "duplicate col {c} in layout {lay:?} for {q:?}"
        );
        assert_eq!(
            arena_of(q, c),
            i as u32,
            "arena_of mismatch for col {c} in {q:?}"
        );
    }
}

fn representative_queries() -> Vec<Query> {
    vec![
        Query::SumAll {
            value_col: COL_AMOUNT,
        },
        Query::FilterAgg {
            filter_col: COL_CATEGORY,
            pred: Pred::Ge,
            thr: 42.5,
            count: true,
        },
        Query::RangeAgg {
            lo: -10.0,
            hi: 100.0,
            count: false,
        },
        Query::GroupAgg {
            group: 7.0,
            count: true,
        },
        Query::PointLookup { target_id: 999.0 },
        Query::MinMaxAll {
            value_col: COL_ID,
            max: true,
        },
        Query::AvgAll {
            value_col: COL_AMOUNT,
        },
        Query::FilterReduce {
            filter_col: COL_ID,
            pred: Pred::Le,
            thr: 5.0,
            agg: Agg::Avg,
        },
        Query::MultiFilterAgg {
            preds: vec![],
            agg: Agg::Min,
        },
        Query::MultiFilterAgg {
            preds: vec![(COL_ID, Pred::Gt, 1.0), (COL_CATEGORY, Pred::Eq, 2.0)],
            agg: Agg::Max,
        },
        Query::CountDistinct { col: COL_CATEGORY },
        Query::GroupMulti { group_cols: vec![] },
        Query::GroupMulti {
            group_cols: vec![COL_CATEGORY, COL_CITY],
        },
        Query::TextEqAgg {
            text_col: COL_CITY,
            code: 3.0,
            agg: Agg::Sum,
        },
        Query::TextInAgg {
            text_col: COL_CITY,
            codes: vec![],
            agg: Agg::Count,
        },
        Query::TextInAgg {
            text_col: COL_STATUS,
            codes: vec![1.0, 2.0, 3.0],
            agg: Agg::Avg,
        },
        Query::TextGroupBy { text_col: COL_CITY },
        Query::TextPoint {
            text_col: COL_STATUS,
            code: 9.0,
        },
        Query::ApproxCountDistinct { col: COL_AMOUNT },
        Query::ApproxQuantile {
            col: COL_AMOUNT,
            q: 0.5,
        },
    ]
}

fn flip_bit(frames: &[Frame], frame_idx: usize, bit_idx: usize) -> Vec<Frame> {
    let mut raw: Vec<[u8; 16]> = wire_bytes_of(frames);
    raw[frame_idx][bit_idx / 8] ^= 1u8 << (bit_idx % 8);
    raw.iter()
        .map(|b| Frame::from_bytes(b).expect("16-byte flipped frame"))
        .collect()
}

// ---------------------------------------------------------------------------
// 1. Wave 2 audit regressions (canonical fields, dedup, try_encode)
// ---------------------------------------------------------------------------

#[test]
fn decode_rejects_non_canonical_fixed_fields_across_all_shapes() {
    // GroupMulti non-empty: pred, value_col, threshold, aux must be canonical.
    let gm = Query::GroupMulti {
        group_cols: vec![COL_CATEGORY, COL_CITY],
    }
    .encode();
    for idx in 0..gm.len() {
        for bad_pred in [0u8, 1, 3, 4, 5, 0xFE, 0xFF] {
            let mut f = gm.clone();
            f[idx].pred = bad_pred;
            assert_eq!(Query::decode(&f), None, "GroupMulti[{idx}] pred={bad_pred}");
        }
        let mut f = gm.clone();
        f[idx].value_col = COL_ID as u8;
        assert_eq!(Query::decode(&f), None, "GroupMulti[{idx}] value_col");

        for bad_thr in [-0.0, 1.0, -1.0, f64::NAN, f64::INFINITY] {
            let mut f = gm.clone();
            f[idx].threshold = bad_thr;
            assert_eq!(Query::decode(&f), None, "GroupMulti[{idx}] thr={bad_thr:?}");
        }
        for bad_aux in [-0.0, 1.0, -1.0, f32::NAN, f32::INFINITY] {
            let mut f = gm.clone();
            f[idx].aux = bad_aux;
            assert_eq!(Query::decode(&f), None, "GroupMulti[{idx}] aux={bad_aux:?}");
        }
    }

    // FilterAgg, FilterReduce, MultiFilterAgg require value_col == COL_AMOUNT.
    let mut fa = Query::FilterAgg {
        filter_col: COL_CATEGORY,
        pred: Pred::Eq,
        thr: 1.0,
        count: false,
    }
    .encode();
    fa[0].value_col = COL_ID as u8;
    assert_eq!(Query::decode(&fa), None);

    let mut fr = Query::FilterReduce {
        filter_col: COL_CATEGORY,
        pred: Pred::Ge,
        thr: 1.0,
        agg: Agg::Sum,
    }
    .encode();
    fr[0].value_col = COL_CITY as u8;
    assert_eq!(Query::decode(&fr), None);

    let mf = Query::MultiFilterAgg {
        preds: vec![(COL_ID, Pred::Gt, 0.0), (COL_CATEGORY, Pred::Eq, 1.0)],
        agg: Agg::Count,
    }
    .encode();
    for idx in 0..mf.len() {
        let mut bad = mf.clone();
        bad[idx].value_col = COL_ID as u8;
        assert_eq!(Query::decode(&bad), None);
    }

    // RangeAgg requires value_col == COL_AMOUNT and filter_col == COL_ID on both frames.
    let mut rg = Query::RangeAgg {
        lo: 1.0,
        hi: 10.0,
        count: false,
    }
    .encode();
    rg[0].value_col = COL_ID as u8;
    rg[1].value_col = COL_ID as u8;
    assert_eq!(Query::decode(&rg), None);
    let mut rg2 = Query::RangeAgg {
        lo: 1.0,
        hi: 10.0,
        count: false,
    }
    .encode();
    rg2[0].filter_col = COL_CATEGORY as u8;
    rg2[1].filter_col = COL_CATEGORY as u8;
    assert_eq!(Query::decode(&rg2), None);

    // GroupAgg and PointLookup validate fixed columns and Pred::Eq.
    let g = Query::GroupAgg {
        group: 1.0,
        count: false,
    }
    .encode();
    let mut g_val = g.clone();
    g_val[0].value_col = 0;
    assert_eq!(Query::decode(&g_val), None);
    let mut g_fc = g.clone();
    g_fc[0].filter_col = COL_ID as u8;
    assert_eq!(Query::decode(&g_fc), None);
    let mut g_pr = g;
    g_pr[0].pred = Pred::Gt.code();
    assert_eq!(Query::decode(&g_pr), None);

    let p = Query::PointLookup { target_id: 1.0 }.encode();
    let mut p_val = p.clone();
    p_val[0].value_col = 0;
    assert_eq!(Query::decode(&p_val), None);
    let mut p_fc = p.clone();
    p_fc[0].filter_col = COL_CATEGORY as u8;
    assert_eq!(Query::decode(&p_fc), None);
    let mut p_pr = p;
    p_pr[0].pred = Pred::Lt.code();
    assert_eq!(Query::decode(&p_pr), None);

    // All Text shapes validate value_col == COL_AMOUNT and pred == Pred::Eq.
    for q in [
        Query::TextEqAgg {
            text_col: COL_CITY,
            code: 1.0,
            agg: Agg::Count,
        },
        Query::TextInAgg {
            text_col: COL_CITY,
            codes: vec![],
            agg: Agg::Count,
        },
        Query::TextInAgg {
            text_col: COL_CITY,
            codes: vec![1.0, 2.0],
            agg: Agg::Sum,
        },
        Query::TextGroupBy { text_col: COL_CITY },
        Query::TextPoint {
            text_col: COL_CITY,
            code: 1.0,
        },
    ] {
        let base = q.encode();
        for idx in 0..base.len() {
            let mut bad_val = base.clone();
            bad_val[idx].value_col = COL_ID as u8;
            assert_eq!(Query::decode(&bad_val), None, "val_col on {q:?}[{idx}]");
            let mut bad_pred = base.clone();
            bad_pred[idx].pred = Pred::Gt.code();
            assert_eq!(Query::decode(&bad_pred), None, "pred on {q:?}[{idx}]");
        }
    }
}

#[test]
fn text_eq_and_text_point_reject_non_finite_and_negative_codes() {
    let bad_codes = [
        f64::NAN,
        f64::from_bits(0x7FF0_0000_0000_0001), // signaling NaN
        f64::from_bits(0xFFF8_0000_0000_0042), // negative quiet NaN
        f64::INFINITY,
        f64::NEG_INFINITY,
        -1.0,
        -0.0001,
        -f64::MIN_POSITIVE,
        -f64::from_bits(1),
        f64::MIN,
    ];
    for bad in bad_codes {
        let teq = Query::TextEqAgg {
            text_col: COL_CITY,
            code: bad,
            agg: Agg::Count,
        }
        .encode();
        assert_eq!(Query::decode(&teq), None, "TextEqAgg code={bad:?}");

        let tpt = Query::TextPoint {
            text_col: COL_STATUS,
            code: bad,
        }
        .encode();
        assert_eq!(Query::decode(&tpt), None, "TextPoint code={bad:?}");
    }

    // Valid +0.0 and -0.0 and f64::MAX survive bit-exact.
    for valid in [0.0f64, -0.0, f64::from_bits(1), 42.0, f64::MAX] {
        let teq = Query::TextEqAgg {
            text_col: COL_CITY,
            code: valid,
            agg: Agg::Min,
        }
        .encode();
        match Query::decode(&teq) {
            Some(Query::TextEqAgg { code, .. }) => assert_eq!(code.to_bits(), valid.to_bits()),
            other => panic!("expected TextEqAgg for {valid:?}, got {other:?}"),
        }
        let tpt = Query::TextPoint {
            text_col: COL_STATUS,
            code: valid,
        }
        .encode();
        match Query::decode(&tpt) {
            Some(Query::TextPoint { code, .. }) => assert_eq!(code.to_bits(), valid.to_bits()),
            other => panic!("expected TextPoint for {valid:?}, got {other:?}"),
        }
    }
}

#[test]
fn try_encode_rejects_column_overflow_and_matches_encode_for_u8_range() {
    let overflow_cols = [
        256usize,
        257,
        1024,
        1usize << 32,
        usize::MAX - 1,
        usize::MAX,
    ];
    for bad in overflow_cols {
        assert_eq!(Query::SumAll { value_col: bad }.try_encode(), None);
        assert_eq!(
            Query::FilterAgg {
                filter_col: bad,
                pred: Pred::Eq,
                thr: 0.0,
                count: false
            }
            .try_encode(),
            None
        );
        assert_eq!(
            Query::MinMaxAll {
                value_col: bad,
                max: true
            }
            .try_encode(),
            None
        );
        assert_eq!(Query::AvgAll { value_col: bad }.try_encode(), None);
        assert_eq!(
            Query::FilterReduce {
                filter_col: bad,
                pred: Pred::Gt,
                thr: 0.0,
                agg: Agg::Sum
            }
            .try_encode(),
            None
        );
        assert_eq!(
            Query::MultiFilterAgg {
                preds: vec![(COL_ID, Pred::Eq, 0.0), (bad, Pred::Lt, 1.0)],
                agg: Agg::Count
            }
            .try_encode(),
            None
        );
        assert_eq!(Query::CountDistinct { col: bad }.try_encode(), None);
        assert_eq!(
            Query::GroupMulti {
                group_cols: vec![COL_CATEGORY, bad]
            }
            .try_encode(),
            None
        );
        assert_eq!(
            Query::TextEqAgg {
                text_col: bad,
                code: 1.0,
                agg: Agg::Sum
            }
            .try_encode(),
            None
        );
        assert_eq!(
            Query::TextInAgg {
                text_col: bad,
                codes: vec![],
                agg: Agg::Count
            }
            .try_encode(),
            None
        );
        assert_eq!(
            Query::TextInAgg {
                text_col: bad,
                codes: vec![1.0],
                agg: Agg::Count
            }
            .try_encode(),
            None
        );
        assert_eq!(Query::TextGroupBy { text_col: bad }.try_encode(), None);
        assert_eq!(
            Query::TextPoint {
                text_col: bad,
                code: 1.0
            }
            .try_encode(),
            None
        );
        assert_eq!(Query::ApproxCountDistinct { col: bad }.try_encode(), None);
        assert_eq!(
            Query::ApproxQuantile { col: bad, q: 0.5 }.try_encode(),
            None
        );
    }

    // All valid column indices 0..=255 match `encode()` byte-for-byte.
    for col in 0usize..=255 {
        let q = Query::SumAll { value_col: col };
        let checked = q.try_encode().expect("0..=255 must encode");
        assert_eq!(wire_bytes_of(&checked), wire_bytes_of(&q.encode()));
        assert_eq!(Query::decode(&checked), Some(q));
    }
}

// ---------------------------------------------------------------------------
// 2. Exhaustive 1-bit flip matrix across all 17 query shapes
// ---------------------------------------------------------------------------

#[test]
fn single_bit_flip_matrix_never_silently_corrupts_semantic_fields() {
    for q in representative_queries() {
        let frames = q.encode();
        for frame_idx in 0..frames.len() {
            for bit_idx in 0..128 {
                let byte_idx = bit_idx / 8;
                let flipped = flip_bit(&frames, frame_idx, bit_idx);
                let decoded = Query::decode(&flipped);

                // Flipping kind (byte 0) must never decode to the original query.
                if byte_idx == 0 {
                    assert_ne!(
                        decoded.as_ref(),
                        Some(&q),
                        "kind bit flip {bit_idx} silently preserved {q:?}"
                    );
                }

                // Flipping fixed semantic bytes (excluding byte 0 `kind`, checked above)
                // must be rejected outright.
                let must_reject = match &q {
                    Query::FilterAgg { .. } | Query::FilterReduce { .. } => byte_idx == 1,
                    Query::RangeAgg { .. } => {
                        byte_idx == 1 || byte_idx == 2 || byte_idx == 3 || byte_idx >= 12
                    }
                    Query::GroupAgg { .. } => (1..=3).contains(&byte_idx) || byte_idx >= 12,
                    Query::PointLookup { .. } => (1..=3).contains(&byte_idx),
                    Query::GroupMulti { .. } => byte_idx != 0 && byte_idx != 2,
                    Query::TextGroupBy { .. } => byte_idx == 1 || byte_idx == 3,
                    Query::TextEqAgg { .. } | Query::TextPoint { .. } => {
                        byte_idx == 1 || byte_idx == 3
                    }
                    Query::TextInAgg { codes, .. } => {
                        byte_idx == 1
                            || byte_idx == 3
                            || (codes.len() > 1 && (byte_idx == 2 || byte_idx >= 12))
                    }
                    Query::MultiFilterAgg { preds, .. } => {
                        byte_idx == 1
                            || (preds.is_empty() && (byte_idx == 2 || (4..12).contains(&byte_idx)))
                            || (preds.len() > 1 && byte_idx >= 12)
                    }
                    Query::MinMaxAll { .. } => byte_idx >= 12,
                    _ => false,
                };
                if must_reject {
                    assert_eq!(
                        decoded, None,
                        "bit flip frame={frame_idx} bit={bit_idx} (byte={byte_idx}) must reject for {q:?}"
                    );
                }

                // Flipping bool aux on FilterAgg (byte 12..16) must reject.
                if matches!(q, Query::FilterAgg { .. }) && byte_idx >= 12 {
                    assert_eq!(decoded, None, "FilterAgg aux bit flip {bit_idx}");
                }

                // Single-bit flip in Agg aux on 1-frame Agg shapes: only +0.0 -> -0.0
                // (sign bit 127) preserves Agg::Count; every other flip rejects or changes Agg.
                if matches!(q, Query::FilterReduce { .. } | Query::TextEqAgg { .. })
                    && byte_idx >= 12
                {
                    if let Some(ref dq) = decoded {
                        assert_ne!(
                            dq, &q,
                            "Agg aux bit flip {bit_idx} unexpectedly preserved {q:?}"
                        );
                    }
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 3. Boundary lengths, wide/empty/null/invalid-UTF-8/extreme frames
// ---------------------------------------------------------------------------

#[test]
fn wide_and_duplicate_layouts_match_reference_oracle_including_large_cols() {
    let cases: Vec<Vec<usize>> = vec![
        vec![],
        vec![0],
        vec![COL_AMOUNT],
        vec![1, 1, 2, 1],
        vec![COL_AMOUNT, COL_CATEGORY, COL_AMOUNT, COL_ID, COL_CATEGORY],
        (0..63).collect(),
        (0..64).collect(),
        (0..65).collect(),
        (0..256).collect(),
        (0..1024).map(|i| i % 256).collect(),
        (0..1024).map(|i| i % 4).collect(),
        // Columns >= 256 exercise the fallback branch safely without shift overflow.
        vec![256, 256, 1, 256, 300, 300],
        vec![
            usize::MAX,
            usize::MAX - 1,
            usize::MAX,
            COL_AMOUNT,
            1usize << 32,
        ],
        vec![255, 256, 255, 512, 256, 0],
    ];

    for cols in cases {
        let expected = ref_dedup_layout(cols.iter().copied());
        let q_gm = Query::GroupMulti {
            group_cols: cols.clone(),
        };
        assert_eq!(
            layout(&q_gm),
            expected,
            "GroupMulti layout for len={}",
            cols.len()
        );
        assert_layout_and_arena_invariants(&q_gm);

        let q_mf = Query::MultiFilterAgg {
            preds: cols
                .iter()
                .enumerate()
                .map(|(i, &c)| (c, ALL_PREDS[i % ALL_PREDS.len()], i as f64))
                .collect(),
            agg: Agg::Sum,
        };
        assert_eq!(
            layout(&q_mf),
            expected,
            "MultiFilterAgg layout for len={}",
            cols.len()
        );
        assert_layout_and_arena_invariants(&q_mf);
    }
}

#[test]
fn wide_variadic_frames_roundtrip_wire_losslessly() {
    for &n in &[0usize, 1, 2, 63, 64, 65, 128, 255, 256, 257, 1024] {
        let mf = Query::MultiFilterAgg {
            preds: (0..n)
                .map(|i| {
                    (
                        i % 256,
                        ALL_PREDS[i % ALL_PREDS.len()],
                        SPECIAL_F64S[i % SPECIAL_F64S.len()],
                    )
                })
                .collect(),
            agg: ALL_AGGS[n % ALL_AGGS.len()],
        };
        let mf_wire = mf.try_encode().expect("wide mf try_encode");
        let mf_bytes = wire_bytes_of(&mf_wire);
        let mf_back: Vec<Frame> = mf_bytes
            .iter()
            .map(|b| Frame::from_bytes(b).unwrap())
            .collect();
        let mf_dec = Query::decode(&mf_back).expect("wide mf decode");
        assert_eq!(
            wire_bytes_of(&mf_dec.encode()),
            mf_bytes,
            "wide mf byte parity n={n}"
        );
        assert_layout_and_arena_invariants(&mf_dec);

        let gm = Query::GroupMulti {
            group_cols: (0..n).map(|i| (i * 7 + 3) % 256).collect(),
        };
        let gm_wire = gm.try_encode().expect("wide gm try_encode");
        let gm_bytes = wire_bytes_of(&gm_wire);
        let gm_back: Vec<Frame> = gm_bytes
            .iter()
            .map(|b| Frame::from_bytes(b).unwrap())
            .collect();
        let gm_dec = Query::decode(&gm_back).expect("wide gm decode");
        assert_eq!(gm_dec, gm, "wide gm parity n={n}");
        assert_layout_and_arena_invariants(&gm_dec);

        let tin = Query::TextInAgg {
            text_col: n % 256,
            codes: (0..n)
                .map(|i| if i % 7 == 0 { -0.0 } else { i as f64 })
                .collect(),
            agg: ALL_AGGS[(n + 2) % ALL_AGGS.len()],
        };
        let tin_wire = tin.try_encode().expect("wide tin try_encode");
        let tin_bytes = wire_bytes_of(&tin_wire);
        let tin_back: Vec<Frame> = tin_bytes
            .iter()
            .map(|b| Frame::from_bytes(b).unwrap())
            .collect();
        let tin_dec = Query::decode(&tin_back).expect("wide tin decode");
        assert_eq!(
            wire_bytes_of(&tin_dec.encode()),
            tin_bytes,
            "wide tin byte parity n={n}"
        );
        assert_layout_and_arena_invariants(&tin_dec);
    }
}

#[test]
fn null_all_ff_sentinel_and_invalid_utf8_bytes_never_panic() {
    // Boundary slice lengths including oversized buffers.
    for len in (0..=64).chain([128, 1024, 4096]) {
        let buf = vec![0xFFu8; len];
        assert_eq!(Frame::from_bytes(&buf).is_some(), len == 16);
    }

    // All-zero, all-0xFF, all-0xFE repeated frames must reject cleanly.
    for fill in [0x00u8, 0xFF, 0xFE] {
        let f = Frame::from_bytes(&[fill; 16]).unwrap();
        for n in 0..=16 {
            let seq = vec![f; n];
            assert_eq!(Query::decode(&seq), None, "fill={fill:#x} len={n}");
        }
    }

    // Invalid UTF-8 sequences (overlong, truncated emoji, lone surrogate) are raw bytes.
    let raw_payloads: [[u8; 16]; 4] = [
        [
            0x80, 0x81, 0xC0, 0xAF, 0xF0, 0x9F, 0x98, 0x80, 0xED, 0xA0, 0x80, 0xFF, 0xFE, 0x00,
            0x01, 0x02,
        ],
        [
            0xC1, 0xBF, 0xE0, 0x80, 0xAF, 0xF5, 0x80, 0x80, 0x80, 0xED, 0xBF, 0xBF, 0xFF, 0xFF,
            0xFF, 0xFF,
        ],
        [
            0x00, 0xFF, 0xFE, 0x00, 0xF0, 0x9F, 0x98, 0x00, 0xC0, 0x00, 0x80, 0x00, 0x00, 0x00,
            0x00, 0x00,
        ],
        [
            KIND_SUM, 0xFF, 0x80, 0xC0, 0xED, 0xA0, 0x80, 0xF0, 0x9F, 0x98, 0x80, 0xFE, 0x00, 0x00,
            0x00, 0x00,
        ],
    ];
    for raw in raw_payloads {
        let f = Frame::from_bytes(&raw).unwrap();
        assert_eq!(
            f.to_bytes(),
            raw,
            "raw wire bytes must round-trip losslessly"
        );
        let _ = Query::decode(&[f]);
    }
}

// ---------------------------------------------------------------------------
// 4. Encode -> wire -> decode -> re-encode determinism
// ---------------------------------------------------------------------------

#[test]
fn roundtrip_is_deterministic_and_bit_exact_for_special_floats() {
    for &t in &SPECIAL_F64S {
        for q in [
            Query::FilterAgg {
                filter_col: COL_AMOUNT,
                pred: Pred::Eq,
                thr: t,
                count: true,
            },
            Query::RangeAgg {
                lo: t,
                hi: -t,
                count: false,
            },
            Query::GroupAgg {
                group: t,
                count: true,
            },
            Query::PointLookup { target_id: t },
            Query::FilterReduce {
                filter_col: COL_CATEGORY,
                pred: Pred::Le,
                thr: t,
                agg: Agg::Max,
            },
            Query::MultiFilterAgg {
                preds: vec![(COL_ID, Pred::Ge, t), (COL_AMOUNT, Pred::Lt, -t)],
                agg: Agg::Avg,
            },
        ] {
            let enc1 = q.try_encode().expect("try_encode");
            let enc2 = q.encode();
            let b1 = wire_bytes_of(&enc1);
            let b2 = wire_bytes_of(&enc2);
            assert_eq!(b1, b2, "encode must be deterministic");
            let back: Vec<Frame> = b1.iter().map(|b| Frame::from_bytes(b).unwrap()).collect();
            let dec = Query::decode(&back).expect("decode must succeed");
            assert_eq!(
                wire_bytes_of(&dec.encode()),
                b1,
                "re-encode must be bit-exact"
            );
            assert_layout_and_arena_invariants(&dec);
        }
    }
}

// ---------------------------------------------------------------------------
// 5. Late corruption & sentinel mixing across wide buffers
// ---------------------------------------------------------------------------

#[test]
fn late_corruption_and_mixed_sentinels_reject_cleanly() {
    const N: usize = 4096;

    // MultiFilterAgg: corrupt the very last frame in every distinct way.
    let mf_base = Query::MultiFilterAgg {
        preds: (0..N).map(|i| (i % 256, Pred::Eq, i as f64)).collect(),
        agg: Agg::Sum,
    }
    .encode();
    for mutate in [
        |f: &mut Frame| f.kind = KIND_SUM,
        |f: &mut Frame| f.value_col = COL_ID as u8,
        |f: &mut Frame| f.pred = 0xFE, // EMPTY_SENTINEL_PRED
        |f: &mut Frame| f.pred = 0xFF,
        |f: &mut Frame| f.aux = Agg::Count.code(),
        |f: &mut Frame| f.aux = -0.0,
    ] {
        let mut frames = mf_base.clone();
        mutate(&mut frames[N - 1]);
        assert_eq!(Query::decode(&frames), None);
    }

    // GroupMulti: corrupt the very last frame (incl. sentinel 0xFE).
    let gm_base = Query::GroupMulti {
        group_cols: (0..N).map(|i| i % 256).collect(),
    }
    .encode();
    for mutate in [
        |f: &mut Frame| f.kind = KIND_TEXT_GROUP,
        |f: &mut Frame| f.value_col = 0,
        |f: &mut Frame| f.pred = 0xFE,
        |f: &mut Frame| f.pred = Pred::Gt.code(),
        |f: &mut Frame| f.threshold = -0.0,
        |f: &mut Frame| f.aux = -0.0,
    ] {
        let mut frames = gm_base.clone();
        mutate(&mut frames[N - 1]);
        assert_eq!(Query::decode(&frames), None);
    }

    // TextInAgg: corrupt the very last frame (incl. empty sentinel -1.0, NaN, -0.0 aux).
    let tin_base = Query::TextInAgg {
        text_col: COL_CITY,
        codes: (0..N).map(|i| i as f64).collect(),
        agg: Agg::Count,
    }
    .encode();
    for mutate in [
        |f: &mut Frame| f.kind = KIND_TEXT_EQ,
        |f: &mut Frame| f.value_col = 0,
        |f: &mut Frame| f.pred = Pred::Gt.code(),
        |f: &mut Frame| f.filter_col = COL_STATUS as u8,
        |f: &mut Frame| f.aux = -0.0, // mismatches +0.0 on frames[0]
        |f: &mut Frame| f.threshold = -1.0,
        |f: &mut Frame| f.threshold = f64::NAN,
        |f: &mut Frame| f.threshold = f64::INFINITY,
        |f: &mut Frame| f.threshold = -f64::from_bits(1),
    ] {
        let mut frames = tin_base.clone();
        mutate(&mut frames[N - 1]);
        assert_eq!(Query::decode(&frames), None);
    }
}

// ---------------------------------------------------------------------------
// 6. Multi-seed deterministic PRNG fuzz (0 panics + full round-trip invariants)
// ---------------------------------------------------------------------------

#[test]
fn prng_fuzz_raw_bytes_and_frame_sequences_hold_all_invariants() {
    let valid_kinds = [
        KIND_SUM,
        KIND_FILTER,
        KIND_RANGE,
        KIND_GROUP,
        KIND_POINT,
        KIND_MINMAX,
        KIND_AVG,
        KIND_FILTER_REDUCE,
        KIND_MULTI_FILTER,
        KIND_COUNT_DISTINCT,
        KIND_GROUP_MULTI,
        KIND_TEXT_EQ,
        KIND_TEXT_IN,
        KIND_TEXT_GROUP,
        KIND_TEXT_POINT,
        KIND_APPROX_COUNT_DISTINCT,
        KIND_APPROX_QUANTILE,
    ];
    let seeds = [
        0xA1B2_C3D4_E5F6_0718u64,
        0xDECA_FBAD_CAFE_BABEu64,
        0x0000_0000_0000_0001u64,
        0xFFFF_FFFF_FFFF_FFF0u64,
    ];

    let mut total_decoded_some = 0usize;
    let mut total_decoded_none = 0usize;

    for seed in seeds {
        let mut rng = Rng(seed);
        for _ in 0..3_000 {
            // 1. Raw byte length fuzz.
            let byte_len = rng.next_usize(40);
            let mut raw = vec![0u8; byte_len];
            for b in &mut raw {
                *b = rng.next_u8();
            }
            let parsed = Frame::from_bytes(&raw);
            assert_eq!(parsed.is_some(), byte_len == 16);
            if let Some(f) = parsed {
                assert_eq!(f.to_bytes().as_slice(), raw.as_slice());
            }

            // 2. Biased frame sequence fuzz.
            let seq_len = rng.next_usize(8);
            let mut seq = Vec::with_capacity(seq_len);
            let base_kind = if rng.next_usize(4) == 0 {
                rng.next_u8()
            } else {
                valid_kinds[rng.next_usize(valid_kinds.len())]
            };
            let base_aux = SPECIAL_F32S[rng.next_usize(SPECIAL_F32S.len())];
            let base_col = if rng.next_usize(3) == 0 {
                rng.next_u8()
            } else {
                rng.next_usize(6) as u8
            };
            for i in 0..seq_len {
                let kind = if i == 0 || rng.next_usize(3) != 0 {
                    base_kind
                } else {
                    rng.next_u8()
                };
                let value_col = if rng.next_usize(4) != 0 {
                    COL_AMOUNT as u8
                } else {
                    rng.next_u8()
                };
                let filter_col = if rng.next_usize(3) != 0 {
                    base_col
                } else {
                    rng.next_u8()
                };
                let pred = match rng.next_usize(6) {
                    0 => Pred::Eq.code(),
                    1 => Pred::Gt.code(),
                    2 => Pred::Lt.code(),
                    3 => 0xFE,
                    4 => rng.next_usize(6) as u8,
                    _ => rng.next_u8(),
                };
                let threshold = if rng.next_usize(3) != 0 {
                    SPECIAL_F64S[rng.next_usize(SPECIAL_F64S.len())]
                } else {
                    f64::from_bits(rng.next_u64())
                };
                let aux = if rng.next_usize(3) != 0 {
                    base_aux
                } else {
                    f32::from_bits(rng.next_u64() as u32)
                };
                seq.push(Frame {
                    kind,
                    value_col,
                    filter_col,
                    pred,
                    threshold,
                    aux,
                });
            }

            match Query::decode(&seq) {
                Some(q) => {
                    total_decoded_some += 1;
                    let re_encoded = q.try_encode().expect("decoded query must try_encode");
                    let re_bytes = wire_bytes_of(&re_encoded);
                    let re_frames: Vec<Frame> = re_bytes
                        .iter()
                        .map(|b| Frame::from_bytes(b).unwrap())
                        .collect();
                    let re_decoded =
                        Query::decode(&re_frames).expect("re-encoded query must decode");
                    // Re-encode bytes must stabilize identically (idempotence).
                    assert_eq!(
                        wire_bytes_of(&re_decoded.encode()),
                        re_bytes,
                        "fuzz roundtrip not idempotent for {q:?}"
                    );
                    assert_layout_and_arena_invariants(&q);
                }
                None => {
                    total_decoded_none += 1;
                }
            }
        }
    }

    assert!(
        total_decoded_some > 200 && total_decoded_none > 5_000,
        "fuzz distribution unexpectedly skewed: some={total_decoded_some} none={total_decoded_none}"
    );
}
