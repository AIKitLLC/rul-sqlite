//! F1 acceptance measurement (issue #5): storage per column and
//! Q1/Q2 timings, compressed vs uncompressed, same session, on the
//! 1M-row events dataset. Prints a markdown table; asserts the
//! acceptance bounds (storage ≤50% raw on amount/id; Q1/Q2 within
//! 10% of uncompressed or faster; store round-trip bit-exact).
//!
//! Note on method: "uncompressed" here is the plain in-RAM slice
//! scan (the fastest possible uncompressed reader); "compressed" is
//! the tile-loop decode+aggregate in `rulite_columns::codec`, which
//! never materialises a full column. This is the honest comparison
//! for the codec layer itself; the rul Tier-2 kernel path consumes
//! raw slices only (upstream gap, see PR body).

use std::time::Instant;

use rulite_columns::codec::{
    decode_tile, encode_with, filter_count_sum, CodecId, CompressedColumn, TILE,
};
use rulite_columns::{gen_dataset, SplitMix64};
use rulite_store::{ColKind, ColumnBatch, ColumnDef, Store};

fn median_ms(mut f: impl FnMut() -> (i64, f64), iters: usize) -> (f64, (i64, f64)) {
    let mut times = Vec::new();
    let mut last = (0, 0.0);
    for _ in 0..iters {
        let t = Instant::now();
        last = f();
        times.push(t.elapsed().as_secs_f64() * 1e3);
    }
    times.sort_by(|a, b| a.partial_cmp(b).unwrap());
    (times[times.len() / 2], last)
}

fn col_report(name: &str, col: &[f64]) -> (usize, usize, String) {
    let cc = CompressedColumn::compress(col);
    let hist: Vec<String> = cc
        .codec_histogram()
        .iter()
        .map(|(c, n)| format!("{}×{}", c.name(), n))
        .collect();
    println!(
        "| {name} | {} | {} | {:.2}% | {} |",
        cc.framed_bytes(),
        col.len() * 8,
        cc.framed_bytes() as f64 / (col.len() * 8) as f64 * 100.0,
        hist.join(", ")
    );
    (cc.framed_bytes(), col.len() * 8, hist.join(", "))
}

fn codec_breakdown(name: &str, col: &[f64]) {
    let raw_bytes = col.len() * 8;
    let codecs = [
        CodecId::Raw,
        CodecId::Delta,
        CodecId::DoubleDelta,
        CodecId::Gorilla,
        CodecId::Lz4,
        CodecId::Zstd,
    ];
    for codec in codecs {
        let mut tiles: Vec<(Vec<u8>, usize)> = Vec::new();
        let mut eligible = true;
        for chunk in col.chunks(TILE) {
            match encode_with(codec, chunk) {
                Some(data) => tiles.push((data, chunk.len())),
                None => {
                    eligible = false;
                    break;
                }
            }
        }
        if !eligible {
            println!("| {name} | {} | n/a | n/a | n/a |", codec.name());
            continue;
        }
        let framed: usize = 21 + tiles.iter().map(|(d, _)| 5 + d.len()).sum::<usize>();
        let mut buf = Vec::with_capacity(TILE);
        let mut times = Vec::with_capacity(11);
        for _ in 0..11 {
            let t = Instant::now();
            for (data, len) in &tiles {
                decode_tile(codec, data, *len, &mut buf);
                std::hint::black_box(&buf);
            }
            times.push(t.elapsed().as_secs_f64() * 1e3);
        }
        times.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let med_ms = times[times.len() / 2];
        println!(
            "| {name} | {} | {} | {:.2}% | {med_ms:.3} |",
            codec.name(),
            framed,
            framed as f64 / raw_bytes as f64 * 100.0
        );
    }
}

fn main() {
    let n = 1_000_000;
    let ds = gen_dataset(n);
    let mut rng = SplitMix64(0xC0DE_0037);
    let random_col: Vec<f64> = (0..n).map(|_| f64::from_bits(rng.next_u64())).collect();
    println!("## Storage (1M-row events + random, framed bytes incl. 21 B header + 5 B/tile)");
    println!("| column | compressed | raw | % of raw | codecs (tiles) |");
    println!("|---|---|---|---|---|");
    let (id_c, id_r, _) = col_report("id", &ds.id);
    let (cat_c, cat_r, _) = col_report("category", &ds.category);
    let (amt_c, amt_r, _) = col_report("amount", &ds.amount);
    let cl = ds.clustered();
    let (cid_c, _, _) = col_report("id (clustered by amount)", &cl.id);
    let (camt_c, _, _) = col_report("amount (clustered)", &cl.amount);
    let _ = col_report("random (u64 bits)", &random_col);
    let _ = (cat_c, cat_r, cid_c);

    println!("\n## Per-codec encoded size & full-scan decode cost (median of 11, 1M rows)");
    println!("| column | codec | framed bytes | % of raw | decode (ms) |");
    println!("|---|---|---|---|---|");
    codec_breakdown("id", &ds.id);
    codec_breakdown("category", &ds.category);
    codec_breakdown("amount", &ds.amount);
    codec_breakdown("id (clustered)", &cl.id);
    codec_breakdown("amount (clustered)", &cl.amount);
    codec_breakdown("random (u64 bits)", &random_col);
    assert!(
        amt_c * 2 <= amt_r,
        "ACCEPTANCE FAIL: amount {} > 50% of raw {}",
        amt_c,
        amt_r
    );
    assert!(
        id_c * 2 <= id_r,
        "ACCEPTANCE FAIL: id {} > 50% of raw {}",
        id_c,
        id_r
    );
    println!(
        "storage acceptance (amount, id ≤50% raw): PASS (clustered amount {} B)",
        camt_c
    );

    // Q1: COUNT+SUM(amount). Q2: filter category == 3, SUM(amount).
    let cc_amount = CompressedColumn::compress(&ds.amount);
    let cc_cat = CompressedColumn::compress(&ds.category);
    let (q1_raw_ms, q1_raw) = median_ms(|| (ds.amount.len() as i64, ds.amount.iter().sum()), 21);
    let (q1_cc_ms, q1_cc) = median_ms(|| cc_amount.count_sum(), 21);
    assert_eq!(q1_raw, q1_cc, "Q1 compressed result must be bit-exact");
    let (q2_raw_ms, q2_raw) = median_ms(
        || {
            ds.category
                .iter()
                .zip(&ds.amount)
                .filter(|(&c, _)| c == 3.0)
                .fold((0i64, 0.0), |(c, s), (_, &v)| (c + 1, s + v))
        },
        21,
    );
    let (q2_cc_ms, q2_cc) = median_ms(|| filter_count_sum(&cc_cat, &cc_amount, 3.0), 21);
    assert_eq!(q2_raw, q2_cc, "Q2 compressed result must be bit-exact");
    println!("\n## Q1/Q2 timings (median of 21, same session)");
    println!("| query | uncompressed (ms) | compressed tile-loop (ms) | ratio |");
    println!("|---|---|---|---|");
    println!(
        "| Q1 COUNT+SUM(amount) | {q1_raw_ms:.3} | {q1_cc_ms:.3} | {:.3} |",
        q1_cc_ms / q1_raw_ms
    );
    println!(
        "| Q2 category=3 SUM(amount) | {q2_raw_ms:.3} | {q2_cc_ms:.3} | {:.3} |",
        q2_cc_ms / q2_raw_ms
    );
    assert!(
        q1_cc_ms <= q1_raw_ms * 1.10,
        "ACCEPTANCE FAIL: Q1 ratio {:.3}",
        q1_cc_ms / q1_raw_ms
    );
    assert!(
        q2_cc_ms <= q2_raw_ms * 1.10,
        "ACCEPTANCE FAIL: Q2 ratio {:.3}",
        q2_cc_ms / q2_raw_ms
    );
    println!("timing acceptance (Q1/Q2 within 10% or faster): PASS");

    // Store round-trip at 1M rows with compression on.
    let dir = std::env::temp_dir().join(format!("rulite-codec-bench-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let defs = |names: &[&str]| {
        names
            .iter()
            .map(|n| ColumnDef {
                name: n.to_string(),
                kind: ColKind::F64,
            })
            .collect::<Vec<_>>()
    };
    let expect = {
        let s = Store::open(&dir).unwrap();
        s.create_table(1, "events", defs(&["id", "category", "amount"]), vec![])
            .unwrap();
        s.append(
            1,
            vec![
                ColumnBatch::F64(ds.id.clone()),
                ColumnBatch::F64(ds.category.clone()),
                ColumnBatch::F64(ds.amount.clone()),
            ],
        )
        .unwrap();
        s.reader().table(1).unwrap().checksum()
    };
    let dir2 = std::env::temp_dir().join(format!("rulite-codec-bench-c-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir2);
    let got = {
        let s = Store::open_compressed(&dir2).unwrap();
        s.create_table(1, "events", defs(&["id", "category", "amount"]), vec![])
            .unwrap();
        s.append(
            1,
            vec![
                ColumnBatch::F64(ds.id.clone()),
                ColumnBatch::F64(ds.category.clone()),
                ColumnBatch::F64(ds.amount.clone()),
            ],
        )
        .unwrap();
        s.reader().table(1).unwrap().checksum()
    };
    drop(ds);
    let reload = Store::open(&dir2).unwrap();
    let reloaded = reload.reader().table(1).unwrap().checksum();
    assert_eq!(expect, got, "in-RAM checksums must match");
    assert_eq!(
        expect, reloaded,
        "compressed disk round-trip must be bit-exact"
    );
    let mut disk = 0u64;
    for e in std::fs::read_dir(&dir2).unwrap() {
        disk += e.unwrap().metadata().unwrap().len();
    }
    println!("\nstore round-trip (1M rows, compression on): bit-exact PASS; store dir total {disk} bytes (incl. MANIFEST + dict-less .ccol files)");
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&dir2);
    println!("\nALL F1 ACCEPTANCE CHECKS PASS");
}
