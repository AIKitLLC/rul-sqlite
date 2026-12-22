//! Zero-allocation sliding-window in-memory SoA ring frames for live market
//! data & hot regime lookup (issue #357 Slice 2).
//!
//! Pure `std`-only, **0 `unsafe`**, **0 external dependencies**, **0 heap
//! allocations** after construction.
//!
//! - [`TickRingFrame`]: fixed-capacity circular SoA tick buffer maintaining
//!   exact `O(1)` checked `i128` running VWAP and order-flow imbalance across
//!   arbitrary wraparounds with **zero drift**.
//! - [`VectorRingFrame`]: fixed-capacity circular row-major `f32` feature-vector
//!   buffer with zero-alloc single-thread exact `f64` top-`k` nearest-regime
//!   lookup (`L2Squared` or `Cosine`).

use std::cmp::Ordering;
use std::fmt;

/// Fail-closed validation & arithmetic errors for sliding-window ring frames.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RingError {
    ZeroCapacity,
    ZeroDim,
    DimMismatch { expected: usize, got: usize },
    NonFinite { index: usize },
    OutOfOrderTimestamp { prev: i64, got: i64 },
    NegativeQty(i64),
    InvalidSide(i8),
    ArithmeticOverflow,
}

impl fmt::Display for RingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ZeroCapacity => write!(f, "ring capacity must be >= 1"),
            Self::ZeroDim => write!(f, "vector ring dim must be >= 1"),
            Self::DimMismatch { expected, got } => {
                write!(
                    f,
                    "vector ring dim mismatch: expected {expected}, got {got}"
                )
            }
            Self::NonFinite { index } => {
                write!(f, "vector ring non-finite component at index {index}")
            }
            Self::OutOfOrderTimestamp { prev, got } => write!(
                f,
                "ring timestamp {got} < previous timestamp {prev} (monotonic required)"
            ),
            Self::NegativeQty(q) => write!(f, "tick ring qty must be >= 0, got {q}"),
            Self::InvalidSide(s) => {
                write!(f, "tick ring side must be +1 (buy) or -1 (sell), got {s}")
            }
            Self::ArithmeticOverflow => write!(f, "ring arithmetic overflow"),
        }
    }
}

impl std::error::Error for RingError {}

/// One tick stored inside [`TickRingFrame`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RingTick {
    pub ts_ns: i64,
    pub price_ticks: i64,
    pub qty: i64,
    pub side: i8,
}

/// Fixed-capacity zero-allocation SoA sliding-window tick buffer with exact
/// `O(1)` checked `i128` running VWAP & order-flow imbalance.
#[derive(Clone, Debug)]
pub struct TickRingFrame {
    cap: usize,
    head: usize, // next write slot
    len: usize,
    last_ts_ns: Option<i64>,
    ts_ns: Vec<i64>,
    price_ticks: Vec<i64>,
    qty: Vec<i64>,
    side: Vec<i8>,
    volume: i128,
    buy_volume: i128,
    sell_volume: i128,
    vwap_num: i128,
}

impl TickRingFrame {
    /// Pre-allocate a fixed-capacity SoA ring buffer (`capacity >= 1`).
    /// No further heap allocations occur during [`TickRingFrame::push`].
    pub fn new(capacity: usize) -> Result<Self, RingError> {
        if capacity == 0 {
            return Err(RingError::ZeroCapacity);
        }
        Ok(Self {
            cap: capacity,
            head: 0,
            len: 0,
            last_ts_ns: None,
            ts_ns: vec![0; capacity],
            price_ticks: vec![0; capacity],
            qty: vec![0; capacity],
            side: vec![0; capacity],
            volume: 0,
            buy_volume: 0,
            sell_volume: 0,
            vwap_num: 0,
        })
    }

    /// Push one tick in `O(1)` with **0 heap allocations**, overwriting the oldest
    /// tick once full. Fail-closed: any validation or overflow error leaves the
    /// ring completely unmodified.
    pub fn push(
        &mut self,
        ts_ns: i64,
        price_ticks: i64,
        qty: i64,
        side: i8,
    ) -> Result<(), RingError> {
        if qty < 0 {
            return Err(RingError::NegativeQty(qty));
        }
        if !matches!(side, -1 | 1) {
            return Err(RingError::InvalidSide(side));
        }
        if let Some(prev) = self.last_ts_ns {
            if ts_ns < prev {
                return Err(RingError::OutOfOrderTimestamp { prev, got: ts_ns });
            }
        }

        let new_q = i128::from(qty);
        let new_vn = i128::from(price_ticks)
            .checked_mul(new_q)
            .ok_or(RingError::ArithmeticOverflow)?;
        let new_buy = if side == 1 { new_q } else { 0 };
        let new_sell = new_q - new_buy;

        let (next_vol, next_buy, next_sell, next_vn) = if self.len == self.cap {
            let old_q = i128::from(self.qty[self.head]);
            let old_vn = i128::from(self.price_ticks[self.head]) * old_q;
            let old_buy = if self.side[self.head] == 1 { old_q } else { 0 };
            let old_sell = old_q - old_buy;
            // `new_vn - old_vn` is mathematically guaranteed to fit in `i128`
            // (|new_vn|, |old_vn| <= 2^126), preventing false transient overflow
            // when evicting opposite-sign or equal-value ticks.
            let next_vol = self
                .volume
                .checked_add(new_q - old_q)
                .ok_or(RingError::ArithmeticOverflow)?;
            let next_buy = self
                .buy_volume
                .checked_add(new_buy - old_buy)
                .ok_or(RingError::ArithmeticOverflow)?;
            let next_sell = self
                .sell_volume
                .checked_add(new_sell - old_sell)
                .ok_or(RingError::ArithmeticOverflow)?;
            let next_vn = self
                .vwap_num
                .checked_add(new_vn - old_vn)
                .ok_or(RingError::ArithmeticOverflow)?;
            (next_vol, next_buy, next_sell, next_vn)
        } else {
            let next_vol = self
                .volume
                .checked_add(new_q)
                .ok_or(RingError::ArithmeticOverflow)?;
            let next_buy = self
                .buy_volume
                .checked_add(new_buy)
                .ok_or(RingError::ArithmeticOverflow)?;
            let next_sell = self
                .sell_volume
                .checked_add(new_sell)
                .ok_or(RingError::ArithmeticOverflow)?;
            let next_vn = self
                .vwap_num
                .checked_add(new_vn)
                .ok_or(RingError::ArithmeticOverflow)?;
            (next_vol, next_buy, next_sell, next_vn)
        };

        // Commit atomically after all checked math succeeds.
        self.ts_ns[self.head] = ts_ns;
        self.price_ticks[self.head] = price_ticks;
        self.qty[self.head] = qty;
        self.side[self.head] = side;
        self.head += 1;
        if self.head == self.cap {
            self.head = 0;
        }
        if self.len < self.cap {
            self.len += 1;
        }
        self.last_ts_ns = Some(ts_ns);
        self.volume = next_vol;
        self.buy_volume = next_buy;
        self.sell_volume = next_sell;
        self.vwap_num = next_vn;
        Ok(())
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }
    #[inline]
    pub fn capacity(&self) -> usize {
        self.cap
    }
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
    #[inline]
    pub fn is_full(&self) -> bool {
        self.len == self.cap
    }
    #[inline]
    pub fn volume(&self) -> i128 {
        self.volume
    }
    #[inline]
    pub fn buy_volume(&self) -> i128 {
        self.buy_volume
    }
    #[inline]
    pub fn sell_volume(&self) -> i128 {
        self.sell_volume
    }
    #[inline]
    pub fn order_flow_imbalance(&self) -> i128 {
        self.buy_volume - self.sell_volume
    }
    #[inline]
    pub fn vwap_num(&self) -> i128 {
        self.vwap_num
    }
    #[inline]
    pub fn vwap_ticks_f64(&self) -> Option<f64> {
        if self.volume == 0 {
            None
        } else {
            Some(self.vwap_num as f64 / self.volume as f64)
        }
    }

    /// Return the `chronological_idx`-th live tick (`0` = oldest, `len - 1` = newest).
    pub fn get_chronological(&self, chronological_idx: usize) -> Option<RingTick> {
        if chronological_idx >= self.len {
            return None;
        }
        let start = if self.len == self.cap { self.head } else { 0 };
        let slot = (start + chronological_idx) % self.cap;
        Some(RingTick {
            ts_ns: self.ts_ns[slot],
            price_ticks: self.price_ticks[slot],
            qty: self.qty[slot],
            side: self.side[slot],
        })
    }

    pub fn oldest(&self) -> Option<RingTick> {
        self.get_chronological(0)
    }

    pub fn latest(&self) -> Option<RingTick> {
        if self.len == 0 {
            None
        } else {
            self.get_chronological(self.len - 1)
        }
    }

    /// Recompute `(volume, buy_volume, sell_volume, vwap_num)` from scratch over
    /// the live ring slots (audit/parity verification helper; uses `wrapping_add`
    /// for `vn` so intermediate chronological orderings of valid mixed-sign sums
    /// never suffer transient overflow).
    pub fn recompute_exact(&self) -> (i128, i128, i128, i128) {
        let mut vol = 0i128;
        let mut buy = 0i128;
        let mut sell = 0i128;
        let mut vn = 0i128;
        for i in 0..self.len {
            let t = self.get_chronological(i).unwrap();
            let q = i128::from(t.qty);
            vol += q;
            if t.side == 1 {
                buy += q;
            } else {
                sell += q;
            }
            vn = vn.wrapping_add(i128::from(t.price_ticks) * q);
        }
        (vol, buy, sell, vn)
    }

    /// Allocated backing storage in bytes (constant across lifetime).
    pub fn capacity_bytes(&self) -> usize {
        self.ts_ns.capacity() * std::mem::size_of::<i64>()
            + self.price_ticks.capacity() * std::mem::size_of::<i64>()
            + self.qty.capacity() * std::mem::size_of::<i64>()
            + self.side.capacity() * std::mem::size_of::<i8>()
    }
}

/// One exact neighbor hit returned by [`VectorRingFrame::nearest_k_exact_into`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RingNeighbor {
    pub id: u64,
    pub ts_ns: i64,
    /// Chronological position inside the live ring (`0` = oldest, `len - 1` = newest).
    pub chronological_pos: usize,
    pub distance: f64,
}

#[inline]
fn ring_neighbor_cmp(a: &RingNeighbor, b: &RingNeighbor) -> Ordering {
    a.distance
        .total_cmp(&b.distance)
        .then(a.chronological_pos.cmp(&b.chronological_pos))
}

/// Fixed-capacity zero-allocation sliding-window `f32` feature-vector ring
/// buffer for low-jitter live market-regime analog lookup (`0` heap allocs after
/// [`VectorRingFrame::new`]).
#[derive(Clone, Debug)]
pub struct VectorRingFrame {
    cap: usize,
    dim: usize,
    head: usize,
    len: usize,
    last_ts_ns: Option<i64>,
    ids: Vec<u64>,
    ts_ns: Vec<i64>,
    /// Flat row-major `cap * dim` buffer.
    data: Vec<f32>,
}

impl VectorRingFrame {
    pub fn new(capacity: usize, dim: usize) -> Result<Self, RingError> {
        if capacity == 0 {
            return Err(RingError::ZeroCapacity);
        }
        if dim == 0 {
            return Err(RingError::ZeroDim);
        }
        let total = capacity
            .checked_mul(dim)
            .ok_or(RingError::ArithmeticOverflow)?;
        Ok(Self {
            cap: capacity,
            dim,
            head: 0,
            len: 0,
            last_ts_ns: None,
            ids: vec![0; capacity],
            ts_ns: vec![0; capacity],
            data: vec![0.0; total],
        })
    }

    /// Push one market-state feature vector with **0 heap allocations**.
    /// Fail-closed on dim mismatch, non-finite float, or out-of-order timestamp.
    pub fn push(&mut self, id: u64, ts_ns: i64, vector: &[f32]) -> Result<(), RingError> {
        if vector.len() != self.dim {
            return Err(RingError::DimMismatch {
                expected: self.dim,
                got: vector.len(),
            });
        }
        for (i, &v) in vector.iter().enumerate() {
            if !v.is_finite() {
                return Err(RingError::NonFinite { index: i });
            }
        }
        if let Some(prev) = self.last_ts_ns {
            if ts_ns < prev {
                return Err(RingError::OutOfOrderTimestamp { prev, got: ts_ns });
            }
        }
        let off = self.head * self.dim;
        self.data[off..off + self.dim].copy_from_slice(vector);
        self.ids[self.head] = id;
        self.ts_ns[self.head] = ts_ns;
        self.head += 1;
        if self.head == self.cap {
            self.head = 0;
        }
        if self.len < self.cap {
            self.len += 1;
        }
        self.last_ts_ns = Some(ts_ns);
        Ok(())
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }
    #[inline]
    pub fn capacity(&self) -> usize {
        self.cap
    }
    #[inline]
    pub fn dim(&self) -> usize {
        self.dim
    }
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
    pub fn capacity_bytes(&self) -> usize {
        self.ids.capacity() * std::mem::size_of::<u64>()
            + self.ts_ns.capacity() * std::mem::size_of::<i64>()
            + self.data.capacity() * std::mem::size_of::<f32>()
    }

    /// Zero-allocation deterministic single-thread exact `f64` top-`k` search
    /// over the live ring window (`cosine = false` => squared L2, `cosine = true`
    /// => Cosine distance `1 - cos(theta)`, returning `1.0` when either vector is
    /// zero-norm, matching `rulite-index` exact semantics bit-for-bit).
    ///
    /// Performs **0 heap allocations** when `out.capacity() >= k`.
    pub fn nearest_k_exact_into(
        &self,
        query: &[f32],
        k: usize,
        cosine: bool,
        out: &mut Vec<RingNeighbor>,
    ) -> Result<(), RingError> {
        if query.len() != self.dim {
            return Err(RingError::DimMismatch {
                expected: self.dim,
                got: query.len(),
            });
        }
        for (i, &v) in query.iter().enumerate() {
            if !v.is_finite() {
                return Err(RingError::NonFinite { index: i });
            }
        }
        out.clear();
        if k == 0 || self.len == 0 {
            return Ok(());
        }

        let q_norm = if cosine {
            let mut n2 = 0.0f64;
            for &x in query {
                let xf = x as f64;
                n2 += xf * xf;
            }
            n2.sqrt()
        } else {
            0.0
        };

        let start = if self.len == self.cap { self.head } else { 0 };
        let dim = self.dim;
        let mut worst_dist = f64::INFINITY;

        for pos in 0..self.len {
            let slot = (start + pos) % self.cap;
            let row = &self.data[slot * dim..(slot + 1) * dim];
            let dist = if !cosine {
                // Exact f64 squared L2 with fast partial cutoff once `out.len() == k`
                let mut acc = 0.0f64;
                let mut early = false;
                let mut d = 0usize;
                while d < dim {
                    let end = (d + 32).min(dim);
                    for j in d..end {
                        let diff = row[j] as f64 - query[j] as f64;
                        acc += diff * diff;
                    }
                    if out.len() == k && acc > worst_dist {
                        early = true;
                        break;
                    }
                    d = end;
                }
                if early {
                    continue;
                }
                acc
            } else if q_norm == 0.0 {
                1.0
            } else {
                let mut dot = 0.0f64;
                let mut r2 = 0.0f64;
                for j in 0..dim {
                    let rf = row[j] as f64;
                    let qf = query[j] as f64;
                    dot += rf * qf;
                    r2 += rf * rf;
                }
                if r2 == 0.0 {
                    1.0
                } else {
                    1.0 - dot / (r2.sqrt() * q_norm)
                }
            };

            let cand = RingNeighbor {
                id: self.ids[slot],
                ts_ns: self.ts_ns[slot],
                chronological_pos: pos,
                distance: dist,
            };
            if out.len() < k {
                out.push(cand);
                // Keep `out` sorted ascending by `(distance, chronological_pos)`.
                let mut idx = out.len() - 1;
                while idx > 0 && ring_neighbor_cmp(&out[idx], &out[idx - 1]) == Ordering::Less {
                    out.swap(idx, idx - 1);
                    idx -= 1;
                }
                if out.len() == k {
                    worst_dist = out[k - 1].distance;
                }
            } else if ring_neighbor_cmp(&cand, &out[k - 1]) == Ordering::Less {
                out[k - 1] = cand;
                let mut idx = k - 1;
                while idx > 0 && ring_neighbor_cmp(&out[idx], &out[idx - 1]) == Ordering::Less {
                    out.swap(idx, idx - 1);
                    idx -= 1;
                }
                worst_dist = out[k - 1].distance;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tick_ring_zero_drift_across_10000_wraparounds_and_fail_closed() {
        let mut ring = TickRingFrame::new(64).unwrap();
        let cap0 = ring.capacity_bytes();
        let mut state = 0x1234_5678_9ABC_DEF0u64;
        let mut next = || {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            state
        };

        let mut ts = 1_700_000_000_000_000_000i64;
        for step in 0..10_000usize {
            ts += (next() % 100) as i64;
            let px = 10_000 + (next() % 5_000) as i64 - 2_500;
            let qty = (next() % 500) as i64;
            let side = if next() & 1 == 0 { 1 } else { -1 };
            ring.push(ts, px, qty, side).unwrap();
            if step % 97 == 0 || step >= 9_950 {
                let (rv, rb, rs, rvn) = ring.recompute_exact();
                assert_eq!(ring.volume(), rv, "volume drift at step {step}");
                assert_eq!(ring.buy_volume(), rb, "buy drift at step {step}");
                assert_eq!(ring.sell_volume(), rs, "sell drift at step {step}");
                assert_eq!(ring.vwap_num(), rvn, "vwap_num drift at step {step}");
            }
        }
        assert_eq!(ring.len(), 64);
        assert!(ring.is_full());
        assert_eq!(ring.capacity_bytes(), cap0, "0 allocs across 10k pushes");

        // Fail-closed errors must NOT mutate ring state!
        let snap = (ring.volume(), ring.vwap_num(), ring.latest());
        assert_eq!(
            ring.push(ts - 1, 100, 10, 1),
            Err(RingError::OutOfOrderTimestamp {
                prev: ts,
                got: ts - 1
            })
        );
        assert_eq!(ring.push(ts, 100, -1, 1), Err(RingError::NegativeQty(-1)));
        assert_eq!(ring.push(ts, 100, 10, 0), Err(RingError::InvalidSide(0)));
        assert_eq!((ring.volume(), ring.vwap_num(), ring.latest()), snap);

        // Regression test for P0 eviction subtraction overflow with mixed-sign prices:
        let mut r6 = TickRingFrame::new(6).unwrap();
        r6.push(0, i64::MIN, i64::MAX, 1).unwrap();
        r6.push(1, i64::MIN, i64::MAX, 1).unwrap();
        for k in 0..4 {
            r6.push(10 + k, i64::MAX, i64::MAX, 1).unwrap();
        }
        let snap6 = (r6.volume(), r6.vwap_num(), r6.latest());
        assert_eq!(r6.push(100, 0, 0, 1), Err(RingError::ArithmeticOverflow));
        assert_eq!((r6.volume(), r6.vwap_num(), r6.latest()), snap6);
        r6.push(100, i64::MIN, i64::MAX, 1).unwrap();
        assert_eq!(r6.vwap_num(), snap6.1);
        assert_eq!(r6.recompute_exact().3, r6.vwap_num());
    }

    #[test]
    fn vector_ring_wraparound_exact_f64_parity_and_zero_alloc() {
        for dim in [16usize, 128usize] {
            let cap = 64usize;
            let mut ring = VectorRingFrame::new(cap, dim).unwrap();
            let cap0 = ring.capacity_bytes();

            let mut all_rows: Vec<(u64, i64, Vec<f32>)> = Vec::new();
            for i in 0..200usize {
                let v: Vec<f32> = (0..dim)
                    .map(|d| (((i * 17 + d * 31) % 97) as f32) * 0.05 - 2.0)
                    .collect();
                let id = (i + 1) as u64;
                let ts = 1_000 + (i as i64) * 10;
                ring.push(id, ts, &v).unwrap();
                all_rows.push((id, ts, v));
            }
            assert_eq!(ring.len(), cap);
            assert_eq!(ring.capacity_bytes(), cap0);

            let live = &all_rows[200 - cap..];
            let query: Vec<f32> = (0..dim).map(|d| (d as f32) * 0.1 - 0.5).collect();
            let mut out = Vec::with_capacity(10);
            let out_cap0 = out.capacity();

            for cosine in [false, true] {
                ring.nearest_k_exact_into(&query, 10, cosine, &mut out)
                    .unwrap();
                assert_eq!(out.capacity(), out_cap0, "0 alloc output vec");
                assert_eq!(out.len(), 10);

                let mut expected: Vec<RingNeighbor> = live
                    .iter()
                    .enumerate()
                    .map(|(pos, (id, ts, v))| {
                        let dist = if !cosine {
                            v.iter()
                                .zip(&query)
                                .map(|(&a, &b)| {
                                    let d = a as f64 - b as f64;
                                    d * d
                                })
                                .sum()
                        } else {
                            let dot: f64 = v
                                .iter()
                                .zip(&query)
                                .map(|(&a, &b)| a as f64 * b as f64)
                                .sum();
                            let na: f64 = v
                                .iter()
                                .map(|&a| (a as f64) * (a as f64))
                                .sum::<f64>()
                                .sqrt();
                            let nb: f64 = query
                                .iter()
                                .map(|&b| (b as f64) * (b as f64))
                                .sum::<f64>()
                                .sqrt();
                            1.0 - dot / (na * nb)
                        };
                        RingNeighbor {
                            id: *id,
                            ts_ns: *ts,
                            chronological_pos: pos,
                            distance: dist,
                        }
                    })
                    .collect();
                expected.sort_by(ring_neighbor_cmp);
                expected.truncate(10);
                for (g, e) in out.iter().zip(expected.iter()) {
                    assert_eq!(g.id, e.id);
                    assert_eq!(g.ts_ns, e.ts_ns);
                    assert_eq!(g.chronological_pos, e.chronological_pos);
                    assert_eq!(g.distance.to_bits(), e.distance.to_bits());
                }
            }

            let mut bad = query.clone();
            bad[3] = f32::NAN;
            assert_eq!(
                ring.push(999, 99_999, &bad),
                Err(RingError::NonFinite { index: 3 })
            );
            assert_eq!(
                ring.nearest_k_exact_into(&bad, 5, false, &mut out),
                Err(RingError::NonFinite { index: 3 })
            );
        }
    }
}
