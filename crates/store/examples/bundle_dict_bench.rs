//! Reproducible `#364` benchmark measuring:
//! 1. `.dict` size dominance on a 4,292-tx Ethereum L1-shaped 3-partition dataset
//!    (`2026-10`, `2026-11`, `2026-12`) when addresses/hashes/wei are stored as
//!    dictionary-encoded `ColKind::Text` vs compact `FixedSizeBinary(20/32)` + `U256Column`
//!    lanes packed into a single-file SHA-256 `RULB1` bundle.
//! 2. Selective HTTP/1.1 `206 Partial Content` Range reads with sub-row-group Bloom +
//!    prefix pruning and per-entry SHA-256 verification.

use std::hint::black_box;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use rulite_columns::codec::compress_tile;
use rulite_columns::{FixedSizeBinaryColumn, FixedWidth, U256Column, U256};
use rulite_store::{
    build_bundle_with_prune_meta, build_bundle_with_prune_meta_zstd, crc32c_bytes,
    pack_store_dir_to_bundle, pack_store_dir_to_bundle_zstd, sha256_bytes, BundleBloom,
    BundleEntryKind, BundleError, BundleRangeSource, ColKind, ColumnBatch, ColumnDef,
    RangeBundleClient, SplitBlockBloom, Store, SubGroupPruneEntry, PRUNE_INDEX_ENTRY,
};

struct SplitMix64(u64);
impl SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
}

fn hex_bytes(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(2 + bytes.len() * 2);
    s.push_str("0x");
    for &b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0f) as usize] as char);
    }
    s
}

struct EthPartition {
    name: &'static str,
    block_nums: Vec<f64>,
    gas_used: Vec<f64>,
    wei_strs: Vec<String>,
    wei_u256: Vec<U256>,
    from_hex: Vec<String>,
    to_hex: Vec<String>,
    tx_hex: Vec<String>,
    from_raw: Vec<[u8; 20]>,
    to_raw: Vec<[u8; 20]>,
    tx_raw: Vec<[u8; 32]>,
}

fn generate_eth_partitions() -> Vec<EthPartition> {
    // 4,292 rows total across 3 monthly partitions matching the ETH L1 PoC shape.
    let specs = [
        ("2026-10", 1_400usize),
        ("2026-11", 1_492),
        ("2026-12", 1_400),
    ];
    let mut rng = SplitMix64(0xE741_2026_0364);

    // Realistic address reuse pool (~600 active senders/receivers) + 100% unique tx hashes.
    let mut addr_pool = Vec::with_capacity(600);
    for _ in 0..600 {
        let mut a = [0u8; 20];
        for chunk in a.chunks_mut(8) {
            let w = rng.next_u64().to_le_bytes();
            chunk.copy_from_slice(&w[..chunk.len()]);
        }
        addr_pool.push(a);
    }

    let mut out = Vec::new();
    let mut block_base = 21_000_000u64;
    for (p_idx, (part_name, count)) in specs.into_iter().enumerate() {
        let mut block_nums = Vec::with_capacity(count);
        let mut gas_used = Vec::with_capacity(count);
        let mut wei_strs = Vec::with_capacity(count);
        let mut wei_u256 = Vec::with_capacity(count);
        let mut from_hex = Vec::with_capacity(count);
        let mut to_hex = Vec::with_capacity(count);
        let mut tx_hex = Vec::with_capacity(count);
        let mut from_raw = Vec::with_capacity(count);
        let mut to_raw = Vec::with_capacity(count);
        let mut tx_raw = Vec::with_capacity(count);

        for i in 0..count {
            block_nums.push((block_base + (i as u64 / 12)) as f64);
            gas_used.push((21_000 + (rng.next_u64() % 280_000)) as f64);

            // Mix realistic ETH wei values (many > 2^53).
            let wei_u128: u128 = 1_000_000_000_000_000_000u128
                .wrapping_mul(1 + u128::from(rng.next_u64() % 50))
                .wrapping_add(u128::from(rng.next_u64()));
            let u = U256::from_u128(wei_u128);
            wei_strs.push(u.to_decimal_str());
            wei_u256.push(u);

            let fa = addr_pool[(rng.next_u64() as usize) % addr_pool.len()];
            let ta = addr_pool[(rng.next_u64() as usize) % addr_pool.len()];
            let mut tx = [0u8; 32];
            // Tag leading byte with partition index to model monotonic/partitioned hash/key prefixes.
            tx[0] = (p_idx as u8) + 1;
            for chunk in tx[1..].chunks_mut(8) {
                let w = rng.next_u64().to_le_bytes();
                chunk.copy_from_slice(&w[..chunk.len()]);
            }

            from_hex.push(hex_bytes(&fa));
            to_hex.push(hex_bytes(&ta));
            tx_hex.push(hex_bytes(&tx));
            from_raw.push(fa);
            to_raw.push(ta);
            tx_raw.push(tx);
        }
        block_base += 200_000;
        out.push(EthPartition {
            name: part_name,
            block_nums,
            gas_used,
            wei_strs,
            wei_u256,
            from_hex,
            to_hex,
            tx_hex,
            from_raw,
            to_raw,
            tx_raw,
        });
    }
    out
}

fn encode_f64_ccol(vals: &[f64]) -> Vec<u8> {
    let mut out = Vec::new();
    for chunk in vals.chunks(1024) {
        let tile = compress_tile(chunk);
        out.push(tile.codec as u8);
        out.extend_from_slice(&(tile.data.len() as u32).to_le_bytes());
        out.extend_from_slice(&tile.data);
    }
    out
}

struct LocalHttpBundleReader {
    addr: SocketAddr,
    len: u64,
}

impl BundleRangeSource for LocalHttpBundleReader {
    fn byte_len(&self) -> u64 {
        self.len
    }

    fn read_range(&self, offset: u64, len: usize) -> Result<Vec<u8>, BundleError> {
        if len == 0 {
            return Ok(Vec::new());
        }
        let end_incl = offset + (len as u64) - 1;
        let mut stream =
            TcpStream::connect(self.addr).map_err(|e| BundleError::Io(format!("connect: {e}")))?;
        let req = format!(
            "GET /eth.rulb HTTP/1.1\r\nHost: localhost\r\nRange: bytes={offset}-{end_incl}\r\nConnection: close\r\n\r\n"
        );
        stream
            .write_all(req.as_bytes())
            .map_err(|e| BundleError::Io(format!("write: {e}")))?;
        let mut resp = Vec::new();
        stream
            .read_to_end(&mut resp)
            .map_err(|e| BundleError::Io(format!("read: {e}")))?;
        let split = resp
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .ok_or_else(|| BundleError::Io("malformed http response".into()))?;
        Ok(resp[split + 4..].to_vec())
    }
}

fn spawn_http_server(
    data: Vec<u8>,
) -> (
    SocketAddr,
    Arc<AtomicU64>,
    Arc<AtomicU64>,
    Arc<AtomicBool>,
    std::thread::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let reqs = Arc::new(AtomicU64::new(0));
    let bytes = Arc::new(AtomicU64::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let (r_c, b_c, s_c) = (Arc::clone(&reqs), Arc::clone(&bytes), Arc::clone(&stop));
    let handle = std::thread::spawn(move || {
        for stream in listener.incoming() {
            if s_c.load(Ordering::Relaxed) {
                break;
            }
            let Ok(mut stream) = stream else { break };
            let mut buf = [0u8; 1024];
            let Ok(n) = stream.read(&mut buf) else {
                continue;
            };
            let req = std::str::from_utf8(&buf[..n]).unwrap_or("");
            if let Some(line) = req.lines().find(|l| l.starts_with("Range: bytes=")) {
                let spec = line.trim_start_matches("Range: bytes=").trim();
                let (s, e) = spec.split_once('-').unwrap();
                let start: usize = s.parse().unwrap();
                let end_incl: usize = e.parse().unwrap();
                let slice = &data[start..=end_incl];
                r_c.fetch_add(1, Ordering::Relaxed);
                b_c.fetch_add(slice.len() as u64, Ordering::Relaxed);
                let hdr = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    slice.len()
                );
                let _ = stream.write_all(hdr.as_bytes());
                let _ = stream.write_all(slice);
            }
        }
    });
    (addr, reqs, bytes, stop, handle)
}

fn median(mut xs: Vec<f64>) -> f64 {
    xs.sort_by(|a, b| a.total_cmp(b));
    xs[xs.len() / 2]
}

fn main() {
    let parts = generate_eth_partitions();
    let total_rows: usize = parts.iter().map(|p| p.block_nums.len()).sum();

    // -----------------------------------------------------------------------
    // 1. Baseline: compressed rulite-store with hex/wei strings in .dict
    // -----------------------------------------------------------------------
    let base_dir = std::env::temp_dir().join(format!("rulite_bundle_dict_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base_dir);
    let mut dict_bundle_total = 0usize;
    let mut dict_only_bytes = 0usize;
    let mut ccol_only_bytes = 0usize;
    let mut dict_zstd_bundle_total = 0usize;
    let mut dict_zstd_only_bytes = 0usize;
    let mut ccol_zstd_only_bytes = 0usize;

    for (idx, p) in parts.iter().enumerate() {
        let pdir = base_dir.join(p.name);
        let store = Store::open_compressed(&pdir).unwrap();
        store
            .create_table(
                (idx + 1) as u64,
                "eth_txs",
                vec![
                    ColumnDef {
                        name: "block_num".into(),
                        kind: ColKind::F64,
                    },
                    ColumnDef {
                        name: "gas_used".into(),
                        kind: ColKind::F64,
                    },
                    ColumnDef {
                        name: "wei_value".into(),
                        kind: ColKind::Text,
                    },
                    ColumnDef {
                        name: "from_addr".into(),
                        kind: ColKind::Text,
                    },
                    ColumnDef {
                        name: "to_addr".into(),
                        kind: ColKind::Text,
                    },
                    ColumnDef {
                        name: "tx_hash".into(),
                        kind: ColKind::Text,
                    },
                ],
                vec![],
            )
            .unwrap();
        store
            .append(
                (idx + 1) as u64,
                vec![
                    ColumnBatch::F64(p.block_nums.clone()),
                    ColumnBatch::F64(p.gas_used.clone()),
                    ColumnBatch::Text(p.wei_strs.clone()),
                    ColumnBatch::Text(p.from_hex.clone()),
                    ColumnBatch::Text(p.to_hex.clone()),
                    ColumnBatch::Text(p.tx_hex.clone()),
                ],
            )
            .unwrap();

        let bundle_path = base_dir.join(format!("{}.rulb", p.name));
        pack_store_dir_to_bundle(&pdir, &bundle_path).unwrap();
        let b = std::fs::read(&bundle_path).unwrap();
        let view = rulite_store::BundleView::open(&b).unwrap();
        for e in view.entries() {
            match e.kind {
                BundleEntryKind::Dictionary => dict_only_bytes += e.len as usize,
                BundleEntryKind::ColumnData => ccol_only_bytes += e.len as usize,
                _ => {}
            }
        }
        dict_bundle_total += b.len();

        let zbundle_path = base_dir.join(format!("{}.zstd.rulb", p.name));
        pack_store_dir_to_bundle_zstd(&pdir, &zbundle_path).unwrap();
        let zb = std::fs::read(&zbundle_path).unwrap();
        let zview = rulite_store::BundleView::open(&zb).unwrap();
        for e in zview.entries() {
            match e.kind.uncompressed_kind() {
                BundleEntryKind::Dictionary => dict_zstd_only_bytes += e.len as usize,
                BundleEntryKind::ColumnData => ccol_zstd_only_bytes += e.len as usize,
                _ => {}
            }
        }
        dict_zstd_bundle_total += zb.len();
    }
    let _ = std::fs::remove_dir_all(&base_dir);

    // -----------------------------------------------------------------------
    // 2. Refined single-file RULB1 bundle: FixedSizeBinary(20/32) + U256Column
    //    + sub-row-group Bloom/prefix pruning metadata (__prune_meta.bin)
    // -----------------------------------------------------------------------
    let mut entries = Vec::new();
    let mut prune_entries = Vec::new();
    let mut refined_bin_bytes = 0usize;
    let mut refined_ccol_bytes = 0usize;
    let mut row_cursor = 0u64;

    for p in &parts {
        let block_ccol = encode_f64_ccol(&p.block_nums);
        let gas_ccol = encode_f64_ccol(&p.gas_used);

        let mut wei_col = U256Column::new();
        for &u in &p.wei_u256 {
            wei_col.push(u);
        }
        let wei_bytes = wei_col.to_storage_bytes();

        let mut from_col = FixedSizeBinaryColumn::new(FixedWidth::Address20);
        for a in &p.from_raw {
            from_col.push_bytes(a).unwrap();
        }
        let from_bytes = from_col.to_storage_bytes();

        let mut to_col = FixedSizeBinaryColumn::new(FixedWidth::Address20);
        for a in &p.to_raw {
            to_col.push_bytes(a).unwrap();
        }
        let to_bytes = to_col.to_storage_bytes();

        let mut tx_col = FixedSizeBinaryColumn::new(FixedWidth::Hash32);
        for h in &p.tx_raw {
            tx_col.push_bytes(h).unwrap();
        }
        let tx_bytes = tx_col.to_storage_bytes();

        refined_ccol_bytes += block_ccol.len() + gas_ccol.len();
        refined_bin_bytes += wei_bytes.len() + from_bytes.len() + to_bytes.len() + tx_bytes.len();

        let tx_entry_name = format!("{}/tx_hash.fsb32", p.name);
        prune_entries.push(SubGroupPruneEntry::build(
            tx_entry_name.clone(),
            "tx_hash",
            row_cursor,
            p.tx_raw.iter().map(|h| h.as_slice()),
            p.tx_raw.len(),
        ));
        row_cursor += p.tx_raw.len() as u64;

        entries.push((
            format!("{}/block_num.ccol", p.name),
            BundleEntryKind::ColumnData,
            block_ccol,
        ));
        entries.push((
            format!("{}/gas_used.ccol", p.name),
            BundleEntryKind::ColumnData,
            gas_ccol,
        ));
        entries.push((
            format!("{}/wei_value.u256", p.name),
            BundleEntryKind::ColumnData,
            wei_bytes,
        ));
        entries.push((
            format!("{}/from_addr.fsb20", p.name),
            BundleEntryKind::ColumnData,
            from_bytes,
        ));
        entries.push((
            format!("{}/to_addr.fsb20", p.name),
            BundleEntryKind::ColumnData,
            to_bytes,
        ));
        entries.push((tx_entry_name, BundleEntryKind::ColumnData, tx_bytes));
    }

    let refined_bundle = build_bundle_with_prune_meta(entries.clone(), &prune_entries).unwrap();
    let refined_total = refined_bundle.len();
    let prune_meta_len = rulite_store::BundleView::open(&refined_bundle)
        .unwrap()
        .entry(PRUNE_INDEX_ENTRY)
        .unwrap()
        .len;

    let refined_zstd_bundle = build_bundle_with_prune_meta_zstd(entries, &prune_entries).unwrap();
    let refined_zstd_total = refined_zstd_bundle.len();
    let refined_zstd_view = rulite_store::BundleView::open(&refined_zstd_bundle).unwrap();
    let mut zstd_entries_compressed = 0usize;
    let mut zstd_entries_kept_raw = 0usize;
    let mut tx_entry_kind = BundleEntryKind::Other;
    for e in refined_zstd_view.entries() {
        if e.name == "2026-11/tx_hash.fsb32" {
            tx_entry_kind = e.kind;
        }
        if e.kind.is_zstd() {
            zstd_entries_compressed += 1;
        } else if e.kind != BundleEntryKind::Other {
            zstd_entries_kept_raw += 1;
        }
    }

    // -----------------------------------------------------------------------
    // 3. HTTP/1.1 206 Range benchmark on refined single-file RULB1 bundle
    // -----------------------------------------------------------------------
    let target_hash = parts[1].tx_raw[777]; // inside 2026-11
    let missing_hash = [0x99u8; 32];

    let (addr, reqs, wire_bytes, stop, handle) = spawn_http_server(refined_bundle.clone());
    let iters = 15usize;
    let mut hit_ms = Vec::with_capacity(iters);
    let mut miss_ms = Vec::with_capacity(iters);
    let mut hit_reqs = 0u64;
    let mut hit_bytes = 0u64;
    let mut miss_reqs = 0u64;
    let mut miss_bytes = 0u64;

    for _ in 0..iters {
        let r0 = reqs.load(Ordering::Relaxed);
        let b0 = wire_bytes.load(Ordering::Relaxed);
        let t0 = Instant::now();
        let mut client = RangeBundleClient::open(LocalHttpBundleReader {
            addr,
            len: refined_total as u64,
        })
        .unwrap();
        let surviving = client
            .prune_entries_for_key("tx_hash", &target_hash)
            .unwrap();
        assert_eq!(surviving, vec!["2026-11/tx_hash.fsb32".to_string()]);
        let raw_tx = client.read_verified_entry(&surviving[0]).unwrap();
        let decoded_tx = FixedSizeBinaryColumn::from_storage_bytes(&raw_tx).unwrap();
        assert_eq!(decoded_tx.get(777), Some(target_hash.as_slice()));
        hit_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        hit_reqs = reqs.load(Ordering::Relaxed) - r0;
        hit_bytes = wire_bytes.load(Ordering::Relaxed) - b0;

        let r1 = reqs.load(Ordering::Relaxed);
        let b1 = wire_bytes.load(Ordering::Relaxed);
        let t1 = Instant::now();
        let mut c_miss = RangeBundleClient::open(LocalHttpBundleReader {
            addr,
            len: refined_total as u64,
        })
        .unwrap();
        let miss_surv = c_miss
            .prune_entries_for_key("tx_hash", &missing_hash)
            .unwrap();
        assert!(miss_surv.is_empty());
        miss_ms.push(t1.elapsed().as_secs_f64() * 1000.0);
        miss_reqs = reqs.load(Ordering::Relaxed) - r1;
        miss_bytes = wire_bytes.load(Ordering::Relaxed) - b1;
    }

    stop.store(true, Ordering::Relaxed);
    let _ = TcpStream::connect(addr);
    handle.join().unwrap();

    let dict_share_pct = (dict_only_bytes as f64 / dict_bundle_total as f64) * 100.0;
    let dict_zstd_share_pct = (dict_zstd_only_bytes as f64 / dict_zstd_bundle_total as f64) * 100.0;
    let dict_zstd_reduction_pct =
        (1.0 - (dict_zstd_bundle_total as f64 / dict_bundle_total as f64)) * 100.0;
    let size_reduction_pct = (1.0 - (refined_total as f64 / dict_bundle_total as f64)) * 100.0;
    let refined_zstd_vs_refined_pct =
        (1.0 - (refined_zstd_total as f64 / refined_total as f64)) * 100.0;
    let refined_zstd_vs_dict_pct =
        (1.0 - (refined_zstd_total as f64 / dict_bundle_total as f64)) * 100.0;
    println!("dataset: {total_rows} rows (3 partitions: 2026-10=1400, 2026-11=1492, 2026-12=1400)");
    println!(
        "baseline_dict_bundle: total={} B dict={} B ({:.1}% of bundle) ccol={} B",
        dict_bundle_total, dict_only_bytes, dict_share_pct, ccol_only_bytes
    );
    println!(
        "baseline_dict_bundle_zstd: total={} B dict={} B ({:.1}% of bundle) ccol={} B reduction_vs_raw_dict={:.1}%",
        dict_zstd_bundle_total, dict_zstd_only_bytes, dict_zstd_share_pct, ccol_zstd_only_bytes, dict_zstd_reduction_pct
    );
    println!(
        "refined_fsb_u256_bundle: total={} B dict=0 B (0.0%) fsb_u256={} B ccol={} B prune_meta={} B size_reduction={:.1}%",
        refined_total, refined_bin_bytes, refined_ccol_bytes, prune_meta_len, size_reduction_pct
    );
    println!(
        "refined_fsb_u256_bundle_zstd: total={} B compressed_entries={} kept_raw={} tx_hash_kind={:?} vs_refined={:.1}% vs_raw_dict={:.1}%",
        refined_zstd_total, zstd_entries_compressed, zstd_entries_kept_raw, tx_entry_kind, refined_zstd_vs_refined_pct, refined_zstd_vs_dict_pct
    );

    // Quick verify HTTP/1.1 206 decode path on refined_zstd_bundle as well.
    let (zaddr, zreqs, zbytes, zstop, zhandle) = spawn_http_server(refined_zstd_bundle.clone());
    let mut zhit_ms = Vec::with_capacity(iters);
    let mut zhit_reqs = 0u64;
    let mut zhit_bytes = 0u64;
    for _ in 0..iters {
        let r0 = zreqs.load(Ordering::Relaxed);
        let b0 = zbytes.load(Ordering::Relaxed);
        let t0 = Instant::now();
        let mut client = RangeBundleClient::open(LocalHttpBundleReader {
            addr: zaddr,
            len: refined_zstd_total as u64,
        })
        .unwrap();
        let surviving = client
            .prune_entries_for_key("tx_hash", &target_hash)
            .unwrap();
        let raw_tx = client.read_verified_decoded_entry(&surviving[0]).unwrap();
        let decoded_tx = FixedSizeBinaryColumn::from_storage_bytes(&raw_tx).unwrap();
        assert_eq!(decoded_tx.get(777), Some(target_hash.as_slice()));
        zhit_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        zhit_reqs = zreqs.load(Ordering::Relaxed) - r0;
        zhit_bytes = zbytes.load(Ordering::Relaxed) - b0;
    }
    zstop.store(true, Ordering::Relaxed);
    let _ = TcpStream::connect(zaddr);
    zhandle.join().unwrap();
    println!(
        "http206_hit_zstd (2026-11 tx_hash lookup + SHA-256 + decode): cold={:.2}ms warm={:.2}ms reqs={} bytes={}/{} ({:.1}% saved)",
        zhit_ms[0],
        median(zhit_ms[1..].to_vec()),
        zhit_reqs,
        zhit_bytes,
        refined_zstd_total,
        (1.0 - zhit_bytes as f64 / refined_zstd_total as f64) * 100.0,
    );
    println!(
        "http206_hit (2026-11 tx_hash lookup + SHA-256 verify): cold={:.2}ms warm={:.2}ms reqs={} bytes={}/{} ({:.1}% saved)",
        hit_ms[0],
        median(hit_ms[1..].to_vec()),
        hit_reqs,
        hit_bytes,
        refined_total,
        (1.0 - hit_bytes as f64 / refined_total as f64) * 100.0,
    );
    println!(
        "http206_miss (absent tx_hash Bloom prune): cold={:.2}ms warm={:.2}ms reqs={} bytes={}/{} ({:.1}% saved)",
        miss_ms[0],
        median(miss_ms[1..].to_vec()),
        miss_reqs,
        miss_bytes,
        refined_total,
        (1.0 - miss_bytes as f64 / refined_total as f64) * 100.0,
    );

    bench_bloom_comparison();
    bench_checksum_comparison();
}

fn bench_bloom_comparison() {
    println!("\n--- SplitBlockBloom (RULP2) vs legacy BundleBloom (RULP1) ---");
    let probe_count = 100_000usize;
    let rounds = 7usize;

    for &n in &[10_000usize, 100_000usize] {
        let mut rng = SplitMix64(0xB100_4180 ^ n as u64);
        let mut present = Vec::with_capacity(n);
        let mut present_hashes = Vec::with_capacity(n);
        for i in 0..n as u32 {
            let mut k = [0u8; 32];
            k[..4].copy_from_slice(&i.to_le_bytes());
            k[4..12].copy_from_slice(&rng.next_u64().to_le_bytes());
            k[12..20].copy_from_slice(&rng.next_u64().to_le_bytes());
            k[20..28].copy_from_slice(&rng.next_u64().to_le_bytes());
            k[28..32].copy_from_slice(&0xA5A5_1234u32.to_le_bytes());
            present_hashes.push(SplitBlockBloom::hash_bytes(&k));
            present.push(k);
        }
        let mut absent = Vec::with_capacity(probe_count);
        let mut absent_hashes = Vec::with_capacity(probe_count);
        for i in 0..probe_count as u32 {
            let mut k = [0u8; 32];
            k[..4].copy_from_slice(&(10_000_000 + i).to_le_bytes());
            k[4..12].copy_from_slice(&rng.next_u64().to_le_bytes());
            k[12..20].copy_from_slice(&rng.next_u64().to_le_bytes());
            k[20..28].copy_from_slice(&rng.next_u64().to_le_bytes());
            k[28..32].copy_from_slice(&0x5A5A_9876u32.to_le_bytes());
            absent_hashes.push(SplitBlockBloom::hash_bytes(&k));
            absent.push(k);
        }

        // Build legacy BundleBloom
        let t0 = Instant::now();
        let mut legacy = BundleBloom::for_items(n);
        for k in &present {
            legacy.insert(k);
        }
        let legacy_ins_ns = t0.elapsed().as_nanos() as f64 / n as f64;

        // Build SplitBlockBloom (RULP2 legacy FNV-1a+SplitMix64 compat)
        let t1 = Instant::now();
        let mut sbbf = SplitBlockBloom::for_items(n);
        for k in &present {
            sbbf.insert_bytes(k);
        }
        let sbbf_ins_ns = t1.elapsed().as_nanos() as f64 / n as f64;

        // Build SplitBlockBloom (RULP3 fast word-mixing hash)
        let t2 = Instant::now();
        let mut sbbf_v3 = SplitBlockBloom::for_items(n);
        for k in &present {
            sbbf_v3.insert_bytes_v3(k);
        }
        let sbbf_v3_ins_ns = t2.elapsed().as_nanos() as f64 / n as f64;

        // Verify 0 false negatives & compute empirical FPR on disjoint absent set.
        let mut leg_fps = 0usize;
        let mut sbbf_fps = 0usize;
        let mut sbbf_v3_fps = 0usize;
        for k in &present {
            assert!(legacy.may_contain(k), "legacy false negative");
            assert!(sbbf.may_contain_bytes(k), "sbbf false negative");
            assert!(sbbf_v3.may_contain_bytes_v3(k), "sbbf_v3 false negative");
        }
        for k in &absent {
            if legacy.may_contain(k) {
                leg_fps += 1;
            }
            if sbbf.may_contain_bytes(k) {
                sbbf_fps += 1;
            }
            if sbbf_v3.may_contain_bytes_v3(k) {
                sbbf_v3_fps += 1;
            }
        }

        // Warmup
        let mut sink = 0usize;
        for k in &absent {
            sink += usize::from(black_box(legacy.may_contain(k)));
            sink += usize::from(black_box(sbbf.may_contain_bytes(k)));
            sink += usize::from(black_box(sbbf_v3.may_contain_bytes_v3(k)));
        }
        black_box(sink);

        let mut leg_neg_ns = Vec::with_capacity(rounds);
        let mut leg_pos_ns = Vec::with_capacity(rounds);
        let mut sbbf_neg_ns = Vec::with_capacity(rounds);
        let mut sbbf_pos_ns = Vec::with_capacity(rounds);
        let mut sbbf_v3_neg_ns = Vec::with_capacity(rounds);
        let mut sbbf_v3_pos_ns = Vec::with_capacity(rounds);
        let mut sbbf_h_neg_ns = Vec::with_capacity(rounds);
        let mut sbbf_h_pos_ns = Vec::with_capacity(rounds);

        for _ in 0..rounds {
            let t = Instant::now();
            let mut hits = 0usize;
            for k in &absent {
                hits += usize::from(legacy.may_contain(black_box(k)));
            }
            black_box(hits);
            leg_neg_ns.push(t.elapsed().as_nanos() as f64 / absent.len() as f64);

            let t = Instant::now();
            let mut hits = 0usize;
            for k in &present {
                hits += usize::from(legacy.may_contain(black_box(k)));
            }
            black_box(hits);
            leg_pos_ns.push(t.elapsed().as_nanos() as f64 / present.len() as f64);

            let t = Instant::now();
            let mut hits = 0usize;
            for k in &absent {
                hits += usize::from(sbbf.may_contain_bytes(black_box(k)));
            }
            black_box(hits);
            sbbf_neg_ns.push(t.elapsed().as_nanos() as f64 / absent.len() as f64);

            let t = Instant::now();
            let mut hits = 0usize;
            for k in &present {
                hits += usize::from(sbbf.may_contain_bytes(black_box(k)));
            }
            black_box(hits);
            sbbf_pos_ns.push(t.elapsed().as_nanos() as f64 / present.len() as f64);

            let t = Instant::now();
            let mut hits = 0usize;
            for k in &absent {
                hits += usize::from(sbbf_v3.may_contain_bytes_v3(black_box(k)));
            }
            black_box(hits);
            sbbf_v3_neg_ns.push(t.elapsed().as_nanos() as f64 / absent.len() as f64);

            let t = Instant::now();
            let mut hits = 0usize;
            for k in &present {
                hits += usize::from(sbbf_v3.may_contain_bytes_v3(black_box(k)));
            }
            black_box(hits);
            sbbf_v3_pos_ns.push(t.elapsed().as_nanos() as f64 / present.len() as f64);

            let t = Instant::now();
            let mut hits = 0usize;
            for &h in &absent_hashes {
                hits += usize::from(sbbf.may_contain_hash(black_box(h)));
            }
            black_box(hits);
            sbbf_h_neg_ns.push(t.elapsed().as_nanos() as f64 / absent_hashes.len() as f64);

            let t = Instant::now();
            let mut hits = 0usize;
            for &h in &present_hashes {
                hits += usize::from(sbbf.may_contain_hash(black_box(h)));
            }
            black_box(hits);
            sbbf_h_pos_ns.push(t.elapsed().as_nanos() as f64 / present_hashes.len() as f64);
        }

        let leg_bpi = (legacy.byte_len() * 8) as f64 / n as f64;
        let sbbf_bpi = (sbbf.byte_len() * 8) as f64 / n as f64;
        let leg_fpr = (leg_fps as f64 / absent.len() as f64) * 100.0;
        let sbbf_fpr = (sbbf_fps as f64 / absent.len() as f64) * 100.0;
        let sbbf_v3_fpr = (sbbf_v3_fps as f64 / absent.len() as f64) * 100.0;

        println!(
            "bloom_n={n} legacy_BundleBloom: bytes={} ({:.2} b/item, k={}) fpr={:.3}% ({}/{}) insert={:.1}ns/op probe_neg={:.1}ns/op probe_pos={:.1}ns/op",
            legacy.byte_len(),
            leg_bpi,
            legacy.k(),
            leg_fpr,
            leg_fps,
            absent.len(),
            legacy_ins_ns,
            median(leg_neg_ns),
            median(leg_pos_ns),
        );
        println!(
            "bloom_n={n} sbbf_SplitBlockBloom: bytes={} ({:.2} b/item, blocks={}) fpr={:.3}% ({}/{}) insert={:.1}ns/op probe_neg={:.1}ns/op probe_pos={:.1}ns/op probe_hash_neg={:.1}ns/op probe_hash_pos={:.1}ns/op",
            sbbf.byte_len(),
            sbbf_bpi,
            sbbf.block_count(),
            sbbf_fpr,
            sbbf_fps,
            absent.len(),
            sbbf_ins_ns,
            median(sbbf_neg_ns),
            median(sbbf_pos_ns),
            median(sbbf_h_neg_ns),
            median(sbbf_h_pos_ns),
        );
        println!(
            "bloom_n={n} sbbf_v3_SplitBlockBloom: bytes={} ({:.2} b/item, blocks={}) fpr={:.3}% ({}/{}) insert={:.1}ns/op probe_neg={:.1}ns/op probe_pos={:.1}ns/op",
            sbbf_v3.byte_len(),
            sbbf_bpi,
            sbbf_v3.block_count(),
            sbbf_v3_fpr,
            sbbf_v3_fps,
            absent.len(),
            sbbf_v3_ins_ns,
            median(sbbf_v3_neg_ns),
            median(sbbf_v3_pos_ns),
        );
    }
}

fn bench_checksum_comparison() {
    println!("\n--- crc32c_bytes (local fast path) vs sha256_bytes (remote RULB1) ---");
    let sizes: &[(usize, usize)] = &[
        (256, 20_000),
        (8 * 1024, 4_000),
        (64 * 1024, 512),
        (1024 * 1024, 32),
    ];
    let rounds = 7usize;
    let mut rng = SplitMix64(0xC3C3_2C00_0418);

    for &(size, iters) in sizes {
        let mut buf = vec![0u8; size];
        for chunk in buf.chunks_mut(8) {
            let w = rng.next_u64().to_le_bytes();
            chunk.copy_from_slice(&w[..chunk.len()]);
        }

        // Warmup
        black_box(crc32c_bytes(black_box(&buf)));
        black_box(sha256_bytes(black_box(&buf)));

        let mut crc_ns = Vec::with_capacity(rounds);
        let mut sha_ns = Vec::with_capacity(rounds);
        for _ in 0..rounds {
            let t0 = Instant::now();
            let mut acc = 0u32;
            for _ in 0..iters {
                acc ^= crc32c_bytes(black_box(&buf));
            }
            black_box(acc);
            crc_ns.push(t0.elapsed().as_nanos() as f64 / iters as f64);

            let t1 = Instant::now();
            let mut last = [0u8; 32];
            for _ in 0..iters {
                let d = sha256_bytes(black_box(&buf));
                last[0] ^= d[0];
            }
            black_box(last);
            sha_ns.push(t1.elapsed().as_nanos() as f64 / iters as f64);
        }

        let c_ns = median(crc_ns);
        let s_ns = median(sha_ns);
        let c_mbs = (size as f64 / (1024.0 * 1024.0)) / (c_ns / 1e9);
        let s_mbs = (size as f64 / (1024.0 * 1024.0)) / (s_ns / 1e9);
        let speedup = s_ns / c_ns;

        println!(
            "checksum size={size} B iters={iters}: crc32c={c_ns:.1}ns/op ({c_mbs:.1} MiB/s) sha256={s_ns:.1}ns/op ({s_mbs:.1} MiB/s) speedup={speedup:.2}x"
        );
    }
}
