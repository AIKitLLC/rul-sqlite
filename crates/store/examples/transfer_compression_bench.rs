//! Reproducible same-host benchmark for `CompressionConfig` transfer profiles,
//! multi-threaded decompression (Tiers 1–3), and `AdaptiveTransferPolicy`
//! (issues #469, #471).
//!
//! Run:
//!   RUSTFLAGS="-C target-cpu=native" cargo run --release -p rulite-store --example transfer_compression_bench

use std::fs;
use std::path::PathBuf;
use std::time::Instant;

use rulite_columns::codec::CompressedColumn;
use rulite_columns::{gen_embeddings, SplitMix64, EMBED_SEED};
use rulite_store::{
    pack_store_dir_to_bundle_with_config, AdaptiveTransferPolicy, BundleView, ColKind, ColumnBatch,
    ColumnDef, CompressionConfig, Store,
};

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
