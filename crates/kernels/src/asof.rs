//! Zero-lookahead point-in-time `ASOF JOIN` kernels over sorted SoA slices
//! (issue #357 — High-Speed Quant & Trading Primitives).
//!
//! Pure `std`-only, **0 `unsafe`**, **0 external dependencies**, **0 heap
//! allocations** in the inner merge loops when writing into caller-owned slices.
//!
//! ## Semantics (backward point-in-time join — matches `kdb+ aj` & `Polars join_asof("backward")`)
//! For every left event `i` (e.g. a trade at `(symbol_i, ts_i)`), find the
//! **last** right event `j` (e.g. the most recent market quote) such that:
//! - `right_sym[j] == left_sym[i]`
//! - `right_ts[j] <= left_ts[i]` (**strictly zero look-ahead bias**)
//! - If `tolerance_ns == Some(tol)`: `(left_ts[i] as i128) - (right_ts[j] as i128) <= (tol as i128)`
//!   (overflow-safe across full `[i64::MIN, i64::MAX]`).
//! - If no right event satisfies all conditions, `out[i] = ASOF_NO_MATCH` (`u32::MAX`).
//!
//! All checked entry points validate monotonic ordering upfront (fail-closed:
//! unsorted timestamps return [`AsofError`] rather than silently introducing
//! look-ahead bias).

use std::fmt;

/// Sentinel output index meaning "no prior right row matched within tolerance".
pub const ASOF_NO_MATCH: u32 = u32::MAX;

/// Fail-closed validation errors for `ASOF JOIN` kernels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AsofError {
    LengthMismatch {
        what: &'static str,
        expected: usize,
        got: usize,
    },
    NegativeTolerance(i64),
    TooManyRightRows(usize),
    UnsortedLeft {
        index: usize,
    },
    UnsortedRight {
        index: usize,
    },
    SymbolOutOfRange {
        side: &'static str,
        index: usize,
        sym: u32,
        num_symbols: usize,
    },
    InvalidTradeSide {
        index: usize,
        side: i8,
    },
    NegativeTradeQty {
        index: usize,
        qty: i64,
    },
    QuoteIndexOutOfRange {
        index: usize,
        quote_idx: usize,
        quotes_len: usize,
    },
    ArithmeticOverflow {
        index: usize,
    },
}

impl fmt::Display for AsofError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LengthMismatch {
                what,
                expected,
                got,
            } => write!(
                f,
                "asof length mismatch for {what}: expected {expected}, got {got}"
            ),
            Self::NegativeTolerance(t) => write!(f, "asof tolerance must be >= 0, got {t}"),
            Self::TooManyRightRows(n) => {
                write!(f, "asof right row count {n} exceeds u32::MAX - 1")
            }
            Self::UnsortedLeft { index } => {
                write!(f, "asof left input violates sorted order at row {index}")
            }
            Self::UnsortedRight { index } => {
                write!(f, "asof right input violates sorted order at row {index}")
            }
            Self::SymbolOutOfRange {
                side,
                index,
                sym,
                num_symbols,
            } => write!(
                f,
                "asof {side} symbol {sym} at row {index} >= num_symbols {num_symbols}"
            ),
            Self::InvalidTradeSide { index, side } => write!(
                f,
                "tca trade_side[{index}] must be +1 (buy) or -1 (sell), got {side}"
            ),
            Self::NegativeTradeQty { index, qty } => {
                write!(f, "tca trade_qty[{index}] must be >= 0, got {qty}")
            }
            Self::QuoteIndexOutOfRange {
                index,
                quote_idx,
                quotes_len,
            } => write!(
                f,
                "tca asof_matches[{index}] = {quote_idx} >= quotes_len {quotes_len}"
            ),
            Self::ArithmeticOverflow { index } => {
                write!(f, "tca i128 arithmetic overflow at trade row {index}")
            }
        }
    }
}

impl std::error::Error for AsofError {}

#[inline]
fn within_tolerance(left_ts: i64, right_ts: i64, tolerance_ns: Option<i64>) -> bool {
    match tolerance_ns {
        None => true,
        Some(tol) => (i128::from(left_ts) - i128::from(right_ts)) <= i128::from(tol),
    }
}

fn validate_common(right_len: usize, tolerance_ns: Option<i64>) -> Result<(), AsofError> {
    if let Some(tol) = tolerance_ns {
        if tol < 0 {
            return Err(AsofError::NegativeTolerance(tol));
        }
    }
    if right_len >= ASOF_NO_MATCH as usize {
        return Err(AsofError::TooManyRightRows(right_len));
    }
    Ok(())
}

/// Reusable caller-owned L1-resident scratch buffer for
/// [`asof_join_backward_interleaved`] (one `u32` per symbol = `4 KiB` for 1,000
/// symbols), giving **0 heap allocations** per join call.
#[derive(Clone, Debug, Default)]
pub struct AsofScratch {
    last_right_for_sym: Vec<u32>,
}

impl AsofScratch {
    pub fn with_symbols(num_symbols: usize) -> Self {
        Self {
            last_right_for_sym: vec![ASOF_NO_MATCH; num_symbols],
        }
    }

    pub fn capacity(&self) -> usize {
        self.last_right_for_sym.capacity()
    }

    #[inline]
    fn reset(&mut self, num_symbols: usize) {
        self.last_right_for_sym.clear();
        self.last_right_for_sym.resize(num_symbols, ASOF_NO_MATCH);
    }
}

/// Single-series backward `ASOF JOIN` (`O(N + M)`, 0 heap allocations).
///
/// Both `left_ts` and `right_ts` must be non-decreasing. Writes the matched
/// right row index (or [`ASOF_NO_MATCH`]) for each left row into `out`.
pub fn asof_join_backward_single(
    left_ts: &[i64],
    right_ts: &[i64],
    tolerance_ns: Option<i64>,
    out: &mut [u32],
) -> Result<(), AsofError> {
    validate_common(right_ts.len(), tolerance_ns)?;
    if out.len() != left_ts.len() {
        return Err(AsofError::LengthMismatch {
            what: "out",
            expected: left_ts.len(),
            got: out.len(),
        });
    }
    for i in 1..left_ts.len() {
        if left_ts[i] < left_ts[i - 1] {
            return Err(AsofError::UnsortedLeft { index: i });
        }
    }
    for j in 1..right_ts.len() {
        if right_ts[j] < right_ts[j - 1] {
            return Err(AsofError::UnsortedRight { index: j });
        }
    }

    let rlen = right_ts.len();
    let mut j = 0usize;
    let mut last = ASOF_NO_MATCH;
    for (i, &lt) in left_ts.iter().enumerate() {
        while j < rlen && right_ts[j] <= lt {
            last = j as u32;
            j += 1;
        }
        out[i] = if last != ASOF_NO_MATCH
            && within_tolerance(lt, right_ts[last as usize], tolerance_ns)
        {
            last
        } else {
            ASOF_NO_MATCH
        };
    }
    Ok(())
}

/// Multi-symbol backward `ASOF JOIN` over **globally timestamp-sorted** interleaved
/// market-data streams (`O(N + M)`, 0 heap allocations with pre-sized [`AsofScratch`]).
///
/// Matches real exchange tick/quote feeds where events across symbols arrive in
/// chronological order:
/// - `left_ts` and `right_ts` are non-decreasing globally.
/// - Every symbol id in `left_sym` and `right_sym` is `< num_symbols`.
/// - Maintains one L1-resident `u32` slot per symbol (`4 * num_symbols` bytes).
#[allow(clippy::too_many_arguments)]
pub fn asof_join_backward_interleaved(
    left_sym: &[u32],
    left_ts: &[i64],
    right_sym: &[u32],
    right_ts: &[i64],
    num_symbols: usize,
    tolerance_ns: Option<i64>,
    scratch: &mut AsofScratch,
    out: &mut [u32],
) -> Result<(), AsofError> {
    validate_common(right_ts.len(), tolerance_ns)?;
    if left_sym.len() != left_ts.len() {
        return Err(AsofError::LengthMismatch {
            what: "left_sym",
            expected: left_ts.len(),
            got: left_sym.len(),
        });
    }
    if right_sym.len() != right_ts.len() {
        return Err(AsofError::LengthMismatch {
            what: "right_sym",
            expected: right_ts.len(),
            got: right_sym.len(),
        });
    }
    if out.len() != left_ts.len() {
        return Err(AsofError::LengthMismatch {
            what: "out",
            expected: left_ts.len(),
            got: out.len(),
        });
    }
    for i in 0..left_ts.len() {
        if i > 0 && left_ts[i] < left_ts[i - 1] {
            return Err(AsofError::UnsortedLeft { index: i });
        }
        if (left_sym[i] as usize) >= num_symbols {
            return Err(AsofError::SymbolOutOfRange {
                side: "left",
                index: i,
                sym: left_sym[i],
                num_symbols,
            });
        }
    }
    for j in 0..right_ts.len() {
        if j > 0 && right_ts[j] < right_ts[j - 1] {
            return Err(AsofError::UnsortedRight { index: j });
        }
        if (right_sym[j] as usize) >= num_symbols {
            return Err(AsofError::SymbolOutOfRange {
                side: "right",
                index: j,
                sym: right_sym[j],
                num_symbols,
            });
        }
    }

    scratch.reset(num_symbols);
    let last_for_sym = scratch.last_right_for_sym.as_mut_slice();
    let rlen = right_ts.len();
    let mut j = 0usize;

    match tolerance_ns {
        None => {
            for i in 0..left_ts.len() {
                let lt = left_ts[i];
                while j < rlen && right_ts[j] <= lt {
                    last_for_sym[right_sym[j] as usize] = j as u32;
                    j += 1;
                }
                out[i] = last_for_sym[left_sym[i] as usize];
            }
        }
        Some(tol) => {
            let tol128 = i128::from(tol);
            for i in 0..left_ts.len() {
                let lt = left_ts[i];
                while j < rlen && right_ts[j] <= lt {
                    last_for_sym[right_sym[j] as usize] = j as u32;
                    j += 1;
                }
                let q = last_for_sym[left_sym[i] as usize];
                out[i] = if q != ASOF_NO_MATCH
                    && (i128::from(lt) - i128::from(right_ts[q as usize])) <= tol128
                {
                    q
                } else {
                    ASOF_NO_MATCH
                };
            }
        }
    }
    Ok(())
}

/// Multi-symbol backward `ASOF JOIN` over tables sorted ascending by `(sym, ts)`
/// (partitioned columnar SoA layout — `O(N + M)`, **0 heap allocations** and no
/// symbol-count cap, supporting arbitrary `u64` instrument IDs).
pub fn asof_join_backward_by_key_sorted(
    left_sym: &[u64],
    left_ts: &[i64],
    right_sym: &[u64],
    right_ts: &[i64],
    tolerance_ns: Option<i64>,
    out: &mut [u32],
) -> Result<(), AsofError> {
    validate_common(right_ts.len(), tolerance_ns)?;
    if left_sym.len() != left_ts.len() {
        return Err(AsofError::LengthMismatch {
            what: "left_sym",
            expected: left_ts.len(),
            got: left_sym.len(),
        });
    }
    if right_sym.len() != right_ts.len() {
        return Err(AsofError::LengthMismatch {
            what: "right_sym",
            expected: right_ts.len(),
            got: right_sym.len(),
        });
    }
    if out.len() != left_ts.len() {
        return Err(AsofError::LengthMismatch {
            what: "out",
            expected: left_ts.len(),
            got: out.len(),
        });
    }
    for i in 1..left_ts.len() {
        if (left_sym[i], left_ts[i]) < (left_sym[i - 1], left_ts[i - 1]) {
            return Err(AsofError::UnsortedLeft { index: i });
        }
    }
    for j in 1..right_ts.len() {
        if (right_sym[j], right_ts[j]) < (right_sym[j - 1], right_ts[j - 1]) {
            return Err(AsofError::UnsortedRight { index: j });
        }
    }

    let rlen = right_ts.len();
    let mut j = 0usize;
    let mut cur_sym: Option<u64> = None;
    let mut last = ASOF_NO_MATCH;

    for i in 0..left_ts.len() {
        let sym = left_sym[i];
        let lt = left_ts[i];
        if cur_sym != Some(sym) {
            cur_sym = Some(sym);
            last = ASOF_NO_MATCH;
            while j < rlen && right_sym[j] < sym {
                j += 1;
            }
        }
        while j < rlen && right_sym[j] == sym && right_ts[j] <= lt {
            last = j as u32;
            j += 1;
        }
        out[i] = if last != ASOF_NO_MATCH
            && within_tolerance(lt, right_ts[last as usize], tolerance_ns)
        {
            last
        } else {
            ASOF_NO_MATCH
        };
    }
    Ok(())
}

/// Deterministic fixed-point execution-quality summary computed directly from an
/// `ASOF JOIN` match array over integer-tick trade & quote prices (0 float
/// drift, checked `i128` accumulation):
/// - `matched`: number of trades matched to a prior valid quote
/// - `unmatched`: number of trades with `ASOF_NO_MATCH`
/// - `signed_half_tick_slippage_sum`: exact quantity-weighted sum over matched
///   trades of `side * (2 * trade_price_ticks - (bid_ticks + ask_ticks)) * qty`
///   (expressed in half-ticks to avoid rounding loss)
/// - `total_notional_ticks`: exact sum over matched trades of `trade_price_ticks * qty`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TcaTickSummary {
    pub matched: u64,
    pub unmatched: u64,
    pub signed_half_tick_slippage_sum: i128,
    pub total_notional_ticks: i128,
}

/// Compute exact fixed-point half-tick implementation shortfall over matched
/// trade/quote pairs (`side`: `+1` buy, `-1` sell; `qty >= 0`; prices in integer ticks).
///
/// Validates `trade_side[i] ∈ {-1, +1}` and `trade_qty[i] >= 0` across **all**
/// rows upfront (fail-closed) and uses checked `i128` arithmetic throughout.
pub fn tca_half_tick_slippage(
    asof_matches: &[u32],
    trade_price_ticks: &[i64],
    trade_qty: &[i64],
    trade_side: &[i8],
    quote_bid_ticks: &[i64],
    quote_ask_ticks: &[i64],
) -> Result<TcaTickSummary, AsofError> {
    let n = asof_matches.len();
    if trade_price_ticks.len() != n {
        return Err(AsofError::LengthMismatch {
            what: "trade_price_ticks",
            expected: n,
            got: trade_price_ticks.len(),
        });
    }
    if trade_qty.len() != n {
        return Err(AsofError::LengthMismatch {
            what: "trade_qty",
            expected: n,
            got: trade_qty.len(),
        });
    }
    if trade_side.len() != n {
        return Err(AsofError::LengthMismatch {
            what: "trade_side",
            expected: n,
            got: trade_side.len(),
        });
    }
    if quote_bid_ticks.len() != quote_ask_ticks.len() {
        return Err(AsofError::LengthMismatch {
            what: "quote_ask_ticks",
            expected: quote_bid_ticks.len(),
            got: quote_ask_ticks.len(),
        });
    }
    for i in 0..n {
        let s = trade_side[i];
        if !matches!(s, -1 | 1) {
            return Err(AsofError::InvalidTradeSide { index: i, side: s });
        }
        let q = trade_qty[i];
        if q < 0 {
            return Err(AsofError::NegativeTradeQty { index: i, qty: q });
        }
    }

    let qlen = quote_bid_ticks.len();
    let mut matched = 0u64;
    let mut unmatched = 0u64;
    let mut slip_sum = 0i128;
    let mut notional = 0i128;

    for i in 0..n {
        let q = asof_matches[i];
        if q == ASOF_NO_MATCH {
            unmatched += 1;
            continue;
        }
        let qi = q as usize;
        if qi >= qlen {
            return Err(AsofError::QuoteIndexOutOfRange {
                index: i,
                quote_idx: qi,
                quotes_len: qlen,
            });
        }
        matched += 1;
        let p2 = i128::from(trade_price_ticks[i]) * 2;
        let mid2 = i128::from(quote_bid_ticks[qi]) + i128::from(quote_ask_ticks[qi]);
        let diff = p2 - mid2;
        let qty = i128::from(trade_qty[i]);
        let side = i128::from(trade_side[i]);
        let row_slip = side
            .checked_mul(diff)
            .and_then(|v| v.checked_mul(qty))
            .ok_or(AsofError::ArithmeticOverflow { index: i })?;
        slip_sum = slip_sum
            .checked_add(row_slip)
            .ok_or(AsofError::ArithmeticOverflow { index: i })?;
        let row_notional = i128::from(trade_price_ticks[i])
            .checked_mul(qty)
            .ok_or(AsofError::ArithmeticOverflow { index: i })?;
        notional = notional
            .checked_add(row_notional)
            .ok_or(AsofError::ArithmeticOverflow { index: i })?;
    }

    Ok(TcaTickSummary {
        matched,
        unmatched,
        signed_half_tick_slippage_sum: slip_sum,
        total_notional_ticks: notional,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn naive_asof_reference(
        left_sym: &[u64],
        left_ts: &[i64],
        right_sym: &[u64],
        right_ts: &[i64],
        tol: Option<i64>,
    ) -> Vec<u32> {
        let mut out = vec![ASOF_NO_MATCH; left_ts.len()];
        for i in 0..left_ts.len() {
            let mut best = ASOF_NO_MATCH;
            for j in 0..right_ts.len() {
                if right_sym[j] == left_sym[i] && right_ts[j] <= left_ts[i] {
                    if let Some(t) = tol {
                        if (i128::from(left_ts[i]) - i128::from(right_ts[j])) > i128::from(t) {
                            continue;
                        }
                    }
                    best = j as u32;
                }
            }
            out[i] = best;
        }
        out
    }

    #[test]
    fn asof_interleaved_by_key_and_single_match_naive_oracle_with_ties_gaps_and_extremes() {
        // Interleaved multi-symbol stream with duplicate right timestamps,
        // trades before first quote (zero look-ahead), missing symbol on right,
        // and extreme i64::MIN / i64::MAX values.
        let right_sym_u32 = vec![0u32, 1, 0, 0, 2, 1, 0];
        let right_ts = vec![i64::MIN + 10, 100, 100, 100, 150, 200, i64::MAX - 5];
        let left_sym_u32 = vec![0u32, 1, 0, 3, 2, 1, 0];
        let left_ts = vec![i64::MIN + 10, 50, 100, 120, 150, 250, i64::MAX];

        let right_sym_u64: Vec<u64> = right_sym_u32.iter().map(|&s| u64::from(s)).collect();
        let left_sym_u64: Vec<u64> = left_sym_u32.iter().map(|&s| u64::from(s)).collect();

        for tol in [None, Some(0), Some(5), Some(50), Some(i64::MAX)] {
            let want =
                naive_asof_reference(&left_sym_u64, &left_ts, &right_sym_u64, &right_ts, tol);
            let mut scratch = AsofScratch::with_symbols(4);
            let cap_before = scratch.capacity();
            let mut got = vec![0u32; left_ts.len()];
            asof_join_backward_interleaved(
                &left_sym_u32,
                &left_ts,
                &right_sym_u32,
                &right_ts,
                4,
                tol,
                &mut scratch,
                &mut got,
            )
            .unwrap();
            assert_eq!(got, want, "interleaved mismatch for tol={tol:?}");
            assert_eq!(scratch.capacity(), cap_before, "zero alloc scratch");
            // Explicit zero-lookahead invariant check
            for (i, &m) in got.iter().enumerate() {
                if m != ASOF_NO_MATCH {
                    assert!(right_ts[m as usize] <= left_ts[i]);
                    assert_eq!(right_sym_u32[m as usize], left_sym_u32[i]);
                }
            }
        }

        // Partitioned `(sym, ts)` sorted variant
        let mut r_ord: Vec<usize> = (0..right_ts.len()).collect();
        r_ord.sort_by_key(|&j| (right_sym_u64[j], right_ts[j], j));
        let r_sym_p: Vec<u64> = r_ord.iter().map(|&j| right_sym_u64[j]).collect();
        let r_ts_p: Vec<i64> = r_ord.iter().map(|&j| right_ts[j]).collect();

        let mut l_ord: Vec<usize> = (0..left_ts.len()).collect();
        l_ord.sort_by_key(|&i| (left_sym_u64[i], left_ts[i], i));
        let l_sym_p: Vec<u64> = l_ord.iter().map(|&i| left_sym_u64[i]).collect();
        let l_ts_p: Vec<i64> = l_ord.iter().map(|&i| left_ts[i]).collect();

        for tol in [None, Some(0), Some(5), Some(50)] {
            let want = naive_asof_reference(&l_sym_p, &l_ts_p, &r_sym_p, &r_ts_p, tol);
            let mut got = vec![0u32; l_ts_p.len()];
            asof_join_backward_by_key_sorted(&l_sym_p, &l_ts_p, &r_sym_p, &r_ts_p, tol, &mut got)
                .unwrap();
            assert_eq!(got, want, "by_key_sorted mismatch for tol={tol:?}");
        }

        // Single-series variant
        let s_right = vec![10i64, 20, 20, 40];
        let s_left = vec![5i64, 10, 20, 25, 45];
        let mut s_out = vec![0u32; s_left.len()];
        asof_join_backward_single(&s_left, &s_right, Some(5), &mut s_out).unwrap();
        assert_eq!(s_out, vec![ASOF_NO_MATCH, 0, 2, 2, 3]);
    }

    #[test]
    fn asof_rejects_unsorted_and_invalid_inputs_fail_closed() {
        let mut out = vec![0u32; 2];
        let mut scratch = AsofScratch::with_symbols(4);
        assert_eq!(
            asof_join_backward_single(&[10, 5], &[1, 2], None, &mut out),
            Err(AsofError::UnsortedLeft { index: 1 })
        );
        assert_eq!(
            asof_join_backward_single(&[1, 2], &[10, 5], None, &mut out),
            Err(AsofError::UnsortedRight { index: 1 })
        );
        assert_eq!(
            asof_join_backward_single(&[1, 2], &[1, 2], Some(-1), &mut out),
            Err(AsofError::NegativeTolerance(-1))
        );
        assert_eq!(
            asof_join_backward_interleaved(
                &[0, 5],
                &[10, 20],
                &[0],
                &[5],
                4,
                None,
                &mut scratch,
                &mut out
            ),
            Err(AsofError::SymbolOutOfRange {
                side: "left",
                index: 1,
                sym: 5,
                num_symbols: 4
            })
        );
        assert_eq!(
            asof_join_backward_by_key_sorted(&[2, 1], &[10, 20], &[1], &[5], None, &mut out),
            Err(AsofError::UnsortedLeft { index: 1 })
        );
        // TCA fail-closed validation: invalid side, negative qty, out-of-range match, i128 overflow
        assert_eq!(
            tca_half_tick_slippage(&[ASOF_NO_MATCH], &[100], &[10], &[0], &[99], &[101]),
            Err(AsofError::InvalidTradeSide { index: 0, side: 0 })
        );
        assert_eq!(
            tca_half_tick_slippage(&[ASOF_NO_MATCH], &[100], &[-5], &[1], &[99], &[101]),
            Err(AsofError::NegativeTradeQty { index: 0, qty: -5 })
        );
        assert_eq!(
            tca_half_tick_slippage(&[0], &[100], &[10], &[1], &[], &[]),
            Err(AsofError::QuoteIndexOutOfRange {
                index: 0,
                quote_idx: 0,
                quotes_len: 0
            })
        );
        assert_eq!(
            tca_half_tick_slippage(
                &[0],
                &[i64::MAX],
                &[i64::MAX],
                &[1],
                &[i64::MIN],
                &[i64::MIN]
            ),
            Err(AsofError::ArithmeticOverflow { index: 0 })
        );
    }

    #[test]
    fn asof_randomized_adversarial_parity_and_tca() {
        // Deterministic LCG generator over 16 symbols, 2,000 trades, 8,000 quotes
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = || {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            state
        };
        let n_sym = 16usize;
        let n_quotes = 8_000usize;
        let n_trades = 2_000usize;

        let mut r_sym = Vec::with_capacity(n_quotes);
        let mut r_ts = Vec::with_capacity(n_quotes);
        let mut q_bid = Vec::with_capacity(n_quotes);
        let mut q_ask = Vec::with_capacity(n_quotes);
        let mut t = 1_000_000i64;
        for _ in 0..n_quotes {
            t += (next() % 5) as i64; // frequent ties (0) and small gaps
            r_sym.push((next() % n_sym as u64) as u32);
            r_ts.push(t);
            let bid = 10_000 + (next() % 100) as i64;
            q_bid.push(bid);
            q_ask.push(bid + 2);
        }

        let mut l_sym = Vec::with_capacity(n_trades);
        let mut l_ts = Vec::with_capacity(n_trades);
        let mut t_px = Vec::with_capacity(n_trades);
        let mut t_qty = Vec::with_capacity(n_trades);
        let mut t_side = Vec::with_capacity(n_trades);
        let mut lt = 999_990i64;
        for _ in 0..n_trades {
            lt += (next() % 20) as i64;
            l_sym.push((next() % n_sym as u64) as u32);
            l_ts.push(lt);
            t_px.push(10_050);
            t_qty.push(10);
            t_side.push(if next() & 1 == 0 { 1 } else { -1 });
        }

        let r_sym64: Vec<u64> = r_sym.iter().map(|&s| u64::from(s)).collect();
        let l_sym64: Vec<u64> = l_sym.iter().map(|&s| u64::from(s)).collect();
        let want = naive_asof_reference(&l_sym64, &l_ts, &r_sym64, &r_ts, Some(100));

        let mut scratch = AsofScratch::with_symbols(n_sym);
        let mut got = vec![0u32; n_trades];
        asof_join_backward_interleaved(
            &l_sym,
            &l_ts,
            &r_sym,
            &r_ts,
            n_sym,
            Some(100),
            &mut scratch,
            &mut got,
        )
        .unwrap();
        assert_eq!(got, want);

        let tca = tca_half_tick_slippage(&got, &t_px, &t_qty, &t_side, &q_bid, &q_ask).unwrap();
        assert_eq!(tca.matched + tca.unmatched, n_trades as u64);
        assert!(tca.matched > 0);
    }
}
