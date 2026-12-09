//! rulite-frames — query shapes and the 16-byte query-frame codec.
//!
//! A query is NOT SQL text. It is a typed [`Query`] value that can be
//! serialised into one or two 16-byte frames (the wire format an agent
//! would send) and decoded back losslessly:
//!
//! ```text
//! byte  0      kind (KIND_*)
//! byte  1      value column index
//! byte  2      filter/key/group column index
//! byte  3      predicate code (Pred::code)
//! bytes 4..12  threshold / bound / group key / target id, f64 LE
//! bytes 12..16 aux f32 LE — for aggregate shapes: 1.0 = COUNT, 0.0 = SUM
//! ```
//!
//! Range queries are a PAIR of frames: a `Gt` frame carrying `lo` and a
//! `Lt` frame carrying `hi` (the rul-adapter builder applies the
//! integer-key `lo - 1` adjustment internally, so the wire format stores
//! the true bounds and decode is exact).
//!
//! This frame format is OUR glue — it is decoded into the typed [`Query`]
//! below, which the rul-adapter then translates into a genuine rul `.rl`
//! program. We never claim the frame is rul's own format.
//!
//! This crate depends on nothing.

/// Frame kind codes (byte 0).
pub const KIND_SUM: u8 = 1;
pub const KIND_FILTER: u8 = 2;
pub const KIND_RANGE: u8 = 3;
pub const KIND_GROUP: u8 = 4;
pub const KIND_POINT: u8 = 5;

/// Dataset column indices used by the frame conventions. The benchmark
/// dataset has exactly three columns; filter/group shapes always take
/// their value from the amount column (see [`layout`]).
pub const COL_ID: usize = 0;
pub const COL_CATEGORY: usize = 1;
pub const COL_AMOUNT: usize = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pred {
    Gt,
    Lt,
    Eq,
}

impl Pred {
    pub fn code(self) -> u8 {
        match self {
            Pred::Gt => 0,
            Pred::Lt => 1,
            Pred::Eq => 2,
        }
    }

    pub fn from_code(code: u8) -> Option<Pred> {
        match code {
            0 => Some(Pred::Gt),
            1 => Some(Pred::Lt),
            2 => Some(Pred::Eq),
            _ => None,
        }
    }
}

/// The typed query shapes the engine can execute. One rul columnar
/// program has exactly ONE scalar output, so COUNT+SUM in one SQL
/// statement becomes TWO rul programs — the `count` flags here select
/// which of the pair a frame asks for.
#[derive(Clone, Debug, PartialEq)]
pub enum Query {
    SumAll { value_col: usize },
    FilterAgg { filter_col: usize, pred: Pred, thr: f64, count: bool },
    RangeAgg { lo: f64, hi: f64, count: bool },
    GroupAgg { group: f64, count: bool },
    PointLookup { target_id: f64 },
}

/// One 16-byte query frame. See the crate docs for the byte layout.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Frame {
    pub kind: u8,
    pub value_col: u8,
    pub filter_col: u8,
    pub pred: u8,
    pub threshold: f64,
    pub aux: f32,
}

impl Frame {
    pub fn to_bytes(&self) -> [u8; 16] {
        let mut b = [0u8; 16];
        b[0] = self.kind;
        b[1] = self.value_col;
        b[2] = self.filter_col;
        b[3] = self.pred;
        b[4..12].copy_from_slice(&self.threshold.to_le_bytes());
        b[12..16].copy_from_slice(&self.aux.to_le_bytes());
        b
    }

    pub fn from_bytes(b: &[u8]) -> Option<Frame> {
        if b.len() != 16 {
            return None;
        }
        Some(Frame {
            kind: b[0],
            value_col: b[1],
            filter_col: b[2],
            pred: b[3],
            threshold: f64::from_le_bytes(b[4..12].try_into().ok()?),
            aux: f32::from_le_bytes(b[12..16].try_into().ok()?),
        })
    }
}

fn count_aux(count: bool) -> f32 {
    if count { 1.0 } else { 0.0 }
}

impl Query {
    /// Serialise into frames: one frame for most shapes, a (lo, hi)
    /// pair for `RangeAgg`.
    pub fn encode(&self) -> Vec<Frame> {
        match *self {
            Query::SumAll { value_col } => vec![Frame {
                kind: KIND_SUM,
                value_col: value_col as u8,
                filter_col: 0,
                pred: Pred::Eq.code(),
                threshold: 0.0,
                aux: 0.0,
            }],
            Query::FilterAgg { filter_col, pred, thr, count } => vec![Frame {
                kind: KIND_FILTER,
                value_col: COL_AMOUNT as u8,
                filter_col: filter_col as u8,
                pred: pred.code(),
                threshold: thr,
                aux: count_aux(count),
            }],
            Query::RangeAgg { lo, hi, count } => vec![
                Frame {
                    kind: KIND_RANGE,
                    value_col: COL_AMOUNT as u8,
                    filter_col: COL_ID as u8,
                    pred: Pred::Gt.code(),
                    threshold: lo,
                    aux: count_aux(count),
                },
                Frame {
                    kind: KIND_RANGE,
                    value_col: COL_AMOUNT as u8,
                    filter_col: COL_ID as u8,
                    pred: Pred::Lt.code(),
                    threshold: hi,
                    aux: count_aux(count),
                },
            ],
            Query::GroupAgg { group, count } => vec![Frame {
                kind: KIND_GROUP,
                value_col: COL_AMOUNT as u8,
                filter_col: COL_CATEGORY as u8,
                pred: Pred::Eq.code(),
                threshold: group,
                aux: count_aux(count),
            }],
            Query::PointLookup { target_id } => vec![Frame {
                kind: KIND_POINT,
                value_col: COL_AMOUNT as u8,
                filter_col: COL_ID as u8,
                pred: Pred::Eq.code(),
                threshold: target_id,
                aux: 0.0,
            }],
        }
    }

    /// Inverse of [`Query::encode`]. Returns `None` for malformed or
    /// unknown frame sequences — never a silently wrong query.
    pub fn decode(frames: &[Frame]) -> Option<Query> {
        let f = frames.first()?;
        let count = f.aux != 0.0;
        match f.kind {
            KIND_SUM if frames.len() == 1 => Some(Query::SumAll { value_col: f.value_col as usize }),
            KIND_FILTER if frames.len() == 1 => Some(Query::FilterAgg {
                filter_col: f.filter_col as usize,
                pred: Pred::from_code(f.pred)?,
                thr: f.threshold,
                count,
            }),
            KIND_RANGE if frames.len() == 2 => {
                let (lo_f, hi_f) = (frames[0], frames[1]);
                if lo_f.pred != Pred::Gt.code() || hi_f.pred != Pred::Lt.code() || hi_f.kind != KIND_RANGE {
                    return None;
                }
                Some(Query::RangeAgg { lo: lo_f.threshold, hi: hi_f.threshold, count })
            }
            KIND_GROUP if frames.len() == 1 => {
                Some(Query::GroupAgg { group: f.threshold, count })
            }
            KIND_POINT if frames.len() == 1 => Some(Query::PointLookup { target_id: f.threshold }),
            _ => None,
        }
    }
}

/// Arena layout per query: dataset column indices (0=id, 1=category,
/// 2=amount) in arena order. IMPORTANT, learned from rul's engine source
/// (`execute_l1_tile_plan`): the zone map passed to
/// `execute_tier2_with_zonemap` is applied ONLY when the filtered column
/// is arena 0 (`fast.arena_id == 0`). FilterAgg therefore puts its filter
/// column first, and when filter == value (Q2) the program is genuinely
/// single-arena, matching rul's fast predicated kernel shape.
pub fn layout(q: &Query) -> Vec<usize> {
    match *q {
        Query::SumAll { value_col } => vec![value_col],
        Query::FilterAgg { filter_col, .. } => {
            if filter_col == COL_AMOUNT { vec![COL_AMOUNT] } else { vec![filter_col, COL_AMOUNT] }
        }
        Query::RangeAgg { .. } | Query::PointLookup { .. } => vec![COL_ID, COL_AMOUNT],
        Query::GroupAgg { .. } => vec![COL_CATEGORY, COL_AMOUNT],
    }
}

/// Arena position of a dataset column within the query's layout.
pub fn arena_of(q: &Query, dataset_col: usize) -> u32 {
    layout(q).iter().position(|&c| c == dataset_col).expect("col in layout") as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roundtrip(q: Query) {
        let frames = q.encode();
        // through the byte codec as well — the wire format must survive it
        let wire: Vec<Frame> = frames
            .iter()
            .map(|f| Frame::from_bytes(&f.to_bytes()).expect("frame bytes"))
            .collect();
        assert_eq!(Query::decode(&wire), Some(q));
    }

    #[test]
    fn roundtrip_all_shapes() {
        roundtrip(Query::SumAll { value_col: 2 });
        roundtrip(Query::FilterAgg { filter_col: 2, pred: Pred::Gt, thr: 9900.0, count: false });
        roundtrip(Query::FilterAgg { filter_col: 1, pred: Pred::Eq, thr: 7.0, count: true });
        roundtrip(Query::FilterAgg { filter_col: 0, pred: Pred::Lt, thr: 5.5, count: true });
        roundtrip(Query::RangeAgg { lo: 500_000.0, hi: 501_000.0, count: false });
        roundtrip(Query::RangeAgg { lo: 0.0, hi: 16_777_217.0, count: true });
        roundtrip(Query::GroupAgg { group: 13.0, count: true });
        roundtrip(Query::PointLookup { target_id: 731_947.0 });
    }

    #[test]
    fn byte_layout_is_as_documented() {
        let q = Query::FilterAgg { filter_col: 2, pred: Pred::Gt, thr: 9900.0, count: false };
        let b = q.encode()[0].to_bytes();
        assert_eq!(b[0], KIND_FILTER);
        assert_eq!(b[1], COL_AMOUNT as u8);
        assert_eq!(b[2], 2);
        assert_eq!(b[3], Pred::Gt.code());
        assert_eq!(f64::from_le_bytes(b[4..12].try_into().unwrap()), 9900.0);
        assert_eq!(f32::from_le_bytes(b[12..16].try_into().unwrap()), 0.0);
        // range encodes as exactly two frames
        assert_eq!(Query::RangeAgg { lo: 1.0, hi: 2.0, count: false }.encode().len(), 2);
    }

    #[test]
    fn decode_rejects_garbage() {
        assert_eq!(Query::decode(&[]), None);
        let bad = Frame { kind: 99, value_col: 0, filter_col: 0, pred: 0, threshold: 0.0, aux: 0.0 };
        assert_eq!(Query::decode(&[bad]), None);
        // range with only one frame is malformed
        let one = Query::RangeAgg { lo: 1.0, hi: 2.0, count: false }.encode()[..1].to_vec();
        assert_eq!(Query::decode(&one), None);
        assert_eq!(Frame::from_bytes(&[0u8; 15]), None);
    }

    #[test]
    fn layout_invariants() {
        // filter == value collapses to a single arena (zone-map fast path)
        assert_eq!(layout(&Query::FilterAgg { filter_col: 2, pred: Pred::Gt, thr: 0.0, count: false }), vec![2]);
        assert_eq!(layout(&Query::FilterAgg { filter_col: 1, pred: Pred::Eq, thr: 0.0, count: false }), vec![1, 2]);
        assert_eq!(layout(&Query::GroupAgg { group: 0.0, count: false }), vec![1, 2]);
        assert_eq!(layout(&Query::RangeAgg { lo: 0.0, hi: 1.0, count: false }), vec![0, 2]);
        let q = Query::GroupAgg { group: 0.0, count: false };
        assert_eq!(arena_of(&q, COL_CATEGORY), 0);
        assert_eq!(arena_of(&q, COL_AMOUNT), 1);
    }
}
