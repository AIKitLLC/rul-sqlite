//! Regression tests added from `scripts/alien_pit_rs.py` mutation testing
//! on `crates/frames/src/lib.rs` (`--kinds all --max 100 --seed 477`).
//!
//! These tests assert bit-exact canonical wire defaults on unused frame fields
//! (`filter_col`, `threshold`, `aux`, `pred`, `value_col`), killing all 8
//! non-equivalent surviving mutants discovered in the BEFORE baseline:
//!   - #49  encode_impl L390 (`SumAll`):          `filter_col: 0` -> `1`
//!   - #50  encode_impl L392 (`SumAll`):          `threshold: 0.0` -> `1.0`
//!   - #51  encode_impl L393 (`SumAll`):          `aux: 0.0` -> `1.0`
//!   - #54  encode_impl L447 (`MinMaxAll`):       `threshold: 0.0` -> `1.0`
//!   - #70  encode_impl L505 (`CountDistinct`):   `aux: 0.0` -> `1.0`
//!   - #88  encode_impl L595 (`TextPoint`):       `aux: 0.0` -> `1.0`
//!   - #91  encode_impl L603 (`ApproxCountDistinct`): `aux: 0.0` -> `1.0`
//!   - #92  encode_impl L608 (`ApproxQuantile`):  `filter_col: 0` -> `1`
//!
//! (The other 2 BEFORE survivors — #316 capacity hint `saturating_add(1)` vs
//! `saturating_add(2)` and #338 `COL_AMOUNT >> 6` vs `COL_AMOUNT >> 7` for
//! `COL_AMOUNT == 2` — are semantically equivalent.)

use rulite_frames::{
    Frame, Pred, Query, COL_AMOUNT, COL_CITY, COL_ID, COL_STATUS, KIND_APPROX_COUNT_DISTINCT,
    KIND_APPROX_QUANTILE, KIND_AVG, KIND_COUNT_DISTINCT, KIND_MINMAX, KIND_POINT, KIND_SUM,
    KIND_TEXT_GROUP, KIND_TEXT_POINT,
};

const POS_ZERO_F64_BITS: u64 = 0.0f64.to_bits();
const POS_ZERO_F32_BITS: u32 = 0.0f32.to_bits();

fn assert_wire_roundtrip_canonical(f: Frame, expected_kind: u8) {
    let raw = f.to_bytes();
    let decoded = Frame::from_bytes(&raw).expect("16-byte frame must decode");
    assert_eq!(decoded.kind, expected_kind);
    assert_eq!(decoded.value_col, f.value_col);
    assert_eq!(decoded.filter_col, f.filter_col);
    assert_eq!(decoded.pred, f.pred);
    assert_eq!(decoded.threshold.to_bits(), f.threshold.to_bits());
    assert_eq!(decoded.aux.to_bits(), f.aux.to_bits());
}

#[test]
fn sum_all_encodes_canonical_zeroed_unused_wire_fields() {
    let frames = Query::SumAll {
        value_col: COL_AMOUNT,
    }
    .encode();
    assert_eq!(frames.len(), 1);
    let f = frames[0];
    assert_wire_roundtrip_canonical(f, KIND_SUM);
    assert_eq!(f.value_col, COL_AMOUNT as u8);
    assert_eq!(f.filter_col, 0);
    assert_eq!(f.pred, Pred::Eq.code());
    assert_eq!(f.threshold.to_bits(), POS_ZERO_F64_BITS);
    assert_eq!(f.aux.to_bits(), POS_ZERO_F32_BITS);
}

#[test]
fn minmax_all_and_avg_all_encode_canonical_zeroed_unused_wire_fields() {
    for max in [false, true] {
        let frames = Query::MinMaxAll {
            value_col: COL_ID,
            max,
        }
        .encode();
        assert_eq!(frames.len(), 1);
        let f = frames[0];
        assert_wire_roundtrip_canonical(f, KIND_MINMAX);
        assert_eq!(f.value_col, COL_ID as u8);
        assert_eq!(f.filter_col, 0);
        assert_eq!(f.pred, Pred::Eq.code());
        assert_eq!(f.threshold.to_bits(), POS_ZERO_F64_BITS);
        let expected_aux = if max { 1.0f32 } else { 0.0f32 }.to_bits();
        assert_eq!(f.aux.to_bits(), expected_aux);
    }

    let avg = Query::AvgAll {
        value_col: COL_AMOUNT,
    }
    .encode();
    assert_eq!(avg.len(), 1);
    assert_wire_roundtrip_canonical(avg[0], KIND_AVG);
    assert_eq!(avg[0].filter_col, 0);
    assert_eq!(avg[0].pred, Pred::Eq.code());
    assert_eq!(avg[0].threshold.to_bits(), POS_ZERO_F64_BITS);
    assert_eq!(avg[0].aux.to_bits(), POS_ZERO_F32_BITS);
}

#[test]
fn count_distinct_and_point_lookup_encode_canonical_zeroed_unused_fields() {
    let cd = Query::CountDistinct { col: COL_CITY }.encode();
    assert_eq!(cd.len(), 1);
    let f = cd[0];
    assert_wire_roundtrip_canonical(f, KIND_COUNT_DISTINCT);
    assert_eq!(f.value_col, COL_CITY as u8);
    assert_eq!(f.filter_col, 0);
    assert_eq!(f.pred, Pred::Eq.code());
    assert_eq!(f.threshold.to_bits(), POS_ZERO_F64_BITS);
    assert_eq!(f.aux.to_bits(), POS_ZERO_F32_BITS);

    let pt = Query::PointLookup { target_id: 99.0 }.encode();
    assert_eq!(pt.len(), 1);
    assert_wire_roundtrip_canonical(pt[0], KIND_POINT);
    assert_eq!(pt[0].value_col, COL_AMOUNT as u8);
    assert_eq!(pt[0].filter_col, COL_ID as u8);
    assert_eq!(pt[0].pred, Pred::Eq.code());
    assert_eq!(pt[0].threshold.to_bits(), 99.0f64.to_bits());
    assert_eq!(pt[0].aux.to_bits(), POS_ZERO_F32_BITS);
}

#[test]
fn text_point_and_text_group_encode_canonical_zeroed_aux_field() {
    let tp = Query::TextPoint {
        text_col: COL_STATUS,
        code: 17.0,
    }
    .encode();
    assert_eq!(tp.len(), 1);
    let f = tp[0];
    assert_wire_roundtrip_canonical(f, KIND_TEXT_POINT);
    assert_eq!(f.value_col, COL_AMOUNT as u8);
    assert_eq!(f.filter_col, COL_STATUS as u8);
    assert_eq!(f.pred, Pred::Eq.code());
    assert_eq!(f.threshold.to_bits(), 17.0f64.to_bits());
    assert_eq!(f.aux.to_bits(), POS_ZERO_F32_BITS);

    let tg = Query::TextGroupBy { text_col: COL_CITY }.encode();
    assert_eq!(tg.len(), 1);
    assert_wire_roundtrip_canonical(tg[0], KIND_TEXT_GROUP);
    assert_eq!(tg[0].threshold.to_bits(), POS_ZERO_F64_BITS);
    assert_eq!(tg[0].aux.to_bits(), POS_ZERO_F32_BITS);
}

#[test]
fn approx_shapes_encode_canonical_zeroed_unused_wire_fields() {
    let acd = Query::ApproxCountDistinct { col: COL_AMOUNT }.encode();
    assert_eq!(acd.len(), 1);
    let f = acd[0];
    assert_wire_roundtrip_canonical(f, KIND_APPROX_COUNT_DISTINCT);
    assert_eq!(f.value_col, COL_AMOUNT as u8);
    assert_eq!(f.filter_col, 0);
    assert_eq!(f.pred, Pred::Eq.code());
    assert_eq!(f.threshold.to_bits(), POS_ZERO_F64_BITS);
    assert_eq!(f.aux.to_bits(), POS_ZERO_F32_BITS);

    let aq = Query::ApproxQuantile {
        col: COL_AMOUNT,
        q: 0.95,
    }
    .encode();
    assert_eq!(aq.len(), 1);
    let g = aq[0];
    assert_wire_roundtrip_canonical(g, KIND_APPROX_QUANTILE);
    assert_eq!(g.value_col, COL_AMOUNT as u8);
    assert_eq!(g.filter_col, 0);
    assert_eq!(g.pred, Pred::Eq.code());
    assert_eq!(g.threshold.to_bits(), 0.95f64.to_bits());
    assert_eq!(g.aux.to_bits(), POS_ZERO_F32_BITS);
}
