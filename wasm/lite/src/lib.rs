//! Ultra-light, zero-dependency WebAssembly edge primitives for `rul-sqlite`.
//!
//! Exposes a minimal C ABI (no `wasm-bindgen`, no allocator, no `std` on
//! `wasm32-unknown-unknown`) for fast edge/Worker cold starts:
//! - Zone-map min/max pruning (`interval_may_match`, NaN-safe matching
//!   `crates/interchange/src/range_reader.rs`)
//! - 256-bit Parquet-compatible Split-Block Bloom Filter (`SBBF_SALT` exact
//!   match with `crates/store/src/bundle_range.rs`)
//! - Filtered `f64` aggregate kernel (`filter_agg_f64`: exact count/sum/min/max)
//! - Castagnoli CRC32C checksum (polynomial `0x82F6_3B78`, exact match with
//!   `crates/store/src/bundle.rs`; local integrity checks only)

#![cfg_attr(target_arch = "wasm32", no_std)]

use core::cell::UnsafeCell;
use core::slice;

#[cfg(all(target_arch = "wasm32", not(test)))]
#[panic_handler]
fn panic(_info: &core::panic::PanicInfo<'_>) -> ! {
    core::arch::wasm32::unreachable()
}

// ---------------------------------------------------------------------------
// Predicate codes
// ---------------------------------------------------------------------------

pub const PRED_EQ: u32 = 0;
pub const PRED_NE: u32 = 1;
pub const PRED_LT: u32 = 2;
pub const PRED_LE: u32 = 3;
pub const PRED_GT: u32 = 4;
pub const PRED_GE: u32 = 5;
pub const PRED_BETWEEN: u32 = 6;

// ---------------------------------------------------------------------------
// Static aligned scratch buffer (zero allocator, single-threaded edge ABI)
// ---------------------------------------------------------------------------

/// Size of the exported 8-byte-aligned scratch buffer (64 KiB = 1 WASM page).
pub const SCRATCH_BYTES: usize = 65_536;

#[repr(C, align(8))]
struct ScratchBuf(UnsafeCell<[u8; SCRATCH_BYTES]>);

// SAFETY: `rul-sqlite-wasm-lite` is built for single-threaded wasm32-unknown-unknown
// instances (no `+atomics` / shared memory). Host callers must not invoke scratch
// functions concurrently from multiple threads without external synchronization.
unsafe impl Sync for ScratchBuf {}

static SCRATCH: ScratchBuf = ScratchBuf(UnsafeCell::new([0u8; SCRATCH_BYTES]));

/// Returns a pointer to the 8-byte-aligned static scratch buffer.
#[no_mangle]
pub extern "C" fn rul_lite_scratch_ptr() -> *mut u8 {
    SCRATCH.0.get().cast::<u8>()
}

/// Returns the byte length of the static scratch buffer (`65_536`).
#[no_mangle]
pub extern "C" fn rul_lite_scratch_len() -> usize {
    SCRATCH_BYTES
}

// ---------------------------------------------------------------------------
// Zone-map min/max pruning (matches crates/interchange/src/range_reader.rs)
// ---------------------------------------------------------------------------

/// Safe zone-map pruning predicate check.
///
/// Returns `true` if a row group with bounds `[min, max]` may contain at least
/// one value satisfying `(pred_kind, lo, hi)`. Never produces a false negative:
/// NaN bounds or unknown `pred_kind` conservatively return `true`.
#[inline]
pub fn interval_may_match(min: f64, max: f64, pred_kind: u32, lo: f64, hi: f64) -> bool {
    if min.is_nan() || max.is_nan() {
        return true;
    }
    match pred_kind {
        PRED_EQ => !lo.is_nan() && lo >= min && lo <= max,
        PRED_NE => {
            // NaN != NaN is true in IEEE-754; only a degenerate point interval
            // strictly equal to a non-NaN target can be provably pruned.
            lo.is_nan() || !(min == max && min == lo)
        }
        PRED_GT => !lo.is_nan() && max > lo,
        PRED_GE => !lo.is_nan() && max >= lo,
        PRED_LT => !lo.is_nan() && min < lo,
        PRED_LE => !lo.is_nan() && min <= lo,
        PRED_BETWEEN => !lo.is_nan() && !hi.is_nan() && max >= lo && min <= hi,
        _ => true,
    }
}

/// C-ABI wrapper for [`interval_may_match`]. Returns `1` (may match) or `0` (pruned).
#[no_mangle]
pub extern "C" fn rul_lite_interval_may_match(
    min: f64,
    max: f64,
    pred_kind: u32,
    lo: f64,
    hi: f64,
) -> u32 {
    u32::from(interval_may_match(min, max, pred_kind, lo, hi))
}

// ---------------------------------------------------------------------------
// Parquet-compatible 256-bit Split-Block Bloom Filter (#418 exact constants)
// ---------------------------------------------------------------------------

/// Bytes per Parquet-compatible Split-Block Bloom Filter block (256 bits = 8 × `u32`).
pub const SBBF_BLOCK_BYTES: usize = 32;
/// Hard upper bound on blocks (1M blocks = 32 MiB) matching `crates/store`.
pub const MAX_SBBF_BLOCKS: usize = 1 << 20;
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

#[inline]
fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

#[inline]
fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

/// Deterministic 64-bit hash matching `SplitBlockBloom::hash_bytes` in `rulite-store`.
#[inline]
pub fn sbbf_hash_bytes(key: &[u8]) -> u64 {
    splitmix64(fnv1a_64(key))
}

#[inline]
fn valid_sbbf_blocks(byte_len: usize) -> Option<usize> {
    if byte_len == 0 || !byte_len.is_multiple_of(SBBF_BLOCK_BYTES) {
        return None;
    }
    let blocks = byte_len / SBBF_BLOCK_BYTES;
    if !blocks.is_power_of_two() || blocks > MAX_SBBF_BLOCKS {
        return None;
    }
    Some(blocks)
}

#[inline]
fn sbbf_block_offset(hash: u64, num_blocks: usize) -> usize {
    let idx = ((hash >> 32).wrapping_mul(num_blocks as u64) >> 32) as usize;
    idx * SBBF_BLOCK_BYTES
}

/// Inserts a precomputed 64-bit hash into a raw little-endian SBBF buffer.
/// Returns `false` if `buf.len()` is not a valid power-of-2 multiple of 32 bytes.
#[inline]
pub fn sbbf_insert_hash(buf: &mut [u8], hash: u64) -> bool {
    let Some(blocks) = valid_sbbf_blocks(buf.len()) else {
        return false;
    };
    let base = sbbf_block_offset(hash, blocks);
    let key = hash as u32;
    let Some(block) = buf.get_mut(base..base + SBBF_BLOCK_BYTES) else {
        return false;
    };
    let (words, _) = block.as_chunks_mut::<4>();
    for (word_bytes, &salt) in words.iter_mut().zip(SBBF_SALT.iter()) {
        let bit = key.wrapping_mul(salt) >> 27;
        let word = u32::from_le_bytes(*word_bytes) | (1u32 << bit);
        *word_bytes = word.to_le_bytes();
    }
    true
}

/// Probes a raw little-endian SBBF buffer for `hash`.
/// Returns `Some(false)` iff `hash` is provably absent, `Some(true)` if it may
/// be present, or `None` if `buf.len()` is invalid.
#[inline]
pub fn sbbf_may_contain_hash(buf: &[u8], hash: u64) -> Option<bool> {
    let blocks = valid_sbbf_blocks(buf.len())?;
    let base = sbbf_block_offset(hash, blocks);
    let key = hash as u32;
    let block = buf.get(base..base + SBBF_BLOCK_BYTES)?;
    let (words, _) = block.as_chunks::<4>();
    for (word_bytes, &salt) in words.iter().zip(SBBF_SALT.iter()) {
        let bit = key.wrapping_mul(salt) >> 27;
        if (u32::from_le_bytes(*word_bytes) & (1u32 << bit)) == 0 {
            return Some(false);
        }
    }
    Some(true)
}

/// C-ABI wrapper for [`sbbf_hash_bytes`]. Returns hash of empty slice if `ptr` is null or `len == 0`.
///
/// # Safety
/// If `len > 0` and `ptr` is non-null, `ptr` must be valid for reads of `len` bytes.
#[no_mangle]
pub unsafe extern "C" fn rul_lite_sbbf_hash_bytes(ptr: *const u8, len: usize) -> u64 {
    if len == 0 || ptr.is_null() {
        return sbbf_hash_bytes(&[]);
    }
    let bytes = unsafe { slice::from_raw_parts(ptr, len) };
    sbbf_hash_bytes(bytes)
}

/// C-ABI wrapper for [`sbbf_insert_hash`]. Returns `1` on success, `0` on invalid buffer.
///
/// # Safety
/// If `buf_ptr` is non-null, it must be uniquely valid for reads and writes of `buf_len` bytes.
#[no_mangle]
pub unsafe extern "C" fn rul_lite_sbbf_insert_hash(
    buf_ptr: *mut u8,
    buf_len: usize,
    hash: u64,
) -> u32 {
    if buf_ptr.is_null() || buf_len > isize::MAX as usize {
        return 0;
    }
    let buf = unsafe { slice::from_raw_parts_mut(buf_ptr, buf_len) };
    u32::from(sbbf_insert_hash(buf, hash))
}

/// C-ABI helper hashing `key` and inserting into `buf`. Returns `1` on success, `0` on error.
///
/// # Safety
/// `buf_ptr` must be uniquely valid for `buf_len` bytes; if `key_len > 0` and `key_ptr` is
/// non-null, `key_ptr` must be valid for reads of `key_len` bytes (and not overlap `buf_ptr`).
#[no_mangle]
pub unsafe extern "C" fn rul_lite_sbbf_insert_bytes(
    buf_ptr: *mut u8,
    buf_len: usize,
    key_ptr: *const u8,
    key_len: usize,
) -> u32 {
    let hash = unsafe { rul_lite_sbbf_hash_bytes(key_ptr, key_len) };
    unsafe { rul_lite_sbbf_insert_hash(buf_ptr, buf_len, hash) }
}

/// C-ABI wrapper for [`sbbf_may_contain_hash`].
/// Returns `1` = may contain, `0` = provably absent, `2` = invalid buffer.
///
/// # Safety
/// If `buf_ptr` is non-null, it must be valid for reads of `buf_len` bytes.
#[no_mangle]
pub unsafe extern "C" fn rul_lite_sbbf_may_contain_hash(
    buf_ptr: *const u8,
    buf_len: usize,
    hash: u64,
) -> u32 {
    if buf_ptr.is_null() || buf_len > isize::MAX as usize {
        return 2;
    }
    let buf = unsafe { slice::from_raw_parts(buf_ptr, buf_len) };
    match sbbf_may_contain_hash(buf, hash) {
        Some(true) => 1,
        Some(false) => 0,
        None => 2,
    }
}

/// C-ABI helper hashing `key` and probing `buf`.
/// Returns `1` = may contain, `0` = provably absent, `2` = invalid buffer.
///
/// # Safety
/// `buf_ptr` must be valid for reads of `buf_len` bytes; if `key_len > 0` and `key_ptr` is
/// non-null, `key_ptr` must be valid for reads of `key_len` bytes.
#[no_mangle]
pub unsafe extern "C" fn rul_lite_sbbf_may_contain_bytes(
    buf_ptr: *const u8,
    buf_len: usize,
    key_ptr: *const u8,
    key_len: usize,
) -> u32 {
    let hash = unsafe { rul_lite_sbbf_hash_bytes(key_ptr, key_len) };
    unsafe { rul_lite_sbbf_may_contain_hash(buf_ptr, buf_len, hash) }
}

// ---------------------------------------------------------------------------
// Filtered aggregate kernel (exact count / sum / min / max over f64 slice)
// ---------------------------------------------------------------------------

/// Result of a filtered aggregate pass over an `f64` slice.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AggResult {
    pub count: u64,
    pub sum: f64,
    pub min: f64,
    pub max: f64,
}

#[inline]
fn pred_matches(v: f64, pred_kind: u32, lo: f64, hi: f64) -> Option<bool> {
    Some(match pred_kind {
        PRED_EQ => v == lo,
        PRED_NE => v != lo,
        PRED_LT => v < lo,
        PRED_LE => v <= lo,
        PRED_GT => v > lo,
        PRED_GE => v >= lo,
        PRED_BETWEEN => v >= lo && v <= hi,
        _ => return None,
    })
}

/// Computes exact `(count, sum, min, max)` for values in `data` matching `(pred_kind, lo, hi)`.
///
/// Returns `None` if `pred_kind` is unknown. When `count == 0`, returns
/// `AggResult { count: 0, sum: 0.0, min: f64::NAN, max: f64::NAN }`.
/// For `PRED_NE`, `NaN` values match the predicate (incrementing `count` and
/// propagating into `sum`, while `min`/`max` track non-`NaN` matched values).
#[inline]
pub fn filter_agg_f64(data: &[f64], pred_kind: u32, lo: f64, hi: f64) -> Option<AggResult> {
    if pred_kind > PRED_BETWEEN {
        return None;
    }
    let mut count = 0u64;
    let mut sum = 0.0f64;
    let mut min = f64::NAN;
    let mut max = f64::NAN;
    for &v in data {
        if pred_matches(v, pred_kind, lo, hi)? {
            count += 1;
            sum += v;
            if !v.is_nan() {
                if min.is_nan() || v < min {
                    min = v;
                }
                if max.is_nan() || v > max {
                    max = v;
                }
            }
        }
    }
    Some(AggResult {
        count,
        sum,
        min,
        max,
    })
}

/// C-ABI wrapper for [`filter_agg_f64`].
///
/// Writes `[count as f64, sum, min, max]` to `out_ptr` (4 contiguous `f64`s).
/// Returns `0` on success, `1` on invalid pointer/alignment/length or unknown predicate.
///
/// # Safety
/// `out_ptr` (if non-null and aligned) must be uniquely valid for writes of 4 `f64` elements;
/// if `data_len > 0`, `data_ptr` (if non-null and aligned) must be valid for reads of
/// `data_len` `f64` elements and must not overlap `out_ptr`.
#[no_mangle]
pub unsafe extern "C" fn rul_lite_filter_agg_f64(
    data_ptr: *const f64,
    data_len: usize,
    pred_kind: u32,
    lo: f64,
    hi: f64,
    out_ptr: *mut f64,
) -> u32 {
    if out_ptr.is_null() || !(out_ptr as usize).is_multiple_of(core::mem::align_of::<f64>()) {
        return 1;
    }
    let data = if data_len == 0 {
        &[]
    } else {
        if data_ptr.is_null()
            || !(data_ptr as usize).is_multiple_of(core::mem::align_of::<f64>())
            || data_len > (isize::MAX as usize) / core::mem::size_of::<f64>()
        {
            return 1;
        }
        unsafe { slice::from_raw_parts(data_ptr, data_len) }
    };
    let Some(res) = filter_agg_f64(data, pred_kind, lo, hi) else {
        return 1;
    };
    let out = unsafe { slice::from_raw_parts_mut(out_ptr, 4) };
    out[0] = res.count as f64;
    out[1] = res.sum;
    out[2] = res.min;
    out[3] = res.max;
    0
}

// ---------------------------------------------------------------------------
// Castagnoli CRC32C (polynomial 0x82F6_3B78, matches crates/store/src/bundle.rs)
// ---------------------------------------------------------------------------

const CRC32C_POLY: u32 = 0x82F6_3B78;

/// Compile-time single-table lookup (1 KiB `.rodata`, ultra-compact for edge WASM).
const CRC32C_TABLE: [u32; 256] = {
    let mut t = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut crc = i as u32;
        let mut j = 0;
        while j < 8 {
            crc = if (crc & 1) != 0 {
                (crc >> 1) ^ CRC32C_POLY
            } else {
                crc >> 1
            };
            j += 1;
        }
        t[i] = crc;
        i += 1;
    }
    t
};

/// Incrementally updates a Castagnoli CRC32C checksum (polynomial `0x82F6_3B78`).
/// Pass `0` as the initial `crc`.
#[inline]
pub fn crc32c_update(mut crc: u32, data: &[u8]) -> u32 {
    crc = !crc;
    for &b in data {
        crc = (crc >> 8) ^ CRC32C_TABLE[((crc ^ u32::from(b)) & 0xff) as usize];
    }
    !crc
}

/// Computes the Castagnoli CRC32C checksum of `data`.
#[inline]
pub fn crc32c_bytes(data: &[u8]) -> u32 {
    crc32c_update(0, data)
}

/// C-ABI wrapper for [`crc32c_update`]. Empty slices (`len == 0`) return `crc` untouched.
///
/// # Safety
/// If `len > 0` and `ptr` is non-null, `ptr` must be valid for reads of `len` bytes.
#[no_mangle]
pub unsafe extern "C" fn rul_lite_crc32c_update(crc: u32, ptr: *const u8, len: usize) -> u32 {
    if len == 0 || ptr.is_null() {
        return crc;
    }
    let bytes = unsafe { slice::from_raw_parts(ptr, len) };
    crc32c_update(crc, bytes)
}

/// C-ABI wrapper for [`crc32c_bytes`]. Empty slices (`len == 0`) return `0`.
///
/// # Safety
/// If `len > 0` and `ptr` is non-null, `ptr` must be valid for reads of `len` bytes.
#[no_mangle]
pub unsafe extern "C" fn rul_lite_crc32c_bytes(ptr: *const u8, len: usize) -> u32 {
    unsafe { rul_lite_crc32c_update(0, ptr, len) }
}

// ---------------------------------------------------------------------------
// Host unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zone_map_pruning_nan_and_bounds() {
        assert!(interval_may_match(10.0, 20.0, PRED_EQ, 10.0, 0.0));
        assert!(interval_may_match(10.0, 20.0, PRED_EQ, 20.0, 0.0));
        assert!(!interval_may_match(10.0, 20.0, PRED_EQ, 9.9, 0.0));
        assert!(!interval_may_match(10.0, 20.0, PRED_EQ, f64::NAN, 0.0));

        assert!(!interval_may_match(5.0, 5.0, PRED_NE, 5.0, 0.0));
        assert!(interval_may_match(5.0, 6.0, PRED_NE, 5.0, 0.0));
        assert!(interval_may_match(5.0, 5.0, PRED_NE, f64::NAN, 0.0));

        assert!(!interval_may_match(10.0, 20.0, PRED_GT, 20.0, 0.0));
        assert!(interval_may_match(10.0, 20.0, PRED_GE, 20.0, 0.0));
        assert!(!interval_may_match(10.0, 20.0, PRED_LT, 10.0, 0.0));
        assert!(interval_may_match(10.0, 20.0, PRED_LE, 10.0, 0.0));

        assert!(interval_may_match(10.0, 20.0, PRED_BETWEEN, 15.0, 25.0));
        assert!(!interval_may_match(10.0, 20.0, PRED_BETWEEN, 21.0, 30.0));
        assert!(!interval_may_match(
            10.0,
            20.0,
            PRED_BETWEEN,
            f64::NAN,
            15.0
        ));

        // NaN bounds are always conservative (true).
        assert!(interval_may_match(f64::NAN, 20.0, PRED_EQ, 15.0, 0.0));
        assert!(interval_may_match(10.0, f64::NAN, PRED_GT, 99.0, 0.0));
        // Unknown predicate is conservative (true).
        assert!(interval_may_match(10.0, 20.0, 99, 0.0, 0.0));
    }

    #[test]
    fn sbbf_parquet_salt_and_validation() {
        let mut buf = [0u8; 4 * SBBF_BLOCK_BYTES];
        assert!(sbbf_insert_hash(&mut buf, 0x1234_5678_9abc_def0));
        assert_eq!(
            sbbf_may_contain_hash(&buf, 0x1234_5678_9abc_def0),
            Some(true)
        );
        assert_eq!(
            sbbf_may_contain_hash(&buf, 0xdead_beef_cafe_babe),
            Some(false)
        );

        let mut single = [0u8; SBBF_BLOCK_BYTES];
        let h = 0x0123_4567_89ab_cdef;
        assert!(sbbf_insert_hash(&mut single, h));
        let key = h as u32;
        for (i, &salt) in SBBF_SALT.iter().enumerate() {
            let word = u32::from_le_bytes(single[i * 4..(i + 1) * 4].try_into().unwrap());
            let expected_bit = 1u32 << (key.wrapping_mul(salt) >> 27);
            assert_eq!(word, expected_bit);
        }

        // Byte key helper matches store SplitBlockBloom::hash_bytes.
        let kh = sbbf_hash_bytes(b"row-42");
        assert!(sbbf_insert_hash(&mut buf, kh));
        assert_eq!(
            sbbf_may_contain_hash(&buf, sbbf_hash_bytes(b"row-42")),
            Some(true)
        );

        // Invalid sizes rejected.
        assert!(!sbbf_insert_hash(&mut [], h));
        assert!(!sbbf_insert_hash(&mut [0u8; 31], h));
        assert!(!sbbf_insert_hash(&mut [0u8; 3 * SBBF_BLOCK_BYTES], h));
        assert_eq!(sbbf_may_contain_hash(&[0u8; 33], h), None);
    }

    #[test]
    fn filter_agg_handles_empty_neg_zero_and_nan() {
        let empty = filter_agg_f64(&[], PRED_GE, 0.0, 0.0).unwrap();
        assert_eq!(empty.count, 0);
        assert_eq!(empty.sum, 0.0);
        assert!(empty.min.is_nan());
        assert!(empty.max.is_nan());

        let data = [-0.0, 1.0, 5.0, 10.0, f64::NAN, -3.0];
        let btw = filter_agg_f64(&data, PRED_BETWEEN, 0.0, 5.0).unwrap();
        assert_eq!(btw.count, 3);
        assert_eq!(btw.sum, 6.0);
        assert_eq!(btw.min, 0.0);
        assert_eq!(btw.max, 5.0);

        let eq_zero = filter_agg_f64(&data, PRED_EQ, 0.0, 0.0).unwrap();
        assert_eq!(eq_zero.count, 1);
        assert_eq!(eq_zero.sum, 0.0);

        let ne = filter_agg_f64(&data, PRED_NE, 5.0, 0.0).unwrap();
        assert_eq!(ne.count, 5); // includes NaN
        assert!(ne.sum.is_nan());
        assert_eq!(ne.min, -3.0);
        assert_eq!(ne.max, 10.0);

        assert!(filter_agg_f64(&data, 42, 0.0, 0.0).is_none());
    }

    #[test]
    fn crc32c_matches_rfc3720_and_incremental() {
        assert_eq!(crc32c_bytes(b""), 0x0000_0000);
        assert_eq!(crc32c_bytes(b"123456789"), 0xe306_9283);
        let inc = crc32c_update(crc32c_update(0, b"1234"), b"56789");
        assert_eq!(inc, 0xe306_9283);
        assert_eq!(crc32c_bytes(&[0x00; 32]), 0x8a91_36aa);
        assert_eq!(crc32c_bytes(&[0xff; 32]), 0x62a8_ab43);
    }
}
