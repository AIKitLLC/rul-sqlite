#![allow(clippy::eq_op, clippy::neg_cmp_op_on_partial_ord)]
//! In-place T-Digest quantile sketch.
//!
//! Inspired by `alienlang/alien@ba4a9b1f` (and the underlying pure K2 merging
//! digest in `alienlang/alien/lib/query/sketch.aln`):
//! - Single initial centroid buffer allocation (`16 + compression * 8` slots).
//! - In-place centroid append; compaction runs only when the buffer is full.
//! - Zero per-value full-sketch copy.
//! - Strict compression bounds: `MIN_COMPRESSION` (`10`) `..=` `MAX_COMPRESSION` (`256`).
//! - Fail-closed errors for invalid compression, `NaN` observations, invalid
//!   quantiles, compression mismatches on merge, and total-count overflow
//!   beyond exact IEEE-754 integer range (`2^53 - 1`).
//! - Separate counters for `-inf` and `+inf` so interpolation never mixes
//!   infinities with finite centroids; `-0.0` is canonicalized to `+0.0`.
//! - Positive centroid weight marks an exact point mass; negative weight
//!   marks a merged approximate centroid (magnitude = `weight.abs()`).

use std::fmt;

/// Minimum allowed compression parameter (inclusive).
pub const MIN_COMPRESSION: usize = 10;
/// Maximum allowed compression parameter (inclusive).
pub const MAX_COMPRESSION: usize = 256;
/// Maximum exact integer observation count representable in `f64` (`2^53 - 1`).
pub const MAX_TOTAL_COUNT: u64 = 9_007_199_254_740_991;

/// One centroid entry in the digest buffer.
///
/// `weight > 0.0` represents an exact point mass; `weight < 0.0` represents
/// a merged approximate centroid with mass `-weight`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Centroid {
    pub mean: f64,
    pub weight: f64,
}

/// Errors returned by [`TDigest`] constructors, updates, merges, and queries.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TDigestError {
    /// Compression was outside `10..=256`.
    InvalidCompression { compression: usize },
    /// Observation or CDF query value was `NaN`.
    NanObservation,
    /// Quantile parameter was `NaN` or outside `[0.0, 1.0]`.
    InvalidQuantile { quantile: f64 },
    /// Attempted to merge two digests with different compression values.
    CompressionMismatch { left: usize, right: usize },
    /// Total count (finite + `-inf` + `+inf`) would exceed `MAX_TOTAL_COUNT`.
    TotalOverflow,
}

impl fmt::Display for TDigestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            TDigestError::InvalidCompression { compression } => write!(
                f,
                "td: compression {compression} must be in {MIN_COMPRESSION}..={MAX_COMPRESSION}"
            ),
            TDigestError::NanObservation => write!(f, "td: NaN observation rejected"),
            TDigestError::InvalidQuantile { quantile } => {
                write!(f, "td: quantile {quantile} must be in [0.0, 1.0]")
            }
            TDigestError::CompressionMismatch { left, right } => {
                write!(f, "td: compression mismatch ({left} vs {right})")
            }
            TDigestError::TotalOverflow => write!(f, "td: total observation count overflow"),
        }
    }
}

impl std::error::Error for TDigestError {}

/// Compute centroid buffer capacity for a validated compression parameter.
#[inline]
pub const fn td_capacity(compression: usize) -> usize {
    16 + compression * 8
}

#[inline(always)]
fn centroid_mass(w: f64) -> f64 {
    if w < 0.0 {
        -w
    } else {
        w
    }
}

#[inline(always)]
fn td_envelope(q: f64, norm: f64) -> f64 {
    norm * (q * (1.0 - q))
}

#[inline(always)]
fn td_atom(weight: f64, protect: f64) -> bool {
    weight > 1.0 && !(weight < protect)
}

#[inline]
fn interpolate(a: f64, b: f64, t: f64) -> f64 {
    if !(t > 0.0) {
        a
    } else if !(t < 1.0) {
        b
    } else if a < 0.0 && b > 0.0 {
        a * (1.0 - t) + b * t
    } else {
        let x = a + (b - a) * t;
        if x < a {
            a
        } else if x > b {
            b
        } else {
            x
        }
    }
}

#[inline]
fn interval_fraction(x: f64, a: f64, b: f64) -> f64 {
    let width = b - a;
    if (width - width) == 0.0 {
        (x - a) / width
    } else {
        (x * 0.5 - a * 0.5) / (b * 0.5 - a * 0.5)
    }
}

#[inline]
fn log_series(r2: f64, mut term: f64) -> f64 {
    let mut sum = 0.0;
    let mut i = 1i64;
    while i <= 25 {
        sum += term / (i as f64);
        term *= r2;
        i += 2;
    }
    2.0 * sum
}

/// Deterministic portable natural log matching `alienlang/alien`'s `log-reduce`
/// so compression cutoffs are identical across native and `wasm32` targets.
#[inline]
fn log_reduce(mut x: f64) -> f64 {
    let mut e = 0i64;
    while x < 0.75 {
        x *= 2.0;
        e -= 1;
    }
    while !(x < 1.5) {
        x *= 0.5;
        e += 1;
    }
    let r = (x - 1.0) / (x + 1.0);
    log_series(r * r, r) + (e as f64) * std::f64::consts::LN_2
}

/// Reusable scratch buffers for zero-allocation repeated compaction.
#[derive(Default)]
struct CompactScratch {
    work: Vec<Centroid>,
    aux: Vec<Centroid>,
}

/// Iterative stable bottom-up merge sort by `mean`, using `aux` as ping-pong buffer.
fn stable_sort_centroids(data: &mut [Centroid], aux: &mut Vec<Centroid>) {
    let n = data.len();
    if n <= 1 {
        return;
    }
    aux.clear();
    aux.resize(
        n,
        Centroid {
            mean: 0.0,
            weight: 0.0,
        },
    );
    let mut width = 1usize;
    let mut src_is_data = true;
    while width < n {
        let (src, dst): (&[Centroid], &mut [Centroid]) = if src_is_data {
            (&*data, aux.as_mut_slice())
        } else {
            (aux.as_slice(), &mut *data)
        };
        let mut left = 0usize;
        while left < n {
            let mid = (left + width).min(n);
            let right = (mid + width).min(n);
            let mut i = left;
            let mut j = mid;
            let mut k = left;
            while i < mid && j < right {
                if src[j].mean < src[i].mean {
                    dst[k] = src[j];
                    j += 1;
                } else {
                    dst[k] = src[i];
                    i += 1;
                }
                k += 1;
            }
            if i < mid {
                dst[k..right].copy_from_slice(&src[i..mid]);
            } else if j < right {
                dst[k..right].copy_from_slice(&src[j..right]);
            }
            left = right;
        }
        src_is_data = !src_is_data;
        width <<= 1;
    }
    if !src_is_data {
        data.copy_from_slice(&aux[..n]);
    }
}

/// Run one K2 clustering pass over non-empty sorted `src`, writing output to `dst`.
fn cluster_run(src: &[Centroid], total: f64, norm: f64, protect: f64, dst: &mut Vec<Centroid>) {
    dst.clear();
    if src.is_empty() {
        return;
    }
    let mut x = src[0].mean;
    let mut weight = src[0].weight;
    let mut before = 0.0;

    for next in &src[1..] {
        let mean = next.mean;
        let next_w = next.weight;
        let w = centroid_mass(weight);
        let mass = centroid_mass(next_w);
        let combined = w + mass;
        let q0 = before / total;
        let q1 = (before + combined) / total;
        let limit_a = td_envelope(q0, norm);
        let limit_b = td_envelope(q1, norm);
        let ratio = combined / total;
        if x == mean {
            weight = if weight < 0.0 || next_w < 0.0 {
                -combined
            } else {
                combined
            };
        } else if !td_atom(weight, protect)
            && !td_atom(next_w, protect)
            && !(ratio > limit_a)
            && !(ratio > limit_b)
        {
            x = interpolate(x, mean, mass / combined);
            weight = -combined;
        } else {
            dst.push(Centroid { mean: x, weight });
            x = mean;
            weight = next_w;
            before += w;
        }
    }
    dst.push(Centroid { mean: x, weight });
}

fn all_exact(xs: &[Centroid]) -> bool {
    xs.iter().all(|c| c.weight > 0.0)
}

/// Coalesce adjacent interior centroids while preserving both endpoints until `len <= cap`.
fn fit_to_cap(xs: &mut Vec<Centroid>, aux: &mut Vec<Centroid>, cap: usize) {
    while xs.len() > cap {
        aux.clear();
        aux.push(xs[0]);
        let mut idx = 1usize;
        let mut rem = xs.len() - 1;
        while rem > 2 {
            let a = xs[idx];
            let b = xs[idx + 1];
            let wb = centroid_mass(b.weight);
            let weight = centroid_mass(a.weight) + wb;
            let mean = interpolate(a.mean, b.mean, wb / weight);
            aux.push(Centroid {
                mean,
                weight: -weight,
            });
            idx += 2;
            rem -= 2;
        }
        aux.extend_from_slice(&xs[idx..]);
        std::mem::swap(xs, aux);
    }
}

/// Compress `scratch.work` (unsorted input centroids) into `out` with hard ceiling `cap`.
///
/// Never swaps `scratch` buffers into `out`, so `out` preserves its exact initial
/// `Vec::with_capacity(cap)` allocation (`cap * 16` bytes) without ever growing.
fn compress_into(
    scratch: &mut CompactScratch,
    out: &mut Vec<Centroid>,
    total: f64,
    compression: usize,
    cap: usize,
) {
    out.clear();
    if scratch.work.is_empty() {
        return;
    }
    stable_sort_centroids(&mut scratch.work, &mut scratch.aux);

    // Group equal means into `scratch.aux` (exact point-mass merging).
    cluster_run(&scratch.work, total, 0.0, 0.0, &mut scratch.aux);
    if scratch.aux.len() <= cap && all_exact(&scratch.aux) {
        out.extend_from_slice(&scratch.aux);
        return;
    }

    let c = compression as f64;
    let r = total / c;
    let ln_r = if r > 1.0 { log_reduce(r) } else { 0.0 };
    let norm = (24.0 + 4.0 * ln_r) / c;

    // Protected clustering: read grouped centroids from `scratch.aux`, write to `scratch.work`.
    cluster_run(&scratch.aux, total, norm, r * 0.25, &mut scratch.work);
    if scratch.work.len() <= cap {
        out.extend_from_slice(&scratch.work);
        return;
    }

    // Fallback: unprotected pass into `scratch.work`, then hard interior pairing into `<= cap`.
    cluster_run(&scratch.aux, total, norm, f64::INFINITY, &mut scratch.work);
    fit_to_cap(&mut scratch.work, &mut scratch.aux, cap);
    out.extend_from_slice(&scratch.work);
}

fn td_at_rank(xs: &[Centroid], rank: f64, last_rank: f64, min: f64, max: f64) -> f64 {
    let mut before = 0.0;
    let mut prev_rank = 0.0;
    let mut prev = min;
    for point in xs {
        let x = point.mean;
        let weight = point.weight;
        let w = centroid_mass(weight);
        let edge = before + (w - 1.0);
        let approx = weight < 0.0;
        let mid = before + 0.5 * (w - 1.0);
        let first = if approx { mid } else { before };
        let final_rank = if approx { mid } else { edge };
        if rank > final_rank {
            before += w;
            prev_rank = final_rank;
            prev = x;
        } else if rank < first && first > prev_rank {
            return interpolate(prev, x, (rank - prev_rank) / (first - prev_rank));
        } else {
            return x;
        }
    }
    if last_rank > prev_rank {
        interpolate(prev, max, (rank - prev_rank) / (last_rank - prev_rank))
    } else {
        max
    }
}

fn td_mass(xs: &[Centroid], x: f64, min: f64, max: f64, end_mass: f64) -> f64 {
    let mut before = 0.0;
    let mut prev = min;
    let mut prev_mass = 0.5;
    for point in xs {
        let mean = point.mean;
        let weight = point.weight;
        let w = centroid_mass(weight);
        let after = before + w;
        let mass = before + 0.5 * w;
        let approx = weight < 0.0;
        if x == mean {
            return mass;
        } else if x < mean {
            let target = if approx { mass } else { before };
            return interpolate(prev_mass, target, interval_fraction(x, prev, mean));
        } else {
            before = after;
            prev = mean;
            prev_mass = if approx { mass } else { after };
        }
    }
    if max == prev {
        prev_mass
    } else {
        interpolate(prev_mass, end_mass, interval_fraction(x, prev, max))
    }
}

/// In-place K2 merging T-Digest quantile sketch.
#[derive(Clone, Debug)]
pub struct TDigest {
    compression: usize,
    cap: usize,
    finite_count: u64,
    neg_inf_count: u64,
    pos_inf_count: u64,
    min: f64,
    max: f64,
    centroids: Vec<Centroid>,
}

impl TDigest {
    /// Allocate an empty T-Digest with compression strictly in `10..=256`.
    ///
    /// Performs a single heap allocation sized for `16 + compression * 8` centroids.
    pub fn new(compression: usize) -> Result<Self, TDigestError> {
        if !(MIN_COMPRESSION..=MAX_COMPRESSION).contains(&compression) {
            return Err(TDigestError::InvalidCompression { compression });
        }
        let cap = td_capacity(compression);
        Ok(Self {
            compression,
            cap,
            finite_count: 0,
            neg_inf_count: 0,
            pos_inf_count: 0,
            min: 0.0,
            max: 0.0,
            centroids: Vec::with_capacity(cap),
        })
    }

    /// Build a T-Digest over a slice of `f64` values in place.
    ///
    /// Validates `compression` first and rejects a leading `NaN` before allocating
    /// the centroid buffer. Reuses one lazy scratch buffer if compaction triggers.
    pub fn from_f64(values: &[f64], compression: usize) -> Result<Self, TDigestError> {
        if !(MIN_COMPRESSION..=MAX_COMPRESSION).contains(&compression) {
            return Err(TDigestError::InvalidCompression { compression });
        }
        if values.is_empty() {
            return Self::new(compression);
        }
        if values[0].is_nan() {
            return Err(TDigestError::NanObservation);
        }
        let mut td = Self::new(compression)?;
        let mut scratch = CompactScratch::default();
        let mut total = 0u64;
        for &raw in values {
            let x = if raw == 0.0 { 0.0 } else { raw };
            if x != x {
                return Err(TDigestError::NanObservation);
            }
            if total >= MAX_TOTAL_COUNT {
                return Err(TDigestError::TotalOverflow);
            }
            if (x - x) != 0.0 {
                if x < 0.0 {
                    td.neg_inf_count += 1;
                } else {
                    td.pos_inf_count += 1;
                }
                total += 1;
            } else if td.centroids.len() < td.cap {
                td.append_finite_unchecked(x);
                total += 1;
            } else {
                td.compact_with_incoming(x, &mut scratch);
                total += 1;
            }
        }
        Ok(td)
    }

    /// Configured compression parameter (`10..=256`).
    #[inline]
    pub const fn compression(&self) -> usize {
        self.compression
    }

    /// Maximum centroid slots held in the buffer (`16 + compression * 8`).
    #[inline]
    pub const fn capacity(&self) -> usize {
        self.cap
    }

    /// Number of active centroids currently stored.
    #[inline]
    pub fn centroid_count(&self) -> usize {
        self.centroids.len()
    }

    /// Active centroids slice (for inspection and bit-exact parity testing).
    #[inline]
    pub fn centroids(&self) -> &[Centroid] {
        &self.centroids
    }

    /// Total finite observations ingested.
    #[inline]
    pub const fn finite_count(&self) -> u64 {
        self.finite_count
    }

    /// Total `-inf` observations ingested.
    #[inline]
    pub const fn neg_inf_count(&self) -> u64 {
        self.neg_inf_count
    }

    /// Total `+inf` observations ingested.
    #[inline]
    pub const fn pos_inf_count(&self) -> u64 {
        self.pos_inf_count
    }

    /// Total observations ingested (finite + `-inf` + `+inf`).
    #[inline]
    pub const fn total_count(&self) -> u64 {
        self.finite_count + self.neg_inf_count + self.pos_inf_count
    }

    /// True iff zero observations have been ingested.
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.total_count() == 0
    }

    /// Minimum finite observation, or `None` when no finite values were ingested.
    #[inline]
    pub const fn min_finite(&self) -> Option<f64> {
        if self.finite_count == 0 {
            None
        } else {
            Some(self.min)
        }
    }

    /// Maximum finite observation, or `None` when no finite values were ingested.
    #[inline]
    pub const fn max_finite(&self) -> Option<f64> {
        if self.finite_count == 0 {
            None
        } else {
            Some(self.max)
        }
    }

    /// Stack size of `TDigest` in bytes (excluding the heap centroid buffer).
    #[inline]
    pub const fn struct_bytes() -> usize {
        std::mem::size_of::<Self>()
    }

    /// Heap capacity reserved for the centroid buffer in bytes.
    #[inline]
    pub fn buffer_bytes(&self) -> usize {
        self.centroids.capacity() * std::mem::size_of::<Centroid>()
    }

    #[inline(always)]
    fn append_finite_unchecked(&mut self, x: f64) {
        if self.finite_count == 0 {
            self.min = x;
            self.max = x;
        } else {
            if x < self.min {
                self.min = x;
            }
            if x > self.max {
                self.max = x;
            }
        }
        self.finite_count += 1;
        self.centroids.push(Centroid {
            mean: x,
            weight: 1.0,
        });
    }

    fn compact_with_incoming(&mut self, x: f64, scratch: &mut CompactScratch) {
        if x < self.min {
            self.min = x;
        }
        if x > self.max {
            self.max = x;
        }
        self.finite_count += 1;
        let total = self.finite_count as f64;
        scratch.work.clear();
        scratch.work.reserve(self.centroids.len() + 1);
        // Prepend incoming value to match `cons((x, 1.0), points)` in the reference algorithm.
        scratch.work.push(Centroid {
            mean: x,
            weight: 1.0,
        });
        scratch.work.extend_from_slice(&self.centroids);
        compress_into(
            scratch,
            &mut self.centroids,
            total,
            self.compression,
            self.cap,
        );
    }

    /// Add one observation in place. Leaves `self` unchanged on error.
    ///
    /// Signed zero `-0.0` is canonicalized to `+0.0`. `±inf` increment endpoint
    /// counters without touching centroids. `NaN` fails closed.
    #[inline]
    pub fn add(&mut self, value: f64) -> Result<(), TDigestError> {
        let x = if value == 0.0 { 0.0 } else { value };
        if x != x {
            return Err(TDigestError::NanObservation);
        }
        if self.total_count() >= MAX_TOTAL_COUNT {
            return Err(TDigestError::TotalOverflow);
        }
        if (x - x) != 0.0 {
            if x < 0.0 {
                self.neg_inf_count += 1;
            } else {
                self.pos_inf_count += 1;
            }
            return Ok(());
        }
        if self.centroids.len() < self.cap {
            self.append_finite_unchecked(x);
            return Ok(());
        }
        let mut scratch = CompactScratch::default();
        self.compact_with_incoming(x, &mut scratch);
        Ok(())
    }

    /// Append a slice of observations sequentially, stopping on the first error.
    pub fn add_slice(&mut self, values: &[f64]) -> Result<(), TDigestError> {
        let mut scratch = CompactScratch::default();
        let mut total = self.total_count();
        for &raw in values {
            let x = if raw == 0.0 { 0.0 } else { raw };
            if x != x {
                return Err(TDigestError::NanObservation);
            }
            if total >= MAX_TOTAL_COUNT {
                return Err(TDigestError::TotalOverflow);
            }
            if (x - x) != 0.0 {
                if x < 0.0 {
                    self.neg_inf_count += 1;
                } else {
                    self.pos_inf_count += 1;
                }
                total += 1;
            } else if self.centroids.len() < self.cap {
                self.append_finite_unchecked(x);
                total += 1;
            } else {
                self.compact_with_incoming(x, &mut scratch);
                total += 1;
            }
        }
        Ok(())
    }

    /// Merge two digests with identical compression into a new digest.
    pub fn merge(&self, other: &Self) -> Result<Self, TDigestError> {
        if self.compression != other.compression {
            return Err(TDigestError::CompressionMismatch {
                left: self.compression,
                right: other.compression,
            });
        }
        let total = self.total_count().saturating_add(other.total_count());
        if total > MAX_TOTAL_COUNT {
            return Err(TDigestError::TotalOverflow);
        }
        let finite_count = self.finite_count + other.finite_count;
        let neg_inf_count = self.neg_inf_count + other.neg_inf_count;
        let pos_inf_count = self.pos_inf_count + other.pos_inf_count;
        let az = self.finite_count == 0;
        let bz = other.finite_count == 0;
        let min = if az || (!bz && other.min < self.min) {
            other.min
        } else {
            self.min
        };
        let max = if az || (!bz && other.max > self.max) {
            other.max
        } else {
            self.max
        };

        let mut out = Self::new(self.compression)?;
        out.finite_count = finite_count;
        out.neg_inf_count = neg_inf_count;
        out.pos_inf_count = pos_inf_count;
        out.min = min;
        out.max = max;

        let mut scratch = CompactScratch::default();
        scratch
            .work
            .reserve(self.centroids.len() + other.centroids.len());
        scratch.work.extend_from_slice(&self.centroids);
        scratch.work.extend_from_slice(&other.centroids);
        compress_into(
            &mut scratch,
            &mut out.centroids,
            finite_count as f64,
            self.compression,
            self.cap,
        );
        Ok(out)
    }

    /// Merge `other` into `self` in place. Leaves `self` unchanged on error.
    pub fn merge_from(&mut self, other: &Self) -> Result<(), TDigestError> {
        if self.compression != other.compression {
            return Err(TDigestError::CompressionMismatch {
                left: self.compression,
                right: other.compression,
            });
        }
        let total = self.total_count().saturating_add(other.total_count());
        if total > MAX_TOTAL_COUNT {
            return Err(TDigestError::TotalOverflow);
        }
        let az = self.finite_count == 0;
        let bz = other.finite_count == 0;
        self.min = if az || (!bz && other.min < self.min) {
            other.min
        } else {
            self.min
        };
        self.max = if az || (!bz && other.max > self.max) {
            other.max
        } else {
            self.max
        };
        self.finite_count += other.finite_count;
        self.neg_inf_count += other.neg_inf_count;
        self.pos_inf_count += other.pos_inf_count;

        let mut scratch = CompactScratch::default();
        scratch
            .work
            .reserve(self.centroids.len() + other.centroids.len());
        scratch.work.extend_from_slice(&self.centroids);
        scratch.work.extend_from_slice(&other.centroids);
        compress_into(
            &mut scratch,
            &mut self.centroids,
            self.finite_count as f64,
            self.compression,
            self.cap,
        );
        Ok(())
    }

    /// Query quantile `q` in `[0.0, 1.0]`. Returns `Ok(None)` for an empty digest.
    pub fn quantile(&self, quantile: f64) -> Result<Option<f64>, TDigestError> {
        if quantile.is_nan() || quantile < 0.0 || quantile > 1.0 {
            return Err(TDigestError::InvalidQuantile { quantile });
        }
        let finite_n = self.finite_count as f64;
        let neg = self.neg_inf_count as f64;
        let pos = self.pos_inf_count as f64;
        let total = finite_n + (neg + pos);
        if total == 0.0 {
            return Ok(None);
        }
        let rank = quantile * (total - 1.0);
        let r = rank - neg;
        let last = finite_n - 1.0;
        if r < 0.0 {
            return Ok(Some(f64::NEG_INFINITY));
        }
        if r > last {
            return Ok(Some(f64::INFINITY));
        }
        if r == 0.0 {
            return Ok(Some(self.min));
        }
        if r == last {
            return Ok(Some(self.max));
        }
        let mut scratch = CompactScratch::default();
        scratch.work.extend_from_slice(&self.centroids);
        let mut flushed = Vec::with_capacity(self.centroids.len());
        compress_into(
            &mut scratch,
            &mut flushed,
            finite_n,
            self.compression,
            self.cap,
        );
        Ok(Some(td_at_rank(&flushed, r, last, self.min, self.max)))
    }

    /// Estimate `P(X < value) + P(X == value) / 2`. Returns `Ok(None)` for an empty digest.
    pub fn cdf(&self, value: f64) -> Result<Option<f64>, TDigestError> {
        if value.is_nan() {
            return Err(TDigestError::NanObservation);
        }
        let n = self.finite_count as f64;
        let neg = self.neg_inf_count as f64;
        let pos = self.pos_inf_count as f64;
        let total = n + (neg + pos);
        if total == 0.0 {
            return Ok(None);
        }
        let mass = if (value - value) != 0.0 {
            if value < 0.0 {
                neg * 0.5
            } else {
                total - pos * 0.5
            }
        } else if n == 0.0 || value < self.min {
            neg
        } else if value > self.max {
            neg + n
        } else {
            let mut scratch = CompactScratch::default();
            scratch.work.extend_from_slice(&self.centroids);
            let mut flushed = Vec::with_capacity(self.centroids.len());
            compress_into(&mut scratch, &mut flushed, n, self.compression, self.cap);
            neg + td_mass(&flushed, value, self.min, self.max, n - 0.5)
        };
        Ok(Some(mass / total))
    }

    /// Bit-exact structural equality (compares headers and raw IEEE-754 bits of every centroid).
    pub fn bit_eq(&self, other: &Self) -> bool {
        if self.compression != other.compression
            || self.cap != other.cap
            || self.finite_count != other.finite_count
            || self.neg_inf_count != other.neg_inf_count
            || self.pos_inf_count != other.pos_inf_count
            || self.min.to_bits() != other.min.to_bits()
            || self.max.to_bits() != other.max.to_bits()
            || self.centroids.len() != other.centroids.len()
        {
            return false;
        }
        self.centroids.iter().zip(&other.centroids).all(|(a, b)| {
            a.mean.to_bits() == b.mean.to_bits() && a.weight.to_bits() == b.weight.to_bits()
        })
    }
}
