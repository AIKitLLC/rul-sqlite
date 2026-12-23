//! In-memory `RULC1` `.ccol` tile-decode benchmark (after upfront `std::fs::read`)
//! comparing:
//!   1. Eager full-column `.ccol` decode + `VerifiedHandle::execute_scalar`
//!   2. Plain `ArenaZoneMap` + lazy `CcolTileProvider` (`execute_scalar_with_tile_providers`)
//!   3. Bloom `ArenaZoneMap` (`build_zone_map_with_bloom`) + lazy `CcolTileProvider`
//!
//! Includes 3 warmup iterations, rotated mode order per iteration to cancel
//! cache/scheduler bias, and a `TempDir` drop guard. Does NOT measure disk
//! I/O (`pread`/`mmap`): `CcolTileIndex::open_file` loads the compressed bytes
//! into `raw: Vec<u8>` before timing starts.
//!
//! Run:
//!   cargo run --locked --release -p rulite-engine --example ccol_lazy_bloom_bench

use std::hint::black_box;
use std::path::{Path, PathBuf};
use std::time::Instant;

use rulite_engine::{
    build_program, build_zone_map, build_zone_map_with_bloom, CcolTileIndex, CcolTileProvider,
    VerifiedHandle,
};
use rulite_frames::{Agg, Pred, Query};
use rulite_rul::L1_TILE_LEN;

const TILES: usize = 256;
const N: usize = L1_TILE_LEN * TILES; // 262,144 rows (2.0 MiB raw f64)
const WARMUP: usize = 3;
const ITERS: usize = 25;

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn median_us(mut v: Vec<f64>) -> f64 {
    v.sort_by(f64::total_cmp);
    v[v.len() / 2]
}

fn write_temp_ccol(dir: &Path, name: &str, col: &[f64]) -> PathBuf {
    let p = dir.join(name);
    let csum = CcolTileIndex::write_f64_file(&p, col).expect("write ccol");
    assert_ne!(csum, 0, "expected non-zero FNV checksum");
    p
}

fn bench_shape(label: &str, path: &Path, col: &[f64], q: &Query) {
    let raw_bytes = std::mem::size_of_val(col);
    let t_zm = Instant::now();
    let zm_plain = build_zone_map(col);
    let zm_plain_us = t_zm.elapsed().as_secs_f64() * 1e6;
    let t_zmb = Instant::now();
    let zm_bloom = build_zone_map_with_bloom(col);
    let zm_bloom_us = t_zmb.elapsed().as_secs_f64() * 1e6;

    let provider = CcolTileProvider::open_file(path).expect("open ccol");
    let cbytes = provider.index().compressed_bytes();
    let ratio = raw_bytes as f64 / cbytes as f64;

    let prog = build_program(col.len(), q, false).0.expect("program");
    let handle = VerifiedHandle::prepare(prog).expect("prepare");
    let want = handle.execute_scalar(black_box(&[col])).expect("oracle");

    let (_, sp) = provider
        .execute_scalar_lazy(&handle, &zm_plain)
        .expect("plain stats");
    let (_, sb) = provider
        .execute_scalar_lazy(&handle, &zm_bloom)
        .expect("bloom stats");
    assert_eq!(sp.verify_ns, 0);
    assert_eq!(sb.verify_ns, 0);

    let mut eager_buf = vec![0.0f64; col.len()];
    let mut run_eager = || {
        let t = Instant::now();
        provider
            .index()
            .decode_range_into(0, black_box(&mut eager_buf))
            .expect("eager decode");
        let got = handle
            .execute_scalar(black_box(&[eager_buf.as_slice()]))
            .expect("eager exec");
        let us = t.elapsed().as_secs_f64() * 1e6;
        assert_eq!(got.to_bits(), want.to_bits());
        us
    };
    let run_plain = || {
        let t = Instant::now();
        let (got, _) = handle
            .execute_scalar_with_tile_providers(
                black_box(&[&[]]),
                black_box(&[Some(&zm_plain)]),
                black_box(&[Some(&provider)]),
            )
            .expect("plain lazy");
        let us = t.elapsed().as_secs_f64() * 1e6;
        assert_eq!(got.to_bits(), want.to_bits());
        us
    };
    let run_bloom = || {
        let t = Instant::now();
        let (got, _) = handle
            .execute_scalar_with_tile_providers(
                black_box(&[&[]]),
                black_box(&[Some(&zm_bloom)]),
                black_box(&[Some(&provider)]),
            )
            .expect("bloom lazy");
        let us = t.elapsed().as_secs_f64() * 1e6;
        assert_eq!(got.to_bits(), want.to_bits());
        us
    };

    for _ in 0..WARMUP {
        let _ = run_eager();
        let _ = run_plain();
        let _ = run_bloom();
    }

    let mut t_eager = Vec::with_capacity(ITERS);
    let mut t_plain = Vec::with_capacity(ITERS);
    let mut t_bloom = Vec::with_capacity(ITERS);
    for i in 0..ITERS {
        match i % 3 {
            0 => {
                t_eager.push(run_eager());
                t_plain.push(run_plain());
                t_bloom.push(run_bloom());
            }
            1 => {
                t_plain.push(run_plain());
                t_bloom.push(run_bloom());
                t_eager.push(run_eager());
            }
            _ => {
                t_bloom.push(run_bloom());
                t_eager.push(run_eager());
                t_plain.push(run_plain());
            }
        }
    }

    let me = median_us(t_eager);
    let mp = median_us(t_plain);
    let mb = median_us(t_bloom);
    println!(
        "| {label} | {cbytes} B ({ratio:.2}×) | {me:.1} µs | {mp:.1} µs ({pd}/{tot}) | {mb:.1} µs ({bd}/{tot}) | {sp_gain:.2}× | PASS |",
        pd = sp.decoded_tiles,
        bd = sb.decoded_tiles,
        tot = sb.total_tiles,
        sp_gain = me / mb.max(0.001),
    );
    eprintln!(
        "  one-time zone-map build: plain={zm_plain_us:.1} µs, bloom={zm_bloom_us:.1} µs ({label})"
    );
}

fn main() {
    let dir =
        TempDir(std::env::temp_dir().join(format!("rulite_ccol_lazy_{}", std::process::id())));
    std::fs::create_dir_all(&dir.0).expect("mkdir temp");

    println!(
        "# In-Memory `.ccol` Tile-Decode + ZoneMap/Bloom Benchmark (N={N}, {TILES} tiles × {L1_TILE_LEN}, warmup={WARMUP}, iters={ITERS}, rotated)"
    );
    println!("| Shape | `.ccol` size (ratio) | Eager full decode | Plain ZM + lazy (tiles) | Bloom ZM + lazy (tiles) | Eager / Bloom | Parity |");
    println!("|---|---:|---:|---:|---:|---:|---|");

    // 1. Range-clustered Gt (only 2/256 tiles > 260,095; note: fast_predicated path skips Bloom)
    let range_col: Vec<f64> = (0..N).map(|i| i as f64).collect();
    let p1 = write_temp_ccol(&dir.0, "range.ccol", &range_col);
    bench_shape(
        "Range-clustered `Gt` (2/256 match, no Bloom consulted)",
        &p1,
        &range_col,
        &Query::FilterReduce {
            filter_col: 2,
            pred: Pred::Gt,
            thr: (L1_TILE_LEN * (TILES - 2) - 1) as f64,
            agg: Agg::Sum,
        },
    );

    // 2. Low-cardinality Eq (every tile spans [0, 10_000], only tile 199 has 4_242.5)
    let lowcard_col: Vec<f64> = (0..N)
        .map(|i| {
            let tile = i / L1_TILE_LEN;
            let off = i % L1_TILE_LEN;
            if off == 0 {
                0.0
            } else if off == 1 {
                10_000.0
            } else if tile == 199 && off == 77 {
                4_242.5
            } else {
                ((tile * 10 + (off % 4)) * 2 + 2) as f64
            }
        })
        .collect();
    let p2 = write_temp_ccol(&dir.0, "lowcard.ccol", &lowcard_col);
    bench_shape(
        "Low-card `Eq` (wide [0,10k], 1/256 hit)",
        &p2,
        &lowcard_col,
        &Query::FilterReduce {
            filter_col: 2,
            pred: Pred::Eq,
            thr: 4_242.5,
            agg: Agg::Sum,
        },
    );

    // 3. High-cardinality Eq (1,024 distinct values/tile -> 256-bit Bloom saturates)
    let hicard_col: Vec<f64> = (0..N)
        .map(|i| {
            let tile = i / L1_TILE_LEN;
            let off = i % L1_TILE_LEN;
            if off == 0 {
                0.0
            } else if off == 1 {
                500_000.0
            } else if tile == 199 && off == 77 {
                333_333.5
            } else {
                (tile * L1_TILE_LEN + off) as f64
            }
        })
        .collect();
    let p3 = write_temp_ccol(&dir.0, "hicard.ccol", &hicard_col);
    bench_shape(
        "High-card `Eq` (1024 uniq/tile, Bloom saturates)",
        &p3,
        &hicard_col,
        &Query::FilterReduce {
            filter_col: 2,
            pred: Pred::Eq,
            thr: 333_333.5,
            agg: Agg::Sum,
        },
    );
}
