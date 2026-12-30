#![allow(clippy::eq_op, clippy::neg_cmp_op_on_partial_ord)]
//! Branch-light IEEE-754 zone-map builder for `f64` and `f32` columns.
//!
//! Inspired by `alienlang/alien@12e71eda`:
//! - A single `(x - x) == 0.0` check separates finite lanes from `±inf`/`NaN`.
//! - `x + 0.0` canonicalizes `-0.0` to `+0.0` in round-to-nearest-even mode
//!   while preserving subnormals and all other finite IEEE-754 values.
//! - Initializing `min = +inf`, `max = -inf`, and `prev = NaN` eliminates
//!   both the `finite_count == 0` bound-seeding branch and the per-lane
//!   `seen` flag branch, while naturally yielding the exact `(+inf, -inf)`
//!   sentinel whenever no finite non-null value exists (empty, all-NULL,
//!   all-NaN, or infinity-only blocks).
//! - Total-order sort flags (`FLAG_ASC`, `FLAG_DESC`) follow
//!   `-inf < finite < +inf < NaN` (with `-0.0` and `+0.0` equal in value,
//!   and any NULL clearing `FLAG_ALL_NOT_NULL`, `FLAG_ASC`, and `FLAG_DESC`).

use std::fmt;

/// Bit flag: block is non-decreasing in total order (`-inf < finite < +inf < NaN`) and has no NULLs.
pub const FLAG_ASC: u8 = 1 << 0;
/// Bit flag: block is non-increasing in total order (`NaN > +inf > finite > -inf`) and has no NULLs.
pub const FLAG_DESC: u8 = 1 << 1;
/// Bit flag: block contains zero NULL rows.
pub const FLAG_ALL_NOT_NULL: u8 = 1 << 2;
/// Bit flag: at least one non-null lane had the exact IEEE-754 `-0.0` bit pattern.
pub const FLAG_HAS_NEG_ZERO: u8 = 1 << 3;
/// Bit flag: at least one non-null lane was `+inf`.
pub const FLAG_HAS_POS_INF: u8 = 1 << 4;
/// Bit flag: at least one non-null lane was `-inf`.
pub const FLAG_HAS_NEG_INF: u8 = 1 << 5;
/// Bit flag: at least one non-null lane was `NaN`.
pub const FLAG_HAS_NAN: u8 = 1 << 6;

const F64_NEG_ZERO_BITS: u64 = 0x8000_0000_0000_0000;
const F32_NEG_ZERO_BITS: u32 = 0x8000_0000;

/// Errors returned when a caller passes a malformed validity bitmap or bool mask.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ZoneMapError {
    /// Validity bitmap had fewer `u64` words than `values.len().div_ceil(64)`.
    BitmapTooShort {
        values_len: usize,
        words_len: usize,
        min_words: usize,
    },
    /// Validity bool slice length did not match `values.len()`.
    MaskLengthMismatch { values_len: usize, mask_len: usize },
}

impl fmt::Display for ZoneMapError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            ZoneMapError::BitmapTooShort {
                values_len,
                words_len,
                min_words,
            } => write!(
                f,
                "zonemap: validity bitmap has {words_len} word(s), need at least {min_words} for {values_len} value(s)"
            ),
            ZoneMapError::MaskLengthMismatch {
                values_len,
                mask_len,
            } => write!(
                f,
                "zonemap: validity mask length {mask_len} does not match values length {values_len}"
            ),
        }
    }
}

impl std::error::Error for ZoneMapError {}

/// Total-order IEEE-754 zone map covering both `f64` and widened `f32` blocks.
///
/// `min` and `max` store exact finite non-null bounds (canonicalizing `-0.0`
/// to `+0.0`). When `finite_count == 0` (empty, all-NULL, all-NaN, or
/// infinity-only blocks), `(min, max)` equals the exact sentinel
/// `(f64::INFINITY, f64::NEG_INFINITY)`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ZoneMap {
    /// Minimum finite non-null value (or `+inf` when `finite_count == 0`).
    pub min: f64,
    /// Maximum finite non-null value (or `-inf` when `finite_count == 0`).
    pub max: f64,
    /// Number of finite non-null rows (includes `-0.0`, `+0.0`, and subnormals).
    pub finite_count: u64,
    /// Number of NULL rows (0 when built without a validity mask/bitmap).
    pub null_count: u64,
    /// Number of non-null `NaN` rows (any payload, quiet or signaling).
    pub nan_count: u64,
    /// Number of non-null `-inf` or `+inf` rows.
    pub inf_count: u64,
    /// Packed `FLAG_*` bitmask.
    pub flags: u8,
}

#[inline(always)]
fn finalize_order_flags(flags: u8, null_count: u64, asc: bool, desc: bool) -> u8 {
    if null_count == 0 {
        flags | FLAG_ALL_NOT_NULL | u8::from(asc) | (u8::from(desc) << 1)
    } else {
        flags
    }
}

#[inline(always)]
fn bitmap_is_valid(bitmap: &[u64], i: usize) -> bool {
    (bitmap[i >> 6] >> (i & 63)) & 1 != 0
}

#[inline(always)]
fn check_bitmap(values_len: usize, bitmap: &[u64]) -> Result<(), ZoneMapError> {
    let min_words = values_len.div_ceil(64);
    if bitmap.len() < min_words {
        return Err(ZoneMapError::BitmapTooShort {
            values_len,
            words_len: bitmap.len(),
            min_words,
        });
    }
    Ok(())
}

#[inline(always)]
fn check_mask(values_len: usize, mask: &[bool]) -> Result<(), ZoneMapError> {
    if mask.len() != values_len {
        return Err(ZoneMapError::MaskLengthMismatch {
            values_len,
            mask_len: mask.len(),
        });
    }
    Ok(())
}

impl ZoneMap {
    /// Returns the empty zone map with exact `(+inf, -inf)` sentinel bounds.
    #[inline]
    pub const fn empty() -> Self {
        Self {
            min: f64::INFINITY,
            max: f64::NEG_INFINITY,
            finite_count: 0,
            null_count: 0,
            nan_count: 0,
            inf_count: 0,
            flags: FLAG_ALL_NOT_NULL | FLAG_ASC | FLAG_DESC,
        }
    }

    /// Build a zone map over a non-null `f64` slice using the branch-light scan.
    #[inline]
    pub fn from_f64(values: &[f64]) -> Self {
        let mut mn = f64::INFINITY;
        let mut mx = f64::NEG_INFINITY;
        let mut finite_count = 0u64;
        let mut nan_count = 0u64;
        let mut inf_count = 0u64;
        let mut flags = 0u8;
        let mut prev = f64::NAN;
        let mut asc = true;
        let mut desc = true;

        for (i, &x) in values.iter().enumerate() {
            if (x - x) == 0.0 {
                let cx = x + 0.0;
                if cx < mn {
                    mn = cx;
                }
                if cx > mx {
                    mx = cx;
                }
                finite_count += 1;
                if x.to_bits() == F64_NEG_ZERO_BITS {
                    flags |= FLAG_HAS_NEG_ZERO;
                }
                asc &= (nan_count == 0) & !(prev > x);
                desc &= !(prev < x);
            } else {
                let is_nan = x != x;
                if is_nan {
                    flags |= FLAG_HAS_NAN;
                    asc &= !(prev > x);
                    desc &= (i as u64) == nan_count;
                    nan_count += 1;
                } else {
                    inf_count += 1;
                    flags |= if x > 0.0 {
                        FLAG_HAS_POS_INF
                    } else {
                        FLAG_HAS_NEG_INF
                    };
                    asc &= (nan_count == 0) & !(prev > x);
                    desc &= !(prev < x);
                }
            }
            prev = x;
        }

        Self {
            min: mn,
            max: mx,
            finite_count,
            null_count: 0,
            nan_count,
            inf_count,
            flags: finalize_order_flags(flags, 0, asc, desc),
        }
    }

    /// Build a zone map over an `f64` slice with an optional LSB-first `u64` validity bitmap.
    ///
    /// Bit `i` equal to `1` means row `i` is non-null; `0` means NULL.
    pub fn from_f64_validity(
        values: &[f64],
        validity: Option<&[u64]>,
    ) -> Result<Self, ZoneMapError> {
        let Some(bitmap) = validity else {
            return Ok(Self::from_f64(values));
        };
        check_bitmap(values.len(), bitmap)?;

        let mut mn = f64::INFINITY;
        let mut mx = f64::NEG_INFINITY;
        let mut finite_count = 0u64;
        let mut null_count = 0u64;
        let mut nan_count = 0u64;
        let mut inf_count = 0u64;
        let mut flags = 0u8;
        let mut prev = f64::NAN;
        let mut asc = true;
        let mut desc = true;

        for (i, &x) in values.iter().enumerate() {
            if !bitmap_is_valid(bitmap, i) {
                null_count += 1;
                asc = false;
                desc = false;
                continue;
            }
            if (x - x) == 0.0 {
                let cx = x + 0.0;
                if cx < mn {
                    mn = cx;
                }
                if cx > mx {
                    mx = cx;
                }
                finite_count += 1;
                if x.to_bits() == F64_NEG_ZERO_BITS {
                    flags |= FLAG_HAS_NEG_ZERO;
                }
                asc &= (nan_count == 0) & !(prev > x);
                desc &= !(prev < x);
            } else {
                let is_nan = x != x;
                if is_nan {
                    flags |= FLAG_HAS_NAN;
                    asc &= !(prev > x);
                    desc &= (i as u64) == nan_count;
                    nan_count += 1;
                } else {
                    inf_count += 1;
                    flags |= if x > 0.0 {
                        FLAG_HAS_POS_INF
                    } else {
                        FLAG_HAS_NEG_INF
                    };
                    asc &= (nan_count == 0) & !(prev > x);
                    desc &= !(prev < x);
                }
            }
            prev = x;
        }

        Ok(Self {
            min: mn,
            max: mx,
            finite_count,
            null_count,
            nan_count,
            inf_count,
            flags: finalize_order_flags(flags, null_count, asc, desc),
        })
    }

    /// Build a zone map over an `f64` slice with a per-row validity bool slice (`true` = non-null).
    pub fn from_f64_mask(values: &[f64], valid: &[bool]) -> Result<Self, ZoneMapError> {
        check_mask(values.len(), valid)?;

        let mut mn = f64::INFINITY;
        let mut mx = f64::NEG_INFINITY;
        let mut finite_count = 0u64;
        let mut null_count = 0u64;
        let mut nan_count = 0u64;
        let mut inf_count = 0u64;
        let mut flags = 0u8;
        let mut prev = f64::NAN;
        let mut asc = true;
        let mut desc = true;

        for (i, (&x, &is_valid)) in values.iter().zip(valid.iter()).enumerate() {
            if !is_valid {
                null_count += 1;
                asc = false;
                desc = false;
                continue;
            }
            if (x - x) == 0.0 {
                let cx = x + 0.0;
                if cx < mn {
                    mn = cx;
                }
                if cx > mx {
                    mx = cx;
                }
                finite_count += 1;
                if x.to_bits() == F64_NEG_ZERO_BITS {
                    flags |= FLAG_HAS_NEG_ZERO;
                }
                asc &= (nan_count == 0) & !(prev > x);
                desc &= !(prev < x);
            } else {
                let is_nan = x != x;
                if is_nan {
                    flags |= FLAG_HAS_NAN;
                    asc &= !(prev > x);
                    desc &= (i as u64) == nan_count;
                    nan_count += 1;
                } else {
                    inf_count += 1;
                    flags |= if x > 0.0 {
                        FLAG_HAS_POS_INF
                    } else {
                        FLAG_HAS_NEG_INF
                    };
                    asc &= (nan_count == 0) & !(prev > x);
                    desc &= !(prev < x);
                }
            }
            prev = x;
        }

        Ok(Self {
            min: mn,
            max: mx,
            finite_count,
            null_count,
            nan_count,
            inf_count,
            flags: finalize_order_flags(flags, null_count, asc, desc),
        })
    }

    /// Build a zone map over a non-null `f32` slice directly in `f32` (zero heap allocation),
    /// widening only the final finite bounds losslessly to `f64`.
    #[inline]
    pub fn from_f32(values: &[f32]) -> Self {
        let mut mn = f32::INFINITY;
        let mut mx = f32::NEG_INFINITY;
        let mut finite_count = 0u64;
        let mut nan_count = 0u64;
        let mut inf_count = 0u64;
        let mut flags = 0u8;
        let mut prev = f32::NAN;
        let mut asc = true;
        let mut desc = true;

        for (i, &x) in values.iter().enumerate() {
            if (x - x) == 0.0 {
                let cx = x + 0.0;
                if cx < mn {
                    mn = cx;
                }
                if cx > mx {
                    mx = cx;
                }
                finite_count += 1;
                if x.to_bits() == F32_NEG_ZERO_BITS {
                    flags |= FLAG_HAS_NEG_ZERO;
                }
                asc &= (nan_count == 0) & !(prev > x);
                desc &= !(prev < x);
            } else {
                let is_nan = x != x;
                if is_nan {
                    flags |= FLAG_HAS_NAN;
                    asc &= !(prev > x);
                    desc &= (i as u64) == nan_count;
                    nan_count += 1;
                } else {
                    inf_count += 1;
                    flags |= if x > 0.0 {
                        FLAG_HAS_POS_INF
                    } else {
                        FLAG_HAS_NEG_INF
                    };
                    asc &= (nan_count == 0) & !(prev > x);
                    desc &= !(prev < x);
                }
            }
            prev = x;
        }

        Self {
            min: mn as f64,
            max: mx as f64,
            finite_count,
            null_count: 0,
            nan_count,
            inf_count,
            flags: finalize_order_flags(flags, 0, asc, desc),
        }
    }

    /// Build a zone map over an `f32` slice with an optional LSB-first `u64` validity bitmap.
    pub fn from_f32_validity(
        values: &[f32],
        validity: Option<&[u64]>,
    ) -> Result<Self, ZoneMapError> {
        let Some(bitmap) = validity else {
            return Ok(Self::from_f32(values));
        };
        check_bitmap(values.len(), bitmap)?;

        let mut mn = f32::INFINITY;
        let mut mx = f32::NEG_INFINITY;
        let mut finite_count = 0u64;
        let mut null_count = 0u64;
        let mut nan_count = 0u64;
        let mut inf_count = 0u64;
        let mut flags = 0u8;
        let mut prev = f32::NAN;
        let mut asc = true;
        let mut desc = true;

        for (i, &x) in values.iter().enumerate() {
            if !bitmap_is_valid(bitmap, i) {
                null_count += 1;
                asc = false;
                desc = false;
                continue;
            }
            if (x - x) == 0.0 {
                let cx = x + 0.0;
                if cx < mn {
                    mn = cx;
                }
                if cx > mx {
                    mx = cx;
                }
                finite_count += 1;
                if x.to_bits() == F32_NEG_ZERO_BITS {
                    flags |= FLAG_HAS_NEG_ZERO;
                }
                asc &= (nan_count == 0) & !(prev > x);
                desc &= !(prev < x);
            } else {
                let is_nan = x != x;
                if is_nan {
                    flags |= FLAG_HAS_NAN;
                    asc &= !(prev > x);
                    desc &= (i as u64) == nan_count;
                    nan_count += 1;
                } else {
                    inf_count += 1;
                    flags |= if x > 0.0 {
                        FLAG_HAS_POS_INF
                    } else {
                        FLAG_HAS_NEG_INF
                    };
                    asc &= (nan_count == 0) & !(prev > x);
                    desc &= !(prev < x);
                }
            }
            prev = x;
        }

        Ok(Self {
            min: mn as f64,
            max: mx as f64,
            finite_count,
            null_count,
            nan_count,
            inf_count,
            flags: finalize_order_flags(flags, null_count, asc, desc),
        })
    }

    /// Build a zone map over an `f32` slice with a per-row validity bool slice (`true` = non-null).
    pub fn from_f32_mask(values: &[f32], valid: &[bool]) -> Result<Self, ZoneMapError> {
        check_mask(values.len(), valid)?;

        let mut mn = f32::INFINITY;
        let mut mx = f32::NEG_INFINITY;
        let mut finite_count = 0u64;
        let mut null_count = 0u64;
        let mut nan_count = 0u64;
        let mut inf_count = 0u64;
        let mut flags = 0u8;
        let mut prev = f32::NAN;
        let mut asc = true;
        let mut desc = true;

        for (i, (&x, &is_valid)) in values.iter().zip(valid.iter()).enumerate() {
            if !is_valid {
                null_count += 1;
                asc = false;
                desc = false;
                continue;
            }
            if (x - x) == 0.0 {
                let cx = x + 0.0;
                if cx < mn {
                    mn = cx;
                }
                if cx > mx {
                    mx = cx;
                }
                finite_count += 1;
                if x.to_bits() == F32_NEG_ZERO_BITS {
                    flags |= FLAG_HAS_NEG_ZERO;
                }
                asc &= (nan_count == 0) & !(prev > x);
                desc &= !(prev < x);
            } else {
                let is_nan = x != x;
                if is_nan {
                    flags |= FLAG_HAS_NAN;
                    asc &= !(prev > x);
                    desc &= (i as u64) == nan_count;
                    nan_count += 1;
                } else {
                    inf_count += 1;
                    flags |= if x > 0.0 {
                        FLAG_HAS_POS_INF
                    } else {
                        FLAG_HAS_NEG_INF
                    };
                    asc &= (nan_count == 0) & !(prev > x);
                    desc &= !(prev < x);
                }
            }
            prev = x;
        }

        Ok(Self {
            min: mn as f64,
            max: mx as f64,
            finite_count,
            null_count,
            nan_count,
            inf_count,
            flags: finalize_order_flags(flags, null_count, asc, desc),
        })
    }

    /// Merge two zone maps conservatively (order flags are preserved only when one side is empty).
    #[inline]
    pub fn merge(&self, other: &Self) -> Self {
        if self.row_count() == 0 {
            return *other;
        }
        if other.row_count() == 0 {
            return *self;
        }
        let null_count = self.null_count.saturating_add(other.null_count);
        let special = (self.flags | other.flags)
            & (FLAG_HAS_NEG_ZERO | FLAG_HAS_POS_INF | FLAG_HAS_NEG_INF | FLAG_HAS_NAN);
        let flags = if null_count == 0 {
            special | FLAG_ALL_NOT_NULL
        } else {
            special
        };
        Self {
            min: if other.min < self.min {
                other.min
            } else {
                self.min
            },
            max: if other.max > self.max {
                other.max
            } else {
                self.max
            },
            finite_count: self.finite_count.saturating_add(other.finite_count),
            null_count,
            nan_count: self.nan_count.saturating_add(other.nan_count),
            inf_count: self.inf_count.saturating_add(other.inf_count),
            flags,
        }
    }

    /// Total number of rows (finite + null + NaN + inf).
    #[inline]
    pub const fn row_count(&self) -> u64 {
        self.finite_count
            .saturating_add(self.null_count)
            .saturating_add(self.nan_count)
            .saturating_add(self.inf_count)
    }

    /// Total number of non-null rows (finite + NaN + inf).
    #[inline]
    pub const fn non_null_count(&self) -> u64 {
        self.finite_count
            .saturating_add(self.nan_count)
            .saturating_add(self.inf_count)
    }

    /// True iff the block has zero rows.
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.row_count() == 0
    }

    /// True iff the block is non-empty and every row is NULL.
    #[inline]
    pub const fn all_null(&self) -> bool {
        self.null_count > 0 && self.non_null_count() == 0
    }

    /// True iff the block has at least one non-null row and every non-null row is `NaN`.
    #[inline]
    pub const fn all_nan(&self) -> bool {
        let nn = self.non_null_count();
        nn > 0 && self.nan_count == nn
    }

    /// True iff the block contains at least one non-null `NaN`.
    #[inline]
    pub const fn has_nan(&self) -> bool {
        self.flags & FLAG_HAS_NAN != 0
    }

    /// True iff the block contains at least one non-null `-0.0`.
    #[inline]
    pub const fn has_neg_zero(&self) -> bool {
        self.flags & FLAG_HAS_NEG_ZERO != 0
    }

    /// True iff the block contains at least one non-null `+inf`.
    #[inline]
    pub const fn has_pos_inf(&self) -> bool {
        self.flags & FLAG_HAS_POS_INF != 0
    }

    /// True iff the block contains at least one non-null `-inf`.
    #[inline]
    pub const fn has_neg_inf(&self) -> bool {
        self.flags & FLAG_HAS_NEG_INF != 0
    }

    /// True iff the block has zero NULL rows.
    #[inline]
    pub const fn all_not_null(&self) -> bool {
        self.flags & FLAG_ALL_NOT_NULL != 0
    }

    /// True iff the block has no NULLs and is non-decreasing in total order.
    #[inline]
    pub const fn is_asc(&self) -> bool {
        self.flags & FLAG_ASC != 0
    }

    /// True iff the block has no NULLs and is non-increasing in total order.
    #[inline]
    pub const fn is_desc(&self) -> bool {
        self.flags & FLAG_DESC != 0
    }

    #[inline(always)]
    fn effective_min(&self) -> f64 {
        if self.has_neg_inf() {
            f64::NEG_INFINITY
        } else {
            self.min
        }
    }

    #[inline(always)]
    fn effective_max(&self) -> f64 {
        if self.has_pos_inf() {
            f64::INFINITY
        } else {
            self.max
        }
    }

    /// Returns `true` ONLY when no non-null value in this block can satisfy `v > threshold`.
    ///
    /// Conservatively returns `false` if the block contains `NaN` or `threshold` is `NaN`.
    /// Empty and all-NULL blocks return `true` (no row can satisfy `v > threshold`).
    #[inline]
    pub fn skips_gt(&self, threshold: f64) -> bool {
        if self.non_null_count() == 0 {
            return true;
        }
        if self.has_nan() || threshold.is_nan() {
            return false;
        }
        self.effective_max() <= threshold
    }

    /// Returns `true` ONLY when no non-null value in this block can satisfy `v >= threshold`.
    ///
    /// Conservatively returns `false` if the block contains `NaN` or `threshold` is `NaN`.
    #[inline]
    pub fn skips_ge(&self, threshold: f64) -> bool {
        if self.non_null_count() == 0 {
            return true;
        }
        if self.has_nan() || threshold.is_nan() {
            return false;
        }
        self.effective_max() < threshold
    }

    /// Returns `true` ONLY when no non-null value in this block can satisfy `v < threshold`.
    ///
    /// Conservatively returns `false` if the block contains `NaN` or `threshold` is `NaN`.
    #[inline]
    pub fn skips_lt(&self, threshold: f64) -> bool {
        if self.non_null_count() == 0 {
            return true;
        }
        if self.has_nan() || threshold.is_nan() {
            return false;
        }
        self.effective_min() >= threshold
    }

    /// Returns `true` ONLY when no non-null value in this block can satisfy `v <= threshold`.
    ///
    /// Conservatively returns `false` if the block contains `NaN` or `threshold` is `NaN`.
    #[inline]
    pub fn skips_le(&self, threshold: f64) -> bool {
        if self.non_null_count() == 0 {
            return true;
        }
        if self.has_nan() || threshold.is_nan() {
            return false;
        }
        self.effective_min() > threshold
    }

    /// Returns `true` ONLY when no non-null value in this block can satisfy `v == target`.
    ///
    /// Handles `-0.0 == +0.0`, `±inf`, and infinity-only blocks exactly.
    /// Conservatively returns `false` if the block contains `NaN` or `target` is `NaN`.
    #[inline]
    pub fn skips_eq(&self, target: f64) -> bool {
        if self.non_null_count() == 0 {
            return true;
        }
        if self.has_nan() || target.is_nan() {
            return false;
        }
        if (target - target) != 0.0 {
            return if target > 0.0 {
                !self.has_pos_inf()
            } else {
                !self.has_neg_inf()
            };
        }
        if self.finite_count == 0 {
            return true;
        }
        target < self.min || target > self.max
    }
}
