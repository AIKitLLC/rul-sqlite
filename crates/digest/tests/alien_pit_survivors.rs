#![forbid(unsafe_code)]
//! Regression tests added from `scripts/alien_pit_rs.py` mutation testing
//! on `rulite-digest` (GitHub issue `#490`, Wave 2).
//!
//! Kills all 15 non-equivalent surviving mutants in `crates/digest/src/bloom.rs`
//! (`--kinds all --max 100 --seed 490`):
//! - `splitmix64`: `#2`, `#5`, `#9`, `#10` (previously only tested tautologically
//!   via `SplitBlockBloom::hash_bytes(&k) == splitmix64(fnv1a_64(&k))`).
//! - `sbbf_hash_bytes`: `#42`, `#49`, `#54`, `#55`, `#59`, `#60`, `#65`, `#67`,
//!   `#86`, `#87`, `#109` (pinned against independent golden vectors across all
//!   length branches: `0`, `1..=3`, `4..=7`, `8..=16`, `17..=32`, and `>32`).
//!
//! Remaining sampled survivors are documented as mathematically equivalent:
//! - `bloom.rs`: `#75`, `#92`, `#102` (extra-long slice passed to `read_u64_le`,
//!   which reads only `bytes[0..8]`), `#204` (unreachable `blocks.get(idx)` `None`
//!   guard because `for_items`/`from_raw` enforce `1 <= power_of_two <= MAX_SBBF_BLOCKS`).
//! - `crc32c.rs`: `#40`, `#43`, `#45`, `#57` (fast-path / stripe-size / 16-GiB cap).
//! - `sha256.rs`: `#1`, `#5`, `#7` (zeroed scratch init / aligned-block fast path).

use rulite_digest::{fnv1a_64, sbbf_hash_bytes, splitmix64, SplitBlockBloom};

/// Kills `bloom.rs` `#2`, `#5`, `#9`, `#10` using canonical SplitMix64 / FNV-1a vectors.
#[test]
fn splitmix64_and_rulp2_match_golden_vectors() {
    let sm_vectors: &[(u64, u64)] = &[
        (0x0000_0000_0000_0000, 0xe220_a839_7b1d_cdaf),
        (0x0000_0000_0000_0001, 0x910a_2dec_8902_5cc1),
        (0x1234_5678_9abc_def0, 0x1619_22c6_45ce_50e8),
        (0xffff_ffff_ffff_ffff, 0xe4d9_7177_1b65_2c20),
    ];
    for &(input, expected) in sm_vectors {
        assert_eq!(
            splitmix64(input),
            expected,
            "splitmix64 mismatch for input={input:#018x}"
        );
    }

    let rulp2_vectors: &[(&[u8], u64, u64)] = &[
        (b"", 0xcbf2_9ce4_8422_2325, 0xc381_7c01_6ba4_ff30),
        (b"abc", 0xe71f_a219_0541_574b, 0x29e3_2c04_ec3f_9c30),
        (
            b"rulite-digest",
            0x55a6_94cc_f8e2_4a4b,
            0x8079_84fb_1645_a422,
        ),
    ];
    for &(key, expected_fnv, expected_rulp2) in rulp2_vectors {
        assert_eq!(fnv1a_64(key), expected_fnv, "fnv1a_64 mismatch for {key:?}");
        assert_eq!(
            SplitBlockBloom::hash_bytes(key),
            expected_rulp2,
            "RULP2 hash_bytes mismatch for {key:?}"
        );
    }
}

/// Kills `bloom.rs` `#42`, `#49`, `#54`, `#55`, `#59`, `#60`, `#65`, `#67`,
/// `#86`, `#87`, and `#109` across every `sbbf_hash_bytes` length branch.
#[test]
fn sbbf_hash_bytes_matches_golden_vectors_all_length_branches() {
    let fixed: &[(&[u8], u64)] = &[
        (b"", 0x1ff5_c292_3a78_8d2c),
        (b"\xab", 0x756b_ae6d_dd5e_606a),
        (b"\x12\x34", 0xef40_32ee_1ca2_a1ab),
        (b"\x12\x34\x56", 0x972c_c19c_f0e7_257e),
        (b"abcd", 0x5074_d1a2_5b38_a605),
        (b"1234567", 0xf55c_ffac_4b48_da57),
        (b"12345678", 0xfb33_83d0_68b1_ef5d),
        (b"0123456789abcdef", 0x039a_9cfa_0fdb_6eb4),
    ];
    for &(key, expected) in fixed {
        assert_eq!(
            sbbf_hash_bytes(key),
            expected,
            "sbbf_hash_bytes mismatch for len={}",
            key.len()
        );
        assert_eq!(SplitBlockBloom::hash_bytes_v3(key), expected);
    }

    let len17: Vec<u8> = (0u8..17)
        .map(|i| i.wrapping_mul(19).wrapping_add(3))
        .collect();
    let len32: Vec<u8> = (0u8..32)
        .map(|i| i.wrapping_mul(29).wrapping_add(7))
        .collect();
    let len33: Vec<u8> = (0u8..33)
        .map(|i| i.wrapping_mul(31).wrapping_add(11))
        .collect();
    let len64: Vec<u8> = (0u8..64)
        .map(|i| i.wrapping_mul(41).wrapping_add(13))
        .collect();

    assert_eq!(sbbf_hash_bytes(&len17), 0xae71_357b_77d7_3fbc);
    assert_eq!(sbbf_hash_bytes(&len32), 0x6c15_ffd1_108b_92f3);
    assert_eq!(sbbf_hash_bytes(&len33), 0xf0ed_76a3_b36f_b009);
    assert_eq!(sbbf_hash_bytes(&len64), 0x363e_bb24_2dbd_3d79);
}
