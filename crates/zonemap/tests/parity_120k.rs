#![forbid(unsafe_code)]
#![allow(clippy::neg_cmp_op_on_partial_ord)]

use rulite_zonemap::{
    tdigest::td_capacity, TDigest, TDigestError, ZoneMap, ZoneMapError, FLAG_ALL_NOT_NULL,
    FLAG_ASC, FLAG_DESC, FLAG_HAS_NAN, FLAG_HAS_NEG_INF, FLAG_HAS_NEG_ZERO, FLAG_HAS_POS_INF,
    MAX_COMPRESSION, MIN_COMPRESSION,
};

/// Deterministic xorshift64* PRNG (zero external deps).
struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn usize(&mut self, upper: usize) -> usize {
        if upper == 0 {
            0
        } else {
            (self.next_u64() as usize) % upper
        }
    }

    fn bool(&mut self, num: u64, den: u64) -> bool {
        (self.next_u64() % den) < num
    }
}

// ============================================================================
// Naive 3-way total-order per-lane `seen`-flag ZoneMap reference
// (mirrors pre-`12e71eda` `alienlang/alien` logic)
// ============================================================================

fn naive_canon_f64(raw: f64) -> f64 {
    if raw == 0.0 {
        0.0
    } else {
        raw
    }
}

fn naive_total_cmp_f64(a: f64, b: f64) -> i8 {
    let a_nan = a.is_nan();
    let b_nan = b.is_nan();
    if a_nan && b_nan {
        return 0;
    }
    if a_nan {
        return 1; // NaN sorts last
    }
    if b_nan {
        return -1;
    }
    let ca = naive_canon_f64(a);
    let cb = naive_canon_f64(b);
    if ca < cb {
        -1
    } else if ca > cb {
        1
    } else {
        0
    }
}

fn naive_zone_f64(values: &[f64], valid: Option<&[bool]>) -> ZoneMap {
    let mut mn = f64::INFINITY;
    let mut mx = f64::NEG_INFINITY;
    let mut finite_count = 0u64;
    let mut null_count = 0u64;
    let mut nan_count = 0u64;
    let mut inf_count = 0u64;
    let mut flags = 0u8;
    let mut seen = false;
    let mut prev = 0.0f64;
    let mut asc = true;
    let mut desc = true;

    for (i, &raw) in values.iter().enumerate() {
        if let Some(mask) = valid {
            if !mask[i] {
                null_count += 1;
                asc = false;
                desc = false;
                continue;
            }
        }
        if raw.to_bits() == 0x8000_0000_0000_0000 {
            flags |= FLAG_HAS_NEG_ZERO;
        }
        let cx = naive_canon_f64(raw);
        if seen {
            let cmp = naive_total_cmp_f64(prev, cx);
            asc = asc && cmp <= 0;
            desc = desc && cmp >= 0;
        }
        if cx.is_nan() {
            nan_count += 1;
            flags |= FLAG_HAS_NAN;
        } else if !cx.is_finite() {
            inf_count += 1;
            if cx > 0.0 {
                flags |= FLAG_HAS_POS_INF;
            } else {
                flags |= FLAG_HAS_NEG_INF;
            }
        } else {
            if finite_count == 0 {
                mn = cx;
                mx = cx;
            } else {
                if cx < mn {
                    mn = cx;
                }
                if cx > mx {
                    mx = cx;
                }
            }
            finite_count += 1;
        }
        seen = true;
        prev = cx;
    }

    if null_count == 0 {
        flags |= FLAG_ALL_NOT_NULL;
        if asc {
            flags |= FLAG_ASC;
        }
        if desc {
            flags |= FLAG_DESC;
        }
    }

    ZoneMap {
        min: mn,
        max: mx,
        finite_count,
        null_count,
        nan_count,
        inf_count,
        flags,
    }
}

fn naive_zone_f32(values: &[f32], valid: Option<&[bool]>) -> ZoneMap {
    let widened: Vec<f64> = values.iter().map(|&v| v as f64).collect();
    naive_zone_f64(&widened, valid)
}

fn pack_bitmap(mask: &[bool]) -> Vec<u64> {
    let mut words = vec![0u64; mask.len().div_ceil(64)];
    for (i, &ok) in mask.iter().enumerate() {
        if ok {
            words[i >> 6] |= 1u64 << (i & 63);
        }
    }
    words
}

fn zone_bit_eq(a: ZoneMap, b: ZoneMap) -> bool {
    a.min.to_bits() == b.min.to_bits()
        && a.max.to_bits() == b.max.to_bits()
        && a.finite_count == b.finite_count
        && a.null_count == b.null_count
        && a.nan_count == b.nan_count
        && a.inf_count == b.inf_count
        && a.flags == b.flags
}

fn boundary_f64s() -> [f64; 10] {
    [
        f64::NEG_INFINITY,
        -f64::MAX,
        -1.0,
        -f64::from_bits(1), // smallest neg subnormal
        -0.0,
        0.0,
        f64::from_bits(1), // smallest pos subnormal
        1.0,
        f64::INFINITY,
        f64::from_bits(0x7ff8_0000_0000_1234), // quiet NaN payload
    ]
}

fn boundary_f32s() -> [f32; 10] {
    [
        f32::NEG_INFINITY,
        -f32::MAX,
        -1.0,
        -f32::from_bits(1),
        -0.0,
        0.0,
        f32::from_bits(1),
        1.0,
        f32::INFINITY,
        f32::from_bits(0x7fc0_1234),
    ]
}

fn gen_f64_value(rng: &mut Rng, mode: usize) -> f64 {
    match mode {
        0 => f64::from_bits(rng.next_u64()), // full random IEEE-754 bit patterns
        1 => {
            // NaN payloads, signaling & quiet
            let payload = (rng.next_u64() & 0x000f_ffff_ffff_ffff) | 1;
            let sign = if rng.bool(1, 2) {
                0x8000_0000_0000_0000
            } else {
                0
            };
            f64::from_bits(sign | 0x7ff0_0000_0000_0000 | payload)
        }
        2 => {
            // Subnormals and signed zeros
            let mant = rng.next_u64() & 0x000f_ffff_ffff_ffff;
            let sign = if rng.bool(1, 2) {
                0x8000_0000_0000_0000
            } else {
                0
            };
            f64::from_bits(sign | mant)
        }
        3 => {
            // Boundary pool
            let pool = [
                f64::NEG_INFINITY,
                -f64::MAX,
                -f64::MIN_POSITIVE,
                -f64::from_bits(1),
                -0.0,
                0.0,
                f64::from_bits(1),
                f64::MIN_POSITIVE,
                f64::MAX,
                f64::INFINITY,
                f64::from_bits(0x7ff8_0000_0000_0001),
                f64::from_bits(0xfff8_0000_0000_0042),
                f64::from_bits(0x7ff0_0000_0000_0001), // signaling NaN
            ];
            pool[rng.usize(pool.len())]
        }
        4 => ((rng.next_u64() as i64) as f64) * 1e-9,
        5 => {
            // Sparse NaN + inf + finite
            let r = rng.usize(10);
            if r == 0 {
                f64::from_bits(0x7ff8_0000_0000_0000 | rng.next_u64() & 0xff)
            } else if r == 1 {
                if rng.bool(1, 2) {
                    f64::INFINITY
                } else {
                    f64::NEG_INFINITY
                }
            } else if r == 2 {
                -0.0
            } else {
                ((rng.next_u64() % 10_000) as f64) - 5_000.0
            }
        }
        6 => 42.5, // constant
        _ => ((rng.usize(32) as f64) - 16.0) * 0.25,
    }
}

fn gen_f32_value(rng: &mut Rng, mode: usize) -> f32 {
    match mode {
        0 => f32::from_bits(rng.next_u64() as u32),
        1 => {
            let payload = ((rng.next_u64() as u32) & 0x007f_ffff) | 1;
            let sign = if rng.bool(1, 2) { 0x8000_0000 } else { 0 };
            f32::from_bits(sign | 0x7f80_0000 | payload)
        }
        2 => {
            let mant = (rng.next_u64() as u32) & 0x007f_ffff;
            let sign = if rng.bool(1, 2) { 0x8000_0000 } else { 0 };
            f32::from_bits(sign | mant)
        }
        3 => {
            let pool = [
                f32::NEG_INFINITY,
                -f32::MAX,
                -f32::MIN_POSITIVE,
                -f32::from_bits(1),
                -0.0,
                0.0,
                f32::from_bits(1),
                f32::MIN_POSITIVE,
                f32::MAX,
                f32::INFINITY,
                f32::from_bits(0x7fc0_0001),
                f32::from_bits(0xffc0_0042),
                f32::from_bits(0x7f80_0001),
            ];
            pool[rng.usize(pool.len())]
        }
        _ => gen_f64_value(rng, mode) as f32,
    }
}

fn check_pruning_soundness(zm: &ZoneMap, values: &[f64], valid: Option<&[bool]>) {
    let probes = [
        f64::NEG_INFINITY,
        -f64::MAX,
        -1000.0,
        -1.0,
        -f64::from_bits(1),
        -0.0,
        0.0,
        f64::from_bits(1),
        1.0,
        1000.0,
        f64::MAX,
        f64::INFINITY,
        f64::NAN,
    ];
    for &t in &probes {
        let s_gt = zm.skips_gt(t);
        let s_ge = zm.skips_ge(t);
        let s_lt = zm.skips_lt(t);
        let s_le = zm.skips_le(t);
        let s_eq = zm.skips_eq(t);

        for (i, &v) in values.iter().enumerate() {
            if let Some(mask) = valid {
                if !mask[i] {
                    continue;
                }
            }
            if s_gt {
                assert!(!(v > t), "unsound skips_gt({t}) for v={v} zm={zm:?}");
            }
            if s_ge {
                assert!(!(v >= t), "unsound skips_ge({t}) for v={v} zm={zm:?}");
            }
            if s_lt {
                assert!(!(v < t), "unsound skips_lt({t}) for v={v} zm={zm:?}");
            }
            if s_le {
                assert!(!(v <= t), "unsound skips_le({t}) for v={v} zm={zm:?}");
            }
            if s_eq {
                assert!(!(v == t), "unsound skips_eq({t}) for v={v} zm={zm:?}");
            }
        }
    }
}

#[test]
fn zonemap_exhaustive_boundary_11111() {
    let b64 = boundary_f64s();
    let b32 = boundary_f32s();
    let mut count = 0usize;

    let mut idx = [0usize; 4];
    for len in 0..=4 {
        let total = 10usize.pow(len as u32);
        for code in 0..total {
            let mut rem = code;
            for slot in &mut idx[..len] {
                *slot = rem % 10;
                rem /= 10;
            }
            let v64: Vec<f64> = idx[..len].iter().map(|&k| b64[k]).collect();
            let v32: Vec<f32> = idx[..len].iter().map(|&k| b32[k]).collect();
            let got64 = ZoneMap::from_f64(&v64);
            let exp64 = naive_zone_f64(&v64, None);
            assert!(
                zone_bit_eq(got64, exp64),
                "f64 mismatch len={len} vals={v64:?}\ngot={got64:?}\nexp={exp64:?}"
            );
            check_pruning_soundness(&got64, &v64, None);

            let got32 = ZoneMap::from_f32(&v32);
            let exp32 = naive_zone_f32(&v32, None);
            assert!(
                zone_bit_eq(got32, exp32),
                "f32 mismatch len={len} vals={v32:?}\ngot={got32:?}\nexp={exp32:?}"
            );
            let v32_w: Vec<f64> = v32.iter().map(|&x| x as f64).collect();
            check_pruning_soundness(&got32, &v32_w, None);
            count += 1;
        }
    }
    assert_eq!(count, 11_111);
}

#[test]
fn zonemap_parity_120k_randomized() {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    const CASES: usize = 120_000;

    let mut f64_buf = Vec::new();
    let mut f32_buf = Vec::new();
    let mut mask_buf = Vec::new();
    let mut f32_widen = Vec::new();

    for case in 0..CASES {
        let len = match case % 16 {
            0 => 0,
            1 => 1,
            2 => 2,
            3 => 63,
            4 => 64,
            5 => 65,
            _ => rng.usize(48),
        };
        let val_mode = rng.usize(8);
        let null_mode = rng.usize(6);

        f64_buf.clear();
        f32_buf.clear();
        for _ in 0..len {
            f64_buf.push(gen_f64_value(&mut rng, val_mode));
            f32_buf.push(gen_f32_value(&mut rng, val_mode));
        }

        // Occasionally sort ascending or descending in total order
        if case % 11 == 0 {
            f64_buf.sort_by(|a, b| naive_total_cmp_f64(*a, *b).cmp(&0));
            f32_buf.sort_by(|a, b| naive_total_cmp_f64(*a as f64, *b as f64).cmp(&0));
        } else if case % 13 == 0 {
            f64_buf.sort_by(|a, b| naive_total_cmp_f64(*b, *a).cmp(&0));
            f32_buf.sort_by(|a, b| naive_total_cmp_f64(*b as f64, *a as f64).cmp(&0));
        }

        let valid_opt = if null_mode == 0 {
            None
        } else {
            mask_buf.clear();
            for i in 0..len {
                let ok = match null_mode {
                    1 => true,
                    2 => false,
                    3 => i != 0,
                    4 => i + 1 != len,
                    _ => rng.bool(3, 4),
                };
                mask_buf.push(ok);
            }
            Some(mask_buf.as_slice())
        };

        let exp64 = naive_zone_f64(&f64_buf, valid_opt);
        let exp32 = naive_zone_f32(&f32_buf, valid_opt);

        match valid_opt {
            None => {
                let got64 = ZoneMap::from_f64(&f64_buf);
                assert!(
                    zone_bit_eq(got64, exp64),
                    "case={case} f64 none mismatch\ngot={got64:?}\nexp={exp64:?}"
                );
                let got64_opt = ZoneMap::from_f64_validity(&f64_buf, None).unwrap();
                assert!(zone_bit_eq(got64_opt, exp64));

                let got32 = ZoneMap::from_f32(&f32_buf);
                assert!(
                    zone_bit_eq(got32, exp32),
                    "case={case} f32 none mismatch\ngot={got32:?}\nexp={exp32:?}"
                );
                let got32_opt = ZoneMap::from_f32_validity(&f32_buf, None).unwrap();
                assert!(zone_bit_eq(got32_opt, exp32));

                if case < 5_000 {
                    check_pruning_soundness(&got64, &f64_buf, None);
                    f32_widen.clear();
                    f32_widen.extend(f32_buf.iter().map(|&x| x as f64));
                    check_pruning_soundness(&got32, &f32_widen, None);
                }
            }
            Some(mask) => {
                let bitmap = pack_bitmap(mask);
                let got64_bm = ZoneMap::from_f64_validity(&f64_buf, Some(&bitmap)).unwrap();
                let got64_mk = ZoneMap::from_f64_mask(&f64_buf, mask).unwrap();
                assert!(
                    zone_bit_eq(got64_bm, exp64),
                    "case={case} f64 bitmap mismatch"
                );
                assert!(
                    zone_bit_eq(got64_mk, exp64),
                    "case={case} f64 mask mismatch"
                );

                let got32_bm = ZoneMap::from_f32_validity(&f32_buf, Some(&bitmap)).unwrap();
                let got32_mk = ZoneMap::from_f32_mask(&f32_buf, mask).unwrap();
                assert!(
                    zone_bit_eq(got32_bm, exp32),
                    "case={case} f32 bitmap mismatch"
                );
                assert!(
                    zone_bit_eq(got32_mk, exp32),
                    "case={case} f32 mask mismatch"
                );

                if case < 5_000 {
                    check_pruning_soundness(&got64_bm, &f64_buf, Some(mask));
                    f32_widen.clear();
                    f32_widen.extend(f32_buf.iter().map(|&x| x as f64));
                    check_pruning_soundness(&got32_bm, &f32_widen, Some(mask));
                }
            }
        }
    }
}

#[test]
fn zonemap_sentinels_merge_and_errors() {
    let empty = ZoneMap::from_f64(&[]);
    assert!(empty.is_empty());
    assert!(!empty.all_null());
    assert!(!empty.all_nan());
    assert!(!empty.has_nan());
    assert!(empty.all_not_null());
    assert!(empty.is_asc());
    assert!(empty.is_desc());
    assert_eq!(empty.min.to_bits(), f64::INFINITY.to_bits());
    assert_eq!(empty.max.to_bits(), f64::NEG_INFINITY.to_bits());
    assert!(empty.skips_eq(0.0));
    assert!(empty.skips_gt(-1.0));
    assert!(empty.skips_ge(-1.0));
    assert!(empty.skips_lt(1.0));
    assert!(empty.skips_le(1.0));

    let all_null = ZoneMap::from_f64_mask(&[1.0, 2.0], &[false, false]).unwrap();
    assert!(all_null.all_null());
    assert!(!all_null.all_nan());
    assert!(!all_null.all_not_null());
    assert_eq!(all_null.min.to_bits(), f64::INFINITY.to_bits());
    assert_eq!(all_null.max.to_bits(), f64::NEG_INFINITY.to_bits());
    assert!(all_null.skips_eq(1.0));

    let all_nan = ZoneMap::from_f64(&[f64::NAN, f64::from_bits(0x7ff8_0000_0000_0099)]);
    assert!(all_nan.all_nan());
    assert!(all_nan.has_nan());
    assert!(!all_nan.all_null());
    assert_eq!(all_nan.min.to_bits(), f64::INFINITY.to_bits());
    assert_eq!(all_nan.max.to_bits(), f64::NEG_INFINITY.to_bits());
    assert!(!all_nan.skips_gt(0.0));
    assert!(!all_nan.skips_ge(0.0));
    assert!(!all_nan.skips_lt(0.0));
    assert!(!all_nan.skips_le(0.0));
    assert!(!all_nan.skips_eq(0.0));

    let inf_only = ZoneMap::from_f64(&[f64::NEG_INFINITY, f64::INFINITY]);
    assert!(!inf_only.all_nan());
    assert!(!inf_only.all_null());
    assert!(inf_only.has_neg_inf());
    assert!(inf_only.has_pos_inf());
    assert_eq!(inf_only.min.to_bits(), f64::INFINITY.to_bits());
    assert_eq!(inf_only.max.to_bits(), f64::NEG_INFINITY.to_bits());
    assert!(inf_only.skips_eq(0.0));
    assert!(!inf_only.skips_eq(f64::INFINITY));
    assert!(!inf_only.skips_eq(f64::NEG_INFINITY));
    assert!(!inf_only.skips_gt(1e300));
    assert!(!inf_only.skips_lt(-1e300));

    let neg_zero = ZoneMap::from_f64(&[-0.0]);
    assert!(neg_zero.has_neg_zero());
    assert_eq!(neg_zero.min.to_bits(), 0u64);
    assert_eq!(neg_zero.max.to_bits(), 0u64);
    assert!(!neg_zero.skips_eq(-0.0));
    assert!(!neg_zero.skips_eq(0.0));
    assert!(neg_zero.skips_eq(f64::from_bits(1)));

    let a = ZoneMap::from_f64(&[-5.0, -0.0]);
    let b = ZoneMap::from_f64(&[3.0, f64::INFINITY]);
    let m = a.merge(&b);
    assert_eq!(m.min, -5.0);
    assert_eq!(m.max, 3.0);
    assert!(m.has_neg_zero());
    assert!(m.has_pos_inf());
    assert!(m.all_not_null());
    assert!(!m.is_asc());
    assert!(!m.is_desc());
    assert!(zone_bit_eq(empty.merge(&a), a));
    assert!(zone_bit_eq(a.merge(&empty), a));

    // Malformed validity slices fail closed
    assert_eq!(
        ZoneMap::from_f64_validity(&[1.0; 65], Some(&[u64::MAX])),
        Err(ZoneMapError::BitmapTooShort {
            values_len: 65,
            words_len: 1,
            min_words: 2
        })
    );
    assert_eq!(
        ZoneMap::from_f32_mask(&[1.0, 2.0], &[true]),
        Err(ZoneMapError::MaskLengthMismatch {
            values_len: 2,
            mask_len: 1
        })
    );
}

// ============================================================================
// Naive copy-per-add T-Digest reference (mirrors pre-`ba4a9b1f` `sk/td-add`)
// ============================================================================

#[derive(Clone)]
struct NaiveTDigest {
    compression: usize,
    cap: usize,
    finite_n: u64,
    neg_inf: u64,
    pos_inf: u64,
    min: f64,
    max: f64,
    points: Vec<(f64, f64)>,
}

fn ref_mass(w: f64) -> f64 {
    if w < 0.0 {
        -w
    } else {
        w
    }
}

fn ref_interp(a: f64, b: f64, t: f64) -> f64 {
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

fn ref_log(mut x: f64) -> f64 {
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
    let r2 = r * r;
    let mut term = r;
    let mut sum = 0.0;
    let mut i = 1i64;
    while i <= 25 {
        sum += term / (i as f64);
        term *= r2;
        i += 2;
    }
    2.0 * sum + (e as f64) * std::f64::consts::LN_2
}

fn ref_cluster(xs: &[(f64, f64)], total: f64, norm: f64, protect: f64) -> Vec<(f64, f64)> {
    if xs.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let (mut x, mut weight) = xs[0];
    let mut before = 0.0;
    for &(mean, next_w) in &xs[1..] {
        let w = ref_mass(weight);
        let mass = ref_mass(next_w);
        let combined = w + mass;
        let q0 = before / total;
        let q1 = (before + combined) / total;
        let limit_a = norm * (q0 * (1.0 - q0));
        let limit_b = norm * (q1 * (1.0 - q1));
        let ratio = combined / total;
        let atom_w = weight > 1.0 && !(weight < protect);
        let atom_n = next_w > 1.0 && !(next_w < protect);
        if x == mean {
            weight = if weight < 0.0 || next_w < 0.0 {
                -combined
            } else {
                combined
            };
        } else if !atom_w && !atom_n && !(ratio > limit_a) && !(ratio > limit_b) {
            x = ref_interp(x, mean, mass / combined);
            weight = -combined;
        } else {
            out.push((x, weight));
            x = mean;
            weight = next_w;
            before += w;
        }
    }
    out.push((x, weight));
    out
}

fn ref_compress(mut xs: Vec<(f64, f64)>, total: f64, compression: usize) -> Vec<(f64, f64)> {
    if xs.is_empty() {
        return xs;
    }
    let cap = td_capacity(compression);
    xs.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap());
    let grouped = ref_cluster(&xs, total, 0.0, 0.0);
    if grouped.len() <= cap && grouped.iter().all(|c| c.1 > 0.0) {
        return grouped;
    }
    let c = compression as f64;
    let r = total / c;
    let norm = (24.0 + 4.0 * if r > 1.0 { ref_log(r) } else { 0.0 }) / c;
    let protected = ref_cluster(&grouped, total, norm, r * 0.25);
    if protected.len() <= cap {
        return protected;
    }
    let mut unprotected = ref_cluster(&grouped, total, norm, f64::INFINITY);
    while unprotected.len() > cap {
        let mut coalesced = Vec::with_capacity(unprotected.len() / 2 + 2);
        coalesced.push(unprotected[0]);
        let mut idx = 1;
        let mut rem = unprotected.len() - 1;
        while rem > 2 {
            let a = unprotected[idx];
            let b = unprotected[idx + 1];
            let wb = ref_mass(b.1);
            let weight = ref_mass(a.1) + wb;
            coalesced.push((ref_interp(a.0, b.0, wb / weight), -weight));
            idx += 2;
            rem -= 2;
        }
        coalesced.extend_from_slice(&unprotected[idx..]);
        unprotected = coalesced;
    }
    unprotected
}

impl NaiveTDigest {
    fn new(compression: usize) -> Result<Self, TDigestError> {
        if !(MIN_COMPRESSION..=MAX_COMPRESSION).contains(&compression) {
            return Err(TDigestError::InvalidCompression { compression });
        }
        Ok(Self {
            compression,
            cap: td_capacity(compression),
            finite_n: 0,
            neg_inf: 0,
            pos_inf: 0,
            min: 0.0,
            max: 0.0,
            points: Vec::new(),
        })
    }

    // Intentionally copies the entire sketch on every single `add`, matching pre-ba4a9b1f.
    fn add_copying(&self, raw: f64) -> Result<Self, TDigestError> {
        if raw.is_nan() {
            return Err(TDigestError::NanObservation);
        }
        let mut next = self.clone();
        if !raw.is_finite() {
            if raw < 0.0 {
                next.neg_inf += 1;
            } else {
                next.pos_inf += 1;
            }
            return Ok(next);
        }
        let x = if raw == 0.0 { 0.0 } else { raw };
        let total = next.finite_n + 1;
        let min = if next.points.is_empty() || x < next.min {
            x
        } else {
            next.min
        };
        let max = if next.points.is_empty() || x > next.max {
            x
        } else {
            next.max
        };
        next.min = min;
        next.max = max;
        next.finite_n = total;
        if next.points.len() < next.cap {
            next.points.push((x, 1.0));
        } else {
            let mut combined = Vec::with_capacity(next.points.len() + 1);
            combined.push((x, 1.0));
            combined.extend_from_slice(&next.points);
            next.points = ref_compress(combined, total as f64, next.compression);
        }
        Ok(next)
    }

    fn from_f64(values: &[f64], compression: usize) -> Result<Self, TDigestError> {
        let mut td = Self::new(compression)?;
        for &v in values {
            td = td.add_copying(v)?;
        }
        Ok(td)
    }
}

fn assert_td_matches_naive(got: &TDigest, exp: &NaiveTDigest, ctx: &str) {
    assert_eq!(got.compression(), exp.compression, "{ctx}: compression");
    assert_eq!(got.capacity(), exp.cap, "{ctx}: cap");
    assert_eq!(got.finite_count(), exp.finite_n, "{ctx}: finite_count");
    assert_eq!(got.neg_inf_count(), exp.neg_inf, "{ctx}: neg_inf");
    assert_eq!(got.pos_inf_count(), exp.pos_inf, "{ctx}: pos_inf");
    assert_eq!(
        got.min_finite().unwrap_or(0.0).to_bits(),
        exp.min.to_bits(),
        "{ctx}: min"
    );
    assert_eq!(
        got.max_finite().unwrap_or(0.0).to_bits(),
        exp.max.to_bits(),
        "{ctx}: max"
    );
    assert_eq!(
        got.centroids().len(),
        exp.points.len(),
        "{ctx}: centroid len"
    );
    for (i, (g, e)) in got.centroids().iter().zip(&exp.points).enumerate() {
        assert_eq!(g.mean.to_bits(), e.0.to_bits(), "{ctx}: centroid[{i}].mean");
        assert_eq!(
            g.weight.to_bits(),
            e.1.to_bits(),
            "{ctx}: centroid[{i}].weight"
        );
    }
}

fn gen_td_values(rng: &mut Rng, len: usize, mode: usize) -> Vec<f64> {
    let mut vals = Vec::with_capacity(len);
    match mode {
        0 => {
            for _ in 0..len {
                vals.push(((rng.next_u64() as i64) as f64) * 1e-12);
            }
        }
        1 => {
            for i in 0..len {
                vals.push(i as f64);
            }
        }
        2 => {
            for i in 0..len {
                vals.push((len - i) as f64);
            }
        }
        3 => {
            let c = ((rng.next_u64() % 100) as f64) - 50.0;
            vals.resize(len, c);
        }
        4 => {
            for _ in 0..len {
                let k = rng.usize(5);
                vals.push(match k {
                    0 => -0.0,
                    1 => 0.0,
                    2 => f64::from_bits(1),
                    3 => -f64::from_bits(1),
                    _ => ((rng.usize(4) as f64) - 2.0) * 10.0,
                });
            }
        }
        5 => {
            let pool = [
                f64::NEG_INFINITY,
                -f64::MAX,
                -1.0,
                -0.0,
                0.0,
                1.0,
                f64::MAX,
                f64::INFINITY,
            ];
            for _ in 0..len {
                vals.push(pool[rng.usize(pool.len())]);
            }
        }
        6 => {
            // NaN injection
            for _ in 0..len {
                vals.push(((rng.next_u64() % 1000) as f64) - 500.0);
            }
            if len > 0 {
                let pos = rng.usize(len);
                vals[pos] = f64::from_bits(0x7ff8_0000_0000_0000 | (rng.next_u64() & 0xffff));
            }
        }
        _ => {
            for _ in 0..len {
                let k = rng.usize(3);
                vals.push(if k == 0 {
                    f64::NEG_INFINITY
                } else {
                    f64::INFINITY
                });
            }
        }
    }
    vals
}

#[test]
fn tdigest_parity_120k_randomized() {
    let mut rng = Rng(0xd1b5_4a32_d192_ed03);
    const CASES: usize = 120_000;
    let mut overflow_cases = 0usize;
    let mut err_cases = 0usize;

    for case in 0..CASES {
        // Test invalid compressions periodically alongside valid range 10..=256.
        let c = if case % 17 == 0 {
            match case % 4 {
                0 => 0,
                1 => rng.usize(10),
                2 => 257 + rng.usize(50),
                _ => 9,
            }
        } else if case % 5 == 0 {
            // Concentrate buffer-overflow coverage on compact compressions (10..=16) for speed.
            MIN_COMPRESSION + rng.usize(7)
        } else {
            MIN_COMPRESSION + rng.usize(MAX_COMPRESSION - MIN_COMPRESSION + 1)
        };

        let mode = rng.usize(8);
        let len = if (MIN_COMPRESSION..=MAX_COMPRESSION).contains(&c) && case % 5 == 0 && c <= 16 {
            let cap = td_capacity(c);
            match case % 3 {
                0 => cap + 1 + rng.usize(24),
                1 => cap.saturating_sub(1) + rng.usize(4),
                _ => rng.usize(16),
            }
        } else if case % 23 == 0 {
            0
        } else if case % 19 == 0 {
            1
        } else {
            rng.usize(20)
        };

        let vals = gen_td_values(&mut rng, len, mode);
        let got = TDigest::from_f64(&vals, c);
        let exp = NaiveTDigest::from_f64(&vals, c);

        match (got, exp) {
            (Err(ge), Err(ee)) => {
                assert_eq!(ge, ee, "case={case} err mismatch");
                err_cases += 1;
            }
            (Ok(g), Ok(e)) => {
                if g.finite_count() as usize > g.capacity() {
                    overflow_cases += 1;
                }
                assert_td_matches_naive(
                    &g,
                    &e,
                    &format!("case={case} c={c} len={len} mode={mode}"),
                );
                if case < 4_000 {
                    // Verify quantile & CDF endpoints and incremental add parity
                    let mut inc = TDigest::new(c).unwrap();
                    for &v in &vals {
                        inc.add(v).unwrap();
                    }
                    assert!(g.bit_eq(&inc), "case={case}: from_f64 vs add mismatch");
                    for &q in &[0.0, 0.25, 0.5, 0.99, 1.0] {
                        let qv = g.quantile(q).unwrap();
                        if vals.is_empty() {
                            assert_eq!(qv, None);
                        } else {
                            assert!(qv.is_some());
                        }
                    }
                }
            }
            (g, e) => panic!(
                "case={case} ok/err mismatch: got={:?} exp_ok={}",
                g.err(),
                e.is_ok()
            ),
        }
    }

    assert!(
        overflow_cases > 5_000,
        "expected heavy overflow coverage, got {overflow_cases}"
    );
    assert!(
        err_cases > 10_000,
        "expected heavy error coverage, got {err_cases}"
    );
}

#[test]
fn tdigest_boundaries_merge_cdf_and_errors() {
    // Boundary compressions: 9 fails, 10 ok, 256 ok, 257 fails.
    assert_eq!(
        TDigest::new(9).unwrap_err(),
        TDigestError::InvalidCompression { compression: 9 }
    );
    assert_eq!(
        TDigest::new(257).unwrap_err(),
        TDigestError::InvalidCompression { compression: 257 }
    );
    let _ = TDigest::new(10).unwrap();
    let _ = TDigest::new(256).unwrap();

    // Empty digest
    let empty = TDigest::new(100).unwrap();
    assert!(empty.is_empty());
    assert_eq!(empty.quantile(0.5).unwrap(), None);
    assert_eq!(empty.cdf(0.0).unwrap(), None);
    assert_eq!(empty.min_finite(), None);
    assert_eq!(empty.max_finite(), None);

    // Invalid quantiles & NaN CDF
    assert!(matches!(
        empty.quantile(-0.01),
        Err(TDigestError::InvalidQuantile { .. })
    ));
    assert!(matches!(
        empty.quantile(1.01),
        Err(TDigestError::InvalidQuantile { .. })
    ));
    assert!(matches!(
        empty.quantile(f64::NAN),
        Err(TDigestError::InvalidQuantile { .. })
    ));
    assert_eq!(empty.cdf(f64::NAN), Err(TDigestError::NanObservation));

    // Singleton finite, -0.0, -inf, +inf
    let s_fin = TDigest::from_f64(&[7.5], 100).unwrap();
    assert_eq!(s_fin.quantile(0.0).unwrap(), Some(7.5));
    assert_eq!(s_fin.quantile(0.5).unwrap(), Some(7.5));
    assert_eq!(s_fin.quantile(1.0).unwrap(), Some(7.5));
    assert_eq!(s_fin.cdf(7.5).unwrap(), Some(0.5));
    assert_eq!(s_fin.cdf(7.0).unwrap(), Some(0.0));
    assert_eq!(s_fin.cdf(8.0).unwrap(), Some(1.0));

    let s_nz = TDigest::from_f64(&[-0.0], 10).unwrap();
    assert_eq!(s_nz.centroids()[0].mean.to_bits(), 0u64);
    assert_eq!(s_nz.min_finite().unwrap().to_bits(), 0u64);
    assert_eq!(s_nz.cdf(-0.0).unwrap(), Some(0.5));

    let s_ninf = TDigest::from_f64(&[f64::NEG_INFINITY], 10).unwrap();
    assert_eq!(s_ninf.quantile(0.5).unwrap(), Some(f64::NEG_INFINITY));
    assert_eq!(s_ninf.cdf(f64::NEG_INFINITY).unwrap(), Some(0.5));
    assert_eq!(s_ninf.cdf(0.0).unwrap(), Some(1.0));

    let s_pinf = TDigest::from_f64(&[f64::INFINITY], 10).unwrap();
    assert_eq!(s_pinf.quantile(0.5).unwrap(), Some(f64::INFINITY));
    assert_eq!(s_pinf.cdf(f64::INFINITY).unwrap(), Some(0.5));
    assert_eq!(s_pinf.cdf(0.0).unwrap(), Some(0.0));

    // NaN at start, end, on full buffer, and after compaction leaves existing state valid.
    assert_eq!(
        TDigest::from_f64(&[f64::NAN, 1.0], 10).unwrap_err(),
        TDigestError::NanObservation
    );
    let cap10 = td_capacity(10);
    let mut full: Vec<f64> = (0..cap10).map(|i| i as f64).collect();
    let mut td = TDigest::from_f64(&full, 10).unwrap();
    assert_eq!(td.add(f64::NAN), Err(TDigestError::NanObservation));
    assert_eq!(td.finite_count(), cap10 as u64);
    td.add(cap10 as f64).unwrap(); // triggers compaction
    assert_eq!(td.add(f64::NAN), Err(TDigestError::NanObservation));
    full.push(cap10 as f64);
    let exp = NaiveTDigest::from_f64(&full, 10).unwrap();
    assert_td_matches_naive(&td, &exp, "after compaction + rejected NaN");

    // Large compression overflow test (c=100, c=256)
    for &c in &[100usize, 256] {
        let cap = td_capacity(c);
        let vals: Vec<f64> = (0..cap + 5).map(|i| ((i * 7919) % 10_000) as f64).collect();
        let got = TDigest::from_f64(&vals, c).unwrap();
        let exp = NaiveTDigest::from_f64(&vals, c).unwrap();
        assert_td_matches_naive(&got, &exp, &format!("c={c} overflow"));
        assert!(got.centroid_count() <= cap);
        assert_eq!(got.buffer_bytes(), cap * 16);
    }

    // Merge parity & compression mismatch error
    let a = TDigest::from_f64(&(0..300).map(|i| i as f64).collect::<Vec<_>>(), 10).unwrap();
    let b = TDigest::from_f64(&(300..600).map(|i| i as f64).collect::<Vec<_>>(), 10).unwrap();
    let mut m_inplace = a.clone();
    m_inplace.merge_from(&b).unwrap();
    let m_new = a.merge(&b).unwrap();
    assert!(m_inplace.bit_eq(&m_new));
    let combined = TDigest::from_f64(&(0..600).map(|i| i as f64).collect::<Vec<_>>(), 10).unwrap();
    let q_merged = m_new.quantile(0.5).unwrap().unwrap();
    let q_single = combined.quantile(0.5).unwrap().unwrap();
    assert!(
        (q_merged - q_single).abs() < 20.0,
        "merged={q_merged} single={q_single}"
    );

    let other_c = TDigest::new(20).unwrap();
    assert_eq!(
        a.merge(&other_c).unwrap_err(),
        TDigestError::CompressionMismatch {
            left: 10,
            right: 20
        }
    );
    assert_eq!(
        m_inplace.merge_from(&other_c).unwrap_err(),
        TDigestError::CompressionMismatch {
            left: 10,
            right: 20
        }
    );
}
