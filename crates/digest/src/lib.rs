#![forbid(unsafe_code)]

//! rulite-digest — pure-Rust, zero-external-dependency, zero-`unsafe`,
//! WASM-safe hashing and probabilistic filter primitives for `rul-sqlite`.
//!
//! Extracted from `rulite-store` (`bundle.rs` and `bundle_range.rs`):
//! - [`crc32c_bytes`] / [`crc32c_update`]: 4-way parallel slice-by-8 Castagnoli
//!   CRC32C (`0x82F6_3B78`) with compile-time GF(2) zero-shift tables.
//! - [`Sha256`] / [`sha256_bytes`] / [`digest_to_hex`]: streaming and one-shot
//!   FIPS 180-4 SHA-256.
//! - [`SplitBlockBloom`]: Apache Parquet-compatible 256-bit (8 × `u32` LE)
//!   Split-Block Bloom Filter supporting both legacy `RULP2`
//!   (`splitmix64(fnv1a_64)`) and fast `RULP3` (128-bit `mum_xor` word mixing),
//!   plus wire-level validation ([`validate_sbbf_block_count`]).

pub mod bloom;
pub mod crc32c;
pub mod sha256;

use std::fmt;

/// Error returned when decoding or validating malformed digest/filter inputs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DigestError(pub String);

impl DigestError {
    #[inline]
    pub fn new(msg: impl Into<String>) -> Self {
        Self(msg.into())
    }

    #[inline]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for DigestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for DigestError {}

pub use bloom::{
    fnv1a_64, sbbf_hash_bytes, splitmix64, validate_sbbf_block_count, SplitBlockBloom,
    MAX_SBBF_BLOCKS, PRUNE_INDEX_V2_MAGIC, PRUNE_INDEX_V3_MAGIC, SBBF_BLOCK_BYTES, SBBF_SALT,
};
pub use crc32c::{crc32c_bytes, crc32c_update};
pub use sha256::{digest_to_hex, sha256_bytes, Sha256};
