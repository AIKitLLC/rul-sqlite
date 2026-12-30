//! Regression tests for Telegram-inspired bundle durability and single-frame
//! zstd pre-allocation validation:
//! - `tdlib/td` `tddb/td/db/binlog/Binlog.cpp:746-765` (sync before rename)
//! - `cocoon/scripts/build-model:152-164` (deterministic atomic publish)
//! - `Loom/rust/audio-payload/src/lib.rs:103-112` (`try_reserve_exact` + strict
//!   header checks before payload allocation)

use std::alloc::{GlobalAlloc, Layout, System};
use std::fs;
use std::sync::atomic::{AtomicUsize, Ordering};

use rulite_store::{
    build_bundle_bytes, pack_store_dir_to_bundle_with_config, BundleEntryKind, BundleError,
    BundleView, CompressionConfig,
};

struct CountingAlloc;

static ALLOC_BYTES: AtomicUsize = AtomicUsize::new(0);
static ALLOC_MAX_SINGLE: AtomicUsize = AtomicUsize::new(0);

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let size = layout.size();
        ALLOC_BYTES.fetch_add(size, Ordering::Relaxed);
        let mut prev = ALLOC_MAX_SINGLE.load(Ordering::Relaxed);
        while size > prev {
            match ALLOC_MAX_SINGLE.compare_exchange_weak(
                prev,
                size,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(cur) => prev = cur,
            }
        }
        System.alloc(layout)
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        System.dealloc(ptr, layout)
    }
}

fn reset_alloc_counters() {
    ALLOC_BYTES.store(0, Ordering::SeqCst);
    ALLOC_MAX_SINGLE.store(0, Ordering::SeqCst);
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn single_frame_zstd_rejects_forged_raw_len_without_allocating_payload() {
    // 64 MiB forged header wrapping a tiny valid zstd frame for b"tiny".
    const FORGED_RAW_LEN: u64 = 64 * 1024 * 1024;
    let z = rulite_columns::codec::zstd_compress_bytes(b"tiny");
    let mut payload = Vec::with_capacity(8 + z.len());
    payload.extend_from_slice(&FORGED_RAW_LEN.to_le_bytes());
    payload.extend_from_slice(&z);

    let bundle = build_bundle_bytes(vec![(
        "bomb.dict".into(),
        BundleEntryKind::DictionaryZstd,
        payload,
    )])
    .unwrap();
    let view = BundleView::open(&bundle).unwrap();

    // Warm up thread-local state once before measuring.
    let _ = rulite_columns::codec::zstd_compress_bytes(b"warmup");
    reset_alloc_counters();
    let err = view.read_verified_decoded_entry("bomb.dict").unwrap_err();
    let max_single = ALLOC_MAX_SINGLE.load(Ordering::SeqCst);
    let total_bytes = ALLOC_BYTES.load(Ordering::SeqCst);

    assert!(
        matches!(err, BundleError::DecompressFailed { .. }),
        "expected DecompressFailed, got {err:?}"
    );
    assert!(
        max_single < 1024 * 1024,
        "forged 64 MiB single-frame raw_len allocated {max_single} B (total {total_bytes} B) before failing"
    );
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn single_frame_zstd_rejects_trailing_and_skippable_frames() {
    // 1. Valid frame followed by trailing garbage bytes.
    let plain = b"hello world hello world";
    let mut trailing = Vec::new();
    trailing.extend_from_slice(&(plain.len() as u64).to_le_bytes());
    trailing.extend_from_slice(&rulite_columns::codec::zstd_compress_bytes(plain));
    trailing.extend_from_slice(&[0xde, 0xad, 0xbe, 0xef]);

    let b1 = build_bundle_bytes(vec![(
        "trailing.dict".into(),
        BundleEntryKind::DictionaryZstd,
        trailing,
    )])
    .unwrap();
    assert!(
        matches!(
            BundleView::open(&b1)
                .unwrap()
                .read_verified_decoded_entry("trailing.dict"),
            Err(BundleError::DecompressFailed { .. })
        ),
        "trailing bytes after valid single zstd frame must fail closed"
    );

    // 2. Concatenated second valid zstd frame claiming only first frame's length.
    let z_part = rulite_columns::codec::zstd_compress_bytes(plain);
    let mut concat = Vec::new();
    concat.extend_from_slice(&(plain.len() as u64).to_le_bytes());
    concat.extend_from_slice(&z_part);
    concat.extend_from_slice(&z_part);

    let b2 = build_bundle_bytes(vec![(
        "concat.dict".into(),
        BundleEntryKind::DictionaryZstd,
        concat,
    )])
    .unwrap();
    assert!(
        matches!(
            BundleView::open(&b2)
                .unwrap()
                .read_verified_decoded_entry("concat.dict"),
            Err(BundleError::DecompressFailed { .. })
        ),
        "concatenated zstd frame must fail closed"
    );

    // 3. RFC 8878 skippable frame (magic 0x184D2A50, length 4, payload 0).
    let mut skippable = Vec::new();
    skippable.extend_from_slice(&0u64.to_le_bytes());
    skippable.extend_from_slice(&0x184D_2A50u32.to_le_bytes());
    skippable.extend_from_slice(&4u32.to_le_bytes());
    skippable.extend_from_slice(&[0u8; 4]);

    let b3 = build_bundle_bytes(vec![(
        "skip.dict".into(),
        BundleEntryKind::DictionaryZstd,
        skippable,
    )])
    .unwrap();
    assert!(
        matches!(
            BundleView::open(&b3)
                .unwrap()
                .read_verified_decoded_entry("skip.dict"),
            Err(BundleError::DecompressFailed { .. })
        ),
        "skippable zstd frame must fail closed"
    );
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn single_frame_zstd_valid_empty_and_repeated_roundtrip() {
    let empty_z = rulite_columns::codec::zstd_compress_bytes(b"");
    let mut empty_payload = Vec::with_capacity(8 + empty_z.len());
    empty_payload.extend_from_slice(&0u64.to_le_bytes());
    empty_payload.extend_from_slice(&empty_z);

    let repeated = b"telegram-oss-inspired durability & prealloc ".repeat(256);
    let rep_z = rulite_columns::codec::zstd_compress_bytes(&repeated);
    let mut rep_payload = Vec::with_capacity(8 + rep_z.len());
    rep_payload.extend_from_slice(&(repeated.len() as u64).to_le_bytes());
    rep_payload.extend_from_slice(&rep_z);

    let bundle = build_bundle_bytes(vec![
        (
            "empty.dict".into(),
            BundleEntryKind::DictionaryZstd,
            empty_payload,
        ),
        (
            "rep.dict".into(),
            BundleEntryKind::DictionaryZstd,
            rep_payload,
        ),
    ])
    .unwrap();
    let view = BundleView::open(&bundle).unwrap();
    assert_eq!(view.read_verified_decoded_entry("empty.dict").unwrap(), b"");
    assert_eq!(
        view.read_verified_decoded_entry("rep.dict").unwrap(),
        repeated
    );
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn pack_and_unpack_roundtrip_overwrite_and_clean_tmp_files() {
    let base = std::env::temp_dir().join(format!(
        "rulite_bundle_durable_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let src_dir = base.join("src");
    let out_dir = base.join("unpacked");
    let bundle_path = base.join("partition.rulb");
    fs::create_dir_all(&src_dir).unwrap();
    fs::write(src_dir.join("MANIFEST"), b"epoch 1\n").unwrap();
    fs::write(
        src_dir.join("t1_c0_e1.dict"),
        b"alpha beta gamma\n".repeat(128),
    )
    .unwrap();
    fs::write(src_dir.join("t1_c1_e1.col"), vec![42u8; 4096]).unwrap();

    // First pack & overwrite pack both succeed and leave no `.tmp-*` artifacts.
    let cfg = CompressionConfig::balanced();
    pack_store_dir_to_bundle_with_config(&src_dir, &bundle_path, &cfg).unwrap();
    pack_store_dir_to_bundle_with_config(&src_dir, &bundle_path, &cfg).unwrap();

    let raw = fs::read(&bundle_path).unwrap();
    let view = BundleView::open(&raw).unwrap();
    assert_eq!(view.unpack_to_dir_parallel(&out_dir, &cfg).unwrap(), 3);
    // Re-unpack overwrites atomically with zero leftover temp files.
    assert_eq!(view.unpack_to_dir_parallel(&out_dir, &cfg).unwrap(), 3);

    assert_eq!(fs::read(out_dir.join("MANIFEST")).unwrap(), b"epoch 1\n");
    assert_eq!(
        fs::read(out_dir.join("t1_c0_e1.dict")).unwrap(),
        b"alpha beta gamma\n".repeat(128)
    );
    assert_eq!(
        fs::read(out_dir.join("t1_c1_e1.col")).unwrap(),
        vec![42u8; 4096]
    );

    for dir in [&base, &out_dir] {
        for e in fs::read_dir(dir).unwrap() {
            let name = e.unwrap().file_name().to_string_lossy().to_string();
            assert!(
                !name.contains(".tmp-"),
                "leftover temp file {name} in {dir:?}"
            );
        }
    }

    // Packing over an existing directory fails cleanly and cleans up temp file.
    let dir_target = base.join("is_a_dir");
    fs::create_dir_all(&dir_target).unwrap();
    assert!(pack_store_dir_to_bundle_with_config(&src_dir, &dir_target, &cfg).is_err());
    for e in fs::read_dir(&base).unwrap() {
        let name = e.unwrap().file_name().to_string_lossy().to_string();
        assert!(
            !name.contains(".tmp-"),
            "leftover temp file {name} after failed pack"
        );
    }

    let _ = fs::remove_dir_all(&base);
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn zstd_decompress_frame_checked_rejects_excessive_window_log() {
    let z = rulite_columns::codec::zstd_compress_bytes(b"window test payload");
    let err = rulite_columns::codec::zstd_decompress_frame_checked(
        &z,
        b"window test payload".len(),
        rulite_columns::codec::ZSTD_MAX_WINDOW_LOG + 1,
    )
    .unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
}
