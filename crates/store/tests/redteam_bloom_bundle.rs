//! Independent adversarial red-team test suite for `rulite_store`'s
//! `SplitBlockBloom` (`RULP2`), `crc32c_bytes`/`crc32c_update`, and `RULB1`
//! bundle writer/reader + tamper rejection.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use rulite_store::bundle_range::{
    build_bundle_with_prune_meta_v3, build_bundle_with_prune_meta_v3_zstd, decode_prune_index_v3,
    encode_prune_index_v3, SubGroupPruneEntryV3, PRUNE_INDEX_V3_MAGIC,
};
use rulite_store::{
    build_bundle_bytes, build_bundle_bytes_zstd, build_bundle_with_prune_meta_v2, crc32c_bytes,
    crc32c_update, decode_prune_index, decode_prune_index_any, decode_prune_index_v2,
    encode_prune_index_v2, pack_store_dir_to_bundle, pack_store_dir_to_bundle_zstd, sha256_bytes,
    BundleEntryKind, BundleError, BundleView, PruneIndex, RangeBundleClient,
    SliceBundleRangeSource, SplitBlockBloom, SubGroupPruneEntryV2, BUNDLE_MAGIC,
    BUNDLE_TRAILER_LEN, MAX_DECOMPRESSED_ENTRY_BYTES, PRUNE_INDEX_ENTRY, PRUNE_INDEX_MAGIC,
    PRUNE_INDEX_V2_MAGIC, SBBF_BLOCK_BYTES, SBBF_SALT,
};

struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn fill_bytes(&mut self, buf: &mut [u8]) {
        for chunk in buf.chunks_mut(8) {
            let v = self.next_u64().to_le_bytes();
            chunk.copy_from_slice(&v[..chunk.len()]);
        }
    }
}

/// Independent bitwise RFC 3720 Castagnoli CRC32C oracle (reflected poly 0x82F6_3B78).
fn oracle_crc32c_bitwise_seed(seed: u32, data: &[u8]) -> u32 {
    const POLY: u32 = 0x82F6_3B78;
    let mut crc = !seed;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ POLY;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

fn oracle_crc32c_bitwise(data: &[u8]) -> u32 {
    oracle_crc32c_bitwise_seed(0, data)
}

/// Independent Apache Parquet Split-Block Bloom Filter oracle for a single 64-bit hash.
fn oracle_sbbf_insert(raw: &mut [u8], hash: u64) {
    let num_blocks = (raw.len() / SBBF_BLOCK_BYTES) as u64;
    let block_idx = ((hash >> 32).wrapping_mul(num_blocks) >> 32) as usize;
    let base = block_idx * SBBF_BLOCK_BYTES;
    let key = hash as u32;
    for (lane, &salt) in SBBF_SALT.iter().enumerate() {
        let bit = key.wrapping_mul(salt) >> 27;
        let off = base + lane * 4;
        let mut word = u32::from_le_bytes([raw[off], raw[off + 1], raw[off + 2], raw[off + 3]]);
        word |= 1u32 << bit;
        raw[off..off + 4].copy_from_slice(&word.to_le_bytes());
    }
}

struct TempDir(PathBuf);

static DIR_SEQ: AtomicU64 = AtomicU64::new(0);

impl TempDir {
    fn new(tag: &str) -> Self {
        let pid = std::process::id();
        let ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let seq = DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("rulite-redteam-{tag}-{pid}-{ns}-{seq}"));
        fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn redteam_sbbf_zero_false_negatives_idempotency_and_parquet_oracle() {
    let mut rng = Rng(0x243F_6A88_85A3_08D3u64);
    let lengths = [
        0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 15, 16, 31, 32, 63, 64, 65, 127, 256, 1024,
    ];
    let mut keys = Vec::new();
    for &len in &lengths {
        for rep in 0..8 {
            let mut key = vec![0u8; len];
            rng.fill_bytes(&mut key);
            if len > 0 && rep == 0 {
                key.fill(0x00);
            } else if len > 0 && rep == 1 {
                key.fill(0xFF);
            }
            keys.push(key);
        }
    }

    let mut sbbf = SplitBlockBloom::for_items(keys.len());
    for k in &keys {
        sbbf.insert_bytes(k);
    }
    let snapshot_once = sbbf.as_bytes().to_vec();

    // Duplicate inserts must be strictly idempotent.
    for _ in 0..3 {
        for k in &keys {
            sbbf.insert_bytes(k);
        }
    }
    assert_eq!(
        sbbf.as_bytes(),
        snapshot_once.as_slice(),
        "SBBF insert not idempotent"
    );

    // Zero false negatives across every inserted key and byte length.
    for (i, k) in keys.iter().enumerate() {
        assert!(
            sbbf.may_contain_bytes(k),
            "SBBF false negative at key #{i} (len={})",
            k.len()
        );
    }

    // Also test for_items(0) and for_items(1) minimal filter sizing.
    for cap in [0usize, 1usize] {
        let mut tiny = SplitBlockBloom::for_items(cap);
        assert!(tiny.block_count() >= 1 && tiny.block_count().is_power_of_two());
        for &len in &[0usize, 1, 7, 8, 15, 64, 1024] {
            let mut k = vec![0xA5u8; len];
            if len > 0 {
                k[len - 1] = len as u8;
            }
            tiny.insert_bytes(&k);
            assert!(tiny.may_contain_bytes(&k), "tiny cap={cap} FN at len={len}");
        }
    }

    // Exact Parquet wire-layout parity vs independent oracle for insert_hash.
    let mut sbbf_h = SplitBlockBloom::for_items(200);
    let mut oracle_raw = vec![0u8; sbbf_h.byte_len()];
    let mut hashes = vec![
        0u64,
        1,
        u64::MAX,
        0x8000_0000_0000_0000,
        0xFFFF_FFFF_0000_0000,
    ];
    for _ in 0..200 {
        hashes.push(rng.next_u64());
    }
    for &h in &hashes {
        sbbf_h.insert_hash(h);
        oracle_sbbf_insert(&mut oracle_raw, h);
    }
    assert_eq!(
        sbbf_h.as_bytes(),
        oracle_raw.as_slice(),
        "SplitBlockBloom wire bytes diverged from Apache Parquet oracle"
    );
    for &h in &hashes {
        assert!(
            sbbf_h.may_contain_hash(h),
            "false negative for hash {h:#018x}"
        );
    }

    // from_raw rejects empty, misaligned, and non-power-of-2 sizes.
    assert!(SplitBlockBloom::from_raw(vec![]).is_err());
    assert!(SplitBlockBloom::from_raw(vec![0; 31]).is_err());
    assert!(SplitBlockBloom::from_raw(vec![0; 33]).is_err());
    assert!(SplitBlockBloom::from_raw(vec![0; 96]).is_err()); // 3 blocks
    assert!(SplitBlockBloom::from_raw(vec![0; 32 * 6]).is_err()); // 6 blocks
}

#[test]
fn redteam_rulp2_corrupt_truncated_and_oversized_header_rejection() {
    let entry = SubGroupPruneEntryV2::build(
        "t0_c0_e1.ccol",
        "pk",
        0,
        [b"alpha".as_slice(), b"beta".as_slice(), b"".as_slice()],
        16,
    );
    let encoded = encode_prune_index_v2(std::slice::from_ref(&entry));
    assert_eq!(&encoded[..8], PRUNE_INDEX_V2_MAGIC);

    // Valid round-trip and decode_prune_index_any dispatch.
    let decoded = decode_prune_index_v2(&encoded).unwrap();
    assert_eq!(decoded, vec![entry]);
    assert!(matches!(
        decode_prune_index_any(&encoded).unwrap(),
        PruneIndex::V2(_)
    ));
    // Cross-magic rejection: V1 decoder must reject RULP2.
    assert!(decode_prune_index(&encoded).is_err());

    // Every single truncation offset 0..encoded.len() must fail closed.
    for cut in 0..encoded.len() {
        assert!(
            decode_prune_index_v2(&encoded[..cut]).is_err(),
            "truncated RULP2 at {cut}/{} unexpectedly succeeded",
            encoded.len()
        );
        assert!(
            decode_prune_index_any(&encoded[..cut]).is_err(),
            "truncated RULP2 (any) at {cut}/{} unexpectedly succeeded",
            encoded.len()
        );
    }

    // Trailing byte must fail closed.
    let mut with_tail = encoded.clone();
    with_tail.push(0);
    assert!(decode_prune_index_v2(&with_tail).is_err());

    // Corrupt magic must fail closed.
    let mut bad_magic = encoded.clone();
    bad_magic[..8].copy_from_slice(PRUNE_INDEX_MAGIC);
    assert!(decode_prune_index_v2(&bad_magic).is_err());
    bad_magic[..8].copy_from_slice(b"RULP9\0\0\0");
    assert!(decode_prune_index_any(&bad_magic).is_err());

    // Corrupt invalid `empty` flag byte and invalid `block_count` declarations
    // (0, non-power-of-2, MAX_SBBF_BLOCKS + 1, u32::MAX) — must fail without OOM.
    let block_count_off = encoded.len() - SBBF_BLOCK_BYTES - 4;
    let empty_flag_off = block_count_off - 16 - 1;

    for bad_empty in [2u8, 127, 255] {
        let mut mutated = encoded.clone();
        mutated[empty_flag_off] = bad_empty;
        assert!(
            decode_prune_index_v2(&mutated).is_err(),
            "invalid empty flag {bad_empty} accepted"
        );
    }

    for bad_blocks in [0u32, 3, 5, 6, (1u32 << 20) + 1, u32::MAX] {
        let mut mutated = encoded.clone();
        mutated[block_count_off..block_count_off + 4].copy_from_slice(&bad_blocks.to_le_bytes());
        assert!(
            decode_prune_index_v2(&mutated).is_err(),
            "invalid SBBF block_count={bad_blocks} accepted"
        );
    }

    // Invalid UTF-8 in entry_name.
    let mut bad_utf8 = encoded.clone();
    bad_utf8[16] = 0xFF;
    assert!(decode_prune_index_v2(&bad_utf8).is_err());
}

#[test]
fn redteam_crc32c_rfc3720_vectors_all_alignments_lengths_and_streaming() {
    // Canonical RFC 3720 / iSCSI test vectors.
    assert_eq!(crc32c_bytes(b""), 0x0000_0000);
    assert_eq!(crc32c_bytes(b"123456789"), 0xE306_9283);
    assert_eq!(crc32c_bytes(&[0x00u8; 32]), 0x8A91_36AA);
    assert_eq!(crc32c_bytes(&[0xFFu8; 32]), 0x62A8_AB43);
    let asc: Vec<u8> = (0..32u8).collect();
    assert_eq!(crc32c_bytes(&asc), 0x46DD_794E);
    let desc: Vec<u8> = (0..=31u8).rev().collect();
    assert_eq!(crc32c_bytes(&desc), 0x113F_DB5C);

    // Every alignment 0..16 x every length 0..512 vs independent bitwise oracle.
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15u64);
    let mut backing = vec![0u8; 512 + 32];
    rng.fill_bytes(&mut backing);
    for len in 0..=512usize {
        let want = oracle_crc32c_bitwise(&backing[..len]);
        for align in 0..16usize {
            let slice = &backing[align..align + len];
            // Shift the source bytes so every alignment receives the identical payload.
            let mut buf = vec![0u8; align + len];
            buf[align..].copy_from_slice(&backing[..len]);
            let got = crc32c_bytes(&buf[align..align + len]);
            assert_eq!(
                got, want,
                "crc32c_bytes mismatch at align={align} len={len}: got={got:#010x} want={want:#010x}"
            );
            // Also verify update with non-zero seed matches bitwise oracle across alignments.
            if align == 0 || align == 1 || align == 7 || align == 15 {
                let mut stream_oracle = oracle_crc32c_bitwise(slice);
                let got_slice = crc32c_bytes(slice);
                assert_eq!(
                    got_slice, stream_oracle,
                    "shifted slice align={align} len={len}"
                );
                stream_oracle = crc32c_update(0, &slice[..len / 3]);
                stream_oracle = crc32c_update(stream_oracle, &slice[len / 3..2 * len / 3]);
                stream_oracle = crc32c_update(stream_oracle, &slice[2 * len / 3..]);
                assert_eq!(
                    stream_oracle, got_slice,
                    "incremental split align={align} len={len}"
                );
            }
        }
    }

    // Large buffers (64 KiB + odd tails, plus 1 MiB + 1/7/31/32/33/63/64/65 for 4-way
    // GF(2) shift-combine boundary coverage) across alignments 0, 1, 3, 7, 15.
    let mut big = vec![0u8; 64 * 1024 + 80];
    rng.fill_bytes(&mut big);
    for &len in &[
        64 * 1024usize,
        64 * 1024 + 1,
        64 * 1024 + 31,
        64 * 1024 + 65,
    ] {
        let want = oracle_crc32c_bitwise(&big[..len]);
        for &align in &[0usize, 1, 3, 7, 15] {
            let mut aligned = vec![0u8; align + len];
            aligned[align..].copy_from_slice(&big[..len]);
            let got = crc32c_bytes(&aligned[align..align + len]);
            assert_eq!(got, want, "large crc32c mismatch align={align} len={len}");
        }
        // Irregular streaming chunk sizes (prime strides).
        let mut crc = 0u32;
        let mut off = 0usize;
        let strides = [1usize, 3, 7, 13, 31, 63, 129, 1021];
        let mut si = 0usize;
        while off < len {
            let step = strides[si % strides.len()].min(len - off);
            crc = crc32c_update(crc, &big[off..off + step]);
            off += step;
            si += 1;
        }
        assert_eq!(crc, want, "large streaming crc32c mismatch len={len}");
    }

    // Non-zero seed parity against bitwise oracle (catches missing init inversion on fast path).
    for &seed in &[0u32, 1, 0xDEAD_BEEF, 0xFFFF_FFFF] {
        for &len in &[
            0usize, 1, 7, 15, 31, 32, 33, 63, 64, 65, 127, 128, 255, 256, 257, 512,
        ] {
            let got = crc32c_update(seed, &backing[..len]);
            let want = oracle_crc32c_bitwise_seed(seed, &backing[..len]);
            assert_eq!(
                got, want,
                "seeded crc32c_update mismatch seed={seed:#x} len={len}"
            );
        }
    }

    // Check 1 MiB + odd tails consistency between single-shot and 64 KiB-chunked updates.
    let mut mib = vec![0u8; 1024 * 1024 + 65];
    rng.fill_bytes(&mut mib);
    for &len in &[
        1024 * 1024usize,
        1024 * 1024 + 1,
        1024 * 1024 + 31,
        1024 * 1024 + 65,
    ] {
        let single = crc32c_bytes(&mib[..len]);
        let mut chunked = 0u32;
        for part in mib[..len].chunks(65_536) {
            chunked = crc32c_update(chunked, part);
        }
        assert_eq!(
            single, chunked,
            "1 MiB single vs chunked crc32c mismatch len={len}"
        );
        // Also compare against 1-byte-at-a-time update (always hits scalar path).
        let seeded = crc32c_update(0x1234_5678, &mib[..len]);
        let mut scalar = 0x1234_5678u32;
        for b in mib[..len].chunks(7) {
            scalar = crc32c_update(scalar, b);
        }
        assert_eq!(
            seeded, scalar,
            "1 MiB seeded vs 7-byte streaming mismatch len={len}"
        );
    }
}

#[test]
fn redteam_sbbf_hash_trailing_zeros_single_bit_sensitivity_and_streaming_sha256_boundaries() {
    // 1. Trailing zero bytes must NOT collapse in mum_xor word-at-a-time hash.
    let mut zero_ext = Vec::new();
    for tz in 0..=24usize {
        let mut k = vec![b'x'];
        k.extend(std::iter::repeat_n(0u8, tz));
        zero_ext.push(k);
    }
    let mut seen_hashes = std::collections::BTreeSet::new();
    for k in &zero_ext {
        let h = SplitBlockBloom::hash_bytes(k);
        assert!(
            seen_hashes.insert(h),
            "SBBF hash collision on trailing-zero key len={}: {h:#018x}",
            k.len()
        );
    }

    // 2. Single-bit flip sensitivity at every byte position across chunk boundaries
    //    for both legacy RULP2 (`hash_bytes`) and fast RULP3 (`hash_bytes_v3`).
    for &len in &[
        1usize, 7, 8, 9, 15, 16, 17, 31, 32, 33, 64, 65, 128, 129, 256,
    ] {
        let base = vec![0x5Au8; len];
        let base_h2 = SplitBlockBloom::hash_bytes(&base);
        let base_h3 = SplitBlockBloom::hash_bytes_v3(&base);
        for pos in 0..len {
            let mut flipped = base.clone();
            flipped[pos] ^= 0x01;
            assert_ne!(
                SplitBlockBloom::hash_bytes(&flipped),
                base_h2,
                "SBBF v2 hash ignored bit flip at pos={pos} len={len}"
            );
            assert_ne!(
                SplitBlockBloom::hash_bytes_v3(&flipped),
                base_h3,
                "SBBF v3 hash ignored bit flip at pos={pos} len={len}"
            );
        }
    }

    // 2b. Trailing zero bytes must NOT collapse in RULP3 word-at-a-time hash either.
    let mut seen_v3 = std::collections::BTreeSet::new();
    for k in &zero_ext {
        let h = SplitBlockBloom::hash_bytes_v3(k);
        assert!(
            seen_v3.insert(h),
            "SBBF v3 hash collision on trailing-zero key len={}: {h:#018x}",
            k.len()
        );
    }

    // 3. Hash quality sanity: FPR on 10k distinct keys must stay well under 2%.
    let mut sbbf = SplitBlockBloom::for_items(10_000);
    for i in 0u64..10_000 {
        sbbf.insert_bytes(&i.to_le_bytes());
    }
    for i in 0u64..10_000 {
        assert!(sbbf.may_contain_bytes(&i.to_le_bytes()), "FN at key {i}");
    }
    let fp = (10_000u64..20_000)
        .filter(|i| sbbf.may_contain_bytes(&i.to_le_bytes()))
        .count();
    assert!(fp <= 150, "SBBF FPR regression at 10k: {fp}/10000 (>1.5%)");

    // 4. Streaming pack_store_dir_to_bundle across SHA-256 55/56/64/119/120/128 B padding
    //    AND 64 KiB streaming chunk boundaries (65535, 65536, 65537, 131109), with zero
    //    leftover `.tmp-*` files in the output directory.
    let src_dir = TempDir::new("stream-sha-src");
    let out_dir = TempDir::new("stream-sha-out");
    let mut rng = Rng(0xCAFE_BABE_1122_3344u64);
    let mut expected = Vec::new();
    for (idx, &sz) in [
        55usize, 56, 57, 63, 64, 65, 119, 120, 128, 65_535, 65_536, 65_537, 131_109,
    ]
    .iter()
    .enumerate()
    {
        let name = format!("t1_c{idx}_e1.col");
        let mut data = vec![0u8; sz];
        rng.fill_bytes(&mut data);
        fs::write(src_dir.0.join(&name), &data).unwrap();
        expected.push((name, BundleEntryKind::ColumnData, data));
    }
    let out_raw = out_dir.0.join("stream.rulb");
    let out_zstd = out_dir.0.join("stream_z.rulb");
    pack_store_dir_to_bundle(&src_dir.0, &out_raw).unwrap();
    pack_store_dir_to_bundle_zstd(&src_dir.0, &out_zstd).unwrap();

    let got_raw = fs::read(&out_raw).unwrap();
    let want_raw = build_bundle_bytes(expected.clone()).unwrap();
    assert_eq!(
        got_raw, want_raw,
        "streaming pack raw != build_bundle_bytes across 64 KiB/SHA boundaries"
    );

    let got_z = fs::read(&out_zstd).unwrap();
    let want_z = build_bundle_bytes_zstd(expected).unwrap();
    assert_eq!(
        got_z, want_z,
        "streaming pack zstd != build_bundle_bytes_zstd across 64 KiB/SHA boundaries"
    );

    // Only the two final bundles should exist in out_dir (no leftover .tmp-* files).
    let mut out_files: Vec<String> = fs::read_dir(&out_dir.0)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
        .collect();
    out_files.sort();
    assert_eq!(out_files, vec!["stream.rulb", "stream_z.rulb"]);

    // NIST FIPS 180-4 2-block SHA-256 vector.
    assert_eq!(
        sha256_bytes(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
        [
            0x24, 0x8d, 0x6a, 0x61, 0xd2, 0x06, 0x38, 0xb8, 0xe5, 0xc0, 0x26, 0x93, 0x0c, 0x3e,
            0x60, 0x39, 0xa3, 0x3c, 0xe4, 0x59, 0x64, 0xff, 0x21, 0x67, 0xf6, 0xec, 0xed, 0xd4,
            0x19, 0xdb, 0x06, 0xc1
        ]
    );
}

#[test]
fn redteam_rulb1_streaming_determinism_and_bitflip_tamper_before_zstd() {
    let dir_a = TempDir::new("bundle-a");
    let dir_b = TempDir::new("bundle-b");
    let out_a = dir_a.0.join("out_a.rulb");
    let out_b = dir_a.0.join("out_b.rulb");
    let out_az = dir_a.0.join("out_az.rulb");
    let out_bz = dir_a.0.join("out_bz.rulb");

    let mut rng = Rng(0x55AA_33CC_F0F0_0F0Fu64);
    let manifest = b"epoch 1\ntable 1 t\n".to_vec();
    let empty_col = Vec::new();
    let comp_col = vec![b'A'; 4096]; // highly compressible -> zstd path
    let mut rand_vec = vec![0u8; 512]; // incompressible -> size-gate keeps raw
    rng.fill_bytes(&mut rand_vec);
    let dict = b"alpha\0beta\0gamma\0alpha\0beta\0gamma\0".repeat(32);

    let files = [
        ("MANIFEST", BundleEntryKind::Manifest, &manifest),
        ("t1_c0_e1.ccol", BundleEntryKind::ColumnData, &comp_col),
        ("t1_c1_e1.col", BundleEntryKind::ColumnData, &empty_col),
        ("t1_c2_e1.vec", BundleEntryKind::VectorData, &rand_vec),
        ("t1_c3_e1.dict", BundleEntryKind::Dictionary, &dict),
    ];

    // Write files in forward order in dir_a and reverse order in dir_b, plus ignored artifacts.
    for (name, _, data) in &files {
        fs::write(dir_a.0.join(name), data).unwrap();
    }
    fs::write(dir_a.0.join("t1_c0_e2.ccol.tmp-123-4"), b"stale-tmp").unwrap();
    fs::write(dir_a.0.join("README.txt"), b"ignored-other").unwrap();
    fs::create_dir(dir_a.0.join("nested")).unwrap();

    for (name, _, data) in files.iter().rev() {
        fs::write(dir_b.0.join(name), data).unwrap();
    }

    let meta_a = pack_store_dir_to_bundle(&dir_a.0, &out_a).unwrap();
    let meta_b = pack_store_dir_to_bundle(&dir_b.0, &out_b).unwrap();
    let bytes_a = fs::read(&out_a).unwrap();
    let bytes_b = fs::read(&out_b).unwrap();
    assert_eq!(
        bytes_a, bytes_b,
        "raw RULB1 writer must be byte-deterministic"
    );
    assert_eq!(meta_a, meta_b);

    // Must equal independent in-memory build_bundle_bytes output byte-for-byte.
    let oracle_raw = build_bundle_bytes(
        files
            .iter()
            .map(|(n, k, d)| ((*n).to_string(), *k, (*d).clone()))
            .collect(),
    )
    .unwrap();
    assert_eq!(
        bytes_a, oracle_raw,
        "pack_store_dir_to_bundle != build_bundle_bytes"
    );

    let meta_az = pack_store_dir_to_bundle_zstd(&dir_a.0, &out_az).unwrap();
    let meta_bz = pack_store_dir_to_bundle_zstd(&dir_b.0, &out_bz).unwrap();
    let bytes_az = fs::read(&out_az).unwrap();
    let bytes_bz = fs::read(&out_bz).unwrap();
    assert_eq!(
        bytes_az, bytes_bz,
        "zstd RULB1 writer must be byte-deterministic"
    );
    assert_eq!(meta_az, meta_bz);

    let oracle_zstd = build_bundle_bytes_zstd(
        files
            .iter()
            .map(|(n, k, d)| ((*n).to_string(), *k, (*d).clone()))
            .collect(),
    )
    .unwrap();
    assert_eq!(
        bytes_az, oracle_zstd,
        "pack_store_dir_to_bundle_zstd != build_bundle_bytes_zstd"
    );

    // Verify zstd compressed entries actually round-trip cleanly and incompressible stayed raw.
    let view_z = BundleView::open(&bytes_az).unwrap();
    assert!(view_z.entry("t1_c0_e1.ccol").unwrap().kind.is_zstd());
    assert!(!view_z.entry("t1_c2_e1.vec").unwrap().kind.is_zstd());
    for (name, _, orig) in &files {
        let decoded = view_z.read_verified_decoded_entry(name).unwrap();
        assert_eq!(&decoded, *orig, "decoded mismatch for {name}");
    }

    // Empty dir produces valid 0-entry RULB1 deterministically.
    let empty_dir = TempDir::new("bundle-empty");
    let empty_out = empty_dir.0.join("empty.rulb");
    let empty_entries = pack_store_dir_to_bundle_zstd(&empty_dir.0, &empty_out).unwrap();
    assert!(empty_entries.is_empty());
    let empty_bytes = fs::read(&empty_out).unwrap();
    assert_eq!(empty_bytes, build_bundle_bytes(vec![]).unwrap());
    assert_eq!(BundleView::open(&empty_bytes).unwrap().entry_count(), 0);

    // Exhaustive single-bit flip tamper rejection across EVERY byte of the zstd RULB1 bundle
    // (including raw_len zstd header bytes, zstd frame, index bytes, sha256, index_len, magic).
    // Tampering a zstd entry's payload/header MUST return EntryDigestMismatch BEFORE zstd decode!
    let ccol_entry = view_z.entry("t1_c0_e1.ccol").unwrap().clone();
    let ccol_start = ccol_entry.offset as usize;
    let ccol_end = ccol_start + ccol_entry.len as usize;
    let index_start = bytes_az.len()
        - BUNDLE_TRAILER_LEN
        - usize::try_from(u64::from_le_bytes(
            bytes_az[bytes_az.len() - 16..bytes_az.len() - 8]
                .try_into()
                .unwrap(),
        ))
        .unwrap();

    for byte_idx in 0..bytes_az.len() {
        let mut tampered = bytes_az.clone();
        tampered[byte_idx] ^= 0x80; // flip MSB (turns zstd raw_len header into >= 2^63 zip-bomb!)
        if byte_idx >= index_start {
            assert!(
                BundleView::open(&tampered).is_err(),
                "bit flip in index/trailer byte {byte_idx} accepted"
            );
            assert!(
                RangeBundleClient::open(SliceBundleRangeSource::new(&tampered)).is_err(),
                "RangeBundleClient accepted tampered byte {byte_idx}"
            );
        } else {
            let v = BundleView::open(&tampered).unwrap();
            assert!(
                v.verify_all().is_err(),
                "verify_all accepted tampered payload byte {byte_idx}"
            );
            if byte_idx >= ccol_start && byte_idx < ccol_end {
                let err = v.read_verified_decoded_entry("t1_c0_e1.ccol");
                assert_eq!(
                    err,
                    Err(BundleError::EntryDigestMismatch {
                        name: "t1_c0_e1.ccol".to_string()
                    }),
                    "byte {byte_idx} inside zstd entry must fail SHA-256 BEFORE zstd decode"
                );
                let rc = RangeBundleClient::open(SliceBundleRangeSource::new(&tampered)).unwrap();
                assert_eq!(
                    rc.read_verified_decoded_entry("t1_c0_e1.ccol"),
                    Err(BundleError::EntryDigestMismatch {
                        name: "t1_c0_e1.ccol".to_string()
                    }),
                    "RangeBundleClient byte {byte_idx} must fail SHA-256 BEFORE zstd decode"
                );
            }
        }
    }

    // Check RULP2 inside RULB1 via RangeBundleClient.
    let prune = vec![SubGroupPruneEntryV2::build(
        "t1_c0_e1.ccol",
        "k",
        0,
        [b"hit".as_slice()],
        8,
    )];
    let bundle_p2 = build_bundle_with_prune_meta_v2(
        vec![(
            "t1_c0_e1.ccol".into(),
            BundleEntryKind::ColumnData,
            comp_col.clone(),
        )],
        &prune,
    )
    .unwrap();
    let mut rc = RangeBundleClient::open(SliceBundleRangeSource::new(&bundle_p2)).unwrap();
    assert_eq!(
        rc.prune_entries_for_key("k", b"hit").unwrap(),
        vec!["t1_c0_e1.ccol"]
    );
    assert!(
        rc.load_prune_index().is_err(),
        "V1 loader must reject RULP2"
    );
    assert_eq!(rc.load_prune_index_v2().unwrap().len(), 1);
    assert!(rc.entry(PRUNE_INDEX_ENTRY).is_some());
}

#[test]
fn redteam_rulb1_zip_bomb_and_corrupt_signed_zstd_guards() {
    // 1. Honestly signed (valid SHA-256) zstd entry declaring > MAX_DECOMPRESSED_ENTRY_BYTES.
    for declared in [
        (MAX_DECOMPRESSED_ENTRY_BYTES as u64) + 1,
        u64::MAX,
        1u64 << 62,
    ] {
        let mut fake = Vec::with_capacity(16);
        fake.extend_from_slice(&declared.to_le_bytes());
        fake.extend_from_slice(b"not-real");
        let bundle = build_bundle_bytes(vec![(
            "bomb.ccol".into(),
            BundleEntryKind::ColumnDataZstd,
            fake,
        )])
        .unwrap();
        let view = BundleView::open(&bundle).unwrap();
        let err = view.read_verified_decoded_entry("bomb.ccol");
        assert!(
            matches!(
                err,
                Err(BundleError::DecompressedSizeLimit { raw_len, .. }) if raw_len == declared
            ),
            "declared={declared} expected DecompressedSizeLimit, got {err:?}"
        );
        let rc = RangeBundleClient::open(SliceBundleRangeSource::new(&bundle)).unwrap();
        assert!(matches!(
            rc.read_verified_decoded_entry("bomb.ccol"),
            Err(BundleError::DecompressedSizeLimit { .. })
        ));
    }

    // 2. Custom explicit limit (16 B) rejects 17-byte real compressed entry.
    let small_payload = vec![b'Z'; 64];
    let zbundle = build_bundle_bytes_zstd(vec![(
        "small.ccol".into(),
        BundleEntryKind::ColumnData,
        small_payload,
    )])
    .unwrap();
    let vz = BundleView::open(&zbundle).unwrap();
    assert!(matches!(
        vz.read_verified_decoded_entry_with_limit("small.ccol", 63),
        Err(BundleError::DecompressedSizeLimit {
            raw_len: 64,
            limit: 63,
            ..
        })
    ));
    assert_eq!(
        vz.read_verified_decoded_entry_with_limit("small.ccol", 64)
            .unwrap()
            .len(),
        64
    );

    // 3. Truncated zstd header (< 8 B) and corrupt zstd frame with honest SHA-256.
    let trunc_bundle = build_bundle_bytes(vec![(
        "trunc.ccol".into(),
        BundleEntryKind::ColumnDataZstd,
        vec![1, 2, 3],
    )])
    .unwrap();
    assert!(matches!(
        BundleView::open(&trunc_bundle)
            .unwrap()
            .read_verified_decoded_entry("trunc.ccol"),
        Err(BundleError::DecompressFailed { .. })
    ));

    let mut bad_frame = 32u64.to_le_bytes().to_vec();
    bad_frame.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF, 0x00, 0x01]);
    let corrupt_bundle = build_bundle_bytes(vec![(
        "corrupt.ccol".into(),
        BundleEntryKind::ColumnDataZstd,
        bad_frame,
    )])
    .unwrap();
    assert!(matches!(
        BundleView::open(&corrupt_bundle)
            .unwrap()
            .read_verified_decoded_entry("corrupt.ccol"),
        Err(BundleError::DecompressFailed { .. })
    ));

    // 4. Short trailer / bad magic / NIST SHA-256 sanity.
    assert!(matches!(BundleView::open(&[]), Err(BundleError::Truncated)));
    assert!(matches!(
        BundleView::open(&[0u8; BUNDLE_TRAILER_LEN - 1]),
        Err(BundleError::Truncated)
    ));
    let mut bad = vec![0u8; BUNDLE_TRAILER_LEN];
    bad[40..48].copy_from_slice(b"RULB2\0\0\0");
    assert_ne!(&bad[40..48], BUNDLE_MAGIC);
    assert!(matches!(BundleView::open(&bad), Err(BundleError::BadMagic)));

    assert_eq!(
        sha256_bytes(b""),
        [
            0xe3, 0xb0, 0xc4, 0x42, 0x98, 0xfc, 0x1c, 0x14, 0x9a, 0xfb, 0xf4, 0xc8, 0x99, 0x6f,
            0xb9, 0x24, 0x27, 0xae, 0x41, 0xe4, 0x64, 0x9b, 0x93, 0x4c, 0xa4, 0x95, 0x99, 0x1b,
            0x78, 0x52, 0xb8, 0x55
        ]
    );
    assert_eq!(
        sha256_bytes(b"abc"),
        [
            0xba, 0x78, 0x16, 0xbf, 0x8f, 0x01, 0xcf, 0xea, 0x41, 0x41, 0x40, 0xde, 0x5d, 0xae,
            0x22, 0x23, 0xb0, 0x03, 0x61, 0xa3, 0x96, 0x17, 0x7a, 0x9c, 0xb4, 0x10, 0xff, 0x61,
            0xf2, 0x00, 0x15, 0xad
        ]
    );
}

fn oracle_legacy_rulp2_hash(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h = h.wrapping_add(0x9e37_79b9_7f4a_7c15);
    h = (h ^ (h >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h = (h ^ (h >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    h ^ (h >> 31)
}

#[test]
fn redteam_rulp2_legacy_compat_vs_rulp3_roundtrip_and_zero_fn() {
    let mut rng = Rng(0x1234_5678_9ABC_DEF0u64);
    let mut keys: Vec<Vec<u8>> = vec![vec![], vec![0], vec![0, 0], vec![0xFF; 33]];
    for &len in &[1usize, 3, 7, 8, 9, 15, 16, 31, 32, 64, 128, 1024] {
        for _ in 0..8 {
            let mut k = vec![0u8; len];
            rng.fill_bytes(&mut k);
            keys.push(k);
        }
    }

    // 1. Legacy RULP2 hash MUST match v0.5.0 splitmix64(fnv1a_64) oracle bit-for-bit,
    //    and a RULP2 filter built strictly from the v0.5.0 oracle has ZERO false negatives.
    let mut legacy_sbbf = SplitBlockBloom::for_items(keys.len());
    for k in &keys {
        let want_h = oracle_legacy_rulp2_hash(k);
        assert_eq!(
            SplitBlockBloom::hash_bytes(k),
            want_h,
            "RULP2 hash drift at len={}",
            k.len()
        );
        legacy_sbbf.insert_hash(want_h);
    }
    let key_refs: Vec<&[u8]> = keys.iter().map(Vec::as_slice).collect();
    let v2_entry =
        SubGroupPruneEntryV2::build("part0.ccol", "pk", 0, key_refs.iter().copied(), keys.len());
    assert_eq!(
        v2_entry.bloom.as_bytes(),
        legacy_sbbf.as_bytes(),
        "RULP2 entry diverged from v0.5.0 oracle"
    );
    for k in &keys {
        assert!(
            v2_entry.may_contain_key(k),
            "RULP2 false negative len={}",
            k.len()
        );
    }

    // 2. RULP3 entry roundtrip, magic check, truncation rejection, and strict cross-rejection.
    let v3_entry =
        SubGroupPruneEntryV3::build("part0.ccol", "pk", 0, key_refs.iter().copied(), keys.len());
    let enc_v2 = encode_prune_index_v2(std::slice::from_ref(&v2_entry));
    let enc_v3 = encode_prune_index_v3(std::slice::from_ref(&v3_entry));
    assert_eq!(&enc_v2[..8], PRUNE_INDEX_V2_MAGIC);
    assert_eq!(&enc_v3[..8], PRUNE_INDEX_V3_MAGIC);

    for cut in 0..enc_v3.len() {
        assert!(
            decode_prune_index_v3(&enc_v3[..cut]).is_err(),
            "truncated RULP3 accepted at {cut}"
        );
        assert!(
            decode_prune_index_any(&enc_v3[..cut]).is_err(),
            "truncated RULP3 (any) accepted at {cut}"
        );
    }
    assert_eq!(
        decode_prune_index_v3(&enc_v3).unwrap(),
        vec![v3_entry.clone()]
    );
    assert!(matches!(
        decode_prune_index_any(&enc_v3).unwrap(),
        PruneIndex::V3(_)
    ));

    assert!(
        decode_prune_index(&enc_v3).is_err(),
        "V1 decoder must reject RULP3"
    );
    assert!(
        decode_prune_index_v2(&enc_v3).is_err(),
        "V2 decoder must reject RULP3"
    );
    assert!(
        decode_prune_index_v3(&enc_v2).is_err(),
        "V3 decoder must reject RULP2"
    );

    // RULP3 bundle roundtrip (raw + zstd) via RangeBundleClient.
    let payload = vec![b'R'; 2048];
    for zstd in [false, true] {
        let bundle = if zstd {
            build_bundle_with_prune_meta_v3_zstd(
                vec![(
                    "part0.ccol".into(),
                    BundleEntryKind::ColumnData,
                    payload.clone(),
                )],
                std::slice::from_ref(&v3_entry),
            )
            .unwrap()
        } else {
            build_bundle_with_prune_meta_v3(
                vec![(
                    "part0.ccol".into(),
                    BundleEntryKind::ColumnData,
                    payload.clone(),
                )],
                std::slice::from_ref(&v3_entry),
            )
            .unwrap()
        };
        let mut rc = RangeBundleClient::open(SliceBundleRangeSource::new(&bundle)).unwrap();
        assert!(
            rc.load_prune_index().is_err(),
            "V1 loader must reject RULP3"
        );
        assert!(
            rc.load_prune_index_v2().is_err(),
            "V2 loader must reject RULP3"
        );
        assert_eq!(
            rc.load_prune_index_v3().unwrap(),
            std::slice::from_ref(&v3_entry)
        );
        for k in &keys {
            assert_eq!(
                rc.prune_entries_for_key("pk", k).unwrap(),
                vec!["part0.ccol"],
                "RULP3 RangeBundleClient false negative len={}",
                k.len()
            );
        }
        assert_eq!(
            rc.read_verified_decoded_entry("part0.ccol").unwrap(),
            payload
        );
    }

    // 3. RULP3 hash quality check: 10k keys zero FN + FPR <= 1.5%.
    let mut sbbf3 = SplitBlockBloom::for_items(10_000);
    for i in 0u64..10_000 {
        sbbf3.insert_bytes_v3(&i.to_le_bytes());
    }
    for i in 0u64..10_000 {
        assert!(
            sbbf3.may_contain_bytes_v3(&i.to_le_bytes()),
            "RULP3 FN at key {i}"
        );
    }
    let fp3 = (10_000u64..20_000)
        .filter(|i| sbbf3.may_contain_bytes_v3(&i.to_le_bytes()))
        .count();
    assert!(
        fp3 <= 150,
        "RULP3 FPR regression at 10k: {fp3}/10000 (>1.5%)"
    );
}
