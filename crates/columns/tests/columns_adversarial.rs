//! Adversarial integration suite for `rulite-columns`.
//!
//! Covers every codec (`Raw`, `Delta`, `DoubleDelta`, `Gorilla`, `Lz4`, and
//! native `Zstd`), `CompressedColumn::{count_sum, filter_count_sum}`,
//! `Dictionary` / `TextColumn`, refinement types (`SafeInt53`, `U256`,
//! `FixedSizeBinaryColumn`), `VectorColumn`, `Dataset::clustered`, and raw
//! column file IO (`write_raw`, `open_raw_column`, `try_read_col`).

use rulite_columns::codec::{
    compress_tile, encode_with, filter_count_sum, lz4_compress_bytes, lz4_decompress_bytes,
    lz4_decompress_into, try_decode_tile, CodecId, CompressedColumn, Tile, TILE,
};
#[cfg(not(target_arch = "wasm32"))]
use rulite_columns::codec::{zstd_compress_bytes, zstd_decompress_into};
use rulite_columns::{
    gen_embeddings, open_raw_column, try_read_col, validate_refinement_str,
    validate_safe_int53_batch, write_raw, Dataset, Dictionary, FixedSizeBinaryColumn, FixedWidth,
    RefinementError, RefinementKind, SafeInt53, SplitMix64, TextColumn, U256Column, VectorColumn,
    VectorError, MAX_SAFE_INT53, U256,
};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

const ALL_CODECS: &[CodecId] = &[
    CodecId::Raw,
    CodecId::Delta,
    CodecId::DoubleDelta,
    CodecId::Gorilla,
    CodecId::Lz4,
    #[cfg(not(target_arch = "wasm32"))]
    CodecId::Zstd,
];

const BIT_EXACT_CODECS: &[CodecId] = &[
    CodecId::Raw,
    CodecId::Gorilla,
    CodecId::Lz4,
    #[cfg(not(target_arch = "wasm32"))]
    CodecId::Zstd,
];

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(tag: &str) -> Self {
        let id = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rulite-columns-adv-{tag}-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn assert_bits_eq(actual: &[f64], expected: &[f64], ctx: &str) {
    assert_eq!(actual.len(), expected.len(), "{ctx}: length mismatch");
    for (i, (a, e)) in actual.iter().zip(expected).enumerate() {
        assert_eq!(
            a.to_bits(),
            e.to_bits(),
            "{ctx}: bit mismatch at {i}: got {a:?} (0x{:016x}), want {e:?} (0x{:016x})",
            a.to_bits(),
            e.to_bits()
        );
    }
}

fn special_floats() -> Vec<f64> {
    vec![
        0.0,
        -0.0,
        1.0,
        -1.0,
        f64::from_bits(1),                     // smallest +subnormal
        f64::from_bits(0x8000_0000_0000_0001), // smallest -subnormal
        f64::from_bits(0x000F_FFFF_FFFF_FFFF), // largest +subnormal
        f64::from_bits(0x800F_FFFF_FFFF_FFFF), // largest -subnormal
        f64::MIN_POSITIVE,
        -f64::MIN_POSITIVE,
        f64::MIN,
        f64::MAX,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NAN,
        f64::from_bits(0x7FF8_0000_0000_0001), // quiet NaN payload
        f64::from_bits(0xFFF8_0000_0000_0042), // negative quiet NaN payload
        f64::from_bits(0x7FF0_0000_0000_0001), // signaling NaN payload
        f64::from_bits(0xFFF0_0000_0000_0001), // negative signaling NaN payload
        9_007_199_254_740_991.0,               // 2^53 - 1
        -9_007_199_254_740_991.0,              // -(2^53 - 1)
        9_007_199_254_740_992.0,               // 2^53
        -9_007_199_254_740_992.0,              // -2^53
        i64::MIN as f64,
        i64::MAX as f64,
        0.5,
        -0.5,
        1.0 + f64::EPSILON,
    ]
}

fn naive_filter_count_sum(filter: &[f64], values: &[f64], threshold: f64) -> (i64, f64) {
    assert_eq!(filter.len(), values.len());
    let mut cnt = 0i64;
    let mut sum = 0.0f64;
    for (&f, &v) in filter.iter().zip(values) {
        if f == threshold {
            cnt += 1;
            sum += v;
        }
    }
    (cnt, sum)
}

fn make_delta_lane_series(len: usize, lane: u8, seed: u64) -> Vec<f64> {
    if len == 0 {
        return Vec::new();
    }
    let mut rng = SplitMix64(seed);
    let mut out = Vec::with_capacity(len);
    let mut cur: i64 = (rng.next_u64() % 1_000) as i64 - 500;
    out.push(cur as f64);
    for i in 1..len {
        let delta: i64 = match lane {
            0 => 7,
            1 => {
                if i == 1 {
                    0
                } else if i == 2 {
                    200
                } else {
                    (rng.next_u64() % 200) as i64
                }
            }
            2 => {
                if i == 1 {
                    0
                } else if i == 2 {
                    10_000
                } else {
                    (rng.next_u64() % 10_000) as i64
                }
            }
            4 => {
                if i == 1 {
                    0
                } else if i == 2 {
                    1_000_000
                } else {
                    (rng.next_u64() % 1_000_000) as i64
                }
            }
            8 => {
                if i == 1 {
                    0
                } else if i == 2 {
                    10_000_000_000
                } else {
                    -((rng.next_u64() % 5_000_000_000) as i64)
                }
            }
            _ => unreachable!("unsupported test lane"),
        };
        cur += delta;
        out.push(cur as f64);
    }
    out
}

fn delta_tile_of(values: &[f64], expected_lane: u8) -> Tile {
    let data = encode_with(CodecId::Delta, values).expect("delta encode");
    if values.len() >= 2 {
        assert_eq!(data[16], expected_lane, "unexpected delta lane width");
    }
    Tile {
        codec: CodecId::Delta,
        data,
        len: values.len(),
    }
}

#[test]
fn codec_id_from_u8_covers_entire_byte_domain() {
    for b in 0u8..=255 {
        let parsed = CodecId::from_u8(b);
        match b {
            0 => assert_eq!(parsed, Some(CodecId::Raw)),
            1 => assert_eq!(parsed, Some(CodecId::Delta)),
            2 => assert_eq!(parsed, Some(CodecId::DoubleDelta)),
            3 => assert_eq!(parsed, Some(CodecId::Gorilla)),
            4 => assert_eq!(parsed, Some(CodecId::Lz4)),
            5 => assert_eq!(parsed, Some(CodecId::Zstd)),
            _ => assert_eq!(parsed, None, "codec id {b} must be rejected"),
        }
        if let Some(c) = parsed {
            assert!(!c.name().is_empty());
        }
    }
}

#[test]
fn forced_codecs_roundtrip_lengths_and_series_bit_exact() {
    let mut out = Vec::new();
    let lengths = [0, 1, 2, 3, 4, 7, 8, 9, 17, TILE - 1, TILE, TILE + 1];

    for &len in &lengths {
        // Constant, linear, quadratic, alternating extreme safe ints, lane 0/1/2/4/8.
        let mut series: Vec<(&str, Vec<f64>)> = vec![
            ("constant_zero", vec![0.0; len]),
            (
                "linear",
                (0..len).map(|i| (i as f64) * 3.0 - 50.0).collect(),
            ),
            (
                "quadratic",
                (0..len).map(|i| (i as i64 * i as i64) as f64).collect(),
            ),
            (
                "extreme_alt",
                (0..len)
                    .map(|i| {
                        if i % 2 == 0 {
                            -9_007_199_254_740_991.0
                        } else {
                            9_007_199_254_740_991.0
                        }
                    })
                    .collect(),
            ),
        ];
        for lane in [0u8, 1, 2, 4, 8] {
            if len >= 3 || lane == 0 {
                series.push((
                    "lane",
                    make_delta_lane_series(len, lane, 0xD1A7_0000 ^ (len as u64) ^ (lane as u64)),
                ));
            }
        }

        for (label, data) in &series {
            for &codec in ALL_CODECS {
                let encoded = encode_with(codec, data);
                if codec == CodecId::DoubleDelta && len < 2 {
                    assert!(
                        encoded.is_none(),
                        "DoubleDelta must decline len={len} ({label})"
                    );
                    continue;
                }
                let encoded = encoded
                    .unwrap_or_else(|| panic!("{codec:?} unexpectedly rejected {label} len={len}"));
                try_decode_tile(codec, &encoded, len, &mut out)
                    .unwrap_or_else(|| panic!("{codec:?} failed decode for {label} len={len}"));
                assert_bits_eq(&out, data, &format!("{codec:?}/{label}/len={len}"));
            }
            let tile = compress_tile(data);
            try_decode_tile(tile.codec, &tile.data, tile.len, &mut out).expect("auto decode");
            assert_bits_eq(&out, data, &format!("auto/{label}/len={len}"));
        }
    }

    // Multi-tile compressed column round-trip across 2*TILE + 17.
    let big: Vec<f64> = (0..(2 * TILE + 17))
        .map(|i| {
            if i < TILE {
                (i as i64 * 5 - 100) as f64
            } else if i < 2 * TILE {
                let j = (i - TILE) as i64;
                (j * j * 3) as f64
            } else {
                f64::from_bits(0x7FF8_0000_0000_0000 | (i as u64))
            }
        })
        .collect();
    let cc = CompressedColumn::compress(&big);
    assert_bits_eq(&cc.decode_all(), &big, "multi-tile 2*TILE+17");
    let mut visited = Vec::new();
    cc.for_each_tile(|t| visited.extend_from_slice(t));
    assert_bits_eq(&visited, &big, "for_each_tile 2*TILE+17");
}

#[test]
fn special_floats_rejected_by_delta_and_preserved_bit_exact() {
    let specials = special_floats();
    let mut out = Vec::new();

    // Every non-eligible scalar must be rejected by Delta and DoubleDelta.
    let ineligible = [
        -0.0,
        0.5,
        -0.5,
        1.0 + f64::EPSILON,
        9_007_199_254_740_992.0,
        -9_007_199_254_740_992.0,
        i64::MIN as f64,
        i64::MAX as f64,
        f64::MIN,
        f64::MAX,
        f64::MIN_POSITIVE,
        -f64::MIN_POSITIVE,
        f64::from_bits(1),
        f64::from_bits(0x8000_0000_0000_0001),
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NAN,
        f64::from_bits(0x7FF0_0000_0000_0001),
        f64::from_bits(0xFFF0_0000_0000_0001),
        f64::from_bits(0x7FF8_0000_0000_0042),
    ];
    for &v in &ineligible {
        assert!(
            encode_with(CodecId::Delta, &[v]).is_none(),
            "Delta must reject {v:?} (0x{:016x})",
            v.to_bits()
        );
        assert!(
            encode_with(CodecId::DoubleDelta, &[0.0, v]).is_none(),
            "DoubleDelta must reject {v:?} (0x{:016x})",
            v.to_bits()
        );
    }

    // All bit-exact codecs (and auto-select) preserve every bit pattern identically.
    for &codec in BIT_EXACT_CODECS {
        let encoded = encode_with(codec, &specials).expect("bit-exact encode");
        try_decode_tile(codec, &encoded, specials.len(), &mut out).expect("bit-exact decode");
        assert_bits_eq(&out, &specials, &format!("{codec:?}/specials"));
        for &v in &specials {
            let e1 = encode_with(codec, &[v]).expect("single encode");
            try_decode_tile(codec, &e1, 1, &mut out).expect("single decode");
            assert_bits_eq(
                &out,
                &[v],
                &format!("{codec:?}/single/0x{:016x}", v.to_bits()),
            );
        }
    }

    let cc = CompressedColumn::compress(&specials);
    assert_bits_eq(&cc.decode_all(), &specials, "auto/specials");
    // Repeat across > 1 tile with negative zeros and signaling NaNs mixed with integers.
    let mut mixed = Vec::with_capacity(TILE + specials.len());
    mixed.extend((0..TILE).map(|i| i as f64));
    mixed.extend_from_slice(&specials);
    let cc_mixed = CompressedColumn::compress(&mixed);
    assert_bits_eq(&cc_mixed.decode_all(), &mixed, "auto/mixed-tiles");
}

#[test]
fn try_decode_tile_rejects_truncation_trailing_bad_lanes_and_corrupt_frames() {
    let mut out = Vec::new();
    let ints = make_delta_lane_series(37, 2, 42);
    let floats = special_floats();

    for &codec in ALL_CODECS {
        let sample: &[f64] = match codec {
            CodecId::Delta | CodecId::DoubleDelta => &ints,
            _ => &floats,
        };
        let encoded = encode_with(codec, sample).expect("encode");

        // Every strict prefix must fail and leave out empty.
        for cut in 0..encoded.len() {
            out.push(123.0);
            assert!(
                try_decode_tile(codec, &encoded[..cut], sample.len(), &mut out).is_none(),
                "{codec:?} accepted truncated prefix {cut}/{}",
                encoded.len()
            );
            assert!(
                out.is_empty(),
                "{codec:?} did not clear out on prefix {cut}"
            );
        }

        // Trailing garbage byte must fail for Raw/Delta/DoubleDelta/Gorilla; verify Lz4/Zstd too.
        let mut with_tail = encoded.clone();
        with_tail.push(0xA5);
        assert!(
            try_decode_tile(codec, &with_tail, sample.len(), &mut out).is_none(),
            "{codec:?} accepted trailing byte"
        );
        assert!(out.is_empty());

        // Non-empty payload with len=0 must fail.
        assert!(
            try_decode_tile(codec, &[0u8; 4], 0, &mut out).is_none(),
            "{codec:?} accepted non-empty payload for len=0"
        );
        // Empty payload with len=0 must succeed for Raw/Delta/DoubleDelta/Gorilla.
        if matches!(
            codec,
            CodecId::Raw | CodecId::Delta | CodecId::DoubleDelta | CodecId::Gorilla
        ) {
            try_decode_tile(codec, &[], 0, &mut out).expect("empty tile");
            assert!(out.is_empty());
        }

        // Wrong row count (len + 1 and len - 1) must fail.
        assert!(try_decode_tile(codec, &encoded, sample.len() + 1, &mut out).is_none());
        assert!(try_decode_tile(codec, &encoded, sample.len() - 1, &mut out).is_none());
    }

    // Crafted Delta/DoubleDelta invalid lane widths (every byte not in {0,1,2,4,8}).
    for bad_lane in 0u8..=255 {
        if matches!(bad_lane, 0 | 1 | 2 | 4 | 8) {
            continue;
        }
        let mut d = vec![0u8; 17];
        d[16] = bad_lane;
        assert!(try_decode_tile(CodecId::Delta, &d, 1, &mut out).is_none());

        let mut dd = vec![0u8; 25];
        dd[24] = bad_lane;
        assert!(try_decode_tile(CodecId::DoubleDelta, &dd, 2, &mut out).is_none());
    }

    // DoubleDelta with len=1 must fail even with 25-byte header.
    assert!(try_decode_tile(CodecId::DoubleDelta, &[0u8; 25], 1, &mut out).is_none());

    // Overflowing len values must return None without panic/OOM.
    for &codec in ALL_CODECS {
        assert!(try_decode_tile(codec, &[0u8; 32], usize::MAX, &mut out).is_none());
        assert!(try_decode_tile(codec, &[0u8; 32], usize::MAX / 8 + 1, &mut out).is_none());
    }

    // Gorilla: flag "10" (reuse window) before any window is set must fail.
    let mut bad_gorilla = 1.0f64.to_bits().to_be_bytes().to_vec();
    bad_gorilla.push(0b1000_0000);
    assert!(try_decode_tile(CodecId::Gorilla, &bad_gorilla, 2, &mut out).is_none());

    // Gorilla: flag "11" with lead=31, meaningful-1=63 (lead+meaningful=95 > 64) must fail.
    let mut overflow_gorilla = 1.0f64.to_bits().to_be_bytes().to_vec();
    // Bits: 11 (new window), 11111 (lead=31), 111111 (meaningful=64), padding zeros.
    overflow_gorilla.extend_from_slice(&[0b1111_1111, 0b1111_1000]);
    assert!(try_decode_tile(CodecId::Gorilla, &overflow_gorilla, 2, &mut out).is_none());

    // Direct byte-level LZ4 & Zstd helpers reject truncated/corrupt payloads.
    let payload = b"rulite-columns-adversarial-compression-payload".repeat(16);
    let lz4 = lz4_compress_bytes(&payload);
    assert_eq!(
        lz4_decompress_bytes(&lz4, payload.len()).as_deref(),
        Some(payload.as_slice())
    );
    let mut dst = vec![0u8; payload.len()];
    assert_eq!(lz4_decompress_into(&lz4, &mut dst), Some(payload.len()));
    assert_eq!(dst, payload);
    assert!(lz4_decompress_bytes(&lz4[..lz4.len() / 2], payload.len()).is_none());
    assert!(lz4_decompress_bytes(&lz4, payload.len() + 1).is_none());
    assert!(lz4_decompress_bytes(&lz4, payload.len() - 1).is_none());
    assert!(lz4_decompress_into(&lz4, &mut dst[..payload.len() - 1]).is_none());

    #[cfg(not(target_arch = "wasm32"))]
    {
        let zstd = zstd_compress_bytes(&payload);
        assert_eq!(zstd_decompress_into(&zstd, &mut dst), Some(payload.len()));
        assert_eq!(dst, payload);
        // Checksum flip must fail zstd decode.
        let mut flipped = zstd.clone();
        let last = flipped.len() - 1;
        flipped[last] ^= 0x01;
        assert!(zstd_decompress_into(&flipped, &mut dst).is_none());
        assert!(zstd_decompress_into(&zstd[..zstd.len() / 2], &mut dst).is_none());
        assert!(zstd_decompress_into(&zstd, &mut dst[..payload.len() - 1]).is_none());
    }
}

#[test]
fn try_decode_tile_prng_bit_flip_fuzz_never_panics() {
    let mut rng = SplitMix64(0xC0DE_F002_CAFE_BABE);
    let ints = make_delta_lane_series(64, 2, 77);
    let floats: Vec<f64> = (0..64)
        .map(|i| (i as f64) * 0.125 + if i % 7 == 0 { -0.0 } else { 0.0 })
        .collect();
    let mut out = Vec::new();

    for &codec in ALL_CODECS {
        let sample: &[f64] = match codec {
            CodecId::Delta | CodecId::DoubleDelta => &ints,
            _ => &floats,
        };
        let encoded = encode_with(codec, sample).expect("encode");
        for _ in 0..250 {
            let mut mutated = encoded.clone();
            let flips = 1 + (rng.next_u64() % 4) as usize;
            for _ in 0..flips {
                let idx = (rng.next_u64() as usize) % mutated.len();
                let bit = 1u8 << (rng.next_u64() % 8);
                mutated[idx] ^= bit;
            }
            let len = match rng.next_u64() % 5 {
                0 => 0,
                1 => 1,
                2 => sample.len(),
                3 => sample.len() + 1,
                _ => (rng.next_u64() % 128) as usize,
            };
            if let Some(()) = try_decode_tile(codec, &mutated, len, &mut out) {
                assert_eq!(out.len(), len);
            } else {
                assert!(out.is_empty());
            }
        }
        // Pure random garbage never panics.
        for _ in 0..100 {
            let blen = (rng.next_u64() % 64) as usize;
            let mut buf = vec![0u8; blen];
            for b in &mut buf {
                *b = rng.next_u64() as u8;
            }
            let len = (rng.next_u64() % 32) as usize;
            if try_decode_tile(codec, &buf, len, &mut out).is_some() {
                assert_eq!(out.len(), len);
            } else {
                assert!(out.is_empty());
            }
        }
    }
}

#[test]
fn count_sum_and_filter_count_sum_match_oracle_across_all_delta_lane_pairs() {
    // Empty and single-row compressed columns.
    let empty = CompressedColumn::compress(&[]);
    assert_eq!(empty.len, 0);
    assert_eq!(empty.payload_bytes(), 0);
    assert_eq!(empty.framed_bytes(), 21);
    assert_eq!(empty.count_sum(), (0, 0.0));
    assert_eq!(filter_count_sum(&empty, &empty, 0.0), (0, 0.0));
    assert_eq!(filter_count_sum(&empty, &empty, -0.0), (0, 0.0));
    assert_eq!(filter_count_sum(&empty, &empty, f64::NAN), (0, 0.0));

    let one_neg_zero = CompressedColumn::compress(&[-0.0]);
    let one_val = CompressedColumn::compress(&[42.0]);
    assert_eq!(filter_count_sum(&one_neg_zero, &one_val, 0.0), (1, 42.0));
    assert_eq!(filter_count_sum(&one_neg_zero, &one_val, -0.0), (1, 42.0));
    assert_eq!(filter_count_sum(&one_neg_zero, &one_val, 0.5), (0, 0.0));
    assert_eq!(
        filter_count_sum(&one_neg_zero, &one_val, f64::NAN),
        (0, 0.0)
    );

    // All 25 (fl, vl) lane combinations across tail boundaries mod 4 and mod 8.
    let lanes = [0u8, 1, 2, 4, 8];
    for &len in &[1, 2, 3, 7, 8, 9, 10, 15, 16, 17, 65] {
        for &fl in &lanes {
            if len < 3 && fl != 0 {
                continue;
            }
            let f_vals = make_delta_lane_series(len, fl, 0xF117 ^ (fl as u64) ^ (len as u64));
            let f_col = CompressedColumn {
                tiles: vec![delta_tile_of(&f_vals, fl)],
                len,
            };
            let thr = f_vals[len / 2];
            for &vl in &lanes {
                if len < 3 && vl != 0 {
                    continue;
                }
                let v_vals = make_delta_lane_series(len, vl, 0x9A10 ^ (vl as u64) ^ (len as u64));
                let v_col = CompressedColumn {
                    tiles: vec![delta_tile_of(&v_vals, vl)],
                    len,
                };
                // Check count_sum matches oracle (for lane 8 check exactness within 2^53 or compare f64 sum).
                let (vc, vs) = v_col.count_sum();
                assert_eq!(vc, len as i64);
                let oracle_sum: f64 = v_vals.iter().sum();
                if vl <= 4 {
                    assert_eq!(
                        vs.to_bits(),
                        oracle_sum.to_bits(),
                        "count_sum vl={vl} len={len}"
                    );
                }
                // Check filter_count_sum for matching integer threshold, -0.0, non-int, NaN, ±Inf.
                assert_eq!(
                    filter_count_sum(&f_col, &v_col, thr),
                    naive_filter_count_sum(&f_vals, &v_vals, thr),
                    "filter_count_sum fl={fl} vl={vl} len={len}"
                );
                assert_eq!(filter_count_sum(&f_col, &v_col, thr + 0.5), (0, 0.0));
                assert_eq!(filter_count_sum(&f_col, &v_col, f64::NAN), (0, 0.0));
                assert_eq!(filter_count_sum(&f_col, &v_col, f64::INFINITY), (0, 0.0));
                assert_eq!(
                    filter_count_sum(&f_col, &v_col, f64::NEG_INFINITY),
                    (0, 0.0)
                );
            }
        }
    }

    // Delta-vs-Gorilla mixed pair with -0.0 and +0.0 matching threshold.
    let f_mixed = vec![0.0, -0.0, 1.0, 0.0, -0.0, 2.0, f64::NAN];
    let v_mixed = vec![10.0, 20.0, 30.0, 40.0, 50.0, 60.0, 70.0];
    let cf = CompressedColumn::compress(&f_mixed);
    let cv = CompressedColumn::compress(&v_mixed);
    assert_eq!(
        filter_count_sum(&cf, &cv, 0.0),
        naive_filter_count_sum(&f_mixed, &v_mixed, 0.0)
    );
    assert_eq!(
        filter_count_sum(&cf, &cv, -0.0),
        naive_filter_count_sum(&f_mixed, &v_mixed, -0.0)
    );
    assert_eq!(filter_count_sum(&cf, &cv, f64::NAN), (0, 0.0));
}

#[test]
#[should_panic(expected = "invalid internal tile")]
fn filter_count_sum_rejects_crafted_zero_len_delta_tile_without_underflow_or_loop() {
    // Crafted Delta tile with len=0 and 17-byte header (lane=0) previously
    // underflowed `(n - 1)` in debug and looped `0..usize::MAX` in release.
    let bad = CompressedColumn {
        tiles: vec![Tile {
            codec: CodecId::Delta,
            data: vec![0u8; 17],
            len: 0,
        }],
        len: 0,
    };
    let _ = filter_count_sum(&bad, &bad, 0.0);
}

#[test]
#[should_panic(expected = "filter/value tile length mismatch")]
fn filter_count_sum_rejects_mismatched_delta_tile_lengths() {
    let f_bad = CompressedColumn {
        tiles: vec![Tile {
            codec: CodecId::Delta,
            data: vec![0u8; 17],
            len: 2,
        }],
        len: 2,
    };
    let v_bad = CompressedColumn {
        tiles: vec![Tile {
            codec: CodecId::Delta,
            data: vec![0u8; 17],
            len: 1,
        }],
        len: 2,
    };
    let _ = filter_count_sum(&f_bad, &v_bad, 0.0);
}

#[test]
fn dictionary_and_text_column_adversarial() {
    let empty = Dictionary::new();
    assert!(empty.is_empty());
    assert_eq!(empty.len(), 0);
    assert_eq!(empty.code(""), None);
    assert_eq!(empty.value(0), None);
    assert_eq!(empty.value(u32::MAX), None);

    // Empty TextColumn.
    let tc_empty = TextColumn::from_strs(&[]);
    assert!(tc_empty.is_empty());
    assert_eq!(tc_empty.decode_all(), Vec::<String>::new());

    // Single-row with embedded NUL, emoji, CJK, NFC vs NFD distinctness.
    let specials = [
        "",
        "",
        "a\0b",
        "a\0c",
        "é",
        "e\u{301}",
        "🚀🔥",
        "Đà Nẵng",
        "東京",
        "same",
        "same",
    ];
    let tc = TextColumn::from_strs(&specials);
    assert_eq!(tc.len(), specials.len());
    assert_eq!(tc.dict.len(), 9);
    assert_ne!(tc.code_of("é"), tc.code_of("e\u{301}"));
    assert_ne!(tc.code_of("a\0b"), tc.code_of("a\0c"));
    assert_eq!(tc.code_of("not-present"), None);
    assert_eq!(tc.dict.value(u32::MAX), None);
    assert_eq!(
        tc.decode_all(),
        specials.iter().map(|s| s.to_string()).collect::<Vec<_>>()
    );
    for (i, &s) in specials.iter().enumerate() {
        assert_eq!(tc.value_at(i), s);
    }

    // All-same column (cardinality 1).
    let same = vec!["constant"; 2049];
    let tc_same = TextColumn::from_strs(&same);
    assert_eq!(tc_same.dict.len(), 1);
    assert_eq!(tc_same.len(), 2049);

    // High-cardinality 10k distinct strings.
    let high: Vec<String> = (0..10_000)
        .map(|i| format!("k_{i:05}_{}", i % 97))
        .collect();
    let tc_high = TextColumn::from_strings(&high);
    assert_eq!(tc_high.dict.len(), 10_000);
    assert_eq!(tc_high.decode_all(), high);
}

#[test]
fn refinement_safe_int53_u256_and_fixed_binary_adversarial() {
    // SafeInt53 exact bounds and malformed literals.
    assert_eq!(SafeInt53::new(MAX_SAFE_INT53).unwrap().as_i64(), 1 << 53);
    assert_eq!(
        SafeInt53::new(-MAX_SAFE_INT53).unwrap().as_i64(),
        -(1 << 53)
    );
    assert_eq!(SafeInt53::parse_str("-0").unwrap().as_i64(), 0);
    assert_eq!(SafeInt53::parse_str("+0").unwrap().as_i64(), 0);
    assert_eq!(SafeInt53::parse_str("+42").unwrap().as_i64(), 42);
    assert_eq!(
        SafeInt53::parse_str("0000000000000000000123")
            .unwrap()
            .as_i64(),
        123
    );
    for bad in [
        "",
        "+",
        "-",
        " 1",
        "1 ",
        "--1",
        "++1",
        "1_000",
        "1.0",
        "1e5",
        "١٢٣",
        "9007199254740993",
        "-9007199254740993",
        "99999999999999999999999999999999999999999",
    ] {
        assert!(
            SafeInt53::parse_str(bad).is_err(),
            "SafeInt53 must reject {bad:?}"
        );
        assert!(validate_refinement_str(RefinementKind::SafeInt53, bad).is_err());
    }
    assert!(validate_safe_int53_batch(&[0, MAX_SAFE_INT53 + 1]).is_err());
    assert_eq!(
        validate_safe_int53_batch(&[-MAX_SAFE_INT53, 0, MAX_SAFE_INT53]).unwrap(),
        vec![-9_007_199_254_740_992.0, 0.0, 9_007_199_254_740_992.0]
    );

    // U256 bounds and malformed decimal/hex strings.
    let max = U256::from_be_bytes([0xFF; 32]);
    assert_eq!(U256::from_decimal_str(&max.to_decimal_str()).unwrap(), max);
    assert_eq!(U256::from_hex_str("0x0").unwrap(), U256::ZERO);
    assert_eq!(U256::from_hex_str("0XAbC").unwrap(), U256::from_u128(0xabc));
    for bad_dec in [
        "",
        "-1",
        "+1",
        " 1",
        "1 ",
        "1_0",
        "1a",
        "١",
        "115792089237316195423570985008687907853269984665640564039457584007913129639936",
    ] {
        assert!(
            U256::from_decimal_str(bad_dec).is_err(),
            "U256 dec must reject {bad_dec:?}"
        );
    }
    for bad_hex in [
        "",
        "0x",
        "0X",
        "+0x1",
        " 0x1",
        "0xzz",
        "0x12345678901234567890123456789012345678901234567890123456789012345",
    ] {
        assert!(
            U256::from_hex_str(bad_hex).is_err(),
            "U256 hex must reject {bad_hex:?}"
        );
    }

    // U256Column storage: empty, multi-row, every truncation, trailing byte, bad magic, huge/32-bit-alias row count.
    let empty_u256 = U256Column::new();
    let empty_bytes = empty_u256.to_storage_bytes();
    assert_eq!(
        U256Column::from_storage_bytes(&empty_bytes).unwrap(),
        empty_u256
    );

    let mut ucol = U256Column::new();
    ucol.push(U256::ZERO);
    ucol.push(U256::from_u128(u128::MAX));
    ucol.push(max);
    let ubytes = ucol.to_storage_bytes();
    assert_eq!(U256Column::from_storage_bytes(&ubytes).unwrap(), ucol);
    for cut in 0..ubytes.len() {
        assert!(U256Column::from_storage_bytes(&ubytes[..cut]).is_err());
    }
    let mut utail = ubytes.clone();
    utail.push(0);
    assert!(U256Column::from_storage_bytes(&utail).is_err());
    let mut ubad = ubytes.clone();
    ubad[0] ^= 0xFF;
    assert!(U256Column::from_storage_bytes(&ubad).is_err());
    for crafted_rows in [u64::MAX, (1u64 << 32) | 1] {
        let mut hdr = b"RU25".to_vec();
        hdr.extend_from_slice(&crafted_rows.to_le_bytes());
        hdr.extend_from_slice(&[0u8; 32]);
        assert!(matches!(
            U256Column::from_storage_bytes(&hdr),
            Err(RefinementError::CorruptStorage { .. })
        ));
    }

    // FixedSizeBinaryColumn: both widths, malformed hex (incl. odd length & multi-byte UTF-8), storage corruption.
    for width in [FixedWidth::Address20, FixedWidth::Hash32] {
        let empty_fx = FixedSizeBinaryColumn::new(width);
        assert_eq!(
            FixedSizeBinaryColumn::from_storage_bytes(&empty_fx.to_storage_bytes()).unwrap(),
            empty_fx
        );

        let mut fx = FixedSizeBinaryColumn::new(width);
        let hex_len = width.byte_len() * 2;
        assert!(fx
            .push_hex(&format!("0x{}", "a".repeat(hex_len - 1)))
            .is_err());
        assert!(fx
            .push_hex(&format!("0x{}", "a".repeat(hex_len + 1)))
            .is_err());
        assert!(fx
            .push_hex(&format!("0x{}", "é".repeat(width.byte_len())))
            .is_err());
        assert!(fx.push_bytes(&vec![0u8; width.byte_len() - 1]).is_err());
        assert!(fx.push_bytes(&vec![0u8; width.byte_len() + 1]).is_err());

        let valid = format!("0x{}", "0f".repeat(width.byte_len()));
        fx.push_hex(&valid).unwrap();
        fx.push_bytes(&vec![0xFF; width.byte_len()]).unwrap();
        let bytes = fx.to_storage_bytes();
        assert_eq!(
            FixedSizeBinaryColumn::from_storage_bytes(&bytes).unwrap(),
            fx
        );
        assert_eq!(fx.get(2), None);
        assert_eq!(fx.get(usize::MAX), None);

        for cut in 0..bytes.len() {
            assert!(FixedSizeBinaryColumn::from_storage_bytes(&bytes[..cut]).is_err());
        }
        let mut tail = bytes.clone();
        tail.push(0);
        assert!(FixedSizeBinaryColumn::from_storage_bytes(&tail).is_err());
        let mut bad_width = bytes.clone();
        bad_width[4..6].copy_from_slice(&16u16.to_le_bytes());
        assert!(FixedSizeBinaryColumn::from_storage_bytes(&bad_width).is_err());
        let mut bad_magic = bytes.clone();
        bad_magic[3] ^= 1;
        assert!(FixedSizeBinaryColumn::from_storage_bytes(&bad_magic).is_err());
        for crafted_rows in [u64::MAX, (1u64 << 32) | 1] {
            let mut hdr = b"RFXB".to_vec();
            hdr.extend_from_slice(&(width.byte_len() as u16).to_le_bytes());
            hdr.extend_from_slice(&crafted_rows.to_le_bytes());
            hdr.extend(std::iter::repeat_n(0u8, width.byte_len()));
            assert!(matches!(
                FixedSizeBinaryColumn::from_storage_bytes(&hdr),
                Err(RefinementError::CorruptStorage { .. })
            ));
        }
    }

    // Deterministic bit-flip fuzz on refinement storage bytes never panics.
    let mut rng = SplitMix64(0xBEEF_1234_5678_9ABC);
    for _ in 0..200 {
        let mut b = ubytes.clone();
        let bi = (rng.next_u64() as usize) % b.len();
        b[bi] ^= 1u8 << (rng.next_u64() % 8);
        let _ = U256Column::from_storage_bytes(&b);
        let mut f = FixedSizeBinaryColumn::new(FixedWidth::Address20);
        f.push_bytes(&[0x42; 20]).unwrap();
        let mut fb = f.to_storage_bytes();
        let fi = (rng.next_u64() as usize) % fb.len();
        fb[fi] ^= 1u8 << (rng.next_u64() % 8);
        let _ = FixedSizeBinaryColumn::from_storage_bytes(&fb);
    }
}

#[test]
fn vector_column_adversarial() {
    assert_eq!(VectorColumn::new(0), Err(VectorError::ZeroDim));
    assert_eq!(
        VectorColumn::from_flat(0, vec![]),
        Err(VectorError::ZeroDim)
    );
    assert_eq!(VectorColumn::from_rows(0, &[]), Err(VectorError::ZeroDim));

    // Empty column with valid dim.
    let empty = VectorColumn::new(4).unwrap();
    assert!(empty.is_empty());
    assert_eq!(empty.len(), 0);
    assert_eq!(empty.select_rows(&[]).len(), 0);

    // Reject non-finite components at every constructor/mutator without mutating state.
    for &bad in &[
        f32::NAN,
        f32::INFINITY,
        f32::NEG_INFINITY,
        f32::from_bits(0x7FC0_0042),
    ] {
        assert!(matches!(
            VectorColumn::from_flat(2, vec![1.0, bad]),
            Err(VectorError::NonFinite { index: 1 })
        ));
        let mut c = VectorColumn::new(2).unwrap();
        assert!(matches!(
            c.push_row(&[bad, 0.0]),
            Err(VectorError::NonFinite { index: 0 })
        ));
        assert!(matches!(
            c.extend_flat(&[0.0, 1.0, bad, 2.0]),
            Err(VectorError::NonFinite { index: 2 })
        ));
        assert_eq!(c.len(), 0);
    }

    // Preserve -0.0, subnormals, f32::MIN, f32::MAX bit-exact.
    let edge = vec![
        -0.0f32,
        0.0f32,
        f32::from_bits(1),
        f32::from_bits(0x8000_0001),
        f32::MIN,
        f32::MAX,
    ];
    let mut vc = VectorColumn::from_flat(3, edge.clone()).unwrap();
    assert_eq!(vc.len(), 2);
    for (a, e) in vc.as_slice().iter().zip(&edge) {
        assert_eq!(a.to_bits(), e.to_bits());
    }
    let other = VectorColumn::from_flat(3, vec![1.0, 2.0, 3.0]).unwrap();
    vc.extend(&other).unwrap();
    assert_eq!(vc.len(), 3);
    assert_eq!(
        vc.select_rows(&[2, 0])
            .as_slice()
            .iter()
            .map(|v| v.to_bits())
            .collect::<Vec<_>>(),
        [1.0f32, 2.0, 3.0, -0.0, 0.0, f32::from_bits(1)].map(f32::to_bits)
    );
    assert!(matches!(
        vc.extend(&VectorColumn::new(2).unwrap()),
        Err(VectorError::DimMismatch {
            expected: 3,
            got: 2
        })
    ));

    // gen_embeddings: 0-row and deterministic non-empty.
    assert!(gen_embeddings(0, 8, 123).is_empty());
    assert_eq!(gen_embeddings(64, 16, 999), gen_embeddings(64, 16, 999));
}

#[test]
fn raw_column_io_adversarial() {
    let dir = TempDirGuard::new("raw-io");
    let path = dir.path.join("col.f64");

    // Empty round-trip.
    let mut buf = Vec::new();
    write_raw(&mut buf, &[]).unwrap();
    std::fs::write(&path, &buf).unwrap();
    assert!(try_read_col(&path, Some(0)).unwrap().is_empty());
    assert!(try_read_col(&path, Some(1)).is_err());

    // Special floats preserved bit-exact.
    let specials = special_floats();
    let mut sbuf = Vec::new();
    write_raw(&mut sbuf, &specials).unwrap();
    std::fs::write(&path, &sbuf).unwrap();
    let loaded = try_read_col(&path, Some(specials.len())).unwrap();
    assert_bits_eq(&loaded, &specials, "raw-io/specials");

    // Every truncation prefix and trailing byte fail cleanly.
    for cut in 0..sbuf.len() {
        std::fs::write(&path, &sbuf[..cut]).unwrap();
        assert!(open_raw_column(&path, None).is_err());
        assert!(try_read_col(&path, None).is_err());
    }
    let mut tail = sbuf.clone();
    tail.push(0);
    std::fs::write(&path, &tail).unwrap();
    assert!(try_read_col(&path, None).is_err());

    // Crafted u64::MAX and 32-bit-aliased row counts fail cleanly.
    for bad_rows in [u64::MAX, (1u64 << 32) | 1] {
        let mut h = bad_rows.to_le_bytes().to_vec();
        h.extend_from_slice(&0.0f64.to_le_bytes());
        std::fs::write(&path, &h).unwrap();
        assert!(try_read_col(&path, None).is_err());
    }
}

#[test]
fn dataset_clustered_handles_nan_without_panic() {
    let ds = Dataset {
        n: 4,
        id: vec![0.0, 1.0, 2.0, 3.0],
        category: vec![1.0, 2.0, 3.0, 4.0],
        amount: vec![10.0, f64::NAN, -5.0, 2.0],
    };
    let cl = ds.clustered();
    assert_eq!(cl.amount.len(), 4);
    assert_eq!(cl.amount[0], -5.0);
    assert_eq!(cl.amount[1], 2.0);
    assert_eq!(cl.amount[2], 10.0);
    assert!(cl.amount[3].is_nan());
}
