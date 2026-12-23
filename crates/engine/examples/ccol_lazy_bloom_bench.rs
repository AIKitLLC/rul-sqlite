//! End-to-end release benchmark over real on-disk `RULC1` `.ccol` files comparing:
//!   1. Eager full-column `.ccol` decode + `VerifiedHandle::execute_scalar`
//!   2. Plain `ArenaZoneMap` + lazy `CcolTileProvider::execute_scalar_lazy`
//!   3. Bloom `ArenaZoneMap` (`build_zone_map_with_bloom`) + lazy `CcolTileProvider`
//!
//! Run:
//!   cargo run --locked --release -p rulite-engine --example ccol_lazy_bloom_bench

use std::hint::black_box;
use std::path::PathBuf;
use std::time::Instant;

use rulite_engine::{
    build_program, build_zone_map, build_zone_map_with_bloom, CcolTileIndex, CcolTileProvider,
    VerifiedHandle,
};
use rulite_frames::{Agg, Pred, Query};
use rulite_rul::L1_TILE_LEN;

const TILES: usize = 256;
const N: usize = L1_TILE_LEN * TILES; // 262,144 rows (2.0 MiB raw f64)
const ITERS: usize = 15;

fn median_us(mut v: Vec<f64>) -> f64 {
    v.sort_by(f64::total_cmp);
    v[v.len() / 2]
}

fn write_temp_ccol(dir: &std::path::Path, name: &str, col: &[f64]) -> PathBuf {
    let p = dir.join(name);
    let _ = CcolTileIndex::write_f64_file(&p, col).expect("write ccol");
    p
}

fn bench_shape(label: &str, path: &std::path::Path, col: &[f64], q: &Query) {
    let raw_bytes = std::mem::size_of_val(col);
    let zm_plain = build_zone_map(col);
    let zm_bloom = build_zone_map_with_bloom(col);
    let provider = CcolTileProvider::open_file(path).expect("open ccol");
    let cbytes = provider.index().compressed_bytes();
    let ratio = raw_bytes as f64 / cbytes as f64;

    let prog = build_program(col.len(), q, false).0.expect("program");
    let handle = VerifiedHandle::prepare(prog).expect("prepare");
    let want = handle.execute_scalar(black_box(&[col])).expect("oracle");

    let mut t_eager = Vec::with_capacity(ITERS);
    let mut t_plain = Vec::with_capacity(ITERS);
    let mut t_bloom = Vec::with_capacity(ITERS);
    let mut plain_stats = None;
    let mut bloom_stats = None;

    let mut eager_buf = vec![0.0f64; col.len()];
    for _ in 0..ITERS {
        let t0 = Instant::now();
        provider
            .index()
            .decode_range_into(0, black_box(&mut eager_buf))
            .expect("eager decode");
        let got_e = handle
            .execute_scalar(black_box(&[eager_buf.as_slice()]))
            .expect("eager exec");
        t_eager.push(t0.elapsed().as_secs_f64() * 1e6);
        assert_eq!(got_e.to_bits(), want.to_bits());

        let t1 = Instant::now();
        let (got_p, sp) = provider
            .execute_scalar_lazy(black_box(&handle), black_box(&zm_plain))
            .expect("plain lazy");
        t_plain.push(t1.elapsed().as_secs_f64() * 1e6);
        assert_eq!(got_p.to_bits(), want.to_bits());
        assert_eq!(sp.verify_ns, 0);
        plain_stats = Some(sp);

        let t2 = Instant::now();
        let (got_b, sb) = provider
            .execute_scalar_lazy(black_box(&handle), black_box(&zm_bloom))
            .expect("bloom lazy");
        t_bloom.push(t2.elapsed().as_secs_f64() * 1e6);
        assert_eq!(got_b.to_bits(), want.to_bits());
        assert_eq!(sb.verify_ns, 0);
        bloom_stats = Some(sb);
    }

    let sp = plain_stats.unwrap();
    let sb = bloom_stats.unwrap();
    let me = median_us(t_eager);
    let mp = median_us(t_plain);
    let mb = median_us(t_bloom);
    println!(
        "| {label} | {cbytes} B ({ratio:.2}×) | {me:.1} µs | {mp:.1} µs ({pd}/{tot} tiles) | {mb:.1} µs ({bd}/{tot} tiles) | {sp_gain:.2}× | PASS |",
        pd = sp.decoded_tiles,
        bd = sb.decoded_tiles,
        tot = sb.total_tiles,
        sp_gain = me / mb.max(0.001),
    );
}

fn main() {
    let dir = std::env::temp_dir().join(format!("rulite_ccol_lazy_{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("mkdir temp");

    println!("# Lazy `.ccol` + ZoneMap/Bloom End-to-End Benchmark (N={N}, {TILES} tiles × {L1_TILE_LEN}, iters={ITERS})");
    println!("| Shape | `.ccol` size (ratio) | Eager full decode | Plain ZM + lazy | Bloom ZM + lazy | Eager / Bloom | Parity |");
    println!("|---|---:|---:|---:|---:|---:|---|");

    // 1. Range-clustered Gt (only 2/256 tiles > 253,000)
    let range_col: Vec<f64> = (0..N).map(|i| i as f64).collect();
    let p1 = write_temp_ccol(&dir, "range.ccol", &range_col);
    bench_shape(
        "Range-clustered `Gt` (2/256 tiles match)",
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
    let p2 = write_temp_ccol(&dir, "lowcard.ccol", &lowcard_col);
    bench_shape(
        "Low-card `Eq` (wide [0,10k], 1/256 tile hit)",
        &p2,
        &lowcard_col,
        &Query::FilterReduce {
            filter_col: 2,
            pred: Pred::Eq,
            thr: 4_242.5,
            agg: Agg::Sum,
        },
    );

    // 3. High-cardinality Eq (1,024 distinct values/tile -> honest 256-bit Bloom saturation)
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
    let p3 = write_temp_ccol(&dir, "hicard.ccol", &hicard_col);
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

    let _ = std::fs::remove_dir_all(&dir);
}
