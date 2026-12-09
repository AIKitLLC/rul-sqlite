//! rulite-columns — SoA column storage for rul-sqlite.
//!
//! Data lives in structure-of-arrays `f64` columns. On disk each column
//! is a raw little-endian binary file (8-byte u64 row count + n * 8
//! bytes of f64 LE) — no text format anywhere.
//!
//! Dataset values are integer-valued on purpose (amounts are integer
//! cents, categories are small integers, ids are sequential), so every
//! SUM is an integer below 2^53 and is exact in f64 in *both* engines
//! regardless of summation order. That makes exact-equality correctness
//! checks against SQLite meaningful.
//!
//! This crate depends on nothing.

use std::path::Path;

// ---------------------------------------------------------------------------
// Deterministic data generation (splitmix64)
// ---------------------------------------------------------------------------

pub struct SplitMix64(pub u64);

impl SplitMix64 {
    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
}

pub const SEED: u64 = 0xA17_5EED_0000_0001;

/// The base dataset: three SoA columns (id, category, amount).
pub struct Dataset {
    pub n: usize,
    pub id: Vec<f64>,
    pub category: Vec<f64>,
    pub amount: Vec<f64>,
}

/// The same rows as a [`Dataset`], reordered by amount ascending. Built
/// on demand via [`Dataset::clustered`] — the layout that lets zone maps
/// skip tiles.
pub struct ClusteredDataset {
    pub id: Vec<f64>,
    pub category: Vec<f64>,
    pub amount: Vec<f64>,
}

impl Dataset {
    pub fn clustered(&self) -> ClusteredDataset {
        let mut order: Vec<usize> = (0..self.amount.len()).collect();
        order.sort_by(|&a, &b| self.amount[a].partial_cmp(&self.amount[b]).unwrap());
        let pick = |col: &[f64]| order.iter().map(|&i| col[i]).collect::<Vec<f64>>();
        ClusteredDataset { id: pick(&self.id), category: pick(&self.category), amount: pick(&self.amount) }
    }
}

/// The three base columns for `n` rows, generated deterministically.
pub fn gen_columns(n: usize) -> (Vec<f64>, Vec<f64>, Vec<f64>) {
    let mut rng = SplitMix64(SEED);
    let mut id = Vec::with_capacity(n);
    let mut category = Vec::with_capacity(n);
    let mut amount = Vec::with_capacity(n);
    for i in 0..n {
        id.push(i as f64);
        category.push((rng.next_u64() % 16) as f64);
        amount.push((1 + rng.next_u64() % 10_000) as f64); // integer cents 1..=10000
    }
    (id, category, amount)
}

pub fn gen_dataset(n: usize) -> Dataset {
    let (id, category, amount) = gen_columns(n);
    Dataset { n, id, category, amount }
}

// ---------------------------------------------------------------------------
// Binary column files: 8-byte u64 row count + n * 8 bytes of f64 LE.
// ---------------------------------------------------------------------------

pub fn write_col(path: &Path, col: &[f64]) {
    let mut buf = Vec::with_capacity(8 + col.len() * 8);
    buf.extend_from_slice(&(col.len() as u64).to_le_bytes());
    for v in col {
        buf.extend_from_slice(&v.to_le_bytes());
    }
    std::fs::write(path, buf).expect("write column file");
}

pub fn read_col(path: &Path) -> Vec<f64> {
    let buf = std::fs::read(path).expect("read column file");
    let n = u64::from_le_bytes(buf[0..8].try_into().unwrap()) as usize;
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        out.push(f64::from_le_bytes(buf[8 + i * 8..16 + i * 8].try_into().unwrap()));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generation_is_deterministic_and_in_range() {
        let a = gen_dataset(1_000);
        let b = gen_dataset(1_000);
        assert_eq!(a.amount, b.amount);
        assert_eq!(a.category, b.category);
        for i in 0..1_000 {
            assert_eq!(a.id[i], i as f64);
            assert!((0.0..16.0).contains(&a.category[i]));
            assert!((1.0..=10_000.0).contains(&a.amount[i]));
            // integer-valued: the exactness premise of the whole project
            assert_eq!(a.amount[i], a.amount[i].trunc());
        }
    }

    #[test]
    fn clustered_is_a_sorted_permutation() {
        let ds = gen_dataset(2_000);
        let cl = ds.clustered();
        // sorted by amount ascending
        assert!(cl.amount.windows(2).all(|w| w[0] <= w[1]));
        // same multiset of ids (a permutation, no rows lost or invented)
        let mut a = cl.id.clone();
        let mut b = ds.id.clone();
        a.sort_by(|x, y| x.partial_cmp(y).unwrap());
        b.sort_by(|x, y| x.partial_cmp(y).unwrap());
        assert_eq!(a, b);
        // payloads travel with their rows
        for i in 0..ds.n {
            let src = cl.id[i] as usize;
            assert_eq!(cl.amount[i], ds.amount[src]);
            assert_eq!(cl.category[i], ds.category[src]);
        }
    }

    #[test]
    fn column_file_roundtrip() {
        let dir = std::env::temp_dir().join(format!("rulite-columns-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("amount.f64");
        let col: Vec<f64> = (0..500).map(|i| (i * 7 % 10_000) as f64).collect();
        write_col(&path, &col);
        assert_eq!(read_col(&path), col);
        std::fs::remove_dir_all(&dir).ok();
    }
}
