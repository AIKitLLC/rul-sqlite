//! rulite-stats — pure-Rust, zero-external-dependency, `#![forbid(unsafe_code)]`,
//! WASM-safe streaming central moments with Sterbenz-shift origin selection.
//!
//! Inspired by `alienlang/alien@80169ab2`:
//! - [`shift_origin`] selects `x0` (the first valid lane) **only** when every
//!   valid lane is non-NaN and lies inside `(1 ± 2^-8) * x0`, guaranteeing every
//!   subtraction `x - x0` is IEEE-754 bit-exact by Sterbenz's Lemma.
//! - A single Welford/Pébay loop body accepts `base` (`0.0` = unshifted),
//!   reading raw lanes when unshifted so `[-0.0]` preserves its exact `-0.0`
//!   mean bit pattern and cancelling/wide-range inputs stay unshifted.
//! - Covers both `f64` and widened `f32` slices, optional LSB-first `u64`
//!   validity bitmaps or `u8` byte masks (`0` = NULL, non-zero = valid),
//!   fail-closed `NaN` / `±inf` / empty / singleton / zero-variance semantics,
//!   and parallel Chan/Pébay [`Moments::merge`].

#![forbid(unsafe_code)]

pub mod moments;

use std::fmt;

pub use moments::{shift_origin, shift_origin_f32, Moments, STERBENZ_FRAC};

/// Error returned when validating inputs, masks, or accumulated central moments.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatsError {
    /// No non-null values were available (empty slice or all-NULL).
    Empty,
    /// Sample count was below the minimum required by the requested statistic.
    InsufficientSamples { required: u64, actual: u64 },
    /// Degrees of freedom (`ddof`) was greater than or equal to sample count.
    InvalidDdof { ddof: u64, count: u64 },
    /// Input contained `NaN` or `±inf`, or an intermediate/final moment overflowed.
    NonFiniteOrOverflow,
    /// An accumulator held invalid state (negative `m2`/`m4` or malformed empty state).
    InvalidAccumulator,
    /// `m2 == 0.0`, so standardized moments (skewness / excess kurtosis) are undefined.
    ZeroVariance,
    /// Merging two accumulators would overflow `u64` sample count.
    CountOverflow,
    /// Validity bitmap had fewer `u64` words than `values.len().div_ceil(64)`.
    BitmapTooShort {
        values_len: usize,
        words_len: usize,
        min_words: usize,
    },
    /// Validity byte mask length did not match `values.len()`.
    MaskLengthMismatch { values_len: usize, mask_len: usize },
}

impl fmt::Display for StatsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            StatsError::Empty => f.write_str("stats: empty sample"),
            StatsError::InsufficientSamples { required, actual } => write!(
                f,
                "stats: need at least {required} sample(s), got {actual}"
            ),
            StatsError::InvalidDdof { ddof, count } => {
                write!(f, "stats: ddof {ddof} must be less than count {count}")
            }
            StatsError::NonFiniteOrOverflow => {
                f.write_str("stats: non-finite input or moment overflow")
            }
            StatsError::InvalidAccumulator => f.write_str("stats: invalid moment accumulator"),
            StatsError::ZeroVariance => {
                f.write_str("stats: standardized moment undefined for zero variance")
            }
            StatsError::CountOverflow => f.write_str("stats: sample count overflow"),
            StatsError::BitmapTooShort {
                values_len,
                words_len,
                min_words,
            } => write!(
                f,
                "stats: validity bitmap has {words_len} word(s), need at least {min_words} for {values_len} value(s)"
            ),
            StatsError::MaskLengthMismatch {
                values_len,
                mask_len,
            } => write!(
                f,
                "stats: validity mask length {mask_len} does not match values length {values_len}"
            ),
        }
    }
}

impl std::error::Error for StatsError {}
