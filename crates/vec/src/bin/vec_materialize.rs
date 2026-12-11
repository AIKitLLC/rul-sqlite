//! Bench support (issue #102, Slice 1): materialise a bench store
//! at dim 768 by streaming the store's own on-disk formats.
//! Args: <dir> <dim> <n>.
//!
//! WHY THIS EXISTS — measured, not convenience: ingesting 1M×768
//! through the product insert/flush path OOM-kills on this shared
//! VM (6.4 GB cell) inside `rulite-store`'s commit, whose
//! serialisation materialises the whole vector column as one
//! `Vec<u8>` beside the live column (~2× the 2.9 GB column bytes;
//! three attempts, all killed at the flush). The formats are
//! simple and documented in `rulite-store`'s source (`.vec`:
//! "RULV1" + u64 rows + u32 dim + f32 LE row-major; `.col`: u64
//! rows + f64 LE; MANIFEST v4 line format with per-column FNV-1a
//! checksums over the decoded values), so this writer streams
//! byte-identical files in bounded memory. It is a BENCH FIXTURE
//! BUILDER, not a product path: `VecStore::open` verifies every
//! checksum on load, and the bench asserts AFTER search results
//! bit-exact vs the raw frame path — a byte-level mistake fails
//! both. The product insert/flush path is benched end-to-end at
//! 1M×128 (see vec_ingest) and gated at dim 768 by the exact-
//! equality tests at smaller N. The store-side fix (streaming
//! commit writer) is recorded as a follow-up in the bench doc.

use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use rulite_columns::{SplitMix64, EMBED_SEED};

struct Fnv(u64);
impl Fnv {
    fn new() -> Fnv {
        Fnv(0xcbf29ce484222325)
    }
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 ^= b as u64;
            self.0 = self.0.wrapping_mul(0x100000001b3);
        }
    }
}

fn writer(dir: &Path, name: &str) -> BufWriter<std::fs::File> {
    BufWriter::with_capacity(
        1 << 20,
        std::fs::File::create(dir.join(name)).expect("create file"),
    )
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let dir = PathBuf::from(&a[1]);
    let dim: usize = a[2].parse().expect("dim");
    let n: usize = a[3].parse().expect("n");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let epoch = 2u64;
    let rows = n as u64;

    // id_hi: every id is row+1 <= n < 2^32, so hi is all 0.0.
    let mut h_hi = Fnv::new();
    {
        let mut w = writer(&dir, &format!("t1_c0_e{epoch}.col"));
        w.write_all(&rows.to_le_bytes()).unwrap();
        let zero = 0.0f64.to_le_bytes();
        let chunk = vec![0u8; 8 * 8192];
        let mut left = n;
        while left > 0 {
            let take = left.min(8192);
            w.write_all(&chunk[..take * 8]).unwrap();
            for _ in 0..take {
                h_hi.write(&zero);
            }
            left -= take;
        }
        w.flush().unwrap();
    }
    // id_lo: id = row + 1 as f64.
    let mut h_lo = Fnv::new();
    {
        let mut w = writer(&dir, &format!("t1_c1_e{epoch}.col"));
        w.write_all(&rows.to_le_bytes()).unwrap();
        let mut buf = Vec::with_capacity(8 * 8192);
        for i in 0..n {
            buf.extend_from_slice(&((i + 1) as f64).to_le_bytes());
            if buf.len() == 8 * 8192 {
                w.write_all(&buf).unwrap();
                buf.clear();
            }
        }
        w.write_all(&buf).unwrap();
        w.flush().unwrap();
        for i in 0..n {
            h_lo.write(&((i + 1) as f64).to_bits().to_le_bytes());
        }
    }
    // vec: the gen_embeddings stream (splitmix64, EMBED_SEED).
    let mut h_vec = Fnv::new();
    h_vec.write(&(dim as u64).to_le_bytes());
    {
        let mut w = writer(&dir, &format!("t1_c2_e{epoch}.vec"));
        w.write_all(b"RULV1").unwrap();
        w.write_all(&rows.to_le_bytes()).unwrap();
        w.write_all(&(dim as u32).to_le_bytes()).unwrap();
        let mut rng = SplitMix64(EMBED_SEED);
        let mut buf = Vec::with_capacity(4 * 8192);
        for _ in 0..n * dim {
            let u = (rng.next_u64() >> 40) as f32;
            let v = u / 16_777_216.0 * 2.0 - 1.0;
            buf.extend_from_slice(&v.to_le_bytes());
            h_vec.write(&v.to_bits().to_le_bytes());
            if buf.len() == 4 * 8192 {
                w.write_all(&buf).unwrap();
                buf.clear();
            }
        }
        w.write_all(&buf).unwrap();
        w.flush().unwrap();
    }
    // cat: row % 16 as f64.
    let mut h_cat = Fnv::new();
    {
        let mut w = writer(&dir, &format!("t1_c3_e{epoch}.col"));
        w.write_all(&rows.to_le_bytes()).unwrap();
        let mut buf = Vec::with_capacity(8 * 8192);
        for i in 0..n {
            let v = (i % 16) as f64;
            buf.extend_from_slice(&v.to_le_bytes());
            h_cat.write(&v.to_bits().to_le_bytes());
            if buf.len() == 8 * 8192 {
                w.write_all(&buf).unwrap();
                buf.clear();
            }
        }
        w.write_all(&buf).unwrap();
        w.flush().unwrap();
    }
    // score: second splitmix stream in [0, 1000), one draw per row.
    let mut h_score = Fnv::new();
    {
        let mut w = writer(&dir, &format!("t1_c4_e{epoch}.col"));
        w.write_all(&rows.to_le_bytes()).unwrap();
        let mut rng = SplitMix64(0x5C0EE);
        let mut buf = Vec::with_capacity(8 * 8192);
        for _ in 0..n {
            let v = (rng.next_u64() >> 40) as f64 / 16_777_216.0 * 1000.0;
            buf.extend_from_slice(&v.to_le_bytes());
            h_score.write(&v.to_bits().to_le_bytes());
            if buf.len() == 8 * 8192 {
                w.write_all(&buf).unwrap();
                buf.clear();
            }
        }
        w.write_all(&buf).unwrap();
        w.flush().unwrap();
    }

    let manifest = format!(
        "RULITE-MANIFEST 4\n\
         epoch {epoch}\n\
         table 1 vec_l2_bench {rows}\n\
         def 1 id_hi f64\n\
         def 1 id_lo f64\n\
         def 1 vec vec{dim}\n\
         def 1 cat f64\n\
         def 1 score f64\n\
         col 1 0 f64 t1_c0_e{epoch}.col - {rows} {} 0\n\
         col 1 1 f64 t1_c1_e{epoch}.col - {rows} {} 0\n\
         col 1 2 vec{dim} t1_c2_e{epoch}.vec - {rows} {} 0\n\
         col 1 3 f64 t1_c3_e{epoch}.col - {rows} {} 0\n\
         col 1 4 f64 t1_c4_e{epoch}.col - {rows} {} 0\n\
         end\n",
        h_hi.0, h_lo.0, h_vec.0, h_cat.0, h_score.0
    );
    std::fs::write(dir.join("MANIFEST"), manifest).unwrap();
    let mut bytes = 0u64;
    for e in std::fs::read_dir(&dir).unwrap() {
        bytes += e.unwrap().metadata().unwrap().len();
    }
    println!("MATERIALIZED {bytes} bytes at epoch {epoch}");
}
