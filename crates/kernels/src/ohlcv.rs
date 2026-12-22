//! Fixed-point `i64`/`i128` OHLCV bar aggregation and zero-lookahead rolling
//! time-window VWAP / order-flow imbalance kernels (issue #357 Slice 2).
//!
//! Pure `std`-only, **0 `unsafe`**, **0 external dependencies**, **0 heap
//! allocations** in inner loops when writing into pre-sized caller buffers.
//!
//! All accumulation uses checked `i128` integer arithmetic so rolling windows
//! suffer **zero floating-point cancellation drift** even across millions of
//! ticks, and every input invariant (monotonic timestamps, `bar_width_ns > 0`,
//! `window_ns >= 0`, `qty >= 0`, `side ∈ {-1, +1}`, overflow) is enforced
//! fail-closed.

use std::fmt;

/// Fail-closed validation and arithmetic errors for OHLCV & rolling VWAP kernels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OhlcvError {
    LengthMismatch {
        what: &'static str,
        expected: usize,
        got: usize,
    },
    NonPositiveBarWidth(i64),
    NegativeWindow(i64),
    UnsortedTimestamps {
        index: usize,
    },
    NegativeTradeQty {
        index: usize,
        qty: i64,
    },
    InvalidTradeSide {
        index: usize,
        side: i8,
    },
    BucketOutOfRange {
        index: usize,
    },
    ArithmeticOverflow {
        index: usize,
    },
}

impl fmt::Display for OhlcvError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LengthMismatch {
                what,
                expected,
                got,
            } => write!(
                f,
                "ohlcv length mismatch for {what}: expected {expected}, got {got}"
            ),
            Self::NonPositiveBarWidth(w) => write!(f, "ohlcv bar_width_ns must be > 0, got {w}"),
            Self::NegativeWindow(w) => write!(f, "rolling window_ns must be >= 0, got {w}"),
            Self::UnsortedTimestamps { index } => {
                write!(f, "ohlcv timestamps violate monotonic order at row {index}")
            }
            Self::NegativeTradeQty { index, qty } => {
                write!(f, "ohlcv qty[{index}] must be >= 0, got {qty}")
            }
            Self::InvalidTradeSide { index, side } => write!(
                f,
                "ohlcv side[{index}] must be +1 (buy) or -1 (sell), got {side}"
            ),
            Self::BucketOutOfRange { index } => {
                write!(f, "ohlcv bucket_start_ns underflowed i64 at row {index}")
            }
            Self::ArithmeticOverflow { index } => {
                write!(f, "ohlcv i128 arithmetic overflow at row {index}")
            }
        }
    }
}

impl std::error::Error for OhlcvError {}

/// Exact fixed-point OHLCV + VWAP + order-flow bar over integer-tick prices.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OhlcvBar {
    /// Euclidean floor-aligned bucket start timestamp in nanoseconds.
    pub bucket_start_ns: i64,
    pub open_ticks: i64,
    pub high_ticks: i64,
    pub low_ticks: i64,
    pub close_ticks: i64,
    /// Total traded volume (`sum(qty)`).
    pub volume: i128,
    /// Buy-initiated volume (`sum(qty)` where `side == +1`).
    pub buy_volume: i128,
    /// Sell-initiated volume (`sum(qty)` where `side == -1`).
    pub sell_volume: i128,
    /// Exact VWAP numerator (`sum(price_ticks * qty)`).
    pub vwap_num: i128,
    /// Number of trade ticks in this bar.
    pub trade_count: u64,
}

impl OhlcvBar {
    /// Exact order-flow imbalance (`buy_volume - sell_volume`).
    #[inline]
    pub fn order_flow_imbalance(&self) -> i128 {
        self.buy_volume - self.sell_volume
    }

    /// Floating-point VWAP in ticks (`None` when `volume == 0`).
    #[inline]
    pub fn vwap_ticks_f64(&self) -> Option<f64> {
        if self.volume == 0 {
            None
        } else {
            Some(self.vwap_num as f64 / self.volume as f64)
        }
    }
}

fn validate_tick_inputs(
    ts_ns: &[i64],
    price_ticks: &[i64],
    qty: &[i64],
    side: &[i8],
) -> Result<(), OhlcvError> {
    let n = ts_ns.len();
    if price_ticks.len() != n {
        return Err(OhlcvError::LengthMismatch {
            what: "price_ticks",
            expected: n,
            got: price_ticks.len(),
        });
    }
    if qty.len() != n {
        return Err(OhlcvError::LengthMismatch {
            what: "qty",
            expected: n,
            got: qty.len(),
        });
    }
    if side.len() != n {
        return Err(OhlcvError::LengthMismatch {
            what: "side",
            expected: n,
            got: side.len(),
        });
    }
    for i in 0..n {
        if i > 0 && ts_ns[i] < ts_ns[i - 1] {
            return Err(OhlcvError::UnsortedTimestamps { index: i });
        }
        if qty[i] < 0 {
            return Err(OhlcvError::NegativeTradeQty {
                index: i,
                qty: qty[i],
            });
        }
        if !matches!(side[i], -1 | 1) {
            return Err(OhlcvError::InvalidTradeSide {
                index: i,
                side: side[i],
            });
        }
    }
    Ok(())
}

#[inline]
fn floor_bucket_start(ts: i64, width: i64, index: usize) -> Result<i64, OhlcvError> {
    let w = i128::from(width);
    let b = i128::from(ts).div_euclid(w) * w;
    i64::try_from(b).map_err(|_| OhlcvError::BucketOutOfRange { index })
}

/// Aggregate sorted trade ticks into Euclidean floor-aligned fixed-point
/// [`OhlcvBar`] buckets in a single `O(N)` pass.
///
/// Writes into caller-owned `out` (`out.clear()` first); **0 heap allocations**
/// when `out.capacity() >= resulting_bars`.
pub fn aggregate_ohlcv_bars_into(
    ts_ns: &[i64],
    price_ticks: &[i64],
    qty: &[i64],
    side: &[i8],
    bar_width_ns: i64,
    out: &mut Vec<OhlcvBar>,
) -> Result<(), OhlcvError> {
    if bar_width_ns <= 0 {
        return Err(OhlcvError::NonPositiveBarWidth(bar_width_ns));
    }
    validate_tick_inputs(ts_ns, price_ticks, qty, side)?;
    out.clear();
    if ts_ns.is_empty() {
        return Ok(());
    }

    let first_bucket = floor_bucket_start(ts_ns[0], bar_width_ns, 0)?;
    let q0 = i128::from(qty[0]);
    let p0 = price_ticks[0];
    let vn0 = i128::from(p0)
        .checked_mul(q0)
        .ok_or(OhlcvError::ArithmeticOverflow { index: 0 })?;
    let mut cur = OhlcvBar {
        bucket_start_ns: first_bucket,
        open_ticks: p0,
        high_ticks: p0,
        low_ticks: p0,
        close_ticks: p0,
        volume: q0,
        buy_volume: if side[0] == 1 { q0 } else { 0 },
        sell_volume: if side[0] == -1 { q0 } else { 0 },
        vwap_num: vn0,
        trade_count: 1,
    };

    for i in 1..ts_ns.len() {
        let b = floor_bucket_start(ts_ns[i], bar_width_ns, i)?;
        let p = price_ticks[i];
        let q = i128::from(qty[i]);
        let vn = i128::from(p)
            .checked_mul(q)
            .ok_or(OhlcvError::ArithmeticOverflow { index: i })?;

        if b == cur.bucket_start_ns {
            if p > cur.high_ticks {
                cur.high_ticks = p;
            }
            if p < cur.low_ticks {
                cur.low_ticks = p;
            }
            cur.close_ticks = p;
            cur.volume = match cur.volume.checked_add(q) {
                Some(v) => v,
                None => {
                    out.clear();
                    return Err(OhlcvError::ArithmeticOverflow { index: i });
                }
            };
            let buy_add = if side[i] == 1 { q } else { 0 };
            let sell_add = q - buy_add;
            cur.buy_volume = match cur.buy_volume.checked_add(buy_add) {
                Some(v) => v,
                None => {
                    out.clear();
                    return Err(OhlcvError::ArithmeticOverflow { index: i });
                }
            };
            cur.sell_volume = match cur.sell_volume.checked_add(sell_add) {
                Some(v) => v,
                None => {
                    out.clear();
                    return Err(OhlcvError::ArithmeticOverflow { index: i });
                }
            };
            cur.vwap_num = match cur.vwap_num.checked_add(vn) {
                Some(v) => v,
                None => {
                    out.clear();
                    return Err(OhlcvError::ArithmeticOverflow { index: i });
                }
            };
            cur.trade_count += 1;
        } else {
            out.push(cur);
            cur = OhlcvBar {
                bucket_start_ns: b,
                open_ticks: p,
                high_ticks: p,
                low_ticks: p,
                close_ticks: p,
                volume: q,
                buy_volume: if side[i] == 1 { q } else { 0 },
                sell_volume: if side[i] == -1 { q } else { 0 },
                vwap_num: vn,
                trade_count: 1,
            };
        }
    }
    out.push(cur);
    Ok(())
}

/// Zero-lookahead, drift-free sliding time-window VWAP & order-flow imbalance
/// over `[ts_ns[i] - window_ns, ts_ns[i]]` (inclusive both ends).
///
/// Single-pass `O(N)` two-pointer scan with **0 heap allocations** and exact
/// checked `i128` running sums (zero floating-point cancellation drift).
#[allow(clippy::too_many_arguments)]
pub fn rolling_vwap_fixed_window(
    ts_ns: &[i64],
    price_ticks: &[i64],
    qty: &[i64],
    side: &[i8],
    window_ns: i64,
    out_vwap_num: &mut [i128],
    out_volume: &mut [i128],
    out_ofi: &mut [i128],
) -> Result<(), OhlcvError> {
    if window_ns < 0 {
        return Err(OhlcvError::NegativeWindow(window_ns));
    }
    let n = ts_ns.len();
    if out_vwap_num.len() != n {
        return Err(OhlcvError::LengthMismatch {
            what: "out_vwap_num",
            expected: n,
            got: out_vwap_num.len(),
        });
    }
    if out_volume.len() != n {
        return Err(OhlcvError::LengthMismatch {
            what: "out_volume",
            expected: n,
            got: out_volume.len(),
        });
    }
    if out_ofi.len() != n {
        return Err(OhlcvError::LengthMismatch {
            what: "out_ofi",
            expected: n,
            got: out_ofi.len(),
        });
    }
    validate_tick_inputs(ts_ns, price_ticks, qty, side)?;

    let w128 = i128::from(window_ns);
    let mut left = 0usize;
    let mut sum_vn = 0i128;
    let mut sum_vol = 0i128;
    let mut sum_ofi = 0i128;

    for i in 0..n {
        let ti = i128::from(ts_ns[i]);
        // Evict ticks strictly older than `ti - window_ns` before adding tick `i`
        // so running totals stay minimal and never suffer false overflow.
        while left < i && (ti - i128::from(ts_ns[left])) > w128 {
            let ql = i128::from(qty[left]);
            let vnl = i128::from(price_ticks[left]) * ql;
            let ofil = i128::from(side[left]) * ql;
            sum_vn = sum_vn
                .checked_sub(vnl)
                .ok_or(OhlcvError::ArithmeticOverflow { index: i })?;
            sum_vol = sum_vol
                .checked_sub(ql)
                .ok_or(OhlcvError::ArithmeticOverflow { index: i })?;
            sum_ofi = sum_ofi
                .checked_sub(ofil)
                .ok_or(OhlcvError::ArithmeticOverflow { index: i })?;
            left += 1;
        }
        let qi = i128::from(qty[i]);
        let vni = i128::from(price_ticks[i])
            .checked_mul(qi)
            .ok_or(OhlcvError::ArithmeticOverflow { index: i })?;
        let ofii = i128::from(side[i]) * qi;

        sum_vn = sum_vn
            .checked_add(vni)
            .ok_or(OhlcvError::ArithmeticOverflow { index: i })?;
        sum_vol = sum_vol
            .checked_add(qi)
            .ok_or(OhlcvError::ArithmeticOverflow { index: i })?;
        sum_ofi = sum_ofi
            .checked_add(ofii)
            .ok_or(OhlcvError::ArithmeticOverflow { index: i })?;

        out_vwap_num[i] = sum_vn;
        out_volume[i] = sum_vol;
        out_ofi[i] = sum_ofi;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ohlcv_bars_and_rolling_vwap_match_naive_oracle_with_ties_and_negative_ts() {
        // Includes negative timestamps (Euclidean floor division), duplicate timestamps,
        // empty gaps between bars, zero-qty tick, and both buy/sell sides.
        let ts = vec![-150i64, -100, -100, -1, 0, 50, 100, 100, 350];
        let px = vec![100i64, 105, 95, 110, 120, 115, 130, 125, 140];
        let qty = vec![10i64, 20, 0, 5, 15, 10, 30, 10, 25];
        let side = vec![1i8, -1, 1, 1, -1, 1, 1, -1, -1];

        let mut bars = Vec::with_capacity(8);
        let cap0 = bars.capacity();
        aggregate_ohlcv_bars_into(&ts, &px, &qty, &side, 100, &mut bars).unwrap();
        assert_eq!(bars.capacity(), cap0, "0 alloc when pre-sized");

        // Expected buckets: -200 ([-150]), -100 ([-100,-100,-1]), 0 ([0,50]), 100 ([100,100]), 300 ([350])
        assert_eq!(bars.len(), 5);
        assert_eq!(bars[0].bucket_start_ns, -200);
        assert_eq!(bars[0].open_ticks, 100);
        assert_eq!(bars[0].vwap_num, 1_000);
        assert_eq!(bars[1].bucket_start_ns, -100);
        assert_eq!(
            (
                bars[1].open_ticks,
                bars[1].high_ticks,
                bars[1].low_ticks,
                bars[1].close_ticks
            ),
            (105, 110, 95, 110)
        );
        assert_eq!(bars[1].volume, 25);
        assert_eq!(bars[1].buy_volume, 5);
        assert_eq!(bars[1].sell_volume, 20);
        assert_eq!(bars[1].order_flow_imbalance(), -15);
        assert_eq!(bars[1].vwap_num, 105 * 20 + 110 * 5);
        assert_eq!(bars[1].trade_count, 3);
        assert_eq!(bars[4].bucket_start_ns, 300);

        // Rolling VWAP over window_ns = 0, 100, 500 against naive O(N^2) oracle
        for w in [0i64, 50, 100, 500] {
            let mut got_vn = vec![0i128; ts.len()];
            let mut got_vol = vec![0i128; ts.len()];
            let mut got_ofi = vec![0i128; ts.len()];
            rolling_vwap_fixed_window(
                &ts,
                &px,
                &qty,
                &side,
                w,
                &mut got_vn,
                &mut got_vol,
                &mut got_ofi,
            )
            .unwrap();

            for i in 0..ts.len() {
                let mut exp_vn = 0i128;
                let mut exp_vol = 0i128;
                let mut exp_ofi = 0i128;
                for j in 0..=i {
                    if (i128::from(ts[i]) - i128::from(ts[j])) <= i128::from(w) {
                        exp_vn += i128::from(px[j]) * i128::from(qty[j]);
                        exp_vol += i128::from(qty[j]);
                        exp_ofi += i128::from(side[j]) * i128::from(qty[j]);
                    }
                }
                assert_eq!(got_vn[i], exp_vn, "vn mismatch w={w} i={i}");
                assert_eq!(got_vol[i], exp_vol, "vol mismatch w={w} i={i}");
                assert_eq!(got_ofi[i], exp_ofi, "ofi mismatch w={w} i={i}");
            }
        }
    }

    #[test]
    fn ohlcv_and_rolling_reject_invalid_inputs_fail_closed() {
        let mut bars = Vec::new();
        assert_eq!(
            aggregate_ohlcv_bars_into(&[1], &[10], &[1], &[1], 0, &mut bars),
            Err(OhlcvError::NonPositiveBarWidth(0))
        );
        assert_eq!(
            aggregate_ohlcv_bars_into(&[10, 5], &[1, 2], &[1, 1], &[1, 1], 10, &mut bars),
            Err(OhlcvError::UnsortedTimestamps { index: 1 })
        );
        assert_eq!(
            aggregate_ohlcv_bars_into(&[1], &[10], &[-1], &[1], 10, &mut bars),
            Err(OhlcvError::NegativeTradeQty { index: 0, qty: -1 })
        );
        assert_eq!(
            aggregate_ohlcv_bars_into(&[1], &[10], &[1], &[0], 10, &mut bars),
            Err(OhlcvError::InvalidTradeSide { index: 0, side: 0 })
        );
        // i64::MIN with bar_width_ns = 10 -> floor bucket is below i64::MIN!
        assert_eq!(
            aggregate_ohlcv_bars_into(&[i64::MIN], &[10], &[1], &[1], 10, &mut bars),
            Err(OhlcvError::BucketOutOfRange { index: 0 })
        );
        let mut vn = vec![0i128; 1];
        let mut vol = vec![0i128; 1];
        let mut ofi = vec![0i128; 1];
        assert_eq!(
            rolling_vwap_fixed_window(&[1], &[10], &[1], &[1], -1, &mut vn, &mut vol, &mut ofi),
            Err(OhlcvError::NegativeWindow(-1))
        );
    }

    #[test]
    fn ohlcv_and_rolling_checked_i128_overflow() {
        let ts = vec![10i64, 10, 10];
        let px = vec![i64::MAX, i64::MAX, i64::MAX];
        let qty = vec![i64::MAX, i64::MAX, i64::MAX];
        let side = vec![1i8, 1, 1];
        let mut bars = Vec::new();
        assert_eq!(
            aggregate_ohlcv_bars_into(&ts, &px, &qty, &side, 100, &mut bars),
            Err(OhlcvError::ArithmeticOverflow { index: 2 })
        );
        let mut vn = vec![0i128; 3];
        let mut vol = vec![0i128; 3];
        let mut ofi = vec![0i128; 3];
        assert_eq!(
            rolling_vwap_fixed_window(&ts, &px, &qty, &side, 100, &mut vn, &mut vol, &mut ofi),
            Err(OhlcvError::ArithmeticOverflow { index: 2 })
        );

        // Regression test for P0 eviction subtraction overflow with mixed-sign prices:
        let ts_e = vec![0i64, 1, 10, 10, 10, 10, 100];
        let px_e = vec![
            i64::MIN,
            i64::MIN,
            i64::MAX,
            i64::MAX,
            i64::MAX,
            i64::MAX,
            0,
        ];
        let qty_e = vec![
            i64::MAX,
            i64::MAX,
            i64::MAX,
            i64::MAX,
            i64::MAX,
            i64::MAX,
            0,
        ];
        let side_e = vec![1i8; 7];
        let mut vn_e = vec![0i128; 7];
        let mut vol_e = vec![0i128; 7];
        let mut ofi_e = vec![0i128; 7];
        assert_eq!(
            rolling_vwap_fixed_window(
                &ts_e, &px_e, &qty_e, &side_e, 90, &mut vn_e, &mut vol_e, &mut ofi_e
            ),
            Err(OhlcvError::ArithmeticOverflow { index: 6 })
        );
    }
}
