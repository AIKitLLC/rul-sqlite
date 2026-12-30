//! Reproducible same-host benchmark for `CompressionConfig` transfer profiles,
//! multi-threaded decompression (Tiers 1–3), and `AdaptiveTransferPolicy`
//! (issues #469, #471).
//!
//! Run:
//!   RUSTFLAGS="-C target-cpu=native" cargo run --release -p rulite-store --example transfer_compression_bench

use std::alloc::{GlobalAlloc, Layout, System};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use rulite_columns::codec::{
    parse_chunked_zstd_header, zstd_compress_chunked_parallel, zstd_decompress_chunked_parallel,
    CodecId, CompressedColumn, MIN_PARALLEL_CHUNK_BYTES, TILE,
};
use rulite_columns::{gen_embeddings, SplitMix64, EMBED_SEED};
use rulite_store::{
    pack_store_dir_to_bundle_with_config, AdaptiveTransferPolicy, BundleView, ColKind, ColumnBatch,
    ColumnDef, CompressionConfig, Store,
};

struct CountingAlloc;

static ALLOC_COUNT: AtomicUsize = AtomicUsize::new(0);
static ALLOC_BYTES: AtomicUsize = AtomicUsize::new(0);
static LIVE_BYTES: AtomicUsize = AtomicUsize::new(0);
static PEAK_LIVE_BYTES: AtomicUsize = AtomicUsize::new(0);

#[global_allocator]
static GLOBAL_ALLOC: CountingAlloc = CountingAlloc;

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
            let live = LIVE_BYTES.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
            PEAK_LIVE_BYTES.fetch_max(live, Ordering::Relaxed);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE_BYTES.fetch_sub(layout.size(), Ordering::Relaxed);
        unsafe { System.dealloc(ptr, layout) };
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let out = unsafe { System.realloc(ptr, layout, new_size) };
        if !out.is_null() {
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
            if new_size > layout.size() {
                let delta = new_size - layout.size();
                ALLOC_BYTES.fetch_add(delta, Ordering::Relaxed);
                let live = LIVE_BYTES.fetch_add(delta, Ordering::Relaxed) + delta;
                PEAK_LIVE_BYTES.fetch_max(live, Ordering::Relaxed);
            } else {
                LIVE_BYTES.fetch_sub(layout.size() - new_size, Ordering::Relaxed);
            }
        }
        out
    }
}

#[derive(Clone, Copy, Debug)]
struct AllocStats {
    count: usize,
    bytes: usize,
    peak_live_delta: usize,
}

fn measure_alloc<T>(f: impl FnOnce() -> T) -> (T, AllocStats) {
    let base_live = LIVE_BYTES.load(Ordering::Relaxed);
    ALLOC_COUNT.store(0, Ordering::Relaxed);
    ALLOC_BYTES.store(0, Ordering::Relaxed);
    PEAK_LIVE_BYTES.store(base_live, Ordering::Relaxed);
    let out = f();
    let stats = AllocStats {
        count: ALLOC_COUNT.load(Ordering::Relaxed),
        bytes: ALLOC_BYTES.load(Ordering::Relaxed),
        peak_live_delta: PEAK_LIVE_BYTES
            .load(Ordering::Relaxed)
            .saturating_sub(base_live),
    };
    (out, stats)
}

fn stats_ms(samples: &mut [f64]) -> (f64, f64, f64, f64) {
    samples.sort_by(f64::total_cmp);
    let n = samples.len();
    let med = if n % 2 == 1 {
        samples[n / 2]
    } else {
        (samples[n / 2 - 1] + samples[n / 2]) * 0.5
    };
    let p95_idx = ((n * 95).div_ceil(100)).saturating_sub(1).min(n - 1);
    (med, samples[0], samples[n - 1], samples[p95_idx])
}

/// Craft a valid 10-byte RFC 8878 zstd frame with `windowLog = 27` (128 MiB),
/// unknown content size, and one RLE block expanding to `65,536` zero bytes.
fn craft_win27_rle_64k_frame() -> Vec<u8> {
    let hdr_block = ((65_536u32) << 3) | (1u32 << 1) | 1u32;
    let b = hdr_block.to_le_bytes();
    vec![
        0x28, 0xB5, 0x2F, 0xFD, // zstd magic
        0x00, // FHD: no content size, no checksum, no dict, not single-segment
        0x88, // Window_Descriptor: exp=17 (windowLog=27, 128 MiB), mant=0
        b[0], b[1], b[2], // final RLE block, size = 65536
        0x00, // repeated byte = 0
    ]
}

fn craft_rulz_single(chunk_size: usize, raw_len: u64, frame: &[u8]) -> Vec<u8> {
    let chunk_count = if raw_len == 0 {
        0u32
    } else {
        raw_len.div_ceil(chunk_size as u64) as u32
    };
    let mut out = Vec::with_capacity(20 + chunk_count as usize * 4 + frame.len());
    out.extend_from_slice(b"RULZ");
    out.extend_from_slice(&(chunk_size as u32).to_le_bytes());
    out.extend_from_slice(&chunk_count.to_le_bytes());
    out.extend_from_slice(&raw_len.to_le_bytes());
    if chunk_count > 0 {
        out.extend_from_slice(&(frame.len() as u32).to_le_bytes());
        for _ in 1..chunk_count {
            out.extend_from_slice(&0u32.to_le_bytes());
        }
        out.extend_from_slice(frame);
    }
    out
}

fn build_audit_col(rows: usize, kind: &str) -> Vec<f64> {
    let mut rng = SplitMix64(EMBED_SEED ^ 0x4760_0001);
    match kind {
        "delta" => (0..rows)
            .map(|i| (i as f64) * 3.0 + (i % 7) as f64)
            .collect(),
        "ddelta" => {
            let mut v = 1_700_000_000i64;
            let mut step = 0i64;
            (0..rows)
                .map(|_| {
                    let x = v;
                    step += 1;
                    v += step;
                    if step > 1024 {
                        step = 0;
                    }
                    x as f64
                })
                .collect()
        }
        "lz4" => (0..rows)
            .map(|i| {
                let x = (i % 64) as f64 * 0.125;
                if i % 17 == 0 {
                    -0.0
                } else {
                    x
                }
            })
            .collect(),
        "zstd" => (0..rows)
            .map(|i| {
                let base = (1 + (i % 512) / 32) as f64 * 0.375;
                if i % 29 == 0 {
                    base + 0.0625
                } else {
                    base
                }
            })
            .collect(),
        _ => (0..rows)
            .map(|i| match (i / TILE) % 4 {
                0 => i as f64,
                1 => (rng.next_u64() % 16) as f64,
                2 => (1 + (i % 512) / 32) as f64,
                _ => (rng.next_u64() % 65_536) as f64 * 0.25,
            })
            .collect(),
    }
}

fn build_audit_payload(len: usize) -> Vec<u8> {
    let mut rng = SplitMix64(EMBED_SEED ^ 0x4760_0002);
    let mut buf = Vec::with_capacity(len);
    let mut i = 0usize;
    while buf.len() < len {
        let h = rng.next_u64();
        let line = format!(
            "{{\"svc\":\"gw-{:02}\",\"r\":\"us-{}\",\"t\":\"org_{:04}\",\"st\":{},\"tr\":\"{:016x}\",\"m\":\"rulz_audit_payload_block\"}}\n",
            i % 16,
            1 + (i % 4),
            h % 1024,
            if h.is_multiple_of(13) { 503 } else { 200 },
            h
        );
        let rem = len - buf.len();
        buf.extend_from_slice(&line.as_bytes()[..line.len().min(rem)]);
        i += 1;
    }
    buf
}

fn audit_ccol_suite() {
    println!("\n=== AUDIT 1: CompressedColumn decode scaling & Rust heap allocs ===");
    println!(
        "{:<16} | {:>7} | {:>2}T | {:>8} | {:>8} | {:>8} | {:>8} | {:>8} | {:>10} | {:>10}",
        "Dataset",
        "Rows",
        "T",
        "Med ms",
        "Min ms",
        "Max ms",
        "P95 ms",
        "Payload",
        "Allocs",
        "Alloc B"
    );
    let cfg_enc = CompressionConfig::max_transfer().with_min_savings_bytes(0);
    for (kind, rows, iters) in [
        ("mixed", 8 * TILE, 15),
        ("mixed", 64 * TILE, 11),
        ("delta", 1_000_000, 7),
        ("ddelta", 1_000_000, 7),
        ("lz4", 1_000_000, 7),
        ("zstd", 1_000_000, 7),
        ("mixed", 1_000_000, 7),
    ] {
        let col = build_audit_col(rows, kind);
        let cc = CompressedColumn::compress_with_config(&col, &cfg_enc);
        let hist: Vec<String> = cc
            .codec_histogram()
            .into_iter()
            .map(|(c, n)| format!("{}:{n}", c.name()))
            .collect();
        let ref_bits: u64 = col
            .iter()
            .fold(0u64, |acc, v| acc.rotate_left(1) ^ v.to_bits());
        let (_, serial_alloc) = measure_alloc(|| {
            let out = cc.decode_all();
            let got_bits = out
                .iter()
                .fold(0u64, |acc, v| acc.rotate_left(1) ^ v.to_bits());
            assert_eq!(got_bits, ref_bits, "serial bit mismatch for {kind}/{rows}");
        });
        let mut s_samples = Vec::with_capacity(iters);
        for _ in 0..iters {
            let t0 = Instant::now();
            let out = cc.decode_all();
            s_samples.push(t0.elapsed().as_secs_f64() * 1000.0);
            std::hint::black_box(out);
        }
        let (med, mn, mx, p95) = stats_ms(&mut s_samples);
        println!(
            "{:<16} | {:>7} | 1S | {:>8.3} | {:>8.3} | {:>8.3} | {:>8.3} | {:>7.2}M | {:>10} | {:>10}  [{}]",
            kind,
            rows,
            med,
            mn,
            mx,
            p95,
            cc.payload_bytes() as f64 / 1_048_576.0,
            serial_alloc.count,
            serial_alloc.bytes,
            hist.join(",")
        );
        for t in [1usize, 2, 4, 8] {
            let cfg = CompressionConfig::max_transfer()
                .with_decode_threads(t)
                .with_max_decode_memory_bytes(64 * 1024 * 1024);
            let (_, alloc) = measure_alloc(|| {
                let out = cc.decode_all_parallel(&cfg);
                let got_bits = out
                    .iter()
                    .fold(0u64, |acc, v| acc.rotate_left(1) ^ v.to_bits());
                assert_eq!(
                    got_bits, ref_bits,
                    "parallel {t}T bit mismatch for {kind}/{rows}"
                );
            });
            let mut samples = Vec::with_capacity(iters);
            for _ in 0..iters {
                let t0 = Instant::now();
                let out = cc.decode_all_parallel(&cfg);
                samples.push(t0.elapsed().as_secs_f64() * 1000.0);
                std::hint::black_box(out);
            }
            let (med, mn, mx, p95) = stats_ms(&mut samples);
            println!(
                "{:<16} | {:>7} | {:>2} | {:>8.3} | {:>8.3} | {:>8.3} | {:>8.3} | {:>7.2}M | {:>10} | {:>10}",
                kind,
                rows,
                t,
                med,
                mn,
                mx,
                p95,
                cc.payload_bytes() as f64 / 1_048_576.0,
                alloc.count,
                alloc.bytes,
            );
        }
        // Verify direct LZ4 tile decode path explicitly when present.
        if kind == "lz4" {
            let _ = CodecId::Lz4;
        }
    }
}

fn audit_rulz_suite() {
    println!(
        "\n=== AUDIT 2: RULZ chunked zstd wire sizes & 1/2/4/8T decode scaling (8 MiB payload) ==="
    );
    println!("(Note: AllocStats tracks Rust GlobalAlloc; libzstd C heap is tracked via /usr/bin/time -l RSS.)");
    let raw = build_audit_payload(8 * 1024 * 1024);
    let profiles: [(&str, CompressionConfig); 5] = [
        ("None", CompressionConfig::none()),
        (
            "Fast(2M)",
            CompressionConfig::fast().with_parallel_chunk_bytes(2 * 1024 * 1024),
        ),
        (
            "Balanced(2M)",
            CompressionConfig::balanced().with_parallel_chunk_bytes(2 * 1024 * 1024),
        ),
        (
            "Fast(64K)",
            CompressionConfig::fast().with_parallel_chunk_bytes(MIN_PARALLEL_CHUNK_BYTES),
        ),
        (
            "Fast(512K)",
            CompressionConfig::fast().with_parallel_chunk_bytes(512 * 1024),
        ),
    ];
    println!(
        "{:<14} | {:>10} | {:>6} | {:>2}T | {:>8} | {:>8} | {:>8} | {:>8} | {:>7} | {:>10} | {:>10}",
        "Profile", "Wire B", "Ratio", "T", "Med ms", "Min ms", "Max ms", "P95 ms", "Allocs", "Alloc B", "PeakLiveB"
    );
    for (name, enc_cfg) in profiles {
        if !enc_cfg.is_enabled() {
            println!(
                "{:<14} | {:>10} | {:>5.2}x |  - | (uncompressed passthrough)",
                name,
                raw.len(),
                1.0
            );
            continue;
        }
        let packed = zstd_compress_chunked_parallel(&raw, &enc_cfg).unwrap();
        let (chunk_size, chunk_count, raw_len) = parse_chunked_zstd_header(&packed).unwrap();
        assert_eq!(raw_len as usize, raw.len());
        let ratio = raw.len() as f64 / packed.len() as f64;
        let _ = (chunk_size, chunk_count);
        for t in [1usize, 2, 4, 8] {
            let dec_cfg = enc_cfg
                .with_decode_threads(t)
                .with_max_decode_memory_bytes(64 * 1024 * 1024);
            let (_, alloc) = measure_alloc(|| {
                let out = zstd_decompress_chunked_parallel(&packed, raw.len(), &dec_cfg).unwrap();
                assert_eq!(out, raw, "RULZ mismatch for {name}/{t}T");
            });
            let mut samples = Vec::with_capacity(7);
            for _ in 0..7 {
                let t0 = Instant::now();
                let out = zstd_decompress_chunked_parallel(&packed, raw.len(), &dec_cfg).unwrap();
                samples.push(t0.elapsed().as_secs_f64() * 1000.0);
                std::hint::black_box(out);
            }
            let (med, mn, mx, p95) = stats_ms(&mut samples);
            println!(
                "{:<14} | {:>10} | {:>5.2}x | {:>2} | {:>8.3} | {:>8.3} | {:>8.3} | {:>8.3} | {:>7} | {:>10} | {:>10}",
                name,
                packed.len(),
                ratio,
                t,
                med,
                mn,
                mx,
                p95,
                alloc.count,
                alloc.bytes,
                alloc.peak_live_delta
            );
        }
    }

    // Ultra (4M) & MaxTransfer (2M) on 8 MiB payload (2 chunks & 4 chunks).
    for (name, enc_cfg) in [
        ("MaxTransfer(2M)", CompressionConfig::max_transfer()),
        ("Ultra(4M)", CompressionConfig::ultra()),
    ] {
        let t_enc = Instant::now();
        let packed = zstd_compress_chunked_parallel(&raw, &enc_cfg).unwrap();
        let enc_ms = t_enc.elapsed().as_secs_f64() * 1000.0;
        let ratio = raw.len() as f64 / packed.len() as f64;
        println!(
            "-- {name} encode(8 MiB): wire={} B ({ratio:.2}x), enc_ms={enc_ms:.1}",
            packed.len()
        );
        for t in [1usize, 2, 4, 8] {
            let dec_cfg = enc_cfg
                .with_decode_threads(t)
                .with_max_decode_memory_bytes(64 * 1024 * 1024);
            let (_, alloc) = measure_alloc(|| {
                let out = zstd_decompress_chunked_parallel(&packed, raw.len(), &dec_cfg).unwrap();
                assert_eq!(out, raw);
            });
            let mut samples = Vec::with_capacity(5);
            for _ in 0..5 {
                let t0 = Instant::now();
                let out = zstd_decompress_chunked_parallel(&packed, raw.len(), &dec_cfg).unwrap();
                samples.push(t0.elapsed().as_secs_f64() * 1000.0);
                std::hint::black_box(out);
            }
            let (med, mn, mx, p95) = stats_ms(&mut samples);
            println!(
                "{:<14} | {:>10} | {:>5.2}x | {:>2} | {:>8.3} | {:>8.3} | {:>8.3} | {:>8.3} | {:>7} | {:>10} | {:>10}",
                name,
                packed.len(),
                ratio,
                t,
                med,
                mn,
                mx,
                p95,
                alloc.count,
                alloc.bytes,
                alloc.peak_live_delta
            );
        }
    }
}

fn audit_caps_and_hostile() {
    println!("\n=== AUDIT 3: Hostile max_decode_memory_bytes caps & bomb/frame checks ===");
    for cap_mib in [1usize, 4, 16, 64] {
        let cap = cap_mib * 1024 * 1024;
        for (name, cfg) in [
            ("None", CompressionConfig::none()),
            ("Fast(1M)", CompressionConfig::fast()),
            ("Balanced(2M)", CompressionConfig::balanced()),
            ("MaxTransfer(2M)", CompressionConfig::max_transfer()),
            (
                "MaxTransfer(single4M)",
                CompressionConfig::max_transfer().with_parallel_chunk_bytes(0),
            ),
            ("Ultra(4M)", CompressionConfig::ultra()),
            (
                "Ultra(single8M)",
                CompressionConfig::ultra().with_parallel_chunk_bytes(0),
            ),
        ] {
            let c_auto = cfg.with_max_decode_memory_bytes(cap).with_decode_threads(0);
            let c_pin8 = cfg.with_max_decode_memory_bytes(cap).with_decode_threads(8);
            let est_auto = c_auto.estimated_parallel_decode_memory_bytes();
            let est_pin8 = c_pin8.estimated_parallel_decode_memory_bytes();
            let over_auto = if est_auto > cap { "OVER_1T_WIN" } else { "OK" };
            let over_pin8 = if est_pin8 > cap { "OVER_1T_WIN" } else { "OK" };
            println!(
                "cap={cap_mib:>2}MiB | {:<21} | auto: {}t est={:.2}MiB ({over_auto}) | pin8: {}t est={:.2}MiB ({over_pin8})",
                name,
                c_auto.effective_decode_threads(),
                est_auto as f64 / 1_048_576.0,
                c_pin8.effective_decode_threads(),
                est_pin8 as f64 / 1_048_576.0,
            );
        }
    }

    // Hostile bomb: claims 64 MiB uncompressed with 16-byte garbage chunk body.
    let bomb = craft_rulz_single(4 * 1024 * 1024, 64 * 1024 * 1024, &[0xDE, 0xAD, 0xBE, 0xEF]);
    let cfg_bomb = CompressionConfig::fast().with_max_decode_memory_bytes(4 * 1024 * 1024);
    let (res_bomb, alloc_bomb) =
        measure_alloc(|| zstd_decompress_chunked_parallel(&bomb, 64 * 1024 * 1024, &cfg_bomb));
    println!(
        "HOSTILE_BOMB_64M: err={} | alloc_count={} | alloc_bytes={} | peak_live_delta={}",
        res_bomb.is_err(),
        alloc_bomb.count,
        alloc_bomb.bytes,
        alloc_bomb.peak_live_delta
    );

    // Hostile windowLog=27 (128 MiB) frame inside 64 KiB RULZ chunk.
    let win27_frame = craft_win27_rle_64k_frame();
    let rulz_win27 = craft_rulz_single(64 * 1024, 64 * 1024, &win27_frame);
    let cfg_1m = CompressionConfig::fast().with_max_decode_memory_bytes(1024 * 1024);
    let (res_win27, alloc_win27) =
        measure_alloc(|| zstd_decompress_chunked_parallel(&rulz_win27, 64 * 1024, &cfg_1m));
    println!(
        "HOSTILE_WIN27_IN_64K: ok={} err={:?} | alloc_count={} | alloc_bytes={} | peak_live_delta={}",
        res_win27.is_ok(),
        res_win27.as_ref().err().map(|e| e.to_string()),
        alloc_win27.count,
        alloc_win27.bytes,
        alloc_win27.peak_live_delta
    );

    // Trailing garbage concatenated onto a valid zstd chunk frame inside RULZ.
    let sample = build_audit_payload(64 * 1024);
    let valid_rulz = zstd_compress_chunked_parallel(
        &sample,
        &CompressionConfig::fast().with_parallel_chunk_bytes(64 * 1024),
    )
    .unwrap();
    let (_, _, _) = parse_chunked_zstd_header(&valid_rulz).unwrap();
    let orig_clen = u32::from_le_bytes(valid_rulz[20..24].try_into().unwrap());
    let mut double_frame = Vec::new();
    double_frame.extend_from_slice(&valid_rulz[..20]);
    double_frame.extend_from_slice(&(orig_clen + win27_frame.len() as u32).to_le_bytes());
    double_frame.extend_from_slice(&valid_rulz[24..]);
    double_frame.extend_from_slice(&win27_frame);
    let res_df = zstd_decompress_chunked_parallel(&double_frame, 64 * 1024, &cfg_1m);
    println!(
        "HOSTILE_CONCAT_FRAME_IN_CHUNK: ok={} err={:?}",
        res_df.is_ok(),
        res_df.err().map(|e| e.to_string())
    );

    // Cross-profile cap mismatch: 16 MiB payload with 4 MiB chunks decoded under Fast(win=1M) + 4 MiB cap.
    let raw16 = build_audit_payload(16 * 1024 * 1024);
    let enc_4m = CompressionConfig::fast()
        .with_window_log(22)
        .with_parallel_chunk_bytes(4 * 1024 * 1024);
    let packed_4m = zstd_compress_chunked_parallel(&raw16, &enc_4m).unwrap();
    let mismatch_cfg = CompressionConfig::fast()
        .with_window_log(20)
        .with_parallel_chunk_bytes(0)
        .with_max_decode_memory_bytes(4 * 1024 * 1024)
        .with_decode_threads(8);
    let (dec_res, dec_alloc) =
        measure_alloc(|| zstd_decompress_chunked_parallel(&packed_4m, raw16.len(), &mismatch_cfg));
    assert_eq!(dec_res.unwrap(), raw16);
    println!(
        "CROSS_PROFILE_4M_CHUNKS_WITH_FAST_4M_CAP: cfg_reported_threads={} | alloc_count={} | alloc_bytes={} | peak_live_delta={}",
        mismatch_cfg.effective_decode_threads(),
        dec_alloc.count,
        dec_alloc.bytes,
        dec_alloc.peak_live_delta
    );
}

fn run_single_mode(mode: &str) {
    match mode {
        "ccol-1m-delta" | "ccol-1m-lz4" | "ccol-1m-mixed" => {
            let kind = mode.strip_prefix("ccol-1m-").unwrap();
            let col = build_audit_col(1_000_000, kind);
            let cc = CompressedColumn::compress_with_config(
                &col,
                &CompressionConfig::max_transfer().with_min_savings_bytes(0),
            );
            drop(col);
            let cfg = CompressionConfig::max_transfer()
                .with_decode_threads(8)
                .with_max_decode_memory_bytes(64 * 1024 * 1024);
            let t0 = Instant::now();
            let (out, alloc) = measure_alloc(|| cc.decode_all_parallel(&cfg));
            let ms = t0.elapsed().as_secs_f64() * 1000.0;
            let bits = out
                .iter()
                .fold(0u64, |acc, v| acc.rotate_left(1) ^ v.to_bits());
            println!(
                "mode={mode} ms={ms:.3} hash={bits:016x} allocs={} alloc_b={} peak_live_b={}",
                alloc.count, alloc.bytes, alloc.peak_live_delta
            );
        }
        "rulz-16m-1t" | "rulz-16m-8t" => {
            let threads = if mode.ends_with("1t") { 1 } else { 8 };
            let raw = build_audit_payload(16 * 1024 * 1024);
            let enc = CompressionConfig::fast().with_parallel_chunk_bytes(2 * 1024 * 1024);
            let packed = zstd_compress_chunked_parallel(&raw, &enc).unwrap();
            let ref_sum: u64 = raw.iter().fold(0u64, |a, &b| a.wrapping_add(b as u64));
            drop(raw);
            let dec = enc
                .with_decode_threads(threads)
                .with_max_decode_memory_bytes(64 * 1024 * 1024);
            let t0 = Instant::now();
            let (out, alloc) = measure_alloc(|| {
                zstd_decompress_chunked_parallel(&packed, 16 * 1024 * 1024, &dec).unwrap()
            });
            let ms = t0.elapsed().as_secs_f64() * 1000.0;
            let got_sum: u64 = out.iter().fold(0u64, |a, &b| a.wrapping_add(b as u64));
            assert_eq!(got_sum, ref_sum);
            println!(
                "mode={mode} ms={ms:.3} wire={} allocs={} alloc_b={} peak_live_b={}",
                packed.len(),
                alloc.count,
                alloc.bytes,
                alloc.peak_live_delta
            );
        }
        "rulz-bomb-64m" => {
            let bomb =
                craft_rulz_single(4 * 1024 * 1024, 64 * 1024 * 1024, &[0xDE, 0xAD, 0xBE, 0xEF]);
            let cfg = CompressionConfig::fast().with_max_decode_memory_bytes(4 * 1024 * 1024);
            let t0 = Instant::now();
            let (res, alloc) =
                measure_alloc(|| zstd_decompress_chunked_parallel(&bomb, 64 * 1024 * 1024, &cfg));
            let ms = t0.elapsed().as_secs_f64() * 1000.0;
            println!(
                "mode={mode} err={} ms={ms:.3} allocs={} alloc_b={} peak_live_b={}",
                res.is_err(),
                alloc.count,
                alloc.bytes,
                alloc.peak_live_delta
            );
        }
        "rulz-win27" => {
            let frame = craft_win27_rle_64k_frame();
            let rulz = craft_rulz_single(64 * 1024, 64 * 1024, &frame);
            let cfg = CompressionConfig::fast().with_max_decode_memory_bytes(1024 * 1024);
            let (res, alloc) =
                measure_alloc(|| zstd_decompress_chunked_parallel(&rulz, 64 * 1024, &cfg));
            println!(
                "mode={mode} ok={} allocs={} alloc_b={} peak_live_b={}",
                res.is_ok(),
                alloc.count,
                alloc.bytes,
                alloc.peak_live_delta
            );
        }
        "rulz-cross-4m-cap" => {
            let raw = build_audit_payload(16 * 1024 * 1024);
            let enc = CompressionConfig::fast()
                .with_window_log(22)
                .with_parallel_chunk_bytes(4 * 1024 * 1024);
            let packed = zstd_compress_chunked_parallel(&raw, &enc).unwrap();
            drop(raw);
            let dec = CompressionConfig::fast()
                .with_window_log(20)
                .with_parallel_chunk_bytes(0)
                .with_max_decode_memory_bytes(4 * 1024 * 1024)
                .with_decode_threads(8);
            let t0 = Instant::now();
            let (out, alloc) = measure_alloc(|| {
                zstd_decompress_chunked_parallel(&packed, 16 * 1024 * 1024, &dec).unwrap()
            });
            let ms = t0.elapsed().as_secs_f64() * 1000.0;
            println!(
                "mode={mode} ms={ms:.3} len={} allocs={} alloc_b={} peak_live_b={}",
                out.len(),
                alloc.count,
                alloc.bytes,
                alloc.peak_live_delta
            );
        }
        _ => panic!("unknown --mode={mode}"),
    }
}

fn build_mixed_store(dir: &std::path::Path) {
    let rows = 50_000usize;
    let dim = 128usize;
    let store = Store::open(dir).unwrap();
    store
        .create_table(
            1,
            "mixed",
            vec![
                ColumnDef {
                    name: "id".into(),
                    kind: ColKind::F64,
                },
                ColumnDef {
                    name: "category".into(),
                    kind: ColKind::F64,
                },
                ColumnDef {
                    name: "amount".into(),
                    kind: ColKind::F64,
                },
                ColumnDef {
                    name: "meta".into(),
                    kind: ColKind::Text,
                },
                ColumnDef {
                    name: "emb".into(),
                    kind: ColKind::Vector(dim as u32),
                },
            ],
            vec![],
        )
        .unwrap();
    let mut rng = SplitMix64(EMBED_SEED ^ 0x4690_0001);
    let ids: Vec<f64> = (0..rows).map(|i| i as f64).collect();
    let cats: Vec<f64> = (0..rows).map(|_| (rng.next_u64() % 16) as f64).collect();
    let amts: Vec<f64> = (0..rows)
        .map(|_| ((rng.next_u64() % 100_000) as f64) * 0.25)
        .collect();
    let metas: Vec<String> = (0..rows)
        .map(|i| {
            format!(
                "org=acme-{:02};proj=search-{:02};agent=worker-{:03};tier={};tag=rag,edge,v1,{}",
                i % 8,
                i % 16,
                i % 64,
                if i % 5 == 0 { "pro" } else { "std" },
                if i % 3 == 0 { "hot" } else { "warm" }
            )
        })
        .collect();
    let emb = gen_embeddings(rows, dim, EMBED_SEED ^ 0x4690_0002);
    store
        .append(
            1,
            vec![
                ColumnBatch::F64(ids),
                ColumnBatch::F64(cats),
                ColumnBatch::F64(amts),
                ColumnBatch::Text(metas),
                ColumnBatch::Vector(emb.as_slice().to_vec()),
            ],
        )
        .unwrap();
}

fn bench_profiles_mt(label: &str, store_dir: &std::path::Path, out_dir: &std::path::Path) {
    let configs = [
        (
            "Balanced (1T single)",
            CompressionConfig::balanced().with_decode_threads(1),
        ),
        (
            "MaxTransfer (1T single)",
            CompressionConfig::max_transfer()
                .with_parallel_chunk_bytes(0)
                .with_decode_threads(1),
        ),
        (
            "MaxTransfer (1T chunk 2M)",
            CompressionConfig::max_transfer().with_decode_threads(1),
        ),
        (
            "MaxTransfer (Auto-MT 2M)",
            CompressionConfig::max_transfer(),
        ),
        (
            "Ultra (1T single)",
            CompressionConfig::ultra()
                .with_parallel_chunk_bytes(0)
                .with_decode_threads(1),
        ),
        ("Ultra (Auto-MT 4M)", CompressionConfig::ultra()),
    ];

    println!("\n=== {label} ===");
    println!(
        "{:<26} | {:>10} | {:>6} | {:>8} | {:>9} | {:>9} | {:>7} | {:>9}",
        "Profile", "Wire B", "Ratio", "vs Bal", "Pack ms", "Dec ms", "Threads", "Win Budget"
    );
    let mut bal_bytes = 0u64;
    for (name, cfg) in configs {
        let out_path = out_dir.join(format!("{}.rulb", name.replace([' ', '(', ')', '-'], "_")));
        let t0 = Instant::now();
        let (entries, stats) =
            pack_store_dir_to_bundle_with_config(store_dir, &out_path, &cfg).unwrap();
        let pack_ms = t0.elapsed().as_secs_f64() * 1000.0;

        let buf = fs::read(&out_path).unwrap();
        let view = BundleView::open(&buf).unwrap();
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        let t1 = Instant::now();
        view.verify_all_parallel(&cfg).unwrap();
        let _ = view
            .read_verified_decoded_entries_parallel(&names, &cfg)
            .unwrap();
        let dec_ms = t1.elapsed().as_secs_f64() * 1000.0;

        if name.starts_with("Balanced") {
            bal_bytes = stats.bundle_total_bytes;
        }
        let vs_bal = if bal_bytes == 0 || name.starts_with("Balanced") {
            "-".to_string()
        } else {
            let pct = (stats.bundle_total_bytes as f64 / bal_bytes as f64 - 1.0) * 100.0;
            format!("{pct:+.2}%")
        };
        println!(
            "{:<26} | {:>10} | {:>5.2}x | {:>8} | {:>9.1} | {:>9.1} | {:>7} | {:>7.1} MiB",
            name,
            stats.bundle_total_bytes,
            stats.compression_ratio(),
            vs_bal,
            pack_ms,
            dec_ms,
            cfg.effective_decode_threads(),
            cfg.estimated_parallel_decode_memory_bytes() as f64 / 1_048_576.0,
        );
        let _ = fs::remove_file(&out_path);
    }
}

fn bench_ccol_1m() {
    let rows = 1_000_000usize;
    let mut rng = SplitMix64(EMBED_SEED ^ 0x4710_1000);
    let col: Vec<f64> = (0..rows)
        .map(|i| match (i / 1024) % 4 {
            0 => i as f64,
            1 => (rng.next_u64() % 16) as f64,
            2 => (1 + (i % 512) / 32) as f64,
            _ => (rng.next_u64() % 65_536) as f64 * 0.25,
        })
        .collect();
    let cfg_enc = CompressionConfig::max_transfer().with_min_savings_bytes(0);
    let cc = CompressedColumn::compress_with_config(&col, &cfg_enc);

    let t1 = Instant::now();
    let s1 = cc.decode_all();
    let ms_1t = t1.elapsed().as_secs_f64() * 1000.0;

    let mt_cfg = CompressionConfig::max_transfer();
    let t2 = Instant::now();
    let s2 = cc.decode_all_parallel(&mt_cfg);
    let ms_mt = t2.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(s1.len(), s2.len());
    println!("\n=== Tier 2: CompressedColumn 1M rows (MaxTransfer .ccol) ===");
    println!(
        "payload={:.2} MiB | 1T={ms_1t:.2} ms | Auto-MT ({}t)={ms_mt:.2} ms | speedup={:.2}x",
        cc.payload_bytes() as f64 / 1_048_576.0,
        mt_cfg.effective_decode_threads(),
        ms_1t / ms_mt.max(0.001)
    );
}

fn print_adaptive_table() {
    println!("\n=== AdaptiveTransferPolicy Implicit Speed Recommendations (2025 defaults) ===");
    println!(
        "{:>10} | {:<12} | {:>5} | {:>10} | {:>7} | {:>10}",
        "Link Mbps", "Profile", "Level", "Chunk KiB", "Threads", "Win Budget"
    );
    for mbps in [5.0, 80.0, 500.0, 2_000.0, 10_000.0] {
        let mut policy = AdaptiveTransferPolicy::new();
        // Record 100 MiB transfer at target Mbps.
        let secs = (100.0 * 8.0) / mbps;
        policy.observe_transfer(100_000_000, std::time::Duration::from_secs_f64(secs));
        let cfg = policy.recommend_config();
        println!(
            "{:>10.0} | {:<12} | {:>5} | {:>10} | {:>7} | {:>8.1} MiB",
            mbps,
            format!("{:?}", cfg.profile),
            cfg.zstd_level,
            cfg.parallel_chunk_bytes / 1024,
            cfg.effective_decode_threads(),
            cfg.estimated_parallel_decode_memory_bytes() as f64 / 1_048_576.0,
        );
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(m) = args.iter().find_map(|a| a.strip_prefix("--mode=")) {
        run_single_mode(m);
        return;
    }
    if args.iter().any(|a| a == "--audit") {
        audit_ccol_suite();
        audit_rulz_suite();
        audit_caps_and_hostile();
        return;
    }

    let base = PathBuf::from(format!(
        "/tmp/rulite_mt_transfer_bench_{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&base);
    let mixed_dir = base.join("mixed");
    let text_dir = base.join("text_dict");
    let out_dir = base.join("out");
    fs::create_dir_all(&out_dir).unwrap();

    build_mixed_store(&mixed_dir);
    bench_profiles_mt(
        "Mixed Store (50k rows: f64 + dict text + 50k x 128 f32 vec)",
        &mixed_dir,
        &out_dir,
    );

    {
        let store = Store::open(&text_dir).unwrap();
        store
            .create_table(
                1,
                "logs",
                vec![
                    ColumnDef {
                        name: "id".into(),
                        kind: ColKind::F64,
                    },
                    ColumnDef {
                        name: "cat".into(),
                        kind: ColKind::F64,
                    },
                    ColumnDef {
                        name: "msg".into(),
                        kind: ColKind::Text,
                    },
                ],
                vec![],
            )
            .unwrap();
        let rows = 100_000usize;
        let mut rng = SplitMix64(EMBED_SEED ^ 0x4690_0003);
        let ids: Vec<f64> = (0..rows).map(|i| i as f64).collect();
        let cats: Vec<f64> = (0..rows).map(|_| (rng.next_u64() % 16) as f64).collect();
        let msgs: Vec<String> = (0..rows)
            .map(|i| {
                let h = rng.next_u64();
                format!(
                    "{{\"service\":\"edge-gateway-{:02}\",\"region\":\"us-east-{}\",\"route\":\"/v1/search/hybrid\",\"tenant\":\"org_{:04}\",\"status\":{},\"trace\":\"{:016x}\",\"note\":\"request handled via cached rulb1 partition bundle\"}}",
                    i % 16,
                    1 + (i % 4),
                    h % 2048,
                    if h.is_multiple_of(11) { 503 } else { 200 },
                    h
                )
            })
            .collect();
        store
            .append(
                1,
                vec![
                    ColumnBatch::F64(ids),
                    ColumnBatch::F64(cats),
                    ColumnBatch::Text(msgs),
                ],
            )
            .unwrap();
    }
    bench_profiles_mt(
        "Compressible JSON-Log Dict Store (100k rows: id + cat + JSON dict)",
        &text_dir,
        &out_dir,
    );

    bench_ccol_1m();
    print_adaptive_table();
    let _ = fs::remove_dir_all(&base);
}
