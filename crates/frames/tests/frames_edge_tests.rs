//! Adversarial & edge-case tests for `rulite-frames`.
//!
//! Complements inline unit tests in `crates/frames/src/lib.rs` by exercising:
//! 1. Empty frames, wrong byte lengths, and single-element/malformed sequences.
//! 2. `NaN`, `±0.0`, `±Inf`, and non-canonical `NaN` payload bit-exactness.
//! 3. Extreme/subnormal/large `f64` values and `u8` wire boundaries.
//! 4. Exhaustive `Pred::apply` boundary truth tables & algebraic laws.
//! 5. Exact parity against independent hand-written wire & query reference loops.
//!
//! Real defects found in `rulite-frames` are recorded honestly as
//! `#[ignore = "known gap: ..."]` tests without weakening assertions.

use rulite_frames::{
    arena_of, layout, Agg, Frame, Pred, Query, COL_AMOUNT, COL_CATEGORY, COL_CITY, COL_ID,
    COL_STATUS, KIND_APPROX_COUNT_DISTINCT, KIND_APPROX_QUANTILE, KIND_AVG, KIND_COUNT_DISTINCT,
    KIND_FILTER, KIND_FILTER_REDUCE, KIND_GROUP, KIND_GROUP_MULTI, KIND_MINMAX, KIND_MULTI_FILTER,
    KIND_POINT, KIND_RANGE, KIND_SUM, KIND_TEXT_EQ, KIND_TEXT_GROUP, KIND_TEXT_IN, KIND_TEXT_POINT,
};

const ALL_PREDS: [Pred; 5] = [Pred::Gt, Pred::Lt, Pred::Eq, Pred::Ge, Pred::Le];
const ALL_AGGS: [Agg; 5] = [Agg::Count, Agg::Sum, Agg::Min, Agg::Max, Agg::Avg];

const ALL_KINDS: [u8; 17] = [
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

fn next_up(x: f64) -> f64 {
    if x.is_nan() || x == f64::INFINITY {
        return x;
    }
    if x == 0.0 {
        return f64::from_bits(1);
    }
    let bits = x.to_bits();
    f64::from_bits(if x > 0.0 { bits + 1 } else { bits - 1 })
}

fn next_down(x: f64) -> f64 {
    if x.is_nan() || x == f64::NEG_INFINITY {
        return x;
    }
    if x == 0.0 {
        return f64::from_bits(0x8000_0000_0000_0001);
    }
    let bits = x.to_bits();
    f64::from_bits(if x > 0.0 { bits - 1 } else { bits + 1 })
}

fn ref_encode_frame(f: Frame) -> [u8; 16] {
    let mut out = [0u8; 16];
    out[0] = f.kind;
    out[1] = f.value_col;
    out[2] = f.filter_col;
    out[3] = f.pred;
    let t = f.threshold.to_bits();
    for i in 0..8 {
        out[4 + i] = ((t >> (8 * i)) & 0xff) as u8;
    }
    let a = f.aux.to_bits();
    for i in 0..4 {
        out[12 + i] = ((a >> (8 * i)) & 0xff) as u8;
    }
    out
}

fn ref_decode_frame(b: &[u8]) -> Option<Frame> {
    if b.len() != 16 {
        return None;
    }
    let mut t = 0u64;
    for i in 0..8 {
        t |= (b[4 + i] as u64) << (8 * i);
    }
    let mut a = 0u32;
    for i in 0..4 {
        a |= (b[12 + i] as u32) << (8 * i);
    }
    Some(Frame {
        kind: b[0],
        value_col: b[1],
        filter_col: b[2],
        pred: b[3],
        threshold: f64::from_bits(t),
        aux: f32::from_bits(a),
    })
}

fn frame_eq_bits(a: Frame, b: Frame) -> bool {
    a.kind == b.kind
        && a.value_col == b.value_col
        && a.filter_col == b.filter_col
        && a.pred == b.pred
        && a.threshold.to_bits() == b.threshold.to_bits()
        && a.aux.to_bits() == b.aux.to_bits()
}

fn wire_roundtrip_frames(q: &Query) -> Vec<Frame> {
    let encoded = q.encode();
    let mut decoded = Vec::with_capacity(encoded.len());
    for f in encoded {
        let bytes = f.to_bytes();
        assert_eq!(bytes, ref_encode_frame(f), "wire encoding parity");
        let back = Frame::from_bytes(&bytes).expect("16 bytes must decode");
        let ref_back = ref_decode_frame(&bytes).unwrap();
        assert!(frame_eq_bits(back, f), "bit-exact frame round-trip");
        assert!(frame_eq_bits(back, ref_back), "wire decoding parity");
        decoded.push(back);
    }
    decoded
}

fn all_single_frame_queries() -> Vec<Query> {
    vec![
        Query::SumAll { value_col: 2 },
        Query::FilterAgg {
            filter_col: 1,
            pred: Pred::Eq,
            thr: 3.0,
            count: true,
        },
        Query::GroupAgg {
            group: 4.0,
            count: false,
        },
        Query::PointLookup { target_id: 99.0 },
        Query::MinMaxAll {
            value_col: 0,
            max: true,
        },
        Query::AvgAll { value_col: 2 },
        Query::FilterReduce {
            filter_col: 2,
            pred: Pred::Ge,
            thr: 10.0,
            agg: Agg::Sum,
        },
        Query::CountDistinct { col: 1 },
        Query::TextEqAgg {
            text_col: COL_CITY,
            code: 2.0,
            agg: Agg::Count,
        },
        Query::TextGroupBy {
            text_col: COL_STATUS,
        },
        Query::TextPoint {
            text_col: COL_CITY,
            code: 5.0,
        },
        Query::ApproxCountDistinct { col: 2 },
        Query::ApproxQuantile { col: 2, q: 0.5 },
    ]
}

// ---------------------------------------------------------------------------
// 1. Empty frames, length checks, and malformed sequence rejection
// ---------------------------------------------------------------------------

#[test]
fn frame_from_bytes_rejects_every_length_except_16() {
    for len in 0..=32usize {
        let buf = vec![0xA5u8; len];
        let got = Frame::from_bytes(&buf);
        if len == 16 {
            assert!(got.is_some(), "len=16 must decode");
        } else {
            assert_eq!(got, None, "len={len} must return None");
        }
    }
}

#[test]
fn constants_are_unique_and_codes_roundtrip_exhaustively() {
    let mut kinds = ALL_KINDS.to_vec();
    kinds.sort_unstable();
    let expected: Vec<u8> = (1..=17).collect();
    assert_eq!(kinds, expected);

    let cols = [COL_ID, COL_CATEGORY, COL_AMOUNT, COL_CITY, COL_STATUS];
    assert_eq!(cols, [0, 1, 2, 3, 4]);

    for p in ALL_PREDS {
        assert_eq!(Pred::from_code(p.code()), Some(p));
    }
    for bad in 5u8..=255 {
        assert_eq!(Pred::from_code(bad), None, "invalid pred code {bad}");
    }

    for a in ALL_AGGS {
        assert_eq!(Agg::from_code(a.code()), Some(a));
    }
    assert_eq!(Agg::from_code(-0.0), Some(Agg::Count));
    for bad in [
        -1.0f32,
        0.5,
        1.5,
        5.0,
        100.0,
        f32::MIN_POSITIVE,
        f32::MIN,
        f32::MAX,
        f32::INFINITY,
        f32::NEG_INFINITY,
        f32::NAN,
    ] {
        assert_eq!(Agg::from_code(bad), None, "invalid agg code {bad:?}");
    }
}

#[test]
fn empty_text_in_roundtrips_and_negative_sentinels_reject() {
    for agg in ALL_AGGS {
        let q = Query::TextInAgg {
            text_col: COL_CITY,
            codes: vec![],
            agg,
        };
        let frames = wire_roundtrip_frames(&q);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].threshold, -1.0);
        assert_eq!(Query::decode(&frames), Some(q));
    }

    // Valid finite non-negative codes (including +0.0 and -0.0) preserve exact bits.
    let valid_frames = Query::TextInAgg {
        text_col: COL_STATUS,
        codes: vec![0.0, -0.0, 7.0],
        agg: Agg::Sum,
    }
    .encode();
    let decoded = Query::decode(&valid_frames).expect("decode valid non-negative codes");
    match decoded {
        Query::TextInAgg {
            text_col,
            codes,
            agg,
        } => {
            assert_eq!(text_col, COL_STATUS);
            assert_eq!(agg, Agg::Sum);
            let bits: Vec<u64> = codes.into_iter().map(f64::to_bits).collect();
            assert_eq!(
                bits,
                vec![0.0f64.to_bits(), (-0.0f64).to_bits(), 7.0f64.to_bits()]
            );
        }
        other => panic!("unexpected query {other:?}"),
    }

    // Per PR #354 strict KIND_TEXT_IN validation, mixed or non-canonical negatives,
    // non-finite thresholds, and multi-frame `-1.0` sentinels must be rejected.
    for bad_codes in [
        vec![-100.0, 0.0, 7.0],
        vec![-f64::from_bits(1), 7.0],
        vec![f64::NEG_INFINITY, 7.0],
        vec![-1.0, 7.0],
        vec![-1.0, -1.0],
        vec![-100.0],
    ] {
        let bad_frames = Query::TextInAgg {
            text_col: COL_STATUS,
            codes: bad_codes.clone(),
            agg: Agg::Sum,
        }
        .encode();
        assert_eq!(
            Query::decode(&bad_frames),
            None,
            "must reject invalid KIND_TEXT_IN codes {bad_codes:?}"
        );
    }
}

#[test]
fn single_frame_shapes_reject_extra_frames_and_invalid_kinds() {
    assert_eq!(Query::decode(&[]), None);

    for bad_kind in (0u8..=255).filter(|k| !ALL_KINDS.contains(k)) {
        let f = Frame {
            kind: bad_kind,
            value_col: 0,
            filter_col: 0,
            pred: 0,
            threshold: 0.0,
            aux: 0.0,
        };
        assert_eq!(Query::decode(&[f]), None, "unknown kind {bad_kind}");
    }

    for q in all_single_frame_queries() {
        let frames = wire_roundtrip_frames(&q);
        assert_eq!(frames.len(), 1);
        assert_eq!(Query::decode(&frames), Some(q));
        let doubled = [frames[0], frames[0]];
        assert_eq!(
            Query::decode(&doubled),
            None,
            "single-frame kind {} must reject len=2",
            frames[0].kind
        );
    }

    // Single-element variadic shapes round-trip cleanly.
    for q in [
        Query::MultiFilterAgg {
            preds: vec![(COL_ID, Pred::Ge, 1.0)],
            agg: Agg::Count,
        },
        Query::GroupMulti {
            group_cols: vec![COL_CATEGORY],
        },
        Query::TextInAgg {
            text_col: COL_CITY,
            codes: vec![42.0],
            agg: Agg::Max,
        },
    ] {
        let frames = wire_roundtrip_frames(&q);
        assert_eq!(frames.len(), 1);
        assert_eq!(Query::decode(&frames), Some(q));
    }
}

#[test]
fn range_and_variadic_shapes_reject_malformed_sequences() {
    let range = Query::RangeAgg {
        lo: 10.0,
        hi: 20.0,
        count: false,
    }
    .encode();
    assert_eq!(Query::decode(&range[..1]), None);
    assert_eq!(Query::decode(&[range[0], range[1], range[0]]), None);
    assert_eq!(Query::decode(&[range[1], range[0]]), None); // swapped Lt, Gt
    assert_eq!(Query::decode(&[range[0], range[0]]), None); // Gt, Gt
    assert_eq!(Query::decode(&[range[1], range[1]]), None); // Lt, Lt

    let mut wrong_kind = range.clone();
    wrong_kind[1].kind = KIND_FILTER;
    assert_eq!(Query::decode(&wrong_kind), None);

    let mut ge_le = range;
    ge_le[0].pred = Pred::Ge.code();
    ge_le[1].pred = Pred::Le.code();
    assert_eq!(Query::decode(&ge_le), None);

    // Invalid pred on FilterAgg, FilterReduce, MultiFilterAgg.
    for bad_pred in [5u8, 128, 255] {
        let mut f1 = Query::FilterAgg {
            filter_col: 0,
            pred: Pred::Eq,
            thr: 1.0,
            count: false,
        }
        .encode();
        f1[0].pred = bad_pred;
        assert_eq!(Query::decode(&f1), None);

        let mut f2 = Query::FilterReduce {
            filter_col: 0,
            pred: Pred::Eq,
            thr: 1.0,
            agg: Agg::Sum,
        }
        .encode();
        f2[0].pred = bad_pred;
        assert_eq!(Query::decode(&f2), None);

        let mut f3 = Query::MultiFilterAgg {
            preds: vec![(0, Pred::Eq, 1.0), (1, Pred::Gt, 2.0)],
            agg: Agg::Sum,
        }
        .encode();
        f3[1].pred = bad_pred;
        assert_eq!(Query::decode(&f3), None);
    }

    // Invalid agg on FilterReduce, MultiFilterAgg, TextEqAgg, TextInAgg.
    for bad_agg in [-1.0f32, 5.0, f32::NAN, f32::INFINITY] {
        let mut f1 = Query::FilterReduce {
            filter_col: 0,
            pred: Pred::Eq,
            thr: 1.0,
            agg: Agg::Count,
        }
        .encode();
        f1[0].aux = bad_agg;
        assert_eq!(Query::decode(&f1), None);

        let mut f2 = Query::MultiFilterAgg {
            preds: vec![(0, Pred::Eq, 1.0)],
            agg: Agg::Count,
        }
        .encode();
        f2[0].aux = bad_agg;
        assert_eq!(Query::decode(&f2), None);

        let mut f3 = Query::TextEqAgg {
            text_col: COL_CITY,
            code: 0.0,
            agg: Agg::Count,
        }
        .encode();
        f3[0].aux = bad_agg;
        assert_eq!(Query::decode(&f3), None);

        let mut f4 = Query::TextInAgg {
            text_col: COL_CITY,
            codes: vec![0.0],
            agg: Agg::Count,
        }
        .encode();
        f4[0].aux = bad_agg;
        assert_eq!(Query::decode(&f4), None);
    }

    // Mixed kinds in MultiFilterAgg / TextInAgg and late mismatch in 3-frame MultiFilterAgg.
    let mut mf = Query::MultiFilterAgg {
        preds: vec![(0, Pred::Gt, 1.0), (1, Pred::Lt, 2.0), (2, Pred::Eq, 3.0)],
        agg: Agg::Min,
    }
    .encode();
    mf[2].aux = Agg::Max.code();
    assert_eq!(Query::decode(&mf), None);
    mf[2].aux = Agg::Min.code();
    mf[2].kind = KIND_SUM;
    assert_eq!(Query::decode(&mf), None);

    let mut tin = Query::TextInAgg {
        text_col: COL_CITY,
        codes: vec![1.0, 2.0, 3.0],
        agg: Agg::Avg,
    }
    .encode();
    tin[2].kind = KIND_TEXT_EQ;
    assert_eq!(Query::decode(&tin), None);
}

#[test]
#[ignore = "known gap: Query::MultiFilterAgg { preds: vec![], .. }.encode() emits an empty Vec<Frame> which Query::decode rejects as None instead of round-tripping"]
fn known_gap_empty_multi_filter_does_not_roundtrip() {
    let q = Query::MultiFilterAgg {
        preds: vec![],
        agg: Agg::Count,
    };
    let frames = q.encode();
    assert_eq!(Query::decode(&frames), Some(q));
}

#[test]
#[ignore = "known gap: Query::GroupMulti { group_cols: vec![] }.encode() emits an empty Vec<Frame> which Query::decode rejects as None instead of round-tripping"]
fn known_gap_empty_group_multi_does_not_roundtrip() {
    let q = Query::GroupMulti { group_cols: vec![] };
    let frames = q.encode();
    assert_eq!(Query::decode(&frames), Some(q));
}

#[test]
#[ignore = "known gap: Query::decode for KIND_RANGE ignores disagreeing aux, value_col, and filter_col between the lo and hi frames, silently taking frame 0's aux"]
fn known_gap_range_decode_accepts_mismatched_pair_metadata() {
    let mut frames = Query::RangeAgg {
        lo: 1.0,
        hi: 10.0,
        count: false,
    }
    .encode();
    frames[1].aux = 1.0; // disagrees with frames[0].aux == 0.0
    assert_eq!(
        Query::decode(&frames),
        None,
        "disagreeing aux across RangeAgg pair must be rejected"
    );
}

#[test]
#[ignore = "known gap: Query::decode for KIND_TEXT_IN uses filter(|&c| c >= 0.0), silently dropping NaN thresholds as if they were the -1.0 empty-IN sentinel instead of returning None"]
fn known_gap_text_in_decode_silently_drops_nan() {
    let frames = Query::TextInAgg {
        text_col: COL_CITY,
        codes: vec![f64::NAN],
        agg: Agg::Count,
    }
    .encode();
    assert_eq!(
        Query::decode(&frames),
        None,
        "NaN dictionary code must be rejected as malformed, not dropped to empty IN"
    );
}

#[test]
#[ignore = "known gap: Query::decode maps aux != 0.0 to bool, so malformed aux=f32::NAN (or 2.0/-1.0) silently decodes as count=true / max=true instead of returning None"]
fn known_gap_bool_aux_accepts_nan_and_non_boolean_values() {
    for bad_aux in [f32::NAN, 2.0f32, -1.0f32] {
        let mut f = Query::FilterAgg {
            filter_col: COL_AMOUNT,
            pred: Pred::Gt,
            thr: 0.0,
            count: false,
        }
        .encode();
        f[0].aux = bad_aux;
        assert_eq!(
            Query::decode(&f),
            None,
            "FilterAgg with malformed aux={bad_aux:?} must return None"
        );
    }
}

// ---------------------------------------------------------------------------
// 2 & 3. NaN, ±0.0, ±Inf, payloads, and extreme/large f64 values
// ---------------------------------------------------------------------------

#[test]
fn frame_wire_codec_preserves_all_f64_and_f32_bit_patterns() {
    let f64_vals: [f64; 14] = [
        0.0,
        -0.0,
        f64::from_bits(1),                     // min positive subnormal
        f64::from_bits(0x000F_FFFF_FFFF_FFFF), // max subnormal
        f64::MIN_POSITIVE,
        f64::EPSILON,
        ((1u64 << 53) as f64),
        ((1u64 << 53) as f64) + 2.0,
        1e308,
        f64::MAX,
        f64::MIN,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::from_bits(0x7FF8_1234_5678_9ABC), // custom quiet NaN payload
    ];
    let f64_snan = f64::from_bits(0x7FF0_0000_0000_0001); // signaling NaN payload
    let f64_neg_nan = f64::from_bits(0xFFF8_0000_0000_0042);

    let f32_vals: [f32; 10] = [
        0.0,
        -0.0,
        f32::from_bits(1),
        f32::MIN_POSITIVE,
        f32::MIN,
        f32::MAX,
        f32::INFINITY,
        f32::NEG_INFINITY,
        f32::from_bits(0x7FC1_2345), // custom quiet NaN payload
        f32::from_bits(0x7F80_0001), // signaling NaN payload
    ];

    for (i, &t) in f64_vals.iter().chain([&f64_snan, &f64_neg_nan]).enumerate() {
        let a = f32_vals[i % f32_vals.len()];
        let f = Frame {
            kind: KIND_FILTER,
            value_col: 255,
            filter_col: 127,
            pred: (i % 5) as u8,
            threshold: t,
            aux: a,
        };
        let bytes = f.to_bytes();
        assert_eq!(bytes, ref_encode_frame(f));
        let back = Frame::from_bytes(&bytes).unwrap();
        assert!(frame_eq_bits(back, f), "lost bits at i={i}");
        assert!(frame_eq_bits(back, ref_decode_frame(&bytes).unwrap()));

        // Threshold survives Query::encode -> wire -> Query::decode bit-for-bit.
        let q = Query::PointLookup { target_id: t };
        let q_frames = wire_roundtrip_frames(&q);
        match Query::decode(&q_frames).unwrap() {
            Query::PointLookup { target_id } => {
                assert_eq!(
                    target_id.to_bits(),
                    t.to_bits(),
                    "Query threshold bits lost"
                );
            }
            other => panic!("unexpected {other:?}"),
        }
    }
}

#[test]
fn approx_quantile_boundary_conditions() {
    let valid_q = [
        0.0f64,
        -0.0,
        f64::from_bits(1),
        f64::MIN_POSITIVE,
        0.5,
        f64::from_bits(1.0f64.to_bits() - 1),
        1.0,
    ];
    for q in valid_q {
        let query = Query::ApproxQuantile { col: 2, q };
        let frames = wire_roundtrip_frames(&query);
        match Query::decode(&frames) {
            Some(Query::ApproxQuantile { col: 2, q: back }) => {
                assert_eq!(back.to_bits(), q.to_bits(), "q={q:?} sign/bits preserved");
            }
            other => panic!("expected valid ApproxQuantile for q={q:?}, got {other:?}"),
        }
    }

    let invalid_q = [
        -f64::from_bits(1),
        -f64::MIN_POSITIVE,
        -f64::EPSILON,
        -1.0,
        f64::from_bits(1.0f64.to_bits() + 1),
        1.0 + f64::EPSILON,
        1.5,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NAN,
        f64::from_bits(0x7FF8_0000_0000_0001),
    ];
    for q in invalid_q {
        let frames = Query::ApproxQuantile { col: 2, q }.encode();
        assert_eq!(
            Query::decode(&frames),
            None,
            "out-of-range/non-finite q={q:?} must return None"
        );
    }
}

#[test]
fn range_agg_edge_bounds_inverted_and_infinite_roundtrip() {
    let pairs = [
        (10.0, 5.0), // inverted / empty range
        (0.0, -0.0), // signed zero bounds
        (f64::NEG_INFINITY, f64::INFINITY),
        (f64::MIN, f64::MAX),
        (f64::from_bits(1), f64::MIN_POSITIVE),
    ];
    for (lo, hi) in pairs {
        for count in [false, true] {
            let q = Query::RangeAgg { lo, hi, count };
            let frames = wire_roundtrip_frames(&q);
            match Query::decode(&frames) {
                Some(Query::RangeAgg {
                    lo: b_lo,
                    hi: b_hi,
                    count: b_cnt,
                }) => {
                    assert_eq!(b_lo.to_bits(), lo.to_bits());
                    assert_eq!(b_hi.to_bits(), hi.to_bits());
                    assert_eq!(b_cnt, count);
                }
                other => panic!("unexpected {other:?}"),
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 4. Predicate boundary conditions
// ---------------------------------------------------------------------------

#[test]
fn pred_apply_ieee_boundaries_and_non_finite_laws() {
    let thresholds = [
        -1e100,
        -((1u64 << 53) as f64),
        -1.0,
        -f64::MIN_POSITIVE,
        -0.0,
        0.0,
        f64::MIN_POSITIVE,
        1.0,
        (1u64 << 53) as f64,
        1e100,
    ];
    for thr in thresholds {
        let lo = next_down(thr);
        let hi = next_up(thr);
        assert!(lo < thr && thr < hi, "ULP bracket for {thr}");

        // Below threshold.
        assert!(!Pred::Gt.apply(lo, thr));
        assert!(Pred::Lt.apply(lo, thr));
        assert!(!Pred::Eq.apply(lo, thr));
        assert!(!Pred::Ge.apply(lo, thr));
        assert!(Pred::Le.apply(lo, thr));

        // Equal to threshold (including -0.0 == +0.0).
        assert!(!Pred::Gt.apply(thr, thr));
        assert!(!Pred::Lt.apply(thr, thr));
        assert!(Pred::Eq.apply(thr, thr));
        assert!(Pred::Ge.apply(thr, thr));
        assert!(Pred::Le.apply(thr, thr));

        // Above threshold.
        assert!(Pred::Gt.apply(hi, thr));
        assert!(!Pred::Lt.apply(hi, thr));
        assert!(!Pred::Eq.apply(hi, thr));
        assert!(Pred::Ge.apply(hi, thr));
        assert!(!Pred::Le.apply(hi, thr));

        // Finite algebraic laws across bracket.
        for v in [lo, thr, hi] {
            assert_eq!(Pred::Gt.apply(v, thr), !Pred::Le.apply(v, thr));
            assert_eq!(Pred::Lt.apply(v, thr), !Pred::Ge.apply(v, thr));
            assert_eq!(
                Pred::Eq.apply(v, thr),
                Pred::Ge.apply(v, thr) && Pred::Le.apply(v, thr)
            );
            let count_true = [Pred::Gt, Pred::Lt, Pred::Eq]
                .into_iter()
                .filter(|p| p.apply(v, thr))
                .count();
            assert_eq!(count_true, 1, "trichotomy for v={v}, thr={thr}");
        }
    }

    // Signed zero cross-comparison.
    for (a, b) in [(-0.0, 0.0), (0.0, -0.0)] {
        assert!(Pred::Eq.apply(a, b));
        assert!(Pred::Ge.apply(a, b));
        assert!(Pred::Le.apply(a, b));
        assert!(!Pred::Gt.apply(a, b));
        assert!(!Pred::Lt.apply(a, b));
    }

    // Infinity comparisons.
    assert!(Pred::Eq.apply(f64::INFINITY, f64::INFINITY));
    assert!(Pred::Eq.apply(f64::NEG_INFINITY, f64::NEG_INFINITY));
    assert!(Pred::Gt.apply(f64::INFINITY, f64::MAX));
    assert!(Pred::Lt.apply(f64::NEG_INFINITY, f64::MIN));
    assert!(Pred::Lt.apply(f64::NEG_INFINITY, f64::INFINITY));

    // NaN breaks trichotomy and negation laws: all 5 predicates return false.
    let nan_pairs = [
        (f64::NAN, 0.0),
        (0.0, f64::NAN),
        (f64::NAN, f64::NAN),
        (f64::NAN, f64::INFINITY),
        (f64::NEG_INFINITY, f64::NAN),
    ];
    for (v, thr) in nan_pairs {
        for p in ALL_PREDS {
            assert!(
                !p.apply(v, thr),
                "{p:?}.apply({v:?}, {thr:?}) must be false"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// 5. Exact parity against hand-written reference loops
// ---------------------------------------------------------------------------

#[test]
fn decoded_frames_match_reference_filter_reduce_and_layout_oracles() {
    // Columns: [id, category, amount, city_code, status_code]
    let id = vec![0.0, 1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0];
    let cat = vec![0.0, 1.0, -0.0, 1.0, 2.0, f64::NAN, 0.0, 2.0];
    let amt = vec![10.0, -0.0, 25.5, f64::MIN_POSITIVE, 1e12, -5.0, 0.0, 42.25];
    let city = vec![0.0, 1.0, 2.0, 1.0, 0.0, 3.0, 2.0, 1.0];
    let cols = [&id, &cat, &amt, &city];
    let n = id.len();

    let eval_pred_ref = |p: Pred, v: f64, thr: f64| match p {
        Pred::Gt => v > thr,
        Pred::Lt => v < thr,
        Pred::Eq => v == thr,
        Pred::Ge => v >= thr,
        Pred::Le => v <= thr,
    };

    // Sweep FilterAgg over every Pred and diverse thresholds via raw wire bytes.
    for pred in ALL_PREDS {
        for thr in [0.0, -0.0, 1.0, 2.0, 25.5, f64::NAN] {
            for count in [false, true] {
                let q = Query::FilterAgg {
                    filter_col: COL_CATEGORY,
                    pred,
                    thr,
                    count,
                };
                let wire = wire_roundtrip_frames(&q);
                let dec = Query::decode(&wire).expect("decode FilterAgg");
                let lay = layout(&dec);
                assert_eq!(lay, vec![COL_CATEGORY, COL_AMOUNT]);
                assert_eq!(arena_of(&dec, COL_CATEGORY), 0);
                assert_eq!(arena_of(&dec, COL_AMOUNT), 1);

                // Frame-driven eval vs independent hand-written loop.
                let (mut frame_sum, mut frame_cnt) = (0.0f64, 0u64);
                let (mut ref_sum, mut ref_cnt) = (0.0f64, 0u64);
                match dec {
                    Query::FilterAgg {
                        filter_col,
                        pred: dp,
                        thr: dthr,
                        count: dc,
                    } => {
                        assert_eq!(dc, count);
                        for i in 0..n {
                            if dp.apply(cols[filter_col][i], dthr) {
                                frame_sum += cols[COL_AMOUNT][i];
                                frame_cnt += 1;
                            }
                        }
                    }
                    other => panic!("unexpected {other:?}"),
                }
                for i in 0..n {
                    if eval_pred_ref(pred, cat[i], thr) {
                        ref_sum += amt[i];
                        ref_cnt += 1;
                    }
                }
                assert_eq!(frame_cnt, ref_cnt);
                assert_eq!(frame_sum.to_bits(), ref_sum.to_bits());
            }
        }
    }

    // MultiFilterAgg wire round-trip + layout dedup + parity vs reference loop.
    let mf = Query::MultiFilterAgg {
        preds: vec![
            (COL_CATEGORY, Pred::Ge, 0.0),
            (COL_ID, Pred::Lt, 7.0),
            (COL_CATEGORY, Pred::Le, 2.0), // duplicate col: must not duplicate in layout
            (COL_CITY, Pred::Ge, 1.0),
        ],
        agg: Agg::Sum,
    };
    let mf_wire = wire_roundtrip_frames(&mf);
    let mf_dec = Query::decode(&mf_wire).expect("decode MultiFilterAgg");
    assert_eq!(
        layout(&mf_dec),
        vec![COL_CATEGORY, COL_ID, COL_CITY, COL_AMOUNT]
    );
    let mut frame_total = 0.0f64;
    if let Query::MultiFilterAgg { preds, agg } = &mf_dec {
        assert_eq!(*agg, Agg::Sum);
        for i in 0..n {
            if preds.iter().all(|&(c, p, t)| p.apply(cols[c][i], t)) {
                frame_total += amt[i];
            }
        }
    }
    let mut ref_total = 0.0f64;
    for i in 0..n {
        if cat[i] >= 0.0 && id[i] < 7.0 && cat[i] <= 2.0 && city[i] >= 1.0 {
            ref_total += amt[i];
        }
    }
    assert_eq!(frame_total.to_bits(), ref_total.to_bits());

    // Layout reference checks for empty / duplicate / amount-present edge cases.
    assert_eq!(
        layout(&Query::MultiFilterAgg {
            preds: vec![],
            agg: Agg::Count
        }),
        vec![COL_AMOUNT]
    );
    assert_eq!(
        layout(&Query::GroupMulti { group_cols: vec![] }),
        vec![COL_AMOUNT]
    );
    assert_eq!(
        layout(&Query::GroupMulti {
            group_cols: vec![COL_AMOUNT, COL_CATEGORY]
        }),
        vec![COL_AMOUNT, COL_CATEGORY]
    );
    assert_eq!(
        layout(&Query::TextEqAgg {
            text_col: COL_AMOUNT,
            code: 0.0,
            agg: Agg::Count
        }),
        vec![COL_AMOUNT]
    );
    assert_eq!(
        layout(&Query::TextInAgg {
            text_col: COL_AMOUNT,
            codes: vec![1.0],
            agg: Agg::Sum
        }),
        vec![COL_AMOUNT]
    );
    assert_eq!(
        layout(&Query::TextPoint {
            text_col: COL_AMOUNT,
            code: 2.0
        }),
        vec![COL_AMOUNT]
    );
}

#[test]
#[should_panic(expected = "col in layout")]
fn arena_of_panics_when_column_absent_from_layout() {
    let q = Query::SumAll {
        value_col: COL_AMOUNT,
    };
    let _ = arena_of(&q, COL_ID);
}
