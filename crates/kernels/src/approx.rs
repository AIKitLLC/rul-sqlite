//! F4 — APPROXIMATE aggregates (roadmap F4, issue #6).
//!
//! # Exactness firewall (read this first)
//!
//! Everything in this module is **approximate by design**. The types
//! are named `Approx*` / carry `approx` in every public function name,
//! their results are estimates with measured error bounds (see the
//! tests at the bottom of this file), and they must **never** be used
//! where an exact answer is required:
//!
//! - They are never returned by the exact frame shapes
//!   (`Query::CountDistinct`, the exact aggregates) or the exact
//!   harness gates (Q1–Q23 check exact equality vs SQLite).
//! - The SQL frontend exposes the estimator only under the explicit
//!   name `APPROX_COUNT_DISTINCT`, never as `COUNT(DISTINCT ...)`.
//! - The exact reference implementations stay in the parent module
//!   ([`crate::count_distinct`]) and in SQLite; the sketches here are
//!   judged *against* them, never substituted for them.
//!
//! Callers who need exactness must call the exact kernels. Callers
//! who ask for an approximation get a small, mergeable, fixed-size
//! sketch state instead of an O(distinct) hash set / O(n) sort.
//!
//! # Algorithms
//!
//! - [`HyperLogLog`] — classic HyperLogLog (Flajolet et al.) with
//!   precision p = 14: m = 2^14 = 16,384 registers of one byte each,
//!   so the serialised state is **exactly 16,384 bytes (16 KiB)**,
//!   the F4 budget. Values are hashed with the splitmix64 finaliser
//!   over the canonical f64 bits (the project's `-0.0 == 0.0`
//!   canonicalisation, shared with the exact kernel), so the sketch
//!   is deterministic: same input, same registers, same estimate, on
//!   every machine and every run. Standard error of the estimator is
//!   ≈ 1.04/√m ≈ 0.81%. Small-cardinality estimates use linear
//!   counting (the standard HLL small-range correction). Merging is
//!   register-wise max, which is *exactly* the sketch of the union —
//!   HLL updates are themselves max-updates, so a merged sketch is
//!   byte-identical to a sketch built over the concatenated input.
//!
//! - [`QuantileSketch`] — a t-digest-style centroid sketch
//!   (Dunning's t-digest, simplified): incoming values are buffered,
//!   sorted in batches and merged into at most
//!   [`TDIGEST_MAX_CENTROIDS`] centroids `(mean, count)`, where a
//!   cluster may grow only up to the t-digest scale limit
//!   `4n/δ · q(1−q)` (δ = [`TDIGEST_DELTA`]) — clusters stay tiny in
//!   the tails (where p99 lives) and may be larger near the median.
//!   If a merge sweep would exceed the centroid cap, the sweep is
//!   retried with a smaller δ until it fits, so the cap is a hard
//!   bound, not an expectation. Serialised state is a 16-byte header
//!   plus 16 bytes per centroid: at most **16,016 bytes**, inside
//!   the 16 KiB budget. Merging concatenates two sketches' centroids and
//!   re-runs the same compression sweep — the merged sketch answers
//!   with the same error bounds as a single-pass sketch (measured in
//!   the tests). Quantile lookup returns the mean of the centroid
//!   whose rank span contains the target rank, so the rank error is
//!   bounded by that centroid's share of n (tiny in the tails by
//!   construction).

// ---------------------------------------------------------------------------
// Shared hashing — identical to the exact kernel's canonicalisation.
// ---------------------------------------------------------------------------

/// Canonical bit key: `-0.0` and `0.0` share a key (SQLite treats
/// them as the same value for DISTINCT); every other value keys by
/// its exact bits. Duplicated here (not imported) only because the
/// parent module's helper is private; the two MUST stay in sync.
fn canon_bits(v: f64) -> u64 {
    if v == 0.0 {
        0.0f64.to_bits()
    } else {
        v.to_bits()
    }
}

/// splitmix64 finaliser: a strong 64-bit avalanche hash. This is the
/// same mixing family the rest of the project uses (dataset
/// generator, join hash table), applied here to canonical f64 bits.
pub fn splitmix64(mut z: u64) -> u64 {
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

// ---------------------------------------------------------------------------
// HyperLogLog — approximate COUNT DISTINCT.
// ---------------------------------------------------------------------------

/// HLL precision: p = 14 → m = 16,384 registers.
pub const HLL_PRECISION: u32 = 14;
/// Number of HLL registers, 2^p.
pub const HLL_REGISTERS: usize = 1 << HLL_PRECISION;
/// Serialised HLL state size in bytes: one byte per register, no
/// header (the precision is a fixed constant of this implementation).
/// Exactly 16,384 bytes = 16 KiB — the F4 per-column budget.
pub const HLL_STATE_BYTES: usize = HLL_REGISTERS;

/// Approximate distinct counter (HyperLogLog). **Approximate** — see
/// the module docs' exactness firewall. The estimate's standard
/// error is ≈ 0.81%; the F4 acceptance bound is 2% relative error
/// at 1M rows, measured per distribution in the tests below.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HyperLogLog {
    registers: Vec<u8>, // length HLL_REGISTERS
}

impl Default for HyperLogLog {
    fn default() -> Self {
        Self::new()
    }
}

impl HyperLogLog {
    pub fn new() -> HyperLogLog {
        HyperLogLog {
            registers: vec![0u8; HLL_REGISTERS],
        }
    }

    /// Serialised state size in bytes (constant 16,384).
    pub fn state_bytes(&self) -> usize {
        HLL_STATE_BYTES
    }

    /// The raw register bytes (the serialised state).
    pub fn to_bytes(&self) -> &[u8] {
        &self.registers
    }

    /// Rebuild a sketch from [`HyperLogLog::to_bytes`] output.
    pub fn from_bytes(bytes: &[u8]) -> Option<HyperLogLog> {
        if bytes.len() != HLL_REGISTERS || bytes.iter().any(|&r| u32::from(r) > 65 - HLL_PRECISION)
        {
            return None;
        }
        Some(HyperLogLog {
            registers: bytes.to_vec(),
        })
    }

    /// Add one value. Deterministic: the hash is a fixed function of
    /// the canonical bits, so insertion order does not matter and
    /// duplicates are (probabilistically) free.
    pub fn add(&mut self, v: f64) {
        let h = splitmix64(canon_bits(v));
        let idx = (h >> (64 - HLL_PRECISION)) as usize;
        // Remaining bits, top-aligned: rho = leading zeros + 1.
        let w = h << HLL_PRECISION;
        let rho = (w.leading_zeros() + 1).min(64 - HLL_PRECISION + 1) as u8;
        if rho > self.registers[idx] {
            self.registers[idx] = rho;
        }
    }

    pub fn add_all(&mut self, col: &[f64]) {
        for &v in col {
            self.add(v);
        }
    }

    /// Build a sketch over a whole column in one pass.
    pub fn from_column(col: &[f64]) -> HyperLogLog {
        let mut h = HyperLogLog::new();
        h.add_all(col);
        h
    }

    /// Merge `other` into `self`: register-wise max. Because every
    /// HLL update is a max-update, the merged sketch is byte-identical
    /// to the sketch of the union of the two inputs — merging is
    /// exact *as a sketch operation*; only the cardinality estimate
    /// read from the sketch is approximate.
    pub fn merge(&mut self, other: &HyperLogLog) {
        for (a, &b) in self.registers.iter_mut().zip(other.registers.iter()) {
            if b > *a {
                *a = b;
            }
        }
    }

    /// The approximate cardinality estimate. `0.0` on an empty sketch.
    pub fn estimate(&self) -> f64 {
        let m = HLL_REGISTERS as f64;
        let alpha = 0.7213 / (1.0 + 1.079 / m);
        let mut sum = 0.0f64;
        let mut zeros = 0usize;
        for &r in &self.registers {
            sum += 2.0f64.powi(-(r as i32));
            if r == 0 {
                zeros += 1;
            }
        }
        let raw = alpha * m * m / sum;
        // Small-range correction (linear counting): far more accurate
        // than the raw estimator while many registers are still zero.
        if raw <= 2.5 * m && zeros > 0 {
            m * (m / zeros as f64).ln()
        } else {
            raw
        }
    }
}

/// One-call approximate COUNT DISTINCT over a column. **Approximate**
/// — for the exact count use [`crate::count_distinct`].
pub fn approx_count_distinct(col: &[f64]) -> f64 {
    HyperLogLog::from_column(col).estimate()
}

// ---------------------------------------------------------------------------
// QuantileSketch — t-digest-style approximate quantiles.
// ---------------------------------------------------------------------------

/// Hard cap on stored centroids. 1,000 centroids × 16 B + the
/// 16 B header = 16,016 B serialised — inside the 16 KiB budget,
/// and the extra resolution (vs 512) is what keeps the merged
/// all-distinct p50 rank error comfortably under the 1% bound.
pub const TDIGEST_MAX_CENTROIDS: usize = 1_000;
/// t-digest compression parameter δ for the first merge sweep.
pub const TDIGEST_DELTA: f64 = 300.0;
/// Serialised header: n (u64) + centroid count (u64).
pub const TDIGEST_HEADER_BYTES: usize = 16;
/// Serialised bytes per centroid: mean f64 + count u64.
pub const TDIGEST_CENTROID_BYTES: usize = 16;
/// Worst-case serialised state: 16 + 1,000×16 = 16,016 bytes ≤ 16 KiB.
pub const TDIGEST_MAX_STATE_BYTES: usize =
    TDIGEST_HEADER_BYTES + TDIGEST_MAX_CENTROIDS * TDIGEST_CENTROID_BYTES;

/// Values are buffered and flushed in sorted batches of this size;
/// the buffer is transient working memory, not sketch state (the
/// serialised state is what [`QuantileSketch::state_bytes`] reports,
/// measured after a flush).
const TDIGEST_BUFFER: usize = 1024;

#[derive(Clone, Copy, Debug, PartialEq)]
struct Centroid {
    mean: f64,
    count: u64,
}

/// One t-digest compression sweep over sorted centroids: greedily
/// accumulate a cluster while its weight stays within the scale
/// limit `4n/δ · q(1−q)` evaluated at the cluster's prospective
/// centre quantile q. Singleton input centroids heavier than the
/// limit pass through untouched (a heavy discrete value must never
/// be split or merged away inaccurately — it stays exact).
fn compress_sweep(sorted: &[Centroid], n: u64, delta: f64) -> Vec<Centroid> {
    let nf = n as f64;
    let mut out: Vec<Centroid> = Vec::new();
    let mut cum_before = 0.0f64; // weight of all emitted clusters
    let mut cur = sorted[0];
    for &next in &sorted[1..] {
        let w = cur.count as f64 + next.count as f64;
        // Quantile at the centre of the prospective merged cluster.
        let q = (cum_before + w / 2.0) / nf;
        let limit = (4.0 * nf / delta) * q * (1.0 - q);
        if w <= limit.max(1.0) {
            cur = Centroid {
                mean: (cur.mean * cur.count as f64 + next.mean * next.count as f64) / w,
                count: cur.count + next.count,
            };
        } else {
            cum_before += cur.count as f64;
            out.push(cur);
            cur = next;
        }
    }
    out.push(cur);
    out
}

/// Compress sorted centroids to at most [`TDIGEST_MAX_CENTROIDS`].
/// The sweep's weight limit is `4n/δ · q(1−q)`: a *smaller* δ allows
/// *heavier* clusters and therefore produces *fewer* centroids, so
/// the retries below halve δ until the cap fits. (If δ reaches its
/// floor and the cap still does not fit — only possible for
/// pathological inputs — adjacent smallest-gap pairs are merged
/// until it does; the state bound holds either way.)
fn compress_to_cap(mut sorted: Vec<Centroid>, n: u64) -> Vec<Centroid> {
    if sorted.len() <= TDIGEST_MAX_CENTROIDS {
        return sorted;
    }
    let mut delta = TDIGEST_DELTA;
    loop {
        let out = compress_sweep(&sorted, n, delta);
        if out.len() <= TDIGEST_MAX_CENTROIDS {
            return out;
        }
        sorted = out;
        if delta > 4.0 {
            delta /= 2.0;
        } else {
            // Last resort: merge adjacent pairs with the smallest
            // mean gap until the cap fits.
            while sorted.len() > TDIGEST_MAX_CENTROIDS {
                let mut best = 0usize;
                let mut best_gap = f64::INFINITY;
                for i in 0..sorted.len() - 1 {
                    let gap = sorted[i + 1].mean - sorted[i].mean;
                    if gap < best_gap {
                        best_gap = gap;
                        best = i;
                    }
                }
                let a = sorted[best];
                let b = sorted[best + 1];
                let w = a.count + b.count;
                sorted[best] = Centroid {
                    mean: (a.mean * a.count as f64 + b.mean * b.count as f64) / w as f64,
                    count: w,
                };
                sorted.remove(best + 1);
            }
            return sorted;
        }
    }
}

/// Approximate quantile sketch (t-digest-style). **Approximate** —
/// see the module docs' exactness firewall. Supports p50/p90/p99
/// (any q ∈ [0, 1]) and merging of partial states.
#[derive(Clone, Debug, PartialEq)]
pub struct QuantileSketch {
    centroids: Vec<Centroid>, // sorted by mean, at most TDIGEST_MAX_CENTROIDS after a flush
    buffer: Vec<f64>,         // unflushed values (transient, not state)
    n: u64,                   // total values added (flushed + buffered)
}

impl Default for QuantileSketch {
    fn default() -> Self {
        Self::new()
    }
}

impl QuantileSketch {
    pub fn new() -> QuantileSketch {
        QuantileSketch {
            centroids: Vec::new(),
            buffer: Vec::new(),
            n: 0,
        }
    }

    /// Total number of values added.
    pub fn count(&self) -> u64 {
        self.n
    }

    /// Number of stored centroids (after flushing the buffer).
    pub fn centroid_count(&mut self) -> usize {
        self.flush();
        self.centroids.len()
    }

    /// Serialised state size in bytes (after flushing the buffer):
    /// 16-byte header + 16 bytes per centroid, at most 16,016.
    pub fn state_bytes(&mut self) -> usize {
        self.flush();
        TDIGEST_HEADER_BYTES + self.centroids.len() * TDIGEST_CENTROID_BYTES
    }

    pub fn add(&mut self, v: f64) {
        self.buffer.push(v);
        self.n += 1;
        if self.buffer.len() >= TDIGEST_BUFFER {
            self.flush();
        }
    }

    pub fn add_all(&mut self, col: &[f64]) {
        for &v in col {
            self.add(v);
        }
    }

    /// Build a sketch over a whole column in one pass.
    pub fn from_column(col: &[f64]) -> QuantileSketch {
        let mut s = QuantileSketch::new();
        s.add_all(col);
        s.flush();
        s
    }

    /// Fold the buffer into the centroid list, compressing to the
    /// cap. Idempotent; called automatically by queries/merges.
    pub fn flush(&mut self) {
        if self.buffer.is_empty() {
            return;
        }
        self.buffer
            .sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let mut merged: Vec<Centroid> =
            Vec::with_capacity(self.centroids.len() + self.buffer.len());
        let mut i = 0;
        let mut j = 0;
        let buf = std::mem::take(&mut self.buffer);
        let singles: Vec<Centroid> = buf
            .iter()
            .map(|&v| Centroid { mean: v, count: 1 })
            .collect();
        while i < self.centroids.len() && j < singles.len() {
            if self.centroids[i].mean <= singles[j].mean {
                merged.push(self.centroids[i]);
                i += 1;
            } else {
                merged.push(singles[j]);
                j += 1;
            }
        }
        merged.extend_from_slice(&self.centroids[i..]);
        merged.extend_from_slice(&singles[j..]);
        // Coalesce exact-equal means first (duplicate-heavy inputs
        // collapse to one centroid per distinct value, exactly).
        let mut coalesced: Vec<Centroid> = Vec::with_capacity(merged.len());
        for c in merged {
            match coalesced.last_mut() {
                Some(last) if last.mean == c.mean => last.count += c.count,
                _ => coalesced.push(c),
            }
        }
        self.centroids = compress_to_cap(coalesced, self.n);
    }

    /// Merge `other` into `self`: concatenate centroids, re-run the
    /// compression sweep. The merged sketch is *a* valid sketch of
    /// the union (t-digest merging is not byte-identical to a
    /// single-pass sketch — centroid boundaries may differ — but it
    /// answers within the same measured error bounds; the tests
    /// assert exactly that).
    pub fn merge(&mut self, other: &QuantileSketch) {
        let mut other = other.clone();
        self.flush();
        other.flush();
        let mut merged = std::mem::take(&mut self.centroids);
        merged.extend_from_slice(&other.centroids);
        merged.sort_by(|a, b| {
            a.mean
                .partial_cmp(&b.mean)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        // Coalesce equal means (exact for duplicate-heavy unions).
        let mut coalesced: Vec<Centroid> = Vec::with_capacity(merged.len());
        for c in merged {
            match coalesced.last_mut() {
                Some(last) if last.mean == c.mean => last.count += c.count,
                _ => coalesced.push(c),
            }
        }
        self.n += other.n;
        self.centroids = compress_to_cap(coalesced, self.n);
    }

    /// Approximate quantile: the value v such that approximately
    /// `q · n` of the added values are ≤ v. `None` on an empty
    /// sketch or for q outside [0, 1]. The returned value is the
    /// mean of the centroid whose rank span contains the target
    /// rank `q·(n−1)` (0-based), so its true rank differs from the
    /// target by at most that centroid's weight — tiny in the tails
    /// by the t-digest scale function.
    pub fn quantile(&mut self, q: f64) -> Option<f64> {
        if !(0.0..=1.0).contains(&q) || self.n == 0 {
            return None;
        }
        self.flush();
        if self.centroids.len() == 1 {
            return Some(self.centroids[0].mean);
        }
        let target = q * (self.n - 1) as f64; // 0-based rank position
        let mut cum = 0.0f64; // values strictly before this centroid
        for c in &self.centroids {
            let w = c.count as f64;
            if target < cum + w {
                return Some(c.mean);
            }
            cum += w;
        }
        Some(self.centroids.last().unwrap().mean)
    }

    /// Serialise: header (n, centroid count) + (mean, count) pairs.
    pub fn to_bytes(&mut self) -> Vec<u8> {
        self.flush();
        let mut out = Vec::with_capacity(self.state_bytes());
        out.extend_from_slice(&self.n.to_le_bytes());
        out.extend_from_slice(&(self.centroids.len() as u64).to_le_bytes());
        for c in &self.centroids {
            out.extend_from_slice(&c.mean.to_le_bytes());
            out.extend_from_slice(&c.count.to_le_bytes());
        }
        out
    }

    /// Rebuild from [`QuantileSketch::to_bytes`] output.
    pub fn from_bytes(bytes: &[u8]) -> Option<QuantileSketch> {
        if bytes.len() < TDIGEST_HEADER_BYTES {
            return None;
        }
        let n = u64::from_le_bytes(bytes[0..8].try_into().ok()?);
        let k = usize::try_from(u64::from_le_bytes(bytes[8..16].try_into().ok()?)).ok()?;
        if k > TDIGEST_MAX_CENTROIDS
            || bytes.len() != TDIGEST_HEADER_BYTES + k * TDIGEST_CENTROID_BYTES
        {
            return None;
        }
        let mut total = 0u64;
        let mut centroids = Vec::with_capacity(k);
        for i in 0..k {
            let off = TDIGEST_HEADER_BYTES + i * TDIGEST_CENTROID_BYTES;
            let mean = f64::from_le_bytes(bytes[off..off + 8].try_into().ok()?);
            let count = u64::from_le_bytes(bytes[off + 8..off + 16].try_into().ok()?);
            if count == 0 {
                return None;
            }
            total = total.checked_add(count)?;
            centroids.push(Centroid { mean, count });
        }
        if total != n {
            return None;
        }
        Some(QuantileSketch {
            centroids,
            buffer: Vec::new(),
            n,
        })
    }
}

/// One-call approximate quantile over a column. **Approximate** —
/// there is no exact quantile kernel to confuse this with; exact
/// quantiles require sorting the column (the tests do exactly that
/// as the reference).
pub fn approx_quantile(col: &[f64], q: f64) -> Option<f64> {
    QuantileSketch::from_column(col).quantile(q)
}

// ---------------------------------------------------------------------------
// Tests — the F4 acceptance, measured per distribution.
//
// Every case runs at n = 1,000,000 (the acceptance scale) against the
// EXACT references: `count_distinct` for distinct counts and a full
// sort for quantiles. Bounds asserted (roadmap F4, verbatim):
//   * approx-count-distinct relative error < 2% on every case;
//   * quantile rank error ≤ 1% for p50 and p99 on every case
//     (p90 is measured and printed too). Rank error definition: a
//     returned value v occupies a rank INTERVAL in the sorted
//     column, [count(< v), count(≤ v)] — a single rank only when v
//     is not duplicated. The error is the distance from the target
//     rank q·n to that interval, divided by n: zero when the
//     interval contains the target (the estimate is then an exact
//     q-quantile under the standard definition "smallest v with
//     count(≤ v) ≥ q·n, or any v whose mass straddles q·n"), and
//     the plain |rank − q·n| / n on duplicate-free data, where the
//     interval has width 1. Without the interval, duplicate-heavy
//     distributions (16 distinct values; 90% one value) could not
//     meet ANY 1% bound with ANY returned value — the mass of a
//     single distinct value is itself several percent of n.
//   * the same bounds after merging two half-dataset sketches;
//   * state sizes: HLL exactly 16,384 B, quantile sketch ≤ 16,016 B.
// Measured errors are printed (run with --nocapture) and transcribed
// into the phase PR — they are deterministic (fixed hash, fixed
// generators), so the printed numbers are reproducible, not samples.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::count_distinct;

    const N: usize = 1_000_000;

    /// Deterministic RNG for the test distributions (splitmix64
    /// stream, same family as the dataset generator).
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            splitmix64(self.0)
        }
    }

    /// The benchmark events `amount` distribution: uniform integers
    /// 1..=10_000 (10,000 distinct, ~100 copies each) — the same
    /// shape as `gen_dataset`'s amount column.
    fn dist_benchmark(n: usize) -> Vec<f64> {
        let mut rng = Rng(0xA17_5EED_0000_0001);
        (0..n).map(|_| (1 + rng.next() % 10_000) as f64).collect()
    }

    /// All-distinct: a deterministic shuffle of 0..n.
    fn dist_all_distinct(n: usize) -> Vec<f64> {
        let mut v: Vec<f64> = (0..n).map(|i| i as f64).collect();
        let mut rng = Rng(0xD157_1C70_0000_0001);
        for i in (1..n).rev() {
            let j = (rng.next() % (i as u64 + 1)) as usize;
            v.swap(i, j);
        }
        v
    }

    /// Only 16 distinct values, uniform.
    fn dist_16_distinct(n: usize) -> Vec<f64> {
        let mut rng = Rng(0x0016_D157_0000_0001);
        (0..n).map(|_| (rng.next() % 16) as f64).collect()
    }

    /// Heavily skewed duplicates: 90% of rows are one value, the
    /// rest spread over 1..=10_000 (≈10,001 distinct).
    fn dist_skewed(n: usize) -> Vec<f64> {
        let mut rng = Rng(0x5CE0_0000_0000_0001);
        (0..n)
            .map(|_| {
                if rng.next() % 10 < 9 {
                    42.0
                } else {
                    (1 + rng.next() % 10_000) as f64
                }
            })
            .collect()
    }

    /// Sorted runs: ascending, each value repeated twice (500k
    /// distinct at n = 1M) — adversarial order for streaming sketches.
    fn dist_sorted_runs(n: usize) -> Vec<f64> {
        (0..n).map(|i| (i / 2) as f64).collect()
    }

    #[test]
    fn adversarial_f4() {
        let mut rng = Rng(70);
        let mut total = 0.;
        let cdf: Vec<_> = (1..=10_000)
            .map(|i| {
                total += (i as f64).powf(-1.1);
                total
            })
            .collect();
        let zipf: Vec<_> = (0..N)
            .map(|_| {
                let target = (rng.next() >> 11) as f64 / (1u64 << 53) as f64 * total;
                (1 + cdf.partition_point(|&v| v <= target)) as f64
            })
            .collect();
        let mut rng = Rng(71);
        let near = (0..N)
            .map(|i| {
                let offset = if i % 100 == 0 {
                    16 + rng.next() % 8192
                } else {
                    rng.next() % 16
                };
                f64::from_bits(1f64.to_bits() + offset)
            })
            .collect();
        for (name, col) in [("zipf", zipf), ("near", near)] {
            let (a, b) = col.split_at(N / 2);
            let mut h = HyperLogLog::from_column(a);
            h.merge(&HyperLogLog::from_column(b));
            assert_eq!(h, HyperLogLog::from_column(&col));
            assert_eq!(h.state_bytes(), 16384);
            let mut merged = QuantileSketch::from_column(a);
            merged.merge(&QuantileSketch::from_column(b));
            let mut sorted = col.clone();
            sorted.sort_by(f64::total_cmp);
            for mut sk in [QuantileSketch::from_column(&col), merged] {
                assert_eq!(sk.count(), N as u64);
                let errors =
                    [0.5, 0.9, 0.99].map(|q| rank_error(&sorted, sk.quantile(q).unwrap(), q));
                eprintln!("{name} rank errors={errors:?} bytes={}", sk.state_bytes());
                assert!(sk.state_bytes() <= TDIGEST_MAX_STATE_BYTES);
                assert!(errors.iter().all(|&e| e <= 0.01));
            }
            check_case(name, &col);
        }
    }

    fn distributions() -> Vec<(&'static str, Vec<f64>)> {
        vec![
            ("benchmark amount (10k distinct)", dist_benchmark(N)),
            ("all-distinct 1M", dist_all_distinct(N)),
            ("only-16-distinct", dist_16_distinct(N)),
            ("skewed (90% one value)", dist_skewed(N)),
            ("sorted runs (x2 repeats)", dist_sorted_runs(N)),
        ]
    }

    /// Rank error of an estimate against the sorted column, as
    /// defined in the module test docs: distance from the target
    /// rank q·n to the estimate's rank interval
    /// [count(< est), count(≤ est)], divided by n.
    fn rank_error(sorted: &[f64], est: f64, q: f64) -> f64 {
        let lo = sorted.partition_point(|&x| x < est) as f64;
        let hi = sorted.partition_point(|&x| x <= est) as f64;
        let target = q * sorted.len() as f64;
        let dist = if target < lo {
            lo - target
        } else if target > hi {
            target - hi
        } else {
            0.0
        };
        dist / sorted.len() as f64
    }

    fn check_case(name: &str, col: &[f64]) -> (f64, f64, f64, f64) {
        let n = col.len() as f64;
        // --- approx count distinct vs the exact kernel ---
        let exact = count_distinct(col) as f64;
        let est = approx_count_distinct(col);
        let rel = (est - exact).abs() / exact;
        // --- quantiles vs the exactly sorted column ---
        let mut sorted = col.to_vec();
        sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let mut sk = QuantileSketch::from_column(col);
        let mut rank_errs = Vec::new();
        for q in [0.5, 0.9, 0.99] {
            let e = sk.quantile(q).unwrap();
            rank_errs.push(rank_error(&sorted, e, q));
        }
        let _ = n;
        eprintln!(
            "F4 case {name}: exact_distinct={exact:.0} hll_est={est:.1} rel_err={:.4}% | \
             rank_err p50={:.4}% p90={:.4}% p99={:.4}% | centroids={} state={}B",
            rel * 100.0,
            rank_errs[0] * 100.0,
            rank_errs[1] * 100.0,
            rank_errs[2] * 100.0,
            sk.centroid_count(),
            sk.state_bytes(),
        );
        assert!(rel < 0.02, "{name}: HLL rel error {rel} >= 2%");
        assert!(
            rank_errs[0] <= 0.01,
            "{name}: p50 rank error {} > 1%",
            rank_errs[0]
        );
        assert!(
            rank_errs[2] <= 0.01,
            "{name}: p99 rank error {} > 1%",
            rank_errs[2]
        );
        (rel, rank_errs[0], rank_errs[1], rank_errs[2])
    }

    #[test]
    fn f4_acceptance_all_distributions() {
        for (name, col) in distributions() {
            check_case(name, &col);
        }
    }

    #[test]
    fn f4_merge_halves_same_bounds() {
        for (name, col) in distributions() {
            let (a, b) = col.split_at(col.len() / 2);
            // HLL: merged sketch must be BYTE-IDENTICAL to the
            // single-pass sketch (max-merge == union sketch).
            let mut h = HyperLogLog::from_column(a);
            h.merge(&HyperLogLog::from_column(b));
            let full = HyperLogLog::from_column(&col);
            assert_eq!(
                h.to_bytes(),
                full.to_bytes(),
                "{name}: merged HLL != full HLL"
            );
            // Quantile: merged sketch meets the same error bounds.
            let mut sorted = col.to_vec();
            sorted.sort_by(|x, y| x.partial_cmp(y).unwrap());
            let n = col.len() as f64;
            let mut merged = QuantileSketch::from_column(a);
            merged.merge(&QuantileSketch::from_column(b));
            assert_eq!(merged.count(), col.len() as u64);
            for q in [0.5, 0.99] {
                let e = merged.quantile(q).unwrap();
                let err = rank_error(&sorted, e, q);
                let _ = n;
                eprintln!(
                    "F4 merge {name}: q={q} est={e} rank_err={:.4}%",
                    err * 100.0
                );
                assert!(
                    err <= 0.01,
                    "{name}: merged p{} rank error {err} > 1%",
                    q * 100.0
                );
            }
        }
    }

    #[test]
    fn f4_state_sizes_within_budget() {
        assert_eq!(HLL_STATE_BYTES, 16_384);
        let h = HyperLogLog::from_column(&dist_benchmark(100_000));
        assert_eq!(h.state_bytes(), 16_384);
        assert_eq!(h.to_bytes().len(), 16_384);
        assert_eq!(HyperLogLog::from_bytes(h.to_bytes()).unwrap(), h);
        const {
            assert!(
                TDIGEST_MAX_STATE_BYTES <= 16_384,
                "quantile worst case exceeds 16 KiB"
            )
        };
        let mut sk = QuantileSketch::from_column(&dist_all_distinct(200_000));
        assert!(sk.state_bytes() <= TDIGEST_MAX_STATE_BYTES);
        let bytes = sk.to_bytes();
        assert_eq!(bytes.len(), sk.state_bytes());
        let mut back = QuantileSketch::from_bytes(&bytes).unwrap();
        assert_eq!(back.count(), sk.count());
        for q in [0.5, 0.9, 0.99] {
            assert_eq!(back.quantile(q), sk.quantile(q), "round-trip q={q}");
        }
    }

    #[test]
    fn f4_small_and_edge_cases() {
        // empty
        let h = HyperLogLog::new();
        assert_eq!(h.estimate(), 0.0);
        let mut sk = QuantileSketch::new();
        assert_eq!(sk.quantile(0.5), None);
        assert_eq!(sk.quantile(1.5), None);
        // single value / constant column: both sketches are exact here
        let col = vec![7.5f64; 10_000];
        assert!((approx_count_distinct(&col) - 1.0).abs() < 0.01);
        let mut sk = QuantileSketch::from_column(&col);
        assert_eq!(sk.quantile(0.5), Some(7.5));
        assert_eq!(sk.quantile(0.99), Some(7.5));
        assert_eq!(
            sk.centroid_count(),
            1,
            "constant column collapses to one centroid"
        );
        // small distinct counts: linear counting keeps HLL near-exact
        let small: Vec<f64> = (0..100).map(|i| (i % 10) as f64).collect();
        let est = approx_count_distinct(&small);
        assert!(
            (est - 10.0).abs() / 10.0 < 0.02,
            "small-cardinality est {est}"
        );
        // -0.0 and 0.0 are ONE distinct value, as in the exact kernel
        let z: Vec<f64> = vec![-0.0, 0.0, -0.0, 0.0];
        assert_eq!(count_distinct(&z), 1);
        assert!((approx_count_distinct(&z) - 1.0).abs() < 0.01);
        // determinism: identical input -> identical registers/centroids
        let col = dist_benchmark(50_000);
        assert_eq!(
            HyperLogLog::from_column(&col).to_bytes(),
            HyperLogLog::from_column(&col).to_bytes()
        );
        assert_eq!(
            QuantileSketch::from_column(&col).to_bytes(),
            QuantileSketch::from_column(&col).to_bytes()
        );
    }
}
