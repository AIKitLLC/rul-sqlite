//! A/B benchmark comparing Rul's `stdlib/sha256.rul` (Tier 0 interpreted RLFX
//! export call via `execute_tier0_export_call`) against pure-Rust FIPS 180-4
//! SHA-256 (matching `crates/store/src/bundle.rs::sha256_bytes`), reporting
//! interleaved AB/BA latency stats (median/min/max/p95), throughput (`MiB/s`),
//! exact 32-byte parity, and process peak RSS (`getrusage`).
//!
//! Run in release mode:
//!   RUSTFLAGS="-C target-cpu=native" cargo run --locked --release -p rulite-rul --example sha256_rul_ab

use std::env;
use std::hint::black_box;
use std::time::Instant;

use rul::bytecode::CAP_NONE;
use rul::engine::{execute_tier0_export_call, Tier0ExportArg};
use rul::linker::link_shared_modules;
use rul::mcp_catalog::stdlib_module_source;
use rul::transpiler::assemble_rul;
use rul::verifier::verify_shared_library;

const SHA256_WRAPPER: &str = r#"
cap 0x0
import region sha256.msg 0
import region sha256.key 1
import region sha256.out 2
import region sha256.state 3
import func sha256::init 0
import func sha256::digest 1
c_export 0 func=2 sym="rul_sha256_digest" params=buf_ro(4),buf_mut(5) ret=i64
proof 1 rule=loop_bound target=0 lo=0 hi=8192 witness=0
proof 2 rule=region_decl target=0 lo=0 hi=67108864 witness=u8:plain
proof 3 rule=region_decl target=1 lo=0 hi=65536 witness=u8:plain
proof 4 rule=region_decl target=2 lo=0 hi=4096 witness=u8:plain
proof 5 rule=region_decl target=3 lo=0 hi=256 witness=i64:plain
proof 6 rule=region_decl target=4 lo=0 hi=67108864 witness=u8:plain
proof 7 rule=region_decl target=5 lo=0 hi=4096 witness=u8:plain
proof 8 rule=func_sig target=0 lo=0 hi=0 witness=i64
proof 9 rule=func_sig target=1 lo=3 hi=i64,i64,i64 witness=i64
proof 10 rule=func_sig target=2 lo=0 hi=0 witness=i64
proof 11 rule=func_region_effect func=0 slot=0 pre=owned post=owned
proof 12 rule=func_region_effect func=0 slot=1 pre=owned post=owned
proof 13 rule=func_region_effect func=0 slot=2 pre=owned post=owned
proof 14 rule=func_region_effect func=0 slot=3 pre=owned post=owned
proof 15 rule=func_region_effect func=1 slot=0 pre=owned post=owned
proof 16 rule=func_region_effect func=1 slot=2 pre=owned post=owned
proof 17 rule=func_region_effect func=1 slot=3 pre=owned post=owned
proof 18 rule=func_region_effect func=2 slot=0 pre=owned post=owned
proof 19 rule=func_region_effect func=2 slot=1 pre=owned post=owned
proof 20 rule=func_region_effect func=2 slot=2 pre=owned post=owned
proof 21 rule=func_region_effect func=2 slot=3 pre=owned post=owned
proof 22 rule=func_region_effect func=2 slot=4 pre=leased post=leased
proof 23 rule=func_region_effect func=2 slot=5 pre=owned post=owned
node $f = Func i64x1 a=2 b=0
node $z = ConstI64 i64x1 const_i64=0
node $one = ConstI64 i64x1 const_i64=1
node $dlen = ConstI64 i64x1 const_i64=32
node $ln = RegionLen i64x1 a=4 b=0
node $g0 = RegionGrow i64x1 a=0 b=$ln
node $si0 = LocalSet i64x1 a=0 b=$z
node $blk0 = Block i64x1 a=0 b=0
node $lp0 = Loop i64x1 proof=1 a=0 b=0
node $i0 = LocalGet i64x1 a=0 b=0
node $lt0 = CmpLt maskx1 a=$i0 b=$ln
node $dn0 = MaskNot maskx1 a=$lt0 b=0
node $br0 = BrIf i64x1 a=$dn0 b=1
node $b0 = RegionLoad u8x1 a=4 b=$i0
node $st0 = RegionStore u8x1 a=0 b=$i0 c=$b0
node $nx0 = Add i64x1 a=$i0 b=$one
node $si0b = LocalSet i64x1 a=0 b=$nx0
node $back0 = Br i64x1 a=0 b=0
node $el0 = End i64x1 a=0 b=0
node $eb0 = End i64x1 a=0 b=0
node $ci = Call i64x1 a=0 b=none c=none
node $ca = CallArg i64x1 a=$z b=none
node $cd = Call i64x1 a=1 b=$z c=$ln
node $si1 = LocalSet i64x1 a=1 b=$z
node $blk1 = Block i64x1 a=0 b=0
node $lp1 = Loop i64x1 proof=1 a=0 b=0
node $i1 = LocalGet i64x1 a=1 b=0
node $lt1 = CmpLt maskx1 a=$i1 b=$dlen
node $dn1 = MaskNot maskx1 a=$lt1 b=0
node $br1 = BrIf i64x1 a=$dn1 b=1
node $b1 = RegionLoad u8x1 a=2 b=$i1
node $st1 = RegionStore u8x1 a=5 b=$i1 c=$b1
node $nx1 = Add i64x1 a=$i1 b=$one
node $si1b = LocalSet i64x1 a=1 b=$nx1
node $back1 = Br i64x1 a=0 b=0
node $el1 = End i64x1 a=0 b=0
node $eb1 = End i64x1 a=0 b=0
node $e = End i64x1 a=$cd b=1
"#;

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

/// Mirror of `crates/store/src/bundle.rs::sha256_bytes` (pure Rust, 0 unsafe).
fn rust_sha256(data: &[u8]) -> [u8; 32] {
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let (full, tail) = data.as_chunks::<64>();
    let mut compress = |block: &[u8; 64]| {
        let mut w = [0u32; 64];
        for (i, chunk) in block.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*chunk);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(SHA256_K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    };
    for block in full {
        compress(block);
    }
    let mut last = [0u8; 64];
    last[..tail.len()].copy_from_slice(tail);
    last[tail.len()] = 0x80;
    if tail.len() >= 56 {
        compress(&last);
        last = [0u8; 64];
    }
    last[56..64].copy_from_slice(&bit_len.to_be_bytes());
    compress(&last);
    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

#[cfg(all(unix, target_pointer_width = "64"))]
#[allow(unsafe_code)]
fn peak_rss_bytes() -> Option<u64> {
    const RUSAGE_SELF: i32 = 0;

    #[repr(C)]
    struct Rusage {
        ru_utime: [i64; 2],
        ru_stime: [i64; 2],
        ru_maxrss: i64,
        _rest: [i64; 13],
    }

    extern "C" {
        fn getrusage(who: i32, usage: *mut Rusage) -> i32;
    }

    // SAFETY: `usage` is a properly aligned, 144-byte `struct rusage` matching
    // LP64 macOS/Linux ABI (`offsetof(ru_maxrss) == 32`).
    let mut usage = Rusage {
        ru_utime: [0; 2],
        ru_stime: [0; 2],
        ru_maxrss: 0,
        _rest: [0; 13],
    };
    let rc = unsafe { getrusage(RUSAGE_SELF, &mut usage) };
    if rc != 0 || usage.ru_maxrss < 0 {
        return None;
    }
    let raw = usage.ru_maxrss as u64;
    if cfg!(any(target_os = "macos", target_os = "ios")) {
        Some(raw)
    } else {
        Some(raw.saturating_mul(1024))
    }
}

#[cfg(not(all(unix, target_pointer_width = "64")))]
fn peak_rss_bytes() -> Option<u64> {
    None
}

struct Stats {
    median_us: f64,
    min_us: f64,
    max_us: f64,
    p95_us: f64,
}

fn summarize(samples_us: &[f64]) -> Stats {
    let mut sorted = samples_us.to_vec();
    sorted.sort_by(f64::total_cmp);
    let n = sorted.len();
    let median_us = if n % 2 == 1 {
        sorted[n / 2]
    } else {
        (sorted[n / 2 - 1] + sorted[n / 2]) * 0.5
    };
    let p95_idx = ((n as f64) * 0.95).ceil() as usize;
    let p95_us = sorted[p95_idx.saturating_sub(1).min(n - 1)];
    Stats {
        median_us,
        min_us: sorted[0],
        max_us: sorted[n - 1],
        p95_us,
    }
}

fn mib_per_s(bytes: usize, us: f64) -> String {
    if bytes == 0 || us <= 0.0 {
        return "—".to_owned();
    }
    let secs = us * 1e-6;
    let mib = bytes as f64 / (1024.0 * 1024.0);
    format!("{:.2}", mib / secs)
}

fn main() -> Result<(), String> {
    let args: Vec<String> = env::args().collect();
    let scale = args
        .iter()
        .position(|a| a == "--iters")
        .and_then(|p| args.get(p + 1))
        .and_then(|s| s.parse::<usize>().ok());

    let sha_src = stdlib_module_source("sha256")
        .ok_or_else(|| "missing embedded stdlib/sha256.rul".to_owned())?;
    let sha_mod = assemble_rul(sha_src).map_err(|e| format!("assemble sha256: {e}"))?;
    let wrapper = assemble_rul(SHA256_WRAPPER).map_err(|e| format!("assemble wrapper: {e}"))?;
    let linked = link_shared_modules(&[sha_mod, wrapper], Some(CAP_NONE))
        .map_err(|e| format!("link_shared_modules: {e}"))?;
    verify_shared_library(&linked.program).map_err(|e| format!("verify_shared_library: {e}"))?;

    // Check NIST vector exactness first.
    let mut out = [0u8; 32];
    let msg = b"abc";
    let res = execute_tier0_export_call(
        &linked.program,
        "rul_sha256_digest",
        &mut [Tier0ExportArg::BufRo(msg), Tier0ExportArg::BufMut(&mut out)],
    )
    .map_err(|e| format!("tier0 call: {e:?}"))?;
    assert_eq!(res.status, 0, "expected RUL_ABI_OK status");
    assert_eq!(res.bits, 32, "expected 32-byte digest return");
    assert_eq!(out, rust_sha256(msg), "NIST 'abc' digest mismatch");

    println!("# stdlib/sha256.rul (Tier 0 RLFX) vs pure-Rust SHA-256");
    if let Some(rss) = peak_rss_bytes() {
        println!(
            "post_link_peak_rss_mib={:.2}",
            rss as f64 / (1024.0 * 1024.0)
        );
    }
    println!(
        "| Input size | iters | Rust median (min–max, p95) µs | Rust MiB/s | rul Tier 0 median (min–max, p95) µs | rul MiB/s | ratio (rul / rust) | Peak RSS (MiB) | Parity |"
    );
    println!("|---|---:|---:|---:|---:|---:|---:|---:|---|");

    for (label, len, default_iters) in [
        ("0 B (empty)", 0usize, 15usize),
        ("3 B (\"abc\")", 3, 15),
        ("64 B (1 block)", 64, 15),
        ("4 KiB chunk", 4096, 5),
    ] {
        let iters = scale.unwrap_or(default_iters).max(3);
        let data: Vec<u8> = if label.contains("abc") {
            b"abc".to_vec()
        } else {
            (0..len).map(|i| ((i * 37 + 11) & 0xff) as u8).collect()
        };
        let want = rust_sha256(&data);
        let mut rul_out = [0u8; 32];
        let mut t_rust = Vec::with_capacity(iters);
        let mut t_rul = Vec::with_capacity(iters);

        // Interleaved AB/BA order cancels scheduler and thermal drift.
        for i in 0..iters {
            if i % 2 == 0 {
                let t0 = Instant::now();
                let d = rust_sha256(black_box(&data));
                t_rust.push(t0.elapsed().as_secs_f64() * 1e6);
                black_box(d);

                let t1 = Instant::now();
                let r = execute_tier0_export_call(
                    black_box(&linked.program),
                    "rul_sha256_digest",
                    &mut [
                        Tier0ExportArg::BufRo(black_box(&data)),
                        Tier0ExportArg::BufMut(&mut rul_out),
                    ],
                )
                .map_err(|e| format!("tier0 ({label}): {e:?}"))?;
                t_rul.push(t1.elapsed().as_secs_f64() * 1e6);
                black_box(r);
            } else {
                let t1 = Instant::now();
                let r = execute_tier0_export_call(
                    black_box(&linked.program),
                    "rul_sha256_digest",
                    &mut [
                        Tier0ExportArg::BufRo(black_box(&data)),
                        Tier0ExportArg::BufMut(&mut rul_out),
                    ],
                )
                .map_err(|e| format!("tier0 ({label}): {e:?}"))?;
                t_rul.push(t1.elapsed().as_secs_f64() * 1e6);
                black_box(r);

                let t0 = Instant::now();
                let d = rust_sha256(black_box(&data));
                t_rust.push(t0.elapsed().as_secs_f64() * 1e6);
                black_box(d);
            }
            assert_eq!(rul_out, want, "{label}: SHA-256 mismatch");
        }
        let sr = summarize(&t_rust);
        let st = summarize(&t_rul);
        let rss_mib = peak_rss_bytes()
            .map(|b| format!("{:.2}", b as f64 / (1024.0 * 1024.0)))
            .unwrap_or_else(|| "n/a".to_owned());
        println!(
            "| {label} | {iters} | {mr:.3} ({rlo:.3}–{rhi:.3}, p95={rp95:.3}) | {rmib} | {mt:.1} ({tlo:.1}–{thi:.1}, p95={tp95:.1}) | {tmib} | {ratio:.0}× slower | {rss_mib} | PASS (exact 32 B) |",
            mr = sr.median_us,
            rlo = sr.min_us,
            rhi = sr.max_us,
            rp95 = sr.p95_us,
            rmib = mib_per_s(len, sr.median_us),
            mt = st.median_us,
            tlo = st.min_us,
            thi = st.max_us,
            tp95 = st.p95_us,
            tmib = mib_per_s(len, st.median_us),
            ratio = st.median_us / sr.median_us.max(0.001),
        );
    }

    if let Some(rss) = peak_rss_bytes() {
        println!("final_peak_rss_mib={:.2}", rss as f64 / (1024.0 * 1024.0));
    }
    Ok(())
}
