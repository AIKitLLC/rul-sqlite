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
//! bytes 12..16 aux f32 LE — legacy boolean shapes (`FilterAgg`, `RangeAgg`,
//!              `GroupAgg`, `MinMaxAll`): 1.0 = COUNT/MAX, 0.0 = SUM/MIN
//!              (bit-exact); `Agg`-bearing shapes (`FilterReduce`,
//!              `MultiFilterAgg`, `TextEqAgg`, `TextInAgg`): `Agg::code()`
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
/// Phase 1: MIN/MAX over a whole column (aux: 1.0 = MAX, 0.0 = MIN).
pub const KIND_MINMAX: u8 = 6;
/// Phase 1: AVG over a whole column (composed SUM+COUNT frame).
pub const KIND_AVG: u8 = 7;
/// Phase 1: single-predicate filter feeding one aggregate (aux = Agg::code).
pub const KIND_FILTER_REDUCE: u8 = 8;
/// Phase 1: multi-predicate AND filter (one frame per predicate,
/// aux = Agg::code, identical on every frame of the sequence).
pub const KIND_MULTI_FILTER: u8 = 9;
/// Phase 1: exact COUNT DISTINCT over one column (glue kernel).
pub const KIND_COUNT_DISTINCT: u8 = 10;
/// Phase 1: multi-column GROUP BY (one frame per group column,
/// value column in byte 1; glue kernel).
pub const KIND_GROUP_MULTI: u8 = 11;
/// L1: equality filter on a dictionary TEXT column (filter_col = the
/// text column, threshold = the resolved dictionary code as f64,
/// pred = Eq, aux = Agg::code). The string itself never travels in a
/// frame — the caller resolves it through the dictionary first, and
/// a string with no code is an empty selection, encoded by the
/// caller as "no query" (see the engine's text facade).
pub const KIND_TEXT_EQ: u8 = 12;
/// L1: IN filter on a text column (one frame per resolved code,
/// aux = Agg::code, identical on every frame; glue kernel).
pub const KIND_TEXT_IN: u8 = 13;
/// L1: GROUP BY on a text column (filter_col = the text column;
/// glue kernel, keys decoded to strings by the caller).
pub const KIND_TEXT_GROUP: u8 = 14;
/// L1: point lookup by text key (filter_col = the text column,
/// threshold = the resolved dictionary code; code-index lookup).
pub const KIND_TEXT_POINT: u8 = 15;
/// F4: APPROXIMATE count distinct over one column (HyperLogLog glue
/// kernel). The result is an ESTIMATE — this kind is deliberately
/// distinct from KIND_COUNT_DISTINCT (exact) so an approximate
/// result can never be mistaken for, or returned as, an exact one.
pub const KIND_APPROX_COUNT_DISTINCT: u8 = 16;
/// F4: APPROXIMATE quantile over one column (t-digest-style glue
/// sketch; threshold = the quantile q in [0, 1]). Approximate only,
/// like KIND_APPROX_COUNT_DISTINCT.
pub const KIND_APPROX_QUANTILE: u8 = 17;

/// Dataset column indices used by the frame conventions. The benchmark
/// dataset has exactly three columns; filter/group shapes always take
/// their value from the amount column (see [`layout`]).
pub const COL_ID: usize = 0;
pub const COL_CATEGORY: usize = 1;
pub const COL_AMOUNT: usize = 2;
/// L1 text dataset column indices: the dictionary code columns of
/// the text table (see `rulite_columns::TextDataset`).
pub const COL_CITY: usize = 3;
pub const COL_STATUS: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pred {
    Gt,
    Lt,
    Eq,
    /// Phase 1: `>=` (rul has no CmpGe opcode; the adapter composes
    /// it as MaskOr(CmpGt, CmpEq) — see the upstream-gap notes).
    Ge,
    /// Phase 1: `<=` (composed as MaskOr(CmpLt, CmpEq), as for Ge).
    Le,
}

impl Pred {
    pub fn code(self) -> u8 {
        match self {
            Pred::Gt => 0,
            Pred::Lt => 1,
            Pred::Eq => 2,
            Pred::Ge => 3,
            Pred::Le => 4,
        }
    }

    pub fn from_code(code: u8) -> Option<Pred> {
        match code {
            0 => Some(Pred::Gt),
            1 => Some(Pred::Lt),
            2 => Some(Pred::Eq),
            3 => Some(Pred::Ge),
            4 => Some(Pred::Le),
            _ => None,
        }
    }

    /// Direct f64 evaluation (glue kernels; exact IEEE semantics,
    /// matching SQLite's comparisons on REAL values).
    pub fn apply(self, v: f64, thr: f64) -> bool {
        match self {
            Pred::Gt => v > thr,
            Pred::Lt => v < thr,
            Pred::Eq => v == thr,
            Pred::Ge => v >= thr,
            Pred::Le => v <= thr,
        }
    }
}

/// The aggregate a reduce frame asks for. Encoded in the frame `aux`
/// field as an integer-valued f32 (the same slot the legacy shapes use
/// for the COUNT flag).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Agg {
    Count,
    Sum,
    Min,
    Max,
    Avg,
}

impl Agg {
    pub fn code(self) -> f32 {
        match self {
            Agg::Count => 0.0,
            Agg::Sum => 1.0,
            Agg::Min => 2.0,
            Agg::Max => 3.0,
            Agg::Avg => 4.0,
        }
    }

    pub fn from_code(code: f32) -> Option<Agg> {
        const COUNT_POS: u32 = 0.0f32.to_bits();
        const COUNT_NEG: u32 = (-0.0f32).to_bits();
        const SUM: u32 = 1.0f32.to_bits();
        const MIN: u32 = 2.0f32.to_bits();
        const MAX: u32 = 3.0f32.to_bits();
        const AVG: u32 = 4.0f32.to_bits();
        match code.to_bits() {
            COUNT_POS | COUNT_NEG => Some(Agg::Count),
            SUM => Some(Agg::Sum),
            MIN => Some(Agg::Min),
            MAX => Some(Agg::Max),
            AVG => Some(Agg::Avg),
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
    SumAll {
        value_col: usize,
    },
    FilterAgg {
        filter_col: usize,
        pred: Pred,
        thr: f64,
        count: bool,
    },
    RangeAgg {
        lo: f64,
        hi: f64,
        count: bool,
    },
    GroupAgg {
        group: f64,
        count: bool,
    },
    PointLookup {
        target_id: f64,
    },
    /// Phase 1: MIN (`max == false`) or MAX over a whole column.
    /// Executed by genuine rul ReduceMin/ReduceMax programs.
    MinMaxAll {
        value_col: usize,
        max: bool,
    },
    /// Phase 1: AVG over a whole column — a native composed frame:
    /// one engine call runs SUM (+COUNT) and divides, with SQLite
    /// semantics (empty input → NULL/None).
    AvgAll {
        value_col: usize,
    },
    /// Phase 1: one predicate feeding one aggregate (value column is
    /// the amount column, per the frame conventions).
    FilterReduce {
        filter_col: usize,
        pred: Pred,
        thr: f64,
        agg: Agg,
    },
    /// Phase 1: AND of several predicates (any columns) feeding one
    /// aggregate over the amount column. A `BETWEEN a AND b` on a
    /// column is expressed as Ge(a) + Lt/Le(b) predicate pairs.
    MultiFilterAgg {
        preds: Vec<(usize, Pred, f64)>,
        agg: Agg,
    },
    /// Phase 1: exact COUNT DISTINCT over one column (glue kernel).
    CountDistinct {
        col: usize,
    },
    /// Phase 1: GROUP BY over several columns (value = amount),
    /// single-pass glue kernel.
    GroupMulti {
        group_cols: Vec<usize>,
    },
    /// L1: `text_col = <string>` feeding one aggregate over the
    /// amount column, where the string has already been resolved to
    /// its dictionary `code`. Executed by the same masked-reduce rul
    /// programs as FilterReduce (the code column is a plain f64
    /// column; equality on codes IS equality on strings).
    TextEqAgg {
        text_col: usize,
        code: f64,
        agg: Agg,
    },
    /// L1: `text_col IN (<strings>)` feeding one aggregate; `codes`
    /// are the resolved dictionary codes (strings with no code are
    /// dropped by the resolver — they can match no row). Glue kernel.
    TextInAgg {
        text_col: usize,
        codes: Vec<f64>,
        agg: Agg,
    },
    /// L1: GROUP BY on a text column (value = amount); the result
    /// keys are dictionary strings. Glue kernel.
    TextGroupBy {
        text_col: usize,
    },
    /// L1: point lookup by text key: the rows carrying `code` on
    /// `text_col`, via the code index (no scan).
    TextPoint {
        text_col: usize,
        code: f64,
    },
    /// F4: APPROXIMATE COUNT DISTINCT over one column (HyperLogLog
    /// glue kernel in rulite-kernels::approx). The result is an
    /// estimate with a measured error bound — it is NOT the exact
    /// [`Query::CountDistinct`] and must never be fed into an
    /// exact-equality check.
    ApproxCountDistinct {
        col: usize,
    },
    /// F4: APPROXIMATE quantile `q` (in [0, 1]) over one column
    /// (t-digest-style glue sketch). Estimate only, as above.
    ApproxQuantile {
        col: usize,
        q: f64,
    },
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
        let b: &[u8; 16] = b.try_into().ok()?;
        Some(Frame {
            kind: b[0],
            value_col: b[1],
            filter_col: b[2],
            pred: b[3],
            threshold: f64::from_le_bytes([b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11]]),
            aux: f32::from_le_bytes([b[12], b[13], b[14], b[15]]),
        })
    }
}

/// Sentinel `pred` byte for canonical empty `MultiFilterAgg` and
/// `GroupMulti` frames. Valid `Pred::code()` values are `0..=4`, and
/// `0xFE` stays distinct from common `0xFF` invalid-pred probes.
const EMPTY_SENTINEL_PRED: u8 = 0xFE;
const AMOUNT_COL: u8 = COL_AMOUNT as u8;
const ID_COL: u8 = COL_ID as u8;
const CATEGORY_COL: u8 = COL_CATEGORY as u8;
const ZERO_F64_BITS: u64 = 0.0f64.to_bits();
const ZERO_F32_BITS: u32 = 0.0f32.to_bits();

#[inline]
fn is_valid_text_code(c: f64) -> bool {
    // IEEE-754 finite non-negative check preserving `-0.0` bit-exact:
    // +0.0..=f64::MAX are < 0x7FF0_0000_0000_0000; -0.0 is 0x8000_0000_0000_0000.
    const POS_INF_BITS: u64 = f64::INFINITY.to_bits();
    const NEG_ZERO_BITS: u64 = (-0.0f64).to_bits();
    let bits = c.to_bits();
    bits < POS_INF_BITS || bits == NEG_ZERO_BITS
}

#[inline]
fn col_byte<const CHECKED: bool>(col: usize) -> Option<u8> {
    if CHECKED {
        u8::try_from(col).ok()
    } else {
        Some(col as u8)
    }
}

fn count_aux(count: bool) -> f32 {
    if count {
        1.0
    } else {
        0.0
    }
}

/// Strict bit-exact boolean `aux` decoder: accepts only `+0.0` (`false`)
/// and `1.0` (`true`), rejecting `-0.0`, `NaN`, `Inf`, and any other value.
fn parse_bool_aux(aux: f32) -> Option<bool> {
    match aux.to_bits() {
        b if b == 0.0f32.to_bits() => Some(false),
        b if b == 1.0f32.to_bits() => Some(true),
        _ => None,
    }
}

impl Query {
    /// Serialise into frames: one frame for most shapes, a (lo, hi)
    /// pair for `RangeAgg`.
    ///
    /// Wire column fields are `u8`, so column indices must be in `0..=255`;
    /// indices above `u8::MAX` truncate on cast. Use [`Query::try_encode`]
    /// when column indices come from untrusted or wide schemas.
    pub fn encode(&self) -> Vec<Frame> {
        self.encode_impl::<false>().unwrap_or_default()
    }

    /// Checked counterpart to [`Query::encode`]: returns `None` instead of
    /// truncating if any column index exceeds `u8::MAX`, or if reserving the
    /// output frame buffer fails.
    pub fn try_encode(&self) -> Option<Vec<Frame>> {
        self.encode_impl::<true>()
    }

    fn encode_impl<const CHECKED: bool>(&self) -> Option<Vec<Frame>> {
        let pred_eq = Pred::Eq.code();
        match self {
            Query::SumAll { value_col } => Some(vec![Frame {
                kind: KIND_SUM,
                value_col: col_byte::<CHECKED>(*value_col)?,
                filter_col: 0,
                pred: pred_eq,
                threshold: 0.0,
                aux: 0.0,
            }]),
            Query::FilterAgg {
                filter_col,
                pred,
                thr,
                count,
            } => Some(vec![Frame {
                kind: KIND_FILTER,
                value_col: AMOUNT_COL,
                filter_col: col_byte::<CHECKED>(*filter_col)?,
                pred: pred.code(),
                threshold: *thr,
                aux: count_aux(*count),
            }]),
            Query::RangeAgg { lo, hi, count } => Some(vec![
                Frame {
                    kind: KIND_RANGE,
                    value_col: AMOUNT_COL,
                    filter_col: ID_COL,
                    pred: Pred::Gt.code(),
                    threshold: *lo,
                    aux: count_aux(*count),
                },
                Frame {
                    kind: KIND_RANGE,
                    value_col: AMOUNT_COL,
                    filter_col: ID_COL,
                    pred: Pred::Lt.code(),
                    threshold: *hi,
                    aux: count_aux(*count),
                },
            ]),
            Query::GroupAgg { group, count } => Some(vec![Frame {
                kind: KIND_GROUP,
                value_col: AMOUNT_COL,
                filter_col: CATEGORY_COL,
                pred: pred_eq,
                threshold: *group,
                aux: count_aux(*count),
            }]),
            Query::PointLookup { target_id } => Some(vec![Frame {
                kind: KIND_POINT,
                value_col: AMOUNT_COL,
                filter_col: ID_COL,
                pred: pred_eq,
                threshold: *target_id,
                aux: 0.0,
            }]),
            Query::MinMaxAll { value_col, max } => Some(vec![Frame {
                kind: KIND_MINMAX,
                value_col: col_byte::<CHECKED>(*value_col)?,
                filter_col: 0,
                pred: pred_eq,
                threshold: 0.0,
                aux: if *max { 1.0 } else { 0.0 },
            }]),
            Query::AvgAll { value_col } => Some(vec![Frame {
                kind: KIND_AVG,
                value_col: col_byte::<CHECKED>(*value_col)?,
                filter_col: 0,
                pred: pred_eq,
                threshold: 0.0,
                aux: 0.0,
            }]),
            Query::FilterReduce {
                filter_col,
                pred,
                thr,
                agg,
            } => Some(vec![Frame {
                kind: KIND_FILTER_REDUCE,
                value_col: AMOUNT_COL,
                filter_col: col_byte::<CHECKED>(*filter_col)?,
                pred: pred.code(),
                threshold: *thr,
                aux: agg.code(),
            }]),
            Query::MultiFilterAgg { preds, agg } => {
                if preds.is_empty() {
                    // Empty AND predicate lists still need a decodable
                    // frame sequence carrying `agg`.
                    return Some(vec![Frame {
                        kind: KIND_MULTI_FILTER,
                        value_col: AMOUNT_COL,
                        filter_col: 0,
                        pred: EMPTY_SENTINEL_PRED,
                        threshold: 0.0,
                        aux: agg.code(),
                    }]);
                }
                let mut out = Vec::new();
                out.try_reserve_exact(preds.len()).ok()?;
                let aux = agg.code();
                for &(col, pred, thr) in preds {
                    out.push(Frame {
                        kind: KIND_MULTI_FILTER,
                        value_col: AMOUNT_COL,
                        filter_col: col_byte::<CHECKED>(col)?,
                        pred: pred.code(),
                        threshold: thr,
                        aux,
                    });
                }
                Some(out)
            }
            Query::CountDistinct { col } => Some(vec![Frame {
                kind: KIND_COUNT_DISTINCT,
                value_col: col_byte::<CHECKED>(*col)?,
                filter_col: 0,
                pred: pred_eq,
                threshold: 0.0,
                aux: 0.0,
            }]),
            Query::GroupMulti { group_cols } => {
                if group_cols.is_empty() {
                    // Sentinel lives in `pred` so all 0..=255 column bytes
                    // remain encodable without collision.
                    return Some(vec![Frame {
                        kind: KIND_GROUP_MULTI,
                        value_col: AMOUNT_COL,
                        filter_col: 0,
                        pred: EMPTY_SENTINEL_PRED,
                        threshold: 0.0,
                        aux: 0.0,
                    }]);
                }
                let mut out = Vec::new();
                out.try_reserve_exact(group_cols.len()).ok()?;
                for &col in group_cols {
                    out.push(Frame {
                        kind: KIND_GROUP_MULTI,
                        value_col: AMOUNT_COL,
                        filter_col: col_byte::<CHECKED>(col)?,
                        pred: pred_eq,
                        threshold: 0.0,
                        aux: 0.0,
                    });
                }
                Some(out)
            }
            Query::TextEqAgg {
                text_col,
                code,
                agg,
            } => Some(vec![Frame {
                kind: KIND_TEXT_EQ,
                value_col: AMOUNT_COL,
                filter_col: col_byte::<CHECKED>(*text_col)?,
                pred: pred_eq,
                threshold: *code,
                aux: agg.code(),
            }]),
            Query::TextInAgg {
                text_col,
                codes,
                agg,
            } => {
                let text_col = col_byte::<CHECKED>(*text_col)?;
                let aux = agg.code();
                if codes.is_empty() {
                    // An IN list that resolved to zero codes can match
                    // no row; it still needs a decodable frame
                    // sequence, so it carries one frame with the
                    // never-matching code -1 (codes are >= 0).
                    return Some(vec![Frame {
                        kind: KIND_TEXT_IN,
                        value_col: AMOUNT_COL,
                        filter_col: text_col,
                        pred: pred_eq,
                        threshold: -1.0,
                        aux,
                    }]);
                }
                let mut out = Vec::new();
                out.try_reserve_exact(codes.len()).ok()?;
                for &code in codes {
                    out.push(Frame {
                        kind: KIND_TEXT_IN,
                        value_col: AMOUNT_COL,
                        filter_col: text_col,
                        pred: pred_eq,
                        threshold: code,
                        aux,
                    });
                }
                Some(out)
            }
            Query::TextGroupBy { text_col } => Some(vec![Frame {
                kind: KIND_TEXT_GROUP,
                value_col: AMOUNT_COL,
                filter_col: col_byte::<CHECKED>(*text_col)?,
                pred: pred_eq,
                threshold: 0.0,
                aux: 0.0,
            }]),
            Query::TextPoint { text_col, code } => Some(vec![Frame {
                kind: KIND_TEXT_POINT,
                value_col: AMOUNT_COL,
                filter_col: col_byte::<CHECKED>(*text_col)?,
                pred: pred_eq,
                threshold: *code,
                aux: 0.0,
            }]),
            Query::ApproxCountDistinct { col } => Some(vec![Frame {
                kind: KIND_APPROX_COUNT_DISTINCT,
                value_col: col_byte::<CHECKED>(*col)?,
                filter_col: 0,
                pred: pred_eq,
                threshold: 0.0,
                aux: 0.0,
            }]),
            Query::ApproxQuantile { col, q } => Some(vec![Frame {
                kind: KIND_APPROX_QUANTILE,
                value_col: col_byte::<CHECKED>(*col)?,
                filter_col: 0,
                pred: pred_eq,
                threshold: *q,
                aux: 0.0,
            }]),
        }
    }

    /// Inverse of [`Query::encode`]. Returns `None` for malformed or
    /// unknown frame sequences — never a silently wrong query.
    pub fn decode(frames: &[Frame]) -> Option<Query> {
        let f = frames.first()?;
        let pred_eq = Pred::Eq.code();
        match f.kind {
            KIND_SUM if frames.len() == 1 => Some(Query::SumAll {
                value_col: f.value_col as usize,
            }),
            KIND_FILTER if frames.len() == 1 => {
                if f.value_col != AMOUNT_COL {
                    return None;
                }
                Some(Query::FilterAgg {
                    filter_col: f.filter_col as usize,
                    pred: Pred::from_code(f.pred)?,
                    thr: f.threshold,
                    count: parse_bool_aux(f.aux)?,
                })
            }
            KIND_RANGE if frames.len() == 2 => {
                let (lo_f, hi_f) = (frames[0], frames[1]);
                if lo_f.pred != Pred::Gt.code()
                    || hi_f.pred != Pred::Lt.code()
                    || hi_f.kind != KIND_RANGE
                    || lo_f.aux.to_bits() != hi_f.aux.to_bits()
                    || lo_f.value_col != AMOUNT_COL
                    || hi_f.value_col != AMOUNT_COL
                    || lo_f.filter_col != ID_COL
                    || hi_f.filter_col != ID_COL
                {
                    return None;
                }
                Some(Query::RangeAgg {
                    lo: lo_f.threshold,
                    hi: hi_f.threshold,
                    count: parse_bool_aux(lo_f.aux)?,
                })
            }
            KIND_GROUP if frames.len() == 1 => {
                if f.value_col != AMOUNT_COL || f.filter_col != CATEGORY_COL || f.pred != pred_eq {
                    return None;
                }
                Some(Query::GroupAgg {
                    group: f.threshold,
                    count: parse_bool_aux(f.aux)?,
                })
            }
            KIND_POINT if frames.len() == 1 => {
                if f.value_col != AMOUNT_COL || f.filter_col != ID_COL || f.pred != pred_eq {
                    return None;
                }
                Some(Query::PointLookup {
                    target_id: f.threshold,
                })
            }
            KIND_MINMAX if frames.len() == 1 => Some(Query::MinMaxAll {
                value_col: f.value_col as usize,
                max: parse_bool_aux(f.aux)?,
            }),
            KIND_AVG if frames.len() == 1 => Some(Query::AvgAll {
                value_col: f.value_col as usize,
            }),
            KIND_FILTER_REDUCE if frames.len() == 1 => {
                if f.value_col != AMOUNT_COL {
                    return None;
                }
                Some(Query::FilterReduce {
                    filter_col: f.filter_col as usize,
                    pred: Pred::from_code(f.pred)?,
                    thr: f.threshold,
                    agg: Agg::from_code(f.aux)?,
                })
            }
            KIND_MULTI_FILTER => {
                if f.value_col != AMOUNT_COL {
                    return None;
                }
                let agg = Agg::from_code(f.aux)?;
                let aux_bits = f.aux.to_bits();
                if frames.len() == 1 && f.pred == EMPTY_SENTINEL_PRED {
                    if f.filter_col != 0 || f.threshold.to_bits() != ZERO_F64_BITS {
                        return None;
                    }
                    return Some(Query::MultiFilterAgg {
                        preds: Vec::new(),
                        agg,
                    });
                }
                let first_pred = Pred::from_code(f.pred)?;
                let mut preds = Vec::new();
                preds.try_reserve_exact(frames.len()).ok()?;
                preds.push((f.filter_col as usize, first_pred, f.threshold));
                for x in &frames[1..] {
                    if x.kind != KIND_MULTI_FILTER
                        || x.value_col != AMOUNT_COL
                        || x.aux.to_bits() != aux_bits
                    {
                        return None;
                    }
                    preds.push((x.filter_col as usize, Pred::from_code(x.pred)?, x.threshold));
                }
                Some(Query::MultiFilterAgg { preds, agg })
            }
            KIND_COUNT_DISTINCT if frames.len() == 1 => Some(Query::CountDistinct {
                col: f.value_col as usize,
            }),
            KIND_GROUP_MULTI => {
                if f.value_col != AMOUNT_COL
                    || f.threshold.to_bits() != ZERO_F64_BITS
                    || f.aux.to_bits() != ZERO_F32_BITS
                {
                    return None;
                }
                if frames.len() == 1 && f.pred == EMPTY_SENTINEL_PRED {
                    if f.filter_col != 0 {
                        return None;
                    }
                    return Some(Query::GroupMulti {
                        group_cols: Vec::new(),
                    });
                }
                if f.pred != pred_eq {
                    return None;
                }
                for x in &frames[1..] {
                    if x.kind != KIND_GROUP_MULTI
                        || x.value_col != AMOUNT_COL
                        || x.pred != pred_eq
                        || x.threshold.to_bits() != ZERO_F64_BITS
                        || x.aux.to_bits() != ZERO_F32_BITS
                    {
                        return None;
                    }
                }
                let mut group_cols = Vec::new();
                group_cols.try_reserve_exact(frames.len()).ok()?;
                group_cols.extend(frames.iter().map(|x| x.filter_col as usize));
                Some(Query::GroupMulti { group_cols })
            }
            KIND_TEXT_EQ if frames.len() == 1 => {
                if f.value_col != AMOUNT_COL
                    || f.pred != pred_eq
                    || !is_valid_text_code(f.threshold)
                {
                    return None;
                }
                Some(Query::TextEqAgg {
                    text_col: f.filter_col as usize,
                    code: f.threshold,
                    agg: Agg::from_code(f.aux)?,
                })
            }
            KIND_TEXT_IN => {
                if f.value_col != AMOUNT_COL || f.pred != pred_eq {
                    return None;
                }
                let agg = Agg::from_code(f.aux)?;
                let aux_bits = f.aux.to_bits();
                let text_col_u8 = f.filter_col;
                let first_code = f.threshold;
                // Single canonical `-1.0` empty-IN sentinel returns with zero allocation.
                if frames.len() == 1 && first_code == -1.0 {
                    return Some(Query::TextInAgg {
                        text_col: text_col_u8 as usize,
                        codes: Vec::new(),
                        agg,
                    });
                }
                if !is_valid_text_code(first_code) {
                    return None;
                }
                let mut codes = Vec::new();
                codes.try_reserve_exact(frames.len()).ok()?;
                codes.push(first_code);
                for x in &frames[1..] {
                    if x.kind != KIND_TEXT_IN
                        || x.value_col != AMOUNT_COL
                        || x.pred != pred_eq
                        || x.aux.to_bits() != aux_bits
                        || x.filter_col != text_col_u8
                        || !is_valid_text_code(x.threshold)
                    {
                        return None; // agg, column, and fixed fields must agree on every frame
                    }
                    codes.push(x.threshold);
                }
                Some(Query::TextInAgg {
                    text_col: text_col_u8 as usize,
                    codes,
                    agg,
                })
            }
            KIND_TEXT_GROUP if frames.len() == 1 => {
                if f.value_col != AMOUNT_COL || f.pred != pred_eq {
                    return None;
                }
                Some(Query::TextGroupBy {
                    text_col: f.filter_col as usize,
                })
            }
            KIND_TEXT_POINT if frames.len() == 1 => {
                if f.value_col != AMOUNT_COL
                    || f.pred != pred_eq
                    || !is_valid_text_code(f.threshold)
                {
                    return None;
                }
                Some(Query::TextPoint {
                    text_col: f.filter_col as usize,
                    code: f.threshold,
                })
            }
            KIND_APPROX_COUNT_DISTINCT if frames.len() == 1 => Some(Query::ApproxCountDistinct {
                col: f.value_col as usize,
            }),
            KIND_APPROX_QUANTILE if frames.len() == 1 => {
                // q outside [0, 1] is malformed, never a query.
                if !(0.0..=1.0).contains(&f.threshold) {
                    return None;
                }
                Some(Query::ApproxQuantile {
                    col: f.value_col as usize,
                    q: f.threshold,
                })
            }
            _ => None,
        }
    }
}

/// Deduplicate columns in first-appearance order using a stack 256-bit
/// bitset for wire-representable columns (`< 256`), appending `COL_AMOUNT`
/// if not already present.
fn dedup_cols_with_amount<I>(iter: I, hint: usize) -> Vec<usize>
where
    I: Iterator<Item = usize>,
{
    let mut seen = [0u64; 4];
    let mut cols = Vec::with_capacity(hint.saturating_add(1).min(257));
    for c in iter {
        if c < 256 {
            let word = &mut seen[c >> 6];
            let bit = 1u64 << (c & 63);
            if (*word & bit) == 0 {
                *word |= bit;
                cols.push(c);
            }
        } else if !cols.contains(&c) {
            cols.push(c);
        }
    }
    if (seen[COL_AMOUNT >> 6] & (1u64 << (COL_AMOUNT & 63))) == 0 {
        cols.push(COL_AMOUNT);
    }
    cols
}

/// Zero-allocation arena position lookup matching `dedup_cols_with_amount`
/// for all wire-representable columns (`< 256`).
fn arena_pos_dedup<I>(iter: I, dataset_col: usize) -> Option<usize>
where
    I: Iterator<Item = usize> + Clone,
{
    let mut seen = [0u64; 4];
    let mut pos = 0usize;
    let mut has_large = false;
    for c in iter.clone() {
        if c == dataset_col {
            return Some(pos);
        }
        if c < 256 {
            let word = &mut seen[c >> 6];
            let bit = 1u64 << (c & 63);
            if (*word & bit) == 0 {
                *word |= bit;
                pos += 1;
            }
        } else {
            has_large = true;
            break;
        }
    }
    if has_large {
        return dedup_cols_with_amount(iter, 0)
            .into_iter()
            .position(|c| c == dataset_col);
    }
    if dataset_col == COL_AMOUNT {
        Some(pos)
    } else {
        None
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
    match q {
        Query::SumAll { value_col } => vec![*value_col],
        Query::FilterAgg { filter_col, .. } => {
            if *filter_col == COL_AMOUNT {
                vec![COL_AMOUNT]
            } else {
                vec![*filter_col, COL_AMOUNT]
            }
        }
        Query::RangeAgg { .. } | Query::PointLookup { .. } => vec![COL_ID, COL_AMOUNT],
        Query::GroupAgg { .. } => vec![COL_CATEGORY, COL_AMOUNT],
        Query::MinMaxAll { value_col, .. } => vec![*value_col],
        Query::AvgAll { value_col } => vec![*value_col],
        Query::FilterReduce { filter_col, .. } => {
            if *filter_col == COL_AMOUNT {
                vec![COL_AMOUNT]
            } else {
                vec![*filter_col, COL_AMOUNT]
            }
        }
        Query::MultiFilterAgg { preds, .. } => {
            // distinct predicate columns in first-appearance order,
            // then the value column if not already present
            dedup_cols_with_amount(preds.iter().map(|&(c, _, _)| c), preds.len())
        }
        Query::CountDistinct { col } => vec![*col],
        Query::GroupMulti { group_cols } => {
            dedup_cols_with_amount(group_cols.iter().copied(), group_cols.len())
        }
        Query::TextEqAgg { text_col, .. }
        | Query::TextInAgg { text_col, .. }
        | Query::TextGroupBy { text_col }
        | Query::TextPoint { text_col, .. } => {
            if *text_col == COL_AMOUNT {
                vec![COL_AMOUNT]
            } else {
                vec![*text_col, COL_AMOUNT]
            }
        }
        // F4 approximate shapes read exactly one column (glue only;
        // there is no rul program for them — see rul-adapter).
        Query::ApproxCountDistinct { col } | Query::ApproxQuantile { col, .. } => vec![*col],
    }
}

/// Arena position of a dataset column within the query's layout.
pub fn arena_of(q: &Query, dataset_col: usize) -> u32 {
    let pos = match q {
        Query::SumAll { value_col }
        | Query::MinMaxAll { value_col, .. }
        | Query::AvgAll { value_col }
        | Query::CountDistinct { col: value_col }
        | Query::ApproxCountDistinct { col: value_col }
        | Query::ApproxQuantile { col: value_col, .. } => (dataset_col == *value_col).then_some(0),
        Query::FilterAgg { filter_col: c, .. }
        | Query::FilterReduce { filter_col: c, .. }
        | Query::TextEqAgg { text_col: c, .. }
        | Query::TextInAgg { text_col: c, .. }
        | Query::TextGroupBy { text_col: c }
        | Query::TextPoint { text_col: c, .. } => {
            if dataset_col == *c {
                Some(0)
            } else if dataset_col == COL_AMOUNT {
                Some(1)
            } else {
                None
            }
        }
        Query::RangeAgg { .. } | Query::PointLookup { .. } => {
            if dataset_col == COL_ID {
                Some(0)
            } else if dataset_col == COL_AMOUNT {
                Some(1)
            } else {
                None
            }
        }
        Query::GroupAgg { .. } => {
            if dataset_col == COL_CATEGORY {
                Some(0)
            } else if dataset_col == COL_AMOUNT {
                Some(1)
            } else {
                None
            }
        }
        Query::MultiFilterAgg { preds, .. } => {
            arena_pos_dedup(preds.iter().map(|&(c, _, _)| c), dataset_col)
        }
        Query::GroupMulti { group_cols } => {
            arena_pos_dedup(group_cols.iter().copied(), dataset_col)
        }
    };
    pos.expect("col in layout") as u32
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
        roundtrip(Query::FilterAgg {
            filter_col: 2,
            pred: Pred::Gt,
            thr: 9900.0,
            count: false,
        });
        roundtrip(Query::FilterAgg {
            filter_col: 1,
            pred: Pred::Eq,
            thr: 7.0,
            count: true,
        });
        roundtrip(Query::FilterAgg {
            filter_col: 0,
            pred: Pred::Lt,
            thr: 5.5,
            count: true,
        });
        roundtrip(Query::RangeAgg {
            lo: 500_000.0,
            hi: 501_000.0,
            count: false,
        });
        roundtrip(Query::RangeAgg {
            lo: 0.0,
            hi: 16_777_217.0,
            count: true,
        });
        roundtrip(Query::GroupAgg {
            group: 13.0,
            count: true,
        });
        roundtrip(Query::PointLookup {
            target_id: 731_947.0,
        });
        // Phase 1 shapes
        roundtrip(Query::MinMaxAll {
            value_col: 2,
            max: true,
        });
        roundtrip(Query::MinMaxAll {
            value_col: 0,
            max: false,
        });
        roundtrip(Query::AvgAll { value_col: 2 });
        roundtrip(Query::FilterReduce {
            filter_col: 2,
            pred: Pred::Ge,
            thr: 100.0,
            agg: Agg::Min,
        });
        roundtrip(Query::FilterReduce {
            filter_col: 1,
            pred: Pred::Eq,
            thr: 3.0,
            agg: Agg::Avg,
        });
        roundtrip(Query::MultiFilterAgg {
            preds: vec![
                (2, Pred::Gt, 5000.0),
                (1, Pred::Eq, 7.0),
                (0, Pred::Ge, 100_000.0),
                (0, Pred::Lt, 200_000.0),
            ],
            agg: Agg::Max,
        });
        roundtrip(Query::CountDistinct { col: 1 });
        roundtrip(Query::GroupMulti {
            group_cols: vec![1, 2],
        });
        // L1 text shapes
        roundtrip(Query::TextEqAgg {
            text_col: COL_CITY,
            code: 42.0,
            agg: Agg::Sum,
        });
        roundtrip(Query::TextEqAgg {
            text_col: COL_STATUS,
            code: 0.0,
            agg: Agg::Count,
        });
        roundtrip(Query::TextInAgg {
            text_col: COL_CITY,
            codes: vec![1.0, 2.0, 3.0],
            agg: Agg::Avg,
        });
        roundtrip(Query::TextInAgg {
            text_col: COL_CITY,
            codes: vec![],
            agg: Agg::Count,
        });
        roundtrip(Query::TextGroupBy { text_col: COL_CITY });
        roundtrip(Query::TextPoint {
            text_col: COL_STATUS,
            code: 7.0,
        });
        // F4 approximate shapes (kind codes distinct from the exact ones)
        roundtrip(Query::ApproxCountDistinct { col: 2 });
        roundtrip(Query::ApproxQuantile { col: 2, q: 0.99 });
        roundtrip(Query::ApproxQuantile { col: 0, q: 0.5 });
    }

    #[test]
    fn f4_approx_frames_are_not_exact_frames() {
        // The exactness firewall at the wire level: approximate kinds
        // differ from KIND_COUNT_DISTINCT, and a malformed quantile
        // (q outside [0,1]) does not decode.
        let approx = Query::ApproxCountDistinct { col: 2 }.encode();
        assert_eq!(approx[0].kind, KIND_APPROX_COUNT_DISTINCT);
        assert_ne!(approx[0].kind, KIND_COUNT_DISTINCT);
        let mut bad = Query::ApproxQuantile { col: 2, q: 0.5 }.encode();
        bad[0].threshold = 1.5;
        assert_eq!(Query::decode(&bad), None);
        assert_eq!(layout(&Query::ApproxQuantile { col: 2, q: 0.99 }), vec![2]);
        assert_eq!(layout(&Query::ApproxCountDistinct { col: 1 }), vec![1]);
    }

    #[test]
    fn l1_layouts_and_in_validation() {
        assert_eq!(
            layout(&Query::TextEqAgg {
                text_col: COL_CITY,
                code: 0.0,
                agg: Agg::Sum
            }),
            vec![COL_CITY, COL_AMOUNT]
        );
        assert_eq!(
            layout(&Query::TextGroupBy {
                text_col: COL_STATUS
            }),
            vec![COL_STATUS, COL_AMOUNT]
        );
        // IN frames with disagreeing agg codes are malformed
        let mut frames = Query::TextInAgg {
            text_col: COL_CITY,
            codes: vec![1.0, 2.0],
            agg: Agg::Sum,
        }
        .encode();
        frames[1].aux = Agg::Count.code();
        assert_eq!(Query::decode(&frames), None);
        // IN frames with disagreeing columns are malformed
        let mut frames = Query::TextInAgg {
            text_col: COL_CITY,
            codes: vec![1.0, 2.0],
            agg: Agg::Sum,
        }
        .encode();
        frames[1].filter_col = COL_STATUS as u8;
        assert_eq!(Query::decode(&frames), None);
    }

    #[test]
    fn phase1_layouts() {
        assert_eq!(
            layout(&Query::MinMaxAll {
                value_col: 2,
                max: false
            }),
            vec![2]
        );
        assert_eq!(
            layout(&Query::FilterReduce {
                filter_col: 2,
                pred: Pred::Gt,
                thr: 0.0,
                agg: Agg::Sum
            }),
            vec![2]
        );
        assert_eq!(
            layout(&Query::FilterReduce {
                filter_col: 1,
                pred: Pred::Eq,
                thr: 0.0,
                agg: Agg::Sum
            }),
            vec![1, 2]
        );
        let mf = Query::MultiFilterAgg {
            preds: vec![
                (2, Pred::Gt, 1.0),
                (1, Pred::Eq, 2.0),
                (0, Pred::Ge, 3.0),
                (0, Pred::Lt, 4.0),
            ],
            agg: Agg::Count,
        };
        assert_eq!(layout(&mf), vec![2, 1, 0]);
        assert_eq!(
            layout(&Query::GroupMulti {
                group_cols: vec![1, 0]
            }),
            vec![1, 0, 2]
        );
    }

    #[test]
    fn decode_rejects_inconsistent_multi_filter() {
        // agg codes disagree across the sequence
        let mut frames = Query::MultiFilterAgg {
            preds: vec![(2, Pred::Gt, 1.0), (1, Pred::Eq, 2.0)],
            agg: Agg::Sum,
        }
        .encode();
        frames[1].aux = Agg::Count.code();
        assert_eq!(Query::decode(&frames), None);
        // mixed kinds in a group-multi sequence
        let mut gm = Query::GroupMulti {
            group_cols: vec![1, 0],
        }
        .encode();
        gm[1].kind = KIND_SUM;
        assert_eq!(Query::decode(&gm), None);
    }

    #[test]
    fn byte_layout_is_as_documented() {
        let q = Query::FilterAgg {
            filter_col: 2,
            pred: Pred::Gt,
            thr: 9900.0,
            count: false,
        };
        let b = q.encode()[0].to_bytes();
        assert_eq!(b[0], KIND_FILTER);
        assert_eq!(b[1], COL_AMOUNT as u8);
        assert_eq!(b[2], 2);
        assert_eq!(b[3], Pred::Gt.code());
        assert_eq!(f64::from_le_bytes(b[4..12].try_into().unwrap()), 9900.0);
        assert_eq!(f32::from_le_bytes(b[12..16].try_into().unwrap()), 0.0);
        // range encodes as exactly two frames
        assert_eq!(
            Query::RangeAgg {
                lo: 1.0,
                hi: 2.0,
                count: false
            }
            .encode()
            .len(),
            2
        );
    }

    #[test]
    fn decode_rejects_garbage() {
        assert_eq!(Query::decode(&[]), None);
        let bad = Frame {
            kind: 99,
            value_col: 0,
            filter_col: 0,
            pred: 0,
            threshold: 0.0,
            aux: 0.0,
        };
        assert_eq!(Query::decode(&[bad]), None);
        // range with only one frame is malformed
        let one = Query::RangeAgg {
            lo: 1.0,
            hi: 2.0,
            count: false,
        }
        .encode()[..1]
            .to_vec();
        assert_eq!(Query::decode(&one), None);
        assert_eq!(Frame::from_bytes(&[0u8; 15]), None);
    }

    #[test]
    fn layout_invariants() {
        // filter == value collapses to a single arena (zone-map fast path)
        assert_eq!(
            layout(&Query::FilterAgg {
                filter_col: 2,
                pred: Pred::Gt,
                thr: 0.0,
                count: false
            }),
            vec![2]
        );
        assert_eq!(
            layout(&Query::FilterAgg {
                filter_col: 1,
                pred: Pred::Eq,
                thr: 0.0,
                count: false
            }),
            vec![1, 2]
        );
        assert_eq!(
            layout(&Query::GroupAgg {
                group: 0.0,
                count: false
            }),
            vec![1, 2]
        );
        assert_eq!(
            layout(&Query::RangeAgg {
                lo: 0.0,
                hi: 1.0,
                count: false
            }),
            vec![0, 2]
        );
        let q = Query::GroupAgg {
            group: 0.0,
            count: false,
        };
        assert_eq!(arena_of(&q, COL_CATEGORY), 0);
        assert_eq!(arena_of(&q, COL_AMOUNT), 1);
    }

    #[test]
    fn empty_multi_filter_and_group_multi_roundtrip() {
        for agg in [Agg::Count, Agg::Sum, Agg::Min, Agg::Max, Agg::Avg] {
            roundtrip(Query::MultiFilterAgg { preds: vec![], agg });
        }
        roundtrip(Query::GroupMulti { group_cols: vec![] });
        roundtrip(Query::GroupMulti {
            group_cols: vec![u8::MAX as usize],
        });
        assert_eq!(Query::decode(&[]), None);

        // Non-canonical sentinel frames must still be rejected.
        let mut bad_mf = Query::MultiFilterAgg {
            preds: vec![],
            agg: Agg::Count,
        }
        .encode();
        bad_mf[0].filter_col = 1;
        assert_eq!(Query::decode(&bad_mf), None);
        bad_mf[0].filter_col = 0;
        bad_mf[0].threshold = 1.0;
        assert_eq!(Query::decode(&bad_mf), None);
        bad_mf[0].threshold = 0.0;
        bad_mf[0].value_col = 0;
        assert_eq!(Query::decode(&bad_mf), None);

        let mut bad_gm = Query::GroupMulti { group_cols: vec![] }.encode();
        bad_gm[0].aux = 1.0;
        assert_eq!(Query::decode(&bad_gm), None);
        bad_gm[0].aux = 0.0;
        bad_gm[0].filter_col = 2;
        assert_eq!(Query::decode(&bad_gm), None);

        // Sentinel frame mixed into a multi-frame GroupMulti sequence is invalid.
        let gm_valid = Query::GroupMulti {
            group_cols: vec![COL_CATEGORY],
        }
        .encode();
        let gm_empty = Query::GroupMulti { group_cols: vec![] }.encode();
        assert_eq!(Query::decode(&[gm_valid[0], gm_empty[0]]), None);
    }

    #[test]
    fn range_decode_rejects_mismatched_pair_metadata() {
        let base = Query::RangeAgg {
            lo: 1.0,
            hi: 10.0,
            count: false,
        }
        .encode();

        let mut bad_aux = base.clone();
        bad_aux[1].aux = 1.0;
        assert_eq!(Query::decode(&bad_aux), None);

        let mut signed_zero_aux = base.clone();
        signed_zero_aux[1].aux = -0.0;
        assert_eq!(Query::decode(&signed_zero_aux), None);

        let mut bad_val_col = base.clone();
        bad_val_col[1].value_col = COL_ID as u8;
        assert_eq!(Query::decode(&bad_val_col), None);

        let mut bad_filter_col = base.clone();
        bad_filter_col[1].filter_col = COL_CATEGORY as u8;
        assert_eq!(Query::decode(&bad_filter_col), None);
    }

    #[test]
    fn text_in_decode_rejects_nan_non_finite_and_invalid_negatives() {
        for bad_code in [
            f64::NAN,
            f64::from_bits(0x7FF8_0000_0000_0042),
            f64::INFINITY,
            f64::NEG_INFINITY,
            -2.0,
            -100.0,
            -f64::from_bits(1),
        ] {
            let frames = Query::TextInAgg {
                text_col: COL_CITY,
                codes: vec![bad_code],
                agg: Agg::Count,
            }
            .encode();
            assert_eq!(
                Query::decode(&frames),
                None,
                "must reject code {bad_code:?}"
            );
        }

        // Empty-IN sentinel must not appear inside a multi-frame sequence.
        let mixed = Query::TextInAgg {
            text_col: COL_CITY,
            codes: vec![-1.0, 5.0],
            agg: Agg::Sum,
        }
        .encode();
        assert_eq!(Query::decode(&mixed), None);

        // Single `-1.0` sentinel round-trips to empty codes; valid ±0.0 stays bit-exact.
        roundtrip(Query::TextInAgg {
            text_col: COL_CITY,
            codes: vec![],
            agg: Agg::Count,
        });
        let zeros = Query::TextInAgg {
            text_col: COL_STATUS,
            codes: vec![0.0, -0.0, 7.0],
            agg: Agg::Sum,
        }
        .encode();
        match Query::decode(&zeros) {
            Some(Query::TextInAgg { codes, .. }) => {
                let bits: Vec<u64> = codes.into_iter().map(f64::to_bits).collect();
                assert_eq!(
                    bits,
                    vec![0.0f64.to_bits(), (-0.0f64).to_bits(), 7.0f64.to_bits()]
                );
            }
            other => panic!("unexpected decode {other:?}"),
        }
    }

    #[test]
    fn bool_aux_accepts_only_exact_zero_or_one() {
        let bad_aux_values = [
            -0.0f32,
            f32::NAN,
            f32::from_bits(0x7FC0_0042),
            f32::INFINITY,
            f32::NEG_INFINITY,
            2.0,
            -1.0,
            0.5,
        ];
        for bad in bad_aux_values {
            let mut f = Query::FilterAgg {
                filter_col: COL_AMOUNT,
                pred: Pred::Gt,
                thr: 0.0,
                count: false,
            }
            .encode();
            f[0].aux = bad;
            assert_eq!(Query::decode(&f), None, "FilterAgg aux={bad:?}");

            let mut r = Query::RangeAgg {
                lo: 1.0,
                hi: 2.0,
                count: false,
            }
            .encode();
            r[0].aux = bad;
            r[1].aux = bad;
            assert_eq!(Query::decode(&r), None, "RangeAgg aux={bad:?}");

            let mut g = Query::GroupAgg {
                group: 1.0,
                count: false,
            }
            .encode();
            g[0].aux = bad;
            assert_eq!(Query::decode(&g), None, "GroupAgg aux={bad:?}");

            let mut m = Query::MinMaxAll {
                value_col: COL_AMOUNT,
                max: false,
            }
            .encode();
            m[0].aux = bad;
            assert_eq!(Query::decode(&m), None, "MinMaxAll aux={bad:?}");
        }
    }
}
