//! rulite-zonemap — zero-dependency, `#![forbid(unsafe_code)]`, WASM-safe
//! IEEE-754 zone maps and in-place T-Digest quantile sketches.
//!
//! Incorporates two algorithms ported from `alienlang/alien` (2026-12-30):
//!
//! 1. **Branch-light IEEE-754 zone-map builder** (inspired by
//!    `alienlang/alien@12e71eda`): single `x - x == 0.0` finite test,
//!    `x + 0.0` canonicalization of `-0.0`, NaN-seed `prev` state removing
//!    the per-lane `seen` branch, covering both `f64` and `f32` (with
//!    optional NULL validity bitmap or bool mask), exact `(+inf, -inf)`
//!    sentinel when no finite non-null values exist, and conservative
//!    predicate-pruning helpers (`skips_gt`, `skips_ge`, `skips_lt`,
//!    `skips_le`, `skips_eq`).
//! 2. **In-place T-Digest quantile sketch** (inspired by
//!    `alienlang/alien@ba4a9b1f`): single initial buffer allocation for
//!    `16 + compression * 8` centroids, in-place append with compaction
//!    only when full, strict compression bounds (`10..=256`), exact
//!    handling of `-0.0`, subnormals, `±inf`, empty and singleton digests,
//!    fail-closed `NaN` / invalid-compression / overflow errors, merge,
//!    quantile, and CDF queries.
//!
//! This crate has zero external dependencies and forbids `unsafe` code.

#![forbid(unsafe_code)]

pub mod tdigest;
pub mod zonemap;

pub use tdigest::{
    Centroid, TDigest, TDigestError, MAX_COMPRESSION, MAX_TOTAL_COUNT, MIN_COMPRESSION,
};
pub use zonemap::{
    ZoneMap, ZoneMapError, FLAG_ALL_NOT_NULL, FLAG_ASC, FLAG_DESC, FLAG_HAS_NAN, FLAG_HAS_NEG_INF,
    FLAG_HAS_NEG_ZERO, FLAG_HAS_POS_INF,
};
