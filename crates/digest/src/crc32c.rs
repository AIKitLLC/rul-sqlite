//! Pure-Rust Castagnoli CRC32C (polynomial `0x82F6_3B78`, 0 external crates, 0 `unsafe`).

/// Reflected Castagnoli polynomial used by RFC 3720 / iSCSI / Parquet / LevelDB.
const CRC32C_POLY: u32 = 0x82F6_3B78;

/// Compile-time slice-by-8 lookup tables (8 KiB `.rodata`, zero runtime init).
const CRC32C_TABLES: [[u32; 256]; 8] = {
    let mut t = [[0u32; 256]; 8];
    let mut i = 0;
    while i < 256 {
        let mut crc = i as u32;
        let mut j = 0;
        while j < 8 {
            crc = if (crc & 1) != 0 {
                (crc >> 1) ^ CRC32C_POLY
            } else {
                crc >> 1
            };
            j += 1;
        }
        t[0][i] = crc;
        i += 1;
    }
    let mut k = 1;
    while k < 8 {
        let mut i = 0;
        while i < 256 {
            let prev = t[k - 1][i];
            t[k][i] = (prev >> 8) ^ t[0][(prev & 0xff) as usize];
            i += 1;
        }
        k += 1;
    }
    t
};

/// Advances raw (un-inverted) CRC32C by one zero byte.
const fn crc32c_step_zero_byte(mut crc: u32) -> u32 {
    let mut i = 0;
    while i < 8 {
        crc = if (crc & 1) != 0 {
            (crc >> 1) ^ CRC32C_POLY
        } else {
            crc >> 1
        };
        i += 1;
    }
    crc
}

/// Branchless GF(2) 32×32 matrix-vector multiply.
#[inline(always)]
const fn gf2_mat_vec(mat: &[u32; 32], mut v: u32) -> u32 {
    let mut sum = 0u32;
    let mut i = 0;
    while i < 32 {
        sum ^= mat[i] & 0u32.wrapping_sub(v & 1);
        v >>= 1;
        i += 1;
    }
    sum
}

const fn gf2_mat_square(mat: &[u32; 32]) -> [u32; 32] {
    let mut out = [0u32; 32];
    let mut i = 0;
    while i < 32 {
        out[i] = gf2_mat_vec(mat, mat[i]);
        i += 1;
    }
    out
}

/// `CRC32C_SHIFT_POW2[k]` advances raw CRC32C by `1 << k` zero bytes (4 KiB `.rodata`).
const CRC32C_SHIFT_POW2: [[u32; 32]; 32] = {
    let mut mats = [[0u32; 32]; 32];
    let mut i = 0;
    while i < 32 {
        mats[0][i] = crc32c_step_zero_byte(1u32 << i);
        i += 1;
    }
    let mut k = 1;
    while k < 32 {
        mats[k] = gf2_mat_square(&mats[k - 1]);
        k += 1;
    }
    mats
};

/// Byte-sliced table advancing raw CRC32C by exactly 64 zero bytes (4 KiB `.rodata`).
const CRC32C_SHIFT_64: [[u32; 256]; 4] = {
    let m64 = &CRC32C_SHIFT_POW2[6];
    let mut t = [[0u32; 256]; 4];
    let mut lane = 0;
    while lane < 4 {
        let mut b = 0;
        while b < 256 {
            t[lane][b] = gf2_mat_vec(m64, (b as u32) << (lane * 8));
            b += 1;
        }
        lane += 1;
    }
    t
};

#[inline(always)]
fn crc32c_step8(crc: u32, chunk: &[u8; 8]) -> u32 {
    let w = u64::from_le_bytes(*chunk);
    let lo = (w as u32) ^ crc;
    let hi = (w >> 32) as u32;
    CRC32C_TABLES[7][(lo & 0xff) as usize]
        ^ CRC32C_TABLES[6][((lo >> 8) & 0xff) as usize]
        ^ CRC32C_TABLES[5][((lo >> 16) & 0xff) as usize]
        ^ CRC32C_TABLES[4][((lo >> 24) & 0xff) as usize]
        ^ CRC32C_TABLES[3][(hi & 0xff) as usize]
        ^ CRC32C_TABLES[2][((hi >> 8) & 0xff) as usize]
        ^ CRC32C_TABLES[1][((hi >> 16) & 0xff) as usize]
        ^ CRC32C_TABLES[0][((hi >> 24) & 0xff) as usize]
}

#[inline(always)]
fn crc32c_shift_64(crc: u32) -> u32 {
    CRC32C_SHIFT_64[0][(crc & 0xff) as usize]
        ^ CRC32C_SHIFT_64[1][((crc >> 8) & 0xff) as usize]
        ^ CRC32C_SHIFT_64[2][((crc >> 16) & 0xff) as usize]
        ^ CRC32C_SHIFT_64[3][((crc >> 24) & 0xff) as usize]
}

/// Incrementally updates a Castagnoli CRC32C checksum (polynomial `0x82F6_3B78`).
///
/// Uses 4-way parallel slice-by-8 streams with compile-time GF(2) power-of-2
/// folding for slices `>= 256` bytes (zero `unsafe`, WASM-safe).
/// Pass `0` as the initial `crc`. Intended for fast **local** tile/entry integrity
/// checks only; remote `RULB1` verification keeps FIPS 180-4 [`crate::sha256_bytes`] mandatory.
#[inline]
pub fn crc32c_update(mut crc: u32, mut data: &[u8]) -> u32 {
    crc = !crc;
    while data.len() >= 256 {
        let tz = (data.len() / 4).ilog2().min(31) as usize;
        let stripe_bytes = 1usize << tz;
        let (s0, rest) = data.split_at(stripe_bytes);
        let (s1, rest) = rest.split_at(stripe_bytes);
        let (s2, rest) = rest.split_at(stripe_bytes);
        let (s3, tail) = rest.split_at(stripe_bytes);
        let (c0_chunks, _) = s0.as_chunks::<8>();
        let (c1_chunks, _) = s1.as_chunks::<8>();
        let (c2_chunks, _) = s2.as_chunks::<8>();
        let (c3_chunks, _) = s3.as_chunks::<8>();
        let mut c0 = crc;
        let mut c1 = 0u32;
        let mut c2 = 0u32;
        let mut c3 = 0u32;
        for (((b0, b1), b2), b3) in c0_chunks
            .iter()
            .zip(c1_chunks)
            .zip(c2_chunks)
            .zip(c3_chunks)
        {
            c0 = crc32c_step8(c0, b0);
            c1 = crc32c_step8(c1, b1);
            c2 = crc32c_step8(c2, b2);
            c3 = crc32c_step8(c3, b3);
        }
        if tz == 6 {
            crc = crc32c_shift_64(crc32c_shift_64(crc32c_shift_64(c0) ^ c1) ^ c2) ^ c3;
        } else {
            let mat = &CRC32C_SHIFT_POW2[tz];
            let mut acc = gf2_mat_vec(mat, c0) ^ c1;
            acc = gf2_mat_vec(mat, acc) ^ c2;
            crc = gf2_mat_vec(mat, acc) ^ c3;
        }
        data = tail;
    }
    let (chunks, tail) = data.as_chunks::<8>();
    for chunk in chunks {
        crc = crc32c_step8(crc, chunk);
    }
    for &b in tail {
        crc = (crc >> 8) ^ CRC32C_TABLES[0][((crc ^ u32::from(b)) & 0xff) as usize];
    }
    !crc
}

/// Computes the Castagnoli CRC32C checksum (polynomial `0x82F6_3B78`) of `data`.
///
/// Pure Rust, zero external crates, zero `unsafe`, WASM-safe.
/// Intended for fast **local** tile/entry integrity checks only; remote `RULB1`
/// verification keeps FIPS 180-4 [`crate::sha256_bytes`] mandatory.
#[inline]
pub fn crc32c_bytes(data: &[u8]) -> u32 {
    crc32c_update(0, data)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn crc32c_bitwise_ref(seed: u32, data: &[u8]) -> u32 {
        let mut crc = !seed;
        for &b in data {
            crc ^= u32::from(b);
            for _ in 0..8 {
                crc = if (crc & 1) != 0 {
                    (crc >> 1) ^ CRC32C_POLY
                } else {
                    crc >> 1
                };
            }
        }
        !crc
    }

    #[test]
    fn crc32c_matches_rfc3720_vectors_incremental_and_unaligned() {
        assert_eq!(crc32c_bytes(b""), 0x0000_0000);
        assert_eq!(crc32c_bytes(b"123456789"), 0xe306_9283);

        // RFC 3720 Appendix B.4 test vectors.
        assert_eq!(crc32c_bytes(&[0x00u8; 32]), 0x8a91_36aa);
        assert_eq!(crc32c_bytes(&[0xffu8; 32]), 0x62a8_ab43);
        let asc: Vec<u8> = (0u8..32).collect();
        assert_eq!(crc32c_bytes(&asc), 0x46dd_794e);
        let desc: Vec<u8> = (0u8..32).rev().collect();
        assert_eq!(crc32c_bytes(&desc), 0x113f_db5c);
        let iscsi: [u8; 48] = [
            0x01, 0xc0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x14, 0x00, 0x00, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x00, 0x14,
            0x00, 0x00, 0x00, 0x18, 0x28, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        ];
        assert_eq!(crc32c_bytes(&iscsi), 0xd996_3a56);

        // Aligned & unaligned offsets across lengths 0..130 match bit-by-bit reference.
        let data: Vec<u8> = (0u8..160)
            .map(|i| i.wrapping_mul(37).wrapping_add(13))
            .collect();
        for offset in 0..8 {
            for len in 0..130 {
                let slice = &data[offset..offset + len];
                assert_eq!(
                    crc32c_bytes(slice),
                    crc32c_bitwise_ref(0, slice),
                    "mismatch at offset={offset} len={len}"
                );
            }
        }

        // Incremental crc32c_update matches one-shot across every split point.
        let full = crc32c_bytes(&data[..129]);
        for split in 0..=129 {
            let inc = crc32c_update(crc32c_update(0, &data[..split]), &data[split..129]);
            assert_eq!(inc, full, "incremental mismatch at split={split}");
        }
        // Multi-chunk streaming (1, 3, 7, 8, 9, 17-byte chunks).
        for step in [1usize, 3, 7, 8, 9, 17] {
            let mut crc = 0u32;
            for chunk in data[..129].chunks(step) {
                crc = crc32c_update(crc, chunk);
            }
            assert_eq!(crc, full, "chunked mismatch at step={step}");
        }

        // Large / parallel-stripe boundary lengths & unaligned offsets match bitwise ref.
        let big: Vec<u8> = (0..1041usize)
            .map(|i| (i.wrapping_mul(131).wrapping_add(17)) as u8)
            .collect();
        for len in [255usize, 256, 257, 300, 511, 512, 513, 1023, 1024, 1025] {
            for offset in 0..16 {
                let slice = &big[offset..offset + len];
                assert_eq!(
                    crc32c_bytes(slice),
                    crc32c_bitwise_ref(0, slice),
                    "parallel mismatch at offset={offset} len={len}"
                );
            }
        }
        // Seeded updates across stripe boundaries.
        for &seed in &[0u32, 1, 0xDEAD_BEEF, 0xFFFF_FFFF] {
            for &len in &[0usize, 1, 63, 64, 255, 256, 257, 512, 1025] {
                assert_eq!(
                    crc32c_update(seed, &big[..len]),
                    crc32c_bitwise_ref(seed, &big[..len]),
                    "seeded mismatch seed={seed:#x} len={len}"
                );
            }
        }
        let big_full = crc32c_bytes(&big[..1025]);
        for split in [0usize, 1, 63, 64, 65, 255, 256, 257, 512, 768, 1024, 1025] {
            let inc = crc32c_update(crc32c_update(0, &big[..split]), &big[split..1025]);
            assert_eq!(inc, big_full, "big incremental mismatch at split={split}");
        }
    }
}
