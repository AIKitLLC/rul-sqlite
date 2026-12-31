//! Sterbenz-shift exact streaming central moments (mean, M2, M3, M4).
//!
//! Algorithm inspired by `alienlang/alien@80169ab2`:
//! - When every non-null lane is finite and within `(1 ± 2^-8) * x0`,
//!   Sterbenz's Lemma guarantees `(x - x0)` is IEEE-754 bit-exact, eliminating
//!   catastrophic rounding of the running mean and central moments at large
//!   offsets (such as `1e16`).
//! - When any lane is `NaN`, `±inf`, or outside `(1 ± 2^-8) * x0` (or when
//!   `x0 == 0.0` or fewer than two valid lanes exist), origin selection returns
//!   `0.0` so the single loop body runs unshifted, preserving exact `-0.0`
//!   mean signs and keeping cancelling values (`[1e16, -1e16, ...]`) accurate.
//! - Zero heap allocations, zero recursion, zero `unsafe`, and WASM-safe.

use crate::StatsError;

/// Exact relative half-width `2^-8` for Sterbenz-shift origin admission.
///
/// Any lane in `[(1 - 2^-8) * x0, (1 + 2^-8) * x0]` (clamped to finite bounds
/// near `±f64::MAX`) lies strictly inside Sterbenz's `[0.5 * x0, 2.0 * x0]`
/// interval (reversed when `x0 < 0.0`), so `x - x0` is exact in IEEE-754.
pub const STERBENZ_FRAC: f64 = 0.00390625;

/// Chunk width for the branch-light inner loop of `in_sterbenz`.
const STERBENZ_CHUNK: usize = 32;

/// Central moment accumulator storing sample count, mean, and unnormalized
/// second through fourth central moments (`M2`, `M3`, `M4`).
///
/// Derived statistics use population formulas by default (`variance` = `M2 / n`,
/// `stddev` = `sqrt(M2 / n)`, `skewness` = `sqrt(n) * M3 / M2^(3/2)`,
/// `excess_kurtosis` = `n * M4 / M2^2 - 3`), with `sample_variance` /
/// `sample_stddev` (`ddof = 1`) and `variance_with_ddof(ddof)` also provided.
///
/// Note on cross-batch `merge` / `add_batch` at huge offsets (e.g. `1e16`):
/// within each slice scan, the running mean stays shifted until finalization so
/// `M2`, `M3`, and `M4` are exact; once materialized into the 40-byte
/// `Moments { count, mean, m2, m3, m4 }`, `mean = base + mu` is rounded to the
/// ULP of `base` (`2.0` at `1e16`), so merging separate offset chunks can lose
/// sub-ULP precision in `b.mean - a.mean`. Prefer a single `from_f64_shifted`
/// scan when offset samples are already contiguous.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Moments {
    /// Number of non-null samples folded into this accumulator.
    pub count: u64,
    /// Arithmetic mean (preserves `-0.0` for unshifted singleton `[-0.0]`).
    pub mean: f64,
    /// Unnormalized second central moment: `sum((x_i - mean)^2)`.
    pub m2: f64,
    /// Unnormalized third central moment: `sum((x_i - mean)^3)`.
    pub m3: f64,
    /// Unnormalized fourth central moment: `sum((x_i - mean)^4)`.
    pub m4: f64,
}

#[inline(always)]
fn sterbenz_bounds(x0: f64) -> Option<(f64, f64)> {
    if !x0.is_finite() || x0 == 0.0 {
        return None;
    }
    let d = STERBENZ_FRAC * x0.abs();
    let raw_lo = x0 - d;
    let raw_hi = x0 + d;
    // Clamp overflowed bounds at ±f64::MAX so ±inf and NaN are always rejected
    // by `x >= lo && x <= hi` while extreme finite clusters stay eligible.
    let lo = if raw_lo.is_finite() { raw_lo } else { f64::MIN };
    let hi = if raw_hi.is_finite() { raw_hi } else { f64::MAX };
    Some((lo, hi))
}

#[inline(always)]
fn in_band(x: f64, lo: f64, hi: f64) -> bool {
    // IEEE-754: false for NaN, false for -inf (finite lo), false for +inf (finite hi).
    x >= lo && x <= hi
}

/// Returns `values[0]` as a Sterbenz-exact shift origin iff `values.len() > 1`,
/// `values[0]` is finite and non-zero, and every lane in `values` is finite
/// and inside `(1 ± 2^-8) * values[0]`. Otherwise returns `0.0` (unshifted).
#[inline]
pub fn shift_origin(values: &[f64]) -> f64 {
    if values.len() <= 1 {
        return 0.0;
    }
    let x0 = values[0];
    let Some((lo, hi)) = sterbenz_bounds(x0) else {
        return 0.0;
    };
    // Quick exit on element 1 so random/unshifted data pays O(1) cost.
    if !in_band(values[1], lo, hi) {
        return 0.0;
    }
    let (chunks, remainder) = values[2..].as_chunks::<STERBENZ_CHUNK>();
    for chunk in chunks {
        let mut ok = true;
        for &x in chunk {
            ok &= in_band(x, lo, hi);
        }
        if !ok {
            return 0.0;
        }
    }
    for &x in remainder {
        if !in_band(x, lo, hi) {
            return 0.0;
        }
    }
    x0
}

/// Widened-`f64` equivalent of [`shift_origin`] for `f32` slices.
#[inline]
pub fn shift_origin_f32(values: &[f32]) -> f64 {
    if values.len() <= 1 {
        return 0.0;
    }
    let x0 = f64::from(values[0]);
    let Some((lo, hi)) = sterbenz_bounds(x0) else {
        return 0.0;
    };
    if !in_band(f64::from(values[1]), lo, hi) {
        return 0.0;
    }
    let (chunks, remainder) = values[2..].as_chunks::<STERBENZ_CHUNK>();
    for chunk in chunks {
        let mut ok = true;
        for &raw in chunk {
            ok &= in_band(f64::from(raw), lo, hi);
        }
        if !ok {
            return 0.0;
        }
    }
    for &raw in remainder {
        if !in_band(f64::from(raw), lo, hi) {
            return 0.0;
        }
    }
    x0
}

#[inline(always)]
fn bitmap_is_valid(bitmap: &[u64], i: usize) -> bool {
    (bitmap[i >> 6] >> (i & 63)) & 1 != 0
}

#[inline(always)]
fn check_bitmap(values_len: usize, bitmap: &[u64]) -> Result<(), StatsError> {
    let min_words = values_len.div_ceil(64);
    if bitmap.len() < min_words {
        return Err(StatsError::BitmapTooShort {
            values_len,
            words_len: bitmap.len(),
            min_words,
        });
    }
    Ok(())
}

#[inline(always)]
fn check_mask(values_len: usize, mask: &[u8]) -> Result<(), StatsError> {
    if mask.len() != values_len {
        return Err(StatsError::MaskLengthMismatch {
            values_len,
            mask_len: mask.len(),
        });
    }
    Ok(())
}

#[inline(always)]
fn step_pebay(
    k: &mut f64,
    mu: &mut f64,
    s2: &mut f64,
    s3: &mut f64,
    s4: &mut f64,
    raw: f64,
    base: f64,
) {
    let x = if base == 0.0 { raw } else { raw - base };
    let d = x - *mu;
    let u = d / *k;
    let u2 = u * u;
    let w = (d * u) * (*k - 1.0);
    let s2_old = *s2;
    let s3_old = *s3;
    *s4 += w * u2 * (*k * (*k - 3.0) + 3.0) + (6.0 * u2 * s2_old - 4.0 * u * s3_old);
    *s3 += u * (w * (*k - 2.0) - 3.0 * s2_old);
    *s2 = s2_old + w;
    *mu += u;
    *k += 1.0;
}

#[inline(always)]
fn checked_moments(
    count: u64,
    base: f64,
    mu: f64,
    s2: f64,
    s3: f64,
    s4: f64,
) -> Result<Moments, StatsError> {
    if count == 0 {
        return Err(StatsError::Empty);
    }
    let mean = if base == 0.0 { mu } else { base + mu };
    let out = Moments {
        count,
        mean,
        m2: s2,
        m3: s3,
        m4: s4,
    };
    out.validate()?;
    Ok(out)
}

#[inline(always)]
fn finish_or_empty(
    count: u64,
    base: f64,
    mu: f64,
    s2: f64,
    s3: f64,
    s4: f64,
) -> Result<Moments, StatsError> {
    if count == 0 {
        return Err(StatsError::Empty);
    }
    checked_moments(count, base, mu, s2, s3, s4)
}

#[inline]
fn collect_slice_f64(values: &[f64], base: f64) -> Result<Moments, StatsError> {
    if values.is_empty() {
        return Err(StatsError::Empty);
    }
    let mut k = 2.0_f64;
    let mut mu = if base == 0.0 { values[0] } else { 0.0 };
    let mut s2 = 0.0_f64;
    let mut s3 = 0.0_f64;
    let mut s4 = 0.0_f64;
    for &raw in &values[1..] {
        step_pebay(&mut k, &mut mu, &mut s2, &mut s3, &mut s4, raw, base);
    }
    checked_moments(values.len() as u64, base, mu, s2, s3, s4)
}

#[inline]
fn collect_slice_f32(values: &[f32], base: f64) -> Result<Moments, StatsError> {
    if values.is_empty() {
        return Err(StatsError::Empty);
    }
    let mut k = 2.0_f64;
    let mut mu = if base == 0.0 {
        f64::from(values[0])
    } else {
        0.0
    };
    let mut s2 = 0.0_f64;
    let mut s3 = 0.0_f64;
    let mut s4 = 0.0_f64;
    for &raw in &values[1..] {
        step_pebay(
            &mut k,
            &mut mu,
            &mut s2,
            &mut s3,
            &mut s4,
            f64::from(raw),
            base,
        );
    }
    checked_moments(values.len() as u64, base, mu, s2, s3, s4)
}

/// Finds the first valid index, its value, and whether all remaining valid
/// lanes lie inside the Sterbenz band around that value.
#[inline]
fn origin_and_first<F>(len: usize, mut get: F) -> Result<(usize, f64, f64), StatsError>
where
    F: FnMut(usize) -> Option<f64>,
{
    let mut first_idx = None;
    let mut first_val = 0.0;
    for i in 0..len {
        if let Some(v) = get(i) {
            first_idx = Some(i);
            first_val = v;
            break;
        }
    }
    let Some(start) = first_idx else {
        return Err(StatsError::Empty);
    };
    let Some((lo, hi)) = sterbenz_bounds(first_val) else {
        return Ok((start, first_val, 0.0));
    };
    let mut saw_second = false;
    for i in (start + 1)..len {
        if let Some(v) = get(i) {
            saw_second = true;
            if !in_band(v, lo, hi) {
                return Ok((start, first_val, 0.0));
            }
        }
    }
    let base = if saw_second { first_val } else { 0.0 };
    Ok((start, first_val, base))
}

#[inline]
fn collect_masked<F>(len: usize, mut get: F) -> Result<Moments, StatsError>
where
    F: FnMut(usize) -> Option<f64>,
{
    let (start, first_val, base) = origin_and_first(len, &mut get)?;
    let mut count = 1u64;
    let mut k = 2.0_f64;
    let mut mu = if base == 0.0 { first_val } else { 0.0 };
    let mut s2 = 0.0_f64;
    let mut s3 = 0.0_f64;
    let mut s4 = 0.0_f64;
    for i in (start + 1)..len {
        if let Some(raw) = get(i) {
            step_pebay(&mut k, &mut mu, &mut s2, &mut s3, &mut s4, raw, base);
            count += 1;
        }
    }
    finish_or_empty(count, base, mu, s2, s3, s4)
}

impl Moments {
    /// Returns an empty accumulator (`count == 0`, zero moments).
    #[inline]
    pub const fn empty() -> Self {
        Self {
            count: 0,
            mean: 0.0,
            m2: 0.0,
            m3: 0.0,
            m4: 0.0,
        }
    }

    /// Returns `true` when no samples have been accumulated.
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Validates accumulator invariants (finite moments, non-negative even moments).
    #[inline]
    pub fn validate(&self) -> Result<(), StatsError> {
        if self.count == 0 {
            if self.mean == 0.0
                && self.mean.is_sign_positive()
                && self.m2 == 0.0
                && self.m3 == 0.0
                && self.m4 == 0.0
            {
                return Err(StatsError::Empty);
            }
            return Err(StatsError::InvalidAccumulator);
        }
        if !self.mean.is_finite()
            || !self.m2.is_finite()
            || !self.m3.is_finite()
            || !self.m4.is_finite()
        {
            return Err(StatsError::NonFiniteOrOverflow);
        }
        if self.m2 < 0.0 || self.m4 < 0.0 {
            return Err(StatsError::InvalidAccumulator);
        }
        Ok(())
    }

    #[inline]
    fn validate_or_empty(&self) -> Result<(), StatsError> {
        if self.count == 0 {
            if self.mean == 0.0
                && self.mean.is_sign_positive()
                && self.m2 == 0.0
                && self.m3 == 0.0
                && self.m4 == 0.0
            {
                return Ok(());
            }
            return Err(StatsError::InvalidAccumulator);
        }
        self.validate()
    }

    /// Computes central moments over a non-null `f64` slice using Sterbenz-shift
    /// origin selection (alias for [`Self::from_f64_shifted`]).
    #[inline]
    pub fn from_f64(values: &[f64]) -> Result<Self, StatsError> {
        Self::from_f64_shifted(values)
    }

    /// Computes central moments over a non-null `f64` slice with Sterbenz-shift
    /// origin selection (`shift_origin`), keeping a single loop body parameterized
    /// by `base` (`0.0` = unshifted, preserving exact `-0.0` means).
    #[inline]
    pub fn from_f64_shifted(values: &[f64]) -> Result<Self, StatsError> {
        let base = shift_origin(values);
        collect_slice_f64(values, base)
    }

    /// Computes central moments over an `f64` slice with an optional LSB-first
    /// `u64` validity bitmap (`1` = valid, `0` = NULL).
    pub fn from_f64_validity(values: &[f64], validity: Option<&[u64]>) -> Result<Self, StatsError> {
        let Some(bitmap) = validity else {
            return Self::from_f64_shifted(values);
        };
        check_bitmap(values.len(), bitmap)?;
        collect_masked(values.len(), |i| {
            bitmap_is_valid(bitmap, i).then_some(values[i])
        })
    }

    /// Computes central moments over an `f64` slice with an optional byte mask
    /// (`0` = NULL, non-zero = valid).
    pub fn from_f64_mask(values: &[f64], valid: Option<&[u8]>) -> Result<Self, StatsError> {
        let Some(mask) = valid else {
            return Self::from_f64_shifted(values);
        };
        check_mask(values.len(), mask)?;
        collect_masked(values.len(), |i| (mask[i] != 0).then_some(values[i]))
    }

    /// Computes central moments over a non-null `f32` slice widened exactly to `f64`
    /// with Sterbenz-shift origin selection.
    #[inline]
    pub fn from_f32(values: &[f32]) -> Result<Self, StatsError> {
        Self::from_f32_shifted(values)
    }

    /// Computes central moments over a non-null `f32` slice widened exactly to `f64`
    /// using Sterbenz-shift origin selection (`shift_origin_f32`).
    #[inline]
    pub fn from_f32_shifted(values: &[f32]) -> Result<Self, StatsError> {
        let base = shift_origin_f32(values);
        collect_slice_f32(values, base)
    }

    /// Computes central moments over an `f32` slice with an optional LSB-first
    /// `u64` validity bitmap (`1` = valid, `0` = NULL).
    pub fn from_f32_validity(values: &[f32], validity: Option<&[u64]>) -> Result<Self, StatsError> {
        let Some(bitmap) = validity else {
            return Self::from_f32_shifted(values);
        };
        check_bitmap(values.len(), bitmap)?;
        collect_masked(values.len(), |i| {
            bitmap_is_valid(bitmap, i).then(|| f64::from(values[i]))
        })
    }

    /// Computes central moments over an `f32` slice with an optional byte mask
    /// (`0` = NULL, non-zero = valid).
    pub fn from_f32_mask(values: &[f32], valid: Option<&[u8]>) -> Result<Self, StatsError> {
        let Some(mask) = valid else {
            return Self::from_f32_shifted(values);
        };
        check_mask(values.len(), mask)?;
        collect_masked(values.len(), |i| {
            (mask[i] != 0).then(|| f64::from(values[i]))
        })
    }

    /// Folds an `f64` batch into `self` via Sterbenz-shift scan + Chan/Pébay [`Self::merge`].
    ///
    /// Empty batches are a no-op (after validating `self`). Errors leave `self` unchanged.
    pub fn add_batch(&mut self, values: &[f64]) -> Result<(), StatsError> {
        self.validate_or_empty()?;
        if values.is_empty() {
            return Ok(());
        }
        let batch = Self::from_f64_shifted(values)?;
        *self = self.merge(&batch)?;
        Ok(())
    }

    /// Folds an `f64` batch with optional `u64` validity bitmap into `self`.
    /// All-NULL or empty batches are a no-op; errors leave `self` unchanged.
    pub fn add_batch_f64_validity(
        &mut self,
        values: &[f64],
        validity: Option<&[u64]>,
    ) -> Result<(), StatsError> {
        self.validate_or_empty()?;
        match Self::from_f64_validity(values, validity) {
            Ok(batch) => {
                *self = self.merge(&batch)?;
                Ok(())
            }
            Err(StatsError::Empty) => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Folds an `f64` batch with optional byte mask (`0` = NULL) into `self`.
    /// All-NULL or empty batches are a no-op; errors leave `self` unchanged.
    pub fn add_batch_f64_mask(
        &mut self,
        values: &[f64],
        valid: Option<&[u8]>,
    ) -> Result<(), StatsError> {
        self.validate_or_empty()?;
        match Self::from_f64_mask(values, valid) {
            Ok(batch) => {
                *self = self.merge(&batch)?;
                Ok(())
            }
            Err(StatsError::Empty) => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Folds an `f32` batch into `self` via Sterbenz-shift scan + Chan/Pébay [`Self::merge`].
    /// Empty batches are a no-op; errors leave `self` unchanged.
    pub fn add_batch_f32(&mut self, values: &[f32]) -> Result<(), StatsError> {
        self.validate_or_empty()?;
        if values.is_empty() {
            return Ok(());
        }
        let batch = Self::from_f32_shifted(values)?;
        *self = self.merge(&batch)?;
        Ok(())
    }

    /// Folds an `f32` batch with optional `u64` validity bitmap into `self`.
    /// All-NULL or empty batches are a no-op; errors leave `self` unchanged.
    pub fn add_batch_f32_validity(
        &mut self,
        values: &[f32],
        validity: Option<&[u64]>,
    ) -> Result<(), StatsError> {
        self.validate_or_empty()?;
        match Self::from_f32_validity(values, validity) {
            Ok(batch) => {
                *self = self.merge(&batch)?;
                Ok(())
            }
            Err(StatsError::Empty) => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Folds an `f32` batch with optional byte mask (`0` = NULL) into `self`.
    /// All-NULL or empty batches are a no-op; errors leave `self` unchanged.
    pub fn add_batch_f32_mask(
        &mut self,
        values: &[f32],
        valid: Option<&[u8]>,
    ) -> Result<(), StatsError> {
        self.validate_or_empty()?;
        match Self::from_f32_mask(values, valid) {
            Ok(batch) => {
                *self = self.merge(&batch)?;
                Ok(())
            }
            Err(StatsError::Empty) => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Combines two moment accumulators via Chan/Golub/LeVeque & Pébay (2008)
    /// parallel central-moment merge formulas up to `M4`.
    pub fn merge(&self, other: &Self) -> Result<Self, StatsError> {
        self.validate_or_empty()?;
        other.validate_or_empty()?;
        if self.count == 0 {
            return Ok(*other);
        }
        if other.count == 0 {
            return Ok(*self);
        }
        let total = self
            .count
            .checked_add(other.count)
            .ok_or(StatsError::CountOverflow)?;
        let na = self.count as f64;
        let nb = other.count as f64;
        let n = total as f64;
        let delta = other.mean - self.mean;
        let mean = if delta.is_finite() {
            if self.count >= other.count {
                self.mean + delta * (nb / n)
            } else {
                other.mean - delta * (na / n)
            }
        } else {
            self.mean * (na / n) + other.mean * (nb / n)
        };
        let delta_n = delta / n;
        let delta_n2 = delta_n * delta_n;
        let term1 = delta * delta_n * na * nb;
        let m2 = self.m2 + other.m2 + term1;
        let m3 = self.m3
            + other.m3
            + term1 * delta_n * (na - nb)
            + 3.0 * delta_n * (na * other.m2 - nb * self.m2);
        let m4 = self.m4
            + other.m4
            + term1 * delta_n2 * (na * na - na * nb + nb * nb)
            + 6.0 * delta_n2 * (na * na * other.m2 + nb * nb * self.m2)
            + 4.0 * delta_n * (na * other.m3 - nb * self.m3);
        let out = Self {
            count: total,
            mean,
            m2,
            m3,
            m4,
        };
        out.validate()?;
        Ok(out)
    }

    /// Population variance (`M2 / count`, i.e., `ddof = 0`).
    #[inline]
    pub fn variance(&self) -> Result<f64, StatsError> {
        self.variance_with_ddof(0)
    }

    /// Sample variance (`M2 / (count - 1)`, i.e., `ddof = 1`).
    /// Fails closed on empty or singleton samples.
    #[inline]
    pub fn sample_variance(&self) -> Result<f64, StatsError> {
        self.variance_with_ddof(1)
    }

    /// Variance with arbitrary degrees-of-freedom offset `ddof` (`M2 / (count - ddof)`).
    #[inline]
    pub fn variance_with_ddof(&self, ddof: u64) -> Result<f64, StatsError> {
        self.validate()?;
        if ddof >= self.count {
            return Err(StatsError::InvalidDdof {
                ddof,
                count: self.count,
            });
        }
        let v = self.m2 / ((self.count - ddof) as f64);
        if v.is_finite() {
            Ok(v)
        } else {
            Err(StatsError::NonFiniteOrOverflow)
        }
    }

    /// Population standard deviation (`sqrt(M2 / count)`).
    #[inline]
    pub fn stddev(&self) -> Result<f64, StatsError> {
        Ok(self.variance()?.sqrt())
    }

    /// Sample standard deviation (`sqrt(M2 / (count - 1))`).
    #[inline]
    pub fn sample_stddev(&self) -> Result<f64, StatsError> {
        Ok(self.sample_variance()?.sqrt())
    }

    /// Population skewness: `sqrt(count) * M3 / M2^(3/2)`.
    ///
    /// Fails closed if `count < 3`, `m2 == 0.0`, or the result is non-finite.
    #[inline]
    pub fn skewness(&self) -> Result<f64, StatsError> {
        self.validate()?;
        if self.count < 3 {
            return Err(StatsError::InsufficientSamples {
                required: 3,
                actual: self.count,
            });
        }
        if self.m2 == 0.0 {
            return Err(StatsError::ZeroVariance);
        }
        let m2_sqrt = self.m2.sqrt();
        let g1 = ((self.m3 / self.m2) / m2_sqrt) * (self.count as f64).sqrt();
        if g1.is_finite() {
            Ok(g1)
        } else {
            Err(StatsError::NonFiniteOrOverflow)
        }
    }

    /// Population excess kurtosis: `count * M4 / M2^2 - 3`.
    ///
    /// Fails closed if `count < 4`, `m2 == 0.0`, or the result is non-finite.
    #[inline]
    pub fn excess_kurtosis(&self) -> Result<f64, StatsError> {
        self.validate()?;
        if self.count < 4 {
            return Err(StatsError::InsufficientSamples {
                required: 4,
                actual: self.count,
            });
        }
        if self.m2 == 0.0 {
            return Err(StatsError::ZeroVariance);
        }
        let g2 = ((self.count as f64) * (self.m4 / self.m2)) / self.m2 - 3.0;
        if g2.is_finite() {
            Ok(g2)
        } else {
            Err(StatsError::NonFiniteOrOverflow)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sterbenz_origin_selection_rules() {
        assert_eq!(shift_origin(&[]), 0.0);
        assert_eq!(shift_origin(&[1e16]), 0.0);
        assert_eq!(shift_origin(&[-0.0]), 0.0);
        assert_eq!(shift_origin(&[0.0, 0.0]), 0.0);
        assert_eq!(shift_origin(&[1e16, 1e16 + 100.0]), 1e16);
        assert_eq!(shift_origin(&[-1e16, -1e16 - 100.0]), -1e16);
        // Outside (1 ± 2^-8)*x0 -> unshifted
        assert_eq!(shift_origin(&[1e16, 1e16 * (1.0 + 1.0 / 128.0)]), 0.0);
        assert_eq!(shift_origin(&[1e16, -1e16, 1.0, 1.0]), 0.0);
        assert_eq!(shift_origin(&[1e16, 1e16, -2e16, 1.0]), 0.0);
        // Non-finite rejection
        assert_eq!(shift_origin(&[1e16, f64::NAN]), 0.0);
        assert_eq!(shift_origin(&[1e16, f64::INFINITY]), 0.0);
        assert_eq!(shift_origin(&[f64::MAX, f64::INFINITY]), 0.0);
        assert_eq!(shift_origin(&[f64::MIN, f64::NEG_INFINITY]), 0.0);
        assert_eq!(shift_origin(&[f64::NAN, 1.0]), 0.0);
    }

    #[test]
    fn singleton_and_neg_zero_preserved() {
        let mz = Moments::from_f64(&[-0.0]).unwrap();
        assert_eq!(mz.count, 1);
        assert_eq!(mz.mean.to_bits(), (-0.0_f64).to_bits());
        assert_eq!(mz.variance().unwrap(), 0.0);
        assert_eq!(
            mz.sample_variance(),
            Err(StatsError::InvalidDdof { ddof: 1, count: 1 })
        );
        assert_eq!(
            mz.skewness(),
            Err(StatsError::InsufficientSamples {
                required: 3,
                actual: 1
            })
        );
        assert_eq!(
            mz.excess_kurtosis(),
            Err(StatsError::InsufficientSamples {
                required: 4,
                actual: 1
            })
        );

        let mz32 = Moments::from_f32(&[-0.0_f32]).unwrap();
        assert_eq!(mz32.mean.to_bits(), (-0.0_f64).to_bits());
    }

    #[test]
    fn empty_and_non_finite_fail_closed() {
        assert_eq!(Moments::from_f64(&[]), Err(StatsError::Empty));
        assert_eq!(Moments::from_f32(&[]), Err(StatsError::Empty));
        assert_eq!(
            Moments::from_f64(&[1.0, f64::NAN]),
            Err(StatsError::NonFiniteOrOverflow)
        );
        assert_eq!(
            Moments::from_f64(&[1.0, f64::INFINITY]),
            Err(StatsError::NonFiniteOrOverflow)
        );
        assert_eq!(
            Moments::from_f64(&[-1e308, 0.0, 1e308]),
            Err(StatsError::NonFiniteOrOverflow)
        );
    }
}
