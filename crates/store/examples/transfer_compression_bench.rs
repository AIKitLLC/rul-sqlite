//! Reproducible same-host benchmark for `CompressionConfig` transfer profiles
//! (issue #469): measures wire bytes, pack/decode throughput, decoder window RAM,
//! streaming mode parity, and simulated 10 Mbps / 100 Mbps WAN total latency.
//!
//! Run:
//!   RUSTFLAGS="-C target-cpu=native" cargo run --release -p rulite-store --example transfer_compression_bench

use std::fs;
use std::path::PathBuf;
use std::time::Instant;

use rulite_columns::{gen_embeddings, SplitMix64, EMBED_SEED};
use rulite_store::{
    pack_store_dir_to_bundle_with_config, BundleView, ColKind, ColumnBatch, ColumnDef,
    CompressionConfig, Store,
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

fn bench_profiles(label: &str, store_dir: &std::path::Path, out_dir: &std::path::Path) {
    let configs = [
        ("None", CompressionConfig::none()),
        ("Fast (zstd-1, 1 MiB)", CompressionConfig::fast()),
        ("Balanced (zstd-3, 2 MiB)", CompressionConfig::balanced()),
        (
            "MaxTransfer (zstd-19, 4 MiB)",
            CompressionConfig::max_transfer(),
        ),
        (
            "MaxTransfer (stream 256 KiB)",
            CompressionConfig::max_transfer().with_max_entry_buffer_bytes(256 * 1024),
        ),
        ("Ultra (zstd-22, 8 MiB)", CompressionConfig::ultra()),
    ];

    println!("\n=== {label} ===");
    println!(
        "{:<28} | {:>10} | {:>6} | {:>8} | {:>9} | {:>9} | {:>8} | {:>8} | {:>8} | {:>8}",
        "Profile",
        "Wire B",
        "Ratio",
        "vs Bal",
        "Pack ms",
        "Dec ms",
        "Win KiB",
        "Stream",
        "10M tot",
        "100M tot"
    );
    let mut bal_bytes = 0u64;
    for (name, cfg) in configs {
        let out_path = out_dir.join(format!("{}.rulb", name.replace([' ', '(', ')', ','], "_")));
        let t0 = Instant::now();
        let (entries, stats) =
            pack_store_dir_to_bundle_with_config(store_dir, &out_path, &cfg).unwrap();
        let pack_ms = t0.elapsed().as_secs_f64() * 1000.0;

        let buf = fs::read(&out_path).unwrap();
        let view = BundleView::open(&buf).unwrap();
        let t1 = Instant::now();
        for e in &entries {
            let _ = view
                .read_verified_decoded_entry_with_config(&e.name, &cfg)
                .unwrap();
        }
        let dec_ms = t1.elapsed().as_secs_f64() * 1000.0;

        if name.starts_with("Balanced") {
            bal_bytes = stats.bundle_total_bytes;
        }
        let vs_bal = if bal_bytes == 0 || name.starts_with("None") || name.starts_with("Fast") {
            "-".to_string()
        } else {
            let pct = (stats.bundle_total_bytes as f64 / bal_bytes as f64 - 1.0) * 100.0;
            format!("{pct:+.2}%")
        };
        let xfer_10m_ms = (stats.bundle_total_bytes as f64 * 8.0) / 10_000.0;
        let xfer_100m_ms = (stats.bundle_total_bytes as f64 * 8.0) / 100_000.0;
        println!(
            "{:<28} | {:>10} | {:>5.2}x | {:>8} | {:>9.1} | {:>9.1} | {:>8} | {:>8} | {:>7.0}ms | {:>7.0}ms",
            name,
            stats.bundle_total_bytes,
            stats.compression_ratio(),
            vs_bal,
            pack_ms,
            dec_ms,
            stats.decoder_window_bytes / 1024,
            stats.entries_streamed,
            pack_ms + xfer_10m_ms + dec_ms,
            pack_ms + xfer_100m_ms + dec_ms,
        );
        let _ = fs::remove_file(&out_path);
    }
}

fn main() {
    let base = PathBuf::from(format!("/tmp/rulite_transfer_bench_{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let mixed_dir = base.join("mixed");
    let rand_dir = base.join("random");
    let out_dir = base.join("out");
    fs::create_dir_all(&out_dir).unwrap();

    build_mixed_store(&mixed_dir);
    bench_profiles(
        "Mixed Store (50k rows: f64 + dict text + 50k x 128 f32 vec)",
        &mixed_dir,
        &out_dir,
    );

    // Compressible text/dict/category dataset (where zstd-19/22 shine on WAN).
    let text_dir = base.join("text_dict");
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
                    (h % 2048),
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
    bench_profiles(
        "Compressible JSON-Log Dict Store (100k rows: id + cat + unique-trace JSON dict)",
        &text_dir,
        &out_dir,
    );

    // Incompressible high-entropy control directory.
    fs::create_dir_all(&rand_dir).unwrap();
    let mut rng = SplitMix64(0xDEAD_BEEF_4690_9999);
    let mut blob = vec![0u8; 4 * 1024 * 1024];
    for chunk in blob.as_chunks_mut::<8>().0 {
        *chunk = rng.next_u64().to_le_bytes();
    }
    fs::write(rand_dir.join("t1_c0_e1.vec"), &blob).unwrap();
    bench_profiles(
        "Incompressible Control (4 MiB PRNG .vec)",
        &rand_dir,
        &out_dir,
    );

    let _ = fs::remove_dir_all(&base);
}
