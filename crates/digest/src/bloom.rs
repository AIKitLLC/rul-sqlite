//! Parquet-compatible 256-bit Split-Block Bloom Filter (`RULP2` legacy
//! `splitmix64(fnv1a_64)` + `RULP3` fast 128-bit `mum_xor` word-mixing hash).
//!
//! Zero external crates, zero `unsafe`, WASM-safe.

use crate::DigestError;

/// 8-byte magic header for the additive v2 binary pruning metadata payload (`SplitBlockBloom`, FNV-1a+SplitMix64).
pub const PRUNE_INDEX_V2_MAGIC: &[u8; 8] = b"RULP2\0\0\0";
/// 8-byte magic header for the additive v3 binary pruning metadata payload (`SplitBlockBloom`, word-mixing `mum_xor`).
pub const PRUNE_INDEX_V3_MAGIC: &[u8; 8] = b"RULP3\0\0\0";
/// Bytes per Parquet-compatible Split-Block Bloom Filter block (256 bits = 8 × `u32`).
pub const SBBF_BLOCK_BYTES: usize = 32;
/// Standard Apache Parquet Split-Block Bloom Filter `SALT` constants.
pub const SBBF_SALT: [u32; 8] = [
    0x47b6_137b,
    0x4497_4d91,
    0x8824_ad5b,
    0xa2b7_289d,
    0x7054_95c7,
    0x2df1_424b,
    0x9efc_4947,
    0x5c6b_fb31,
];

/// Hard upper bound on blocks in a single `SplitBlockBloom` (1M blocks = 32 MiB)
/// to reject malformed `block_count` declarations fail-closed on 32-bit/64-bit targets.
pub const MAX_SBBF_BLOCKS: usize = 1 << 20;

/// Legacy FNV-1a 64-bit hash used by `RULP1` and `RULP2` wire compatibility.
#[inline]
pub fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// SplitMix64 finalizer used for `RULP1`/`RULP2` wire compatibility.
#[inline]
pub fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

const SBBF_H0: u64 = 0xa076_1d64_78bd_642f;
const SBBF_H1: u64 = 0xe703_7ed1_a0b4_28db;
const SBBF_H2: u64 = 0x8ebc_6af0_9c88_c6e3;
const SBBF_H3: u64 = 0x5899_65cc_7537_4cc3;

#[inline(always)]
fn read_u32_le(bytes: &[u8]) -> u32 {
    u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

#[inline(always)]
fn read_u64_le(bytes: &[u8]) -> u64 {
    u64::from_le_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ])
}

#[inline(always)]
fn mum_xor(a: u64, b: u64) -> u64 {
    let p = u128::from(a).wrapping_mul(u128::from(b));
    (p as u64) ^ ((p >> 64) as u64)
}

/// Fast pure-Rust 64-bit word-mixing hash with 128-bit multiply-XOR avalanche
/// (zero `unsafe`, zero external crates, endian-independent). Used by `RULP3`.
#[inline]
pub fn sbbf_hash_bytes(key: &[u8]) -> u64 {
    let len = key.len();
    let len_u64 = len as u64;
    let (a, b) = if len <= 16 {
        if len >= 8 {
            (read_u64_le(&key[..8]), read_u64_le(&key[len - 8..]))
        } else if len >= 4 {
            (
                u64::from(read_u32_le(&key[..4])),
                u64::from(read_u32_le(&key[len - 4..])),
            )
        } else if len > 0 {
            let v = (u64::from(key[0]) << 16)
                | (u64::from(key[len >> 1]) << 8)
                | u64::from(key[len - 1]);
            (v, 0)
        } else {
            (0, 0)
        }
    } else if len <= 32 {
        let head = &key[..16];
        let tail = &key[len - 16..];
        let r0 = mum_xor(
            read_u64_le(&head[..8]) ^ SBBF_H0,
            read_u64_le(&head[8..16]) ^ SBBF_H1,
        );
        let r1 = mum_xor(
            read_u64_le(&tail[..8]) ^ SBBF_H2,
            read_u64_le(&tail[8..16]) ^ SBBF_H3,
        );
        return mum_xor(r0 ^ len_u64, r1 ^ SBBF_H0);
    } else {
        let mut s0 = SBBF_H0 ^ len_u64;
        let mut s1 = SBBF_H1;
        let (chunks, _) = key.as_chunks::<32>();
        for c in chunks {
            s0 = mum_xor(read_u64_le(&c[..8]) ^ s0, read_u64_le(&c[8..16]) ^ SBBF_H2);
            s1 = mum_xor(
                read_u64_le(&c[16..24]) ^ s1,
                read_u64_le(&c[24..32]) ^ SBBF_H3,
            );
        }
        let tail = &key[len - 32..];
        let r0 = mum_xor(
            read_u64_le(&tail[..8]) ^ s0,
            read_u64_le(&tail[8..16]) ^ SBBF_H1,
        );
        let r1 = mum_xor(
            read_u64_le(&tail[16..24]) ^ s1,
            read_u64_le(&tail[24..32]) ^ SBBF_H2,
        );
        return mum_xor(r0 ^ SBBF_H0, r1 ^ len_u64);
    };
    mum_xor(a ^ SBBF_H0 ^ len_u64, b ^ SBBF_H1)
}

#[inline(always)]
fn sbbf_block_index(hash: u64, num_blocks: usize) -> usize {
    // Parquet SBBF block selection: ((uint64_t)(uint32_t)(hash >> 32) * num_blocks) >> 32
    ((hash >> 32).wrapping_mul(num_blocks as u64) >> 32) as usize
}

/// Validates a wire-declared SBBF block count (power of 2 in `1..=MAX_SBBF_BLOCKS`).
#[inline]
pub fn validate_sbbf_block_count(blocks: usize) -> Result<(), DigestError> {
    if blocks == 0 || !blocks.is_power_of_two() || blocks > MAX_SBBF_BLOCKS {
        return Err(DigestError::new(format!(
            "invalid SBBF block count {blocks} (must be power of 2 in 1..={MAX_SBBF_BLOCKS})"
        )));
    }
    Ok(())
}

/// Parquet-compatible 256-bit (8 × `u32` LE) Split-Block Bloom Filter.
///
/// Each key touches exactly one 32-byte block (fitting inside a single 64-byte
/// CPU cache line) and sets/checks 1 bit per 32-bit lane using [`SBBF_SALT`],
/// matching the Apache Parquet Split-Block Bloom Filter specification.
/// Callers with precomputed XXH64 hashes may use [`Self::insert_hash`] and
/// [`Self::may_contain_hash`] directly for wire compatibility with Parquet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SplitBlockBloom {
    bytes: Vec<u8>,
}

impl SplitBlockBloom {
    /// Deterministic sizing targeting ~10 bits/item with a power-of-2 block count `>= 1`.
    pub fn for_items(expected_items: usize) -> Self {
        let target_bits = expected_items.saturating_mul(10);
        let min_blocks = target_bits.div_ceil(256).max(1);
        let blocks = min_blocks
            .checked_next_power_of_two()
            .unwrap_or(MAX_SBBF_BLOCKS)
            .min(MAX_SBBF_BLOCKS);
        Self {
            bytes: vec![0u8; blocks * SBBF_BLOCK_BYTES],
        }
    }

    /// Wraps raw little-endian 256-bit block bytes, enforcing non-empty,
    /// 32-byte-multiple, power-of-2 block count `<= MAX_SBBF_BLOCKS`.
    pub fn from_raw(bytes: Vec<u8>) -> Result<Self, DigestError> {
        if bytes.is_empty() || !bytes.len().is_multiple_of(SBBF_BLOCK_BYTES) {
            return Err(DigestError::new(
                "invalid SBBF byte length (must be non-empty multiple of 32)",
            ));
        }
        let blocks = bytes.len() / SBBF_BLOCK_BYTES;
        validate_sbbf_block_count(blocks)?;
        Ok(Self { bytes })
    }

    /// Number of 256-bit (32-byte) blocks in this filter.
    #[inline]
    pub fn block_count(&self) -> usize {
        self.bytes.len() / SBBF_BLOCK_BYTES
    }

    /// Total serialized byte length (`block_count() * 32`).
    #[inline]
    pub fn byte_len(&self) -> usize {
        self.bytes.len()
    }

    /// Raw little-endian 256-bit block bytes (Parquet wire layout).
    #[inline]
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Inserts a precomputed 64-bit hash into the single selected 256-bit block.
    #[inline]
    pub fn insert_hash(&mut self, hash: u64) {
        let (blocks, _) = self.bytes.as_chunks_mut::<SBBF_BLOCK_BYTES>();
        let idx = sbbf_block_index(hash, blocks.len());
        let Some(block) = blocks.get_mut(idx) else {
            return;
        };
        let key = hash as u32;
        let (words, _) = block.as_chunks_mut::<4>();
        let [w0, w1, w2, w3, w4, w5, w6, w7] = words else {
            return;
        };
        *w0 = (u32::from_le_bytes(*w0) | (1u32 << (key.wrapping_mul(SBBF_SALT[0]) >> 27)))
            .to_le_bytes();
        *w1 = (u32::from_le_bytes(*w1) | (1u32 << (key.wrapping_mul(SBBF_SALT[1]) >> 27)))
            .to_le_bytes();
        *w2 = (u32::from_le_bytes(*w2) | (1u32 << (key.wrapping_mul(SBBF_SALT[2]) >> 27)))
            .to_le_bytes();
        *w3 = (u32::from_le_bytes(*w3) | (1u32 << (key.wrapping_mul(SBBF_SALT[3]) >> 27)))
            .to_le_bytes();
        *w4 = (u32::from_le_bytes(*w4) | (1u32 << (key.wrapping_mul(SBBF_SALT[4]) >> 27)))
            .to_le_bytes();
        *w5 = (u32::from_le_bytes(*w5) | (1u32 << (key.wrapping_mul(SBBF_SALT[5]) >> 27)))
            .to_le_bytes();
        *w6 = (u32::from_le_bytes(*w6) | (1u32 << (key.wrapping_mul(SBBF_SALT[6]) >> 27)))
            .to_le_bytes();
        *w7 = (u32::from_le_bytes(*w7) | (1u32 << (key.wrapping_mul(SBBF_SALT[7]) >> 27)))
            .to_le_bytes();
    }

    /// Returns `false` iff `hash` is provably absent from this filter (zero false negatives).
    ///
    /// Branchless single-pass check across all 8 lanes in the selected 32-byte block
    /// to avoid data-dependent branch mispredictions on negative probes.
    #[inline]
    pub fn may_contain_hash(&self, hash: u64) -> bool {
        let (blocks, _) = self.bytes.as_chunks::<SBBF_BLOCK_BYTES>();
        let idx = sbbf_block_index(hash, blocks.len());
        let Some(block) = blocks.get(idx) else {
            return false;
        };
        let key = hash as u32;
        let (words, _) = block.as_chunks::<4>();
        let [w0, w1, w2, w3, w4, w5, w6, w7] = words else {
            return false;
        };
        let b0 = key.wrapping_mul(SBBF_SALT[0]) >> 27;
        let b1 = key.wrapping_mul(SBBF_SALT[1]) >> 27;
        let b2 = key.wrapping_mul(SBBF_SALT[2]) >> 27;
        let b3 = key.wrapping_mul(SBBF_SALT[3]) >> 27;
        let b4 = key.wrapping_mul(SBBF_SALT[4]) >> 27;
        let b5 = key.wrapping_mul(SBBF_SALT[5]) >> 27;
        let b6 = key.wrapping_mul(SBBF_SALT[6]) >> 27;
        let b7 = key.wrapping_mul(SBBF_SALT[7]) >> 27;
        let hit = (u32::from_le_bytes(*w0) >> b0)
            & (u32::from_le_bytes(*w1) >> b1)
            & (u32::from_le_bytes(*w2) >> b2)
            & (u32::from_le_bytes(*w3) >> b3)
            & (u32::from_le_bytes(*w4) >> b4)
            & (u32::from_le_bytes(*w5) >> b5)
            & (u32::from_le_bytes(*w6) >> b6)
            & (u32::from_le_bytes(*w7) >> b7);
        (hit & 1) != 0
    }

    /// Computes the legacy `RULP2` (`v0.5.0`) 64-bit hash used by [`Self::insert_bytes`]
    /// and [`Self::may_contain_bytes`] (FNV-1a 64 mixed with SplitMix64 for full avalanche).
    #[inline]
    pub fn hash_bytes(key: &[u8]) -> u64 {
        splitmix64(fnv1a_64(key))
    }

    /// Computes the fast `RULP3` pure-Rust 64-bit hash used by [`Self::insert_bytes_v3`]
    /// and [`Self::may_contain_bytes_v3`] (word-at-a-time 128-bit multiply-XOR mixing).
    #[inline]
    pub fn hash_bytes_v3(key: &[u8]) -> u64 {
        sbbf_hash_bytes(key)
    }

    /// Inserts `key` in `O(1)` time using the legacy `RULP2` (`v0.5.0`) hash.
    #[inline]
    pub fn insert_bytes(&mut self, key: &[u8]) {
        self.insert_hash(Self::hash_bytes(key));
    }

    /// Returns `false` iff `key` is provably absent using the legacy `RULP2` (`v0.5.0`) hash.
    #[inline]
    pub fn may_contain_bytes(&self, key: &[u8]) -> bool {
        self.may_contain_hash(Self::hash_bytes(key))
    }

    /// Inserts `key` in `O(1)` time using the fast `RULP3` word-mixing hash.
    #[inline]
    pub fn insert_bytes_v3(&mut self, key: &[u8]) {
        self.insert_hash(Self::hash_bytes_v3(key));
    }

    /// Returns `false` iff `key` is provably absent using the fast `RULP3` word-mixing hash.
    #[inline]
    pub fn may_contain_bytes_v3(&self, key: &[u8]) -> bool {
        self.may_contain_hash(Self::hash_bytes_v3(key))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn sbbf_sizing_parquet_salt_zero_fn_and_bounded_fpr() {
        assert_eq!(SplitBlockBloom::for_items(0).block_count(), 1);
        assert_eq!(SplitBlockBloom::for_items(1).block_count(), 1);
        assert_eq!(SplitBlockBloom::for_items(25).block_count(), 1);
        assert_eq!(SplitBlockBloom::for_items(100).block_count(), 4);
        assert_eq!(SplitBlockBloom::for_items(10_000).block_count(), 512);
        assert_eq!(SplitBlockBloom::for_items(100_000).block_count(), 4_096);
        for n in [0usize, 1, 10, 100, 1_000, 10_000, 100_000] {
            let f = SplitBlockBloom::for_items(n);
            assert!(f.block_count() >= 1 && f.block_count().is_power_of_two());
            assert_eq!(f.byte_len(), f.block_count() * SBBF_BLOCK_BYTES);
            assert_eq!(f.as_bytes().len(), f.byte_len());
        }

        assert_eq!(
            SBBF_SALT,
            [
                0x47b6_137b,
                0x4497_4d91,
                0x8824_ad5b,
                0xa2b7_289d,
                0x7054_95c7,
                0x2df1_424b,
                0x9efc_4947,
                0x5c6b_fb31,
            ]
        );

        assert!(SplitBlockBloom::from_raw(vec![]).is_err());
        assert!(SplitBlockBloom::from_raw(vec![0u8; 31]).is_err());
        assert!(SplitBlockBloom::from_raw(vec![0u8; 33]).is_err());
        assert!(SplitBlockBloom::from_raw(vec![0u8; 3 * SBBF_BLOCK_BYTES]).is_err());
        assert!(validate_sbbf_block_count(0).is_err());
        assert!(validate_sbbf_block_count(3).is_err());
        assert!(validate_sbbf_block_count(MAX_SBBF_BLOCKS + 1).is_err());
        assert!(validate_sbbf_block_count(MAX_SBBF_BLOCKS).is_ok());

        let mut single = SplitBlockBloom::for_items(100);
        let h = 0x0123_4567_89ab_cdefu64;
        single.insert_hash(h);
        let block_idx = ((h >> 32).wrapping_mul(single.block_count() as u64) >> 32) as usize;
        let raw = single.as_bytes();
        for b in 0..single.block_count() {
            let slice = &raw[b * 32..(b + 1) * 32];
            if b == block_idx {
                for (i, &salt) in SBBF_SALT.iter().enumerate() {
                    let word = u32::from_le_bytes(slice[i * 4..i * 4 + 4].try_into().unwrap());
                    let expected = 1u32 << ((h as u32).wrapping_mul(salt) >> 27);
                    assert_eq!(word, expected);
                }
            } else {
                assert!(slice.iter().all(|&x| x == 0));
            }
        }
        assert!(single.may_contain_hash(h));
        let roundtrip = SplitBlockBloom::from_raw(raw.to_vec()).unwrap();
        assert_eq!(roundtrip, single);
        assert!(roundtrip.may_contain_hash(h));

        let mut state = 0xC0FF_EE42_0418_0001u64;
        let mut next = || {
            state = splitmix64(state);
            state
        };
        let n = 10_000usize;
        let mut present = Vec::with_capacity(n);
        for i in 0..n as u32 {
            let mut k = [0u8; 16];
            k[..4].copy_from_slice(&i.to_le_bytes());
            k[4..12].copy_from_slice(&next().to_le_bytes());
            k[12..16].copy_from_slice(&0x1357_2468u32.to_le_bytes());
            present.push(k);
        }
        let mut sbbf_v2 = SplitBlockBloom::for_items(present.len());
        let mut sbbf_v3 = SplitBlockBloom::for_items(present.len());
        for k in &present {
            sbbf_v2.insert_bytes(k);
            sbbf_v3.insert_bytes_v3(k);
        }
        for k in &present {
            assert!(sbbf_v2.may_contain_bytes(k), "SBBF v2 false negative!");
            assert!(sbbf_v3.may_contain_bytes_v3(k), "SBBF v3 false negative!");
        }
        let mut fps_v2 = 0usize;
        let mut fps_v3 = 0usize;
        for i in 0..n as u32 {
            let mut k = [0u8; 16];
            k[..4].copy_from_slice(&(200_000 + i).to_le_bytes());
            k[4..12].copy_from_slice(&next().to_le_bytes());
            k[12..16].copy_from_slice(&0x2468_1357u32.to_le_bytes());
            if sbbf_v2.may_contain_bytes(&k) {
                fps_v2 += 1;
            }
            if sbbf_v3.may_contain_bytes_v3(&k) {
                fps_v3 += 1;
            }
        }
        assert!(fps_v2 < 200, "SBBF v2 FPR too high: {fps_v2}/{n}");
        assert!(fps_v3 < 200, "SBBF v3 FPR too high: {fps_v3}/{n}");
    }

    #[test]
    fn rulp2_legacy_hash_and_rulp3_avalanche_and_trailing_zeros() {
        let mut seen_v2 = BTreeSet::new();
        let mut seen_v3 = BTreeSet::new();
        for tz in 0..=24usize {
            let mut k = vec![b'x'];
            k.extend(std::iter::repeat_n(0u8, tz));
            let h2 = SplitBlockBloom::hash_bytes(&k);
            assert_eq!(h2, splitmix64(fnv1a_64(&k)));
            assert!(seen_v2.insert(h2), "RULP2 trailing-zero collision tz={tz}");
            let h3 = SplitBlockBloom::hash_bytes_v3(&k);
            assert!(seen_v3.insert(h3), "RULP3 trailing-zero collision tz={tz}");
        }
        for &len in &[
            1usize, 7, 8, 9, 15, 16, 17, 31, 32, 33, 64, 65, 128, 129, 256,
        ] {
            let base = vec![0x5Au8; len];
            let base_h2 = SplitBlockBloom::hash_bytes(&base);
            let base_h3 = SplitBlockBloom::hash_bytes_v3(&base);
            for pos in 0..len {
                let mut flipped = base.clone();
                flipped[pos] ^= 0x01;
                assert_ne!(SplitBlockBloom::hash_bytes(&flipped), base_h2);
                assert_ne!(SplitBlockBloom::hash_bytes_v3(&flipped), base_h3);
            }
        }
        assert_eq!(PRUNE_INDEX_V2_MAGIC, b"RULP2\0\0\0");
        assert_eq!(PRUNE_INDEX_V3_MAGIC, b"RULP3\0\0\0");
    }
}
