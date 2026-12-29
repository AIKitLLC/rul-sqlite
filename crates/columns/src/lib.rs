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
//! Uses `zerocopy` for raw f64 IO and `lz4_flex` (F1 codec fallback,
//! see [`codec`]).

pub mod codec;
pub mod refinement;
pub mod vector;

pub use codec::{AdaptiveTransferPolicy, CompressionConfig, CompressionProfile};
pub use refinement::{
    validate_refinement_str, validate_safe_int53_batch, FixedSizeBinaryColumn, FixedWidth,
    RefinementError, RefinementKind, SafeInt53, U256Column, MAX_SAFE_INT53, U256,
};
pub use vector::{gen_embeddings, VectorColumn, VectorError, EMBED_SEED};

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
        order.sort_by(|&a, &b| self.amount[a].total_cmp(&self.amount[b]));
        let pick = |col: &[f64]| order.iter().map(|&i| col[i]).collect::<Vec<f64>>();
        ClusteredDataset {
            id: pick(&self.id),
            category: pick(&self.category),
            amount: pick(&self.amount),
        }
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
    Dataset {
        n,
        id,
        category,
        amount,
    }
}

// ---------------------------------------------------------------------------
// L1 — TEXT via dictionary encoding (docs/compatibility_roadmap.md).
//
// A text column is stored as a [`Dictionary`] (each distinct string
// once) plus a code column: one f64 per row holding the string's u32
// dictionary code. The code column is an ordinary SoA f64 column, so
// the SIMD layout, the rul programs and the glue kernels all work on
// it unchanged — text equality is code equality, text IN is code-set
// membership, text GROUP BY is group-by over codes with the keys
// decoded once at the end. Codes are assigned in first-appearance
// order and are exact in f64 (cardinality is far below 2^53).
// ---------------------------------------------------------------------------

/// Unique strings ↔ u32 codes. Code order is first-appearance order
/// in the data the dictionary was built from — NOT sorted order;
/// callers that need SQLite's `ORDER BY` (BINARY collation) sort the
/// decoded strings, exactly as the engine's text GROUP BY does.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Dictionary {
    values: Vec<String>,
    index: std::collections::HashMap<String, u32>,
}

impl Dictionary {
    pub fn new() -> Dictionary {
        Dictionary::default()
    }

    pub fn with_capacity(capacity: usize) -> Dictionary {
        Dictionary {
            values: Vec::with_capacity(capacity),
            index: std::collections::HashMap::with_capacity(capacity),
        }
    }

    /// Return the code for `s`, interning it if new.
    pub fn intern(&mut self, s: &str) -> u32 {
        if let Some(&c) = self.index.get(s) {
            return c;
        }
        let c = self.values.len() as u32;
        self.values.push(s.to_string());
        self.index.insert(s.to_string(), c);
        c
    }

    /// The code for `s`, or `None` if the string is not in the
    /// dictionary. A missing value is a normal empty-result case for
    /// queries, never an error and never a panic.
    pub fn code(&self, s: &str) -> Option<u32> {
        self.index.get(s).copied()
    }

    /// The string for `code`, or `None` if out of range.
    pub fn value(&self, code: u32) -> Option<&str> {
        self.values.get(code as usize).map(String::as_str)
    }

    pub fn len(&self) -> usize {
        self.values.len()
    }

    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    /// All distinct strings, in code order.
    pub fn values(&self) -> &[String] {
        &self.values
    }
}

/// One dictionary-encoded TEXT column: the dictionary plus the
/// per-row codes as an f64 SoA column (the storage layout every
/// other column in this engine uses).
#[derive(Clone, Debug, PartialEq)]
pub struct TextColumn {
    pub dict: Dictionary,
    /// Row codes as f64, one per row, same length as the table.
    pub codes: Vec<f64>,
}

impl TextColumn {
    /// Build a text column from owned strings, interning as we go.
    pub fn from_strings(values: &[String]) -> TextColumn {
        let mut dict = Dictionary::new();
        let codes = values.iter().map(|v| dict.intern(v) as f64).collect();
        TextColumn { dict, codes }
    }

    /// Build a text column from string slices.
    pub fn from_strs(values: &[&str]) -> TextColumn {
        let mut dict = Dictionary::new();
        let codes = values.iter().map(|v| dict.intern(v) as f64).collect();
        TextColumn { dict, codes }
    }

    pub fn len(&self) -> usize {
        self.codes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.codes.is_empty()
    }

    /// Code for a query string; `None` = not present in this column.
    pub fn code_of(&self, s: &str) -> Option<u32> {
        self.dict.code(s)
    }

    /// The string stored at `row`.
    pub fn value_at(&self, row: usize) -> &str {
        self.dict
            .value(self.codes[row] as u32)
            .expect("row code in dictionary")
    }

    /// Decode every row back to its string (test/reference helper —
    /// query paths never materialise this).
    pub fn decode_all(&self) -> Vec<String> {
        self.codes
            .iter()
            .map(|&c| self.dict.value(c as u32).unwrap().to_string())
            .collect()
    }
}

/// The events dataset plus two TEXT columns: `city` (realistic
/// cardinality, ~200 distinct values incl. unicode names and the
/// empty string) and `status` (duplicate-heavy, 12 distinct values).
/// The base columns are exactly [`gen_dataset`]'s, so the text table
/// joins the numeric table row-for-row on `id`.
pub struct TextDataset {
    pub base: Dataset,
    pub city: TextColumn,
    pub status: TextColumn,
}

/// City pool for the generated dataset: hand-picked specials first
/// (empty string, unicode, multi-word), then generated names up to
/// `CITY_CARDINALITY` distinct values.
pub const CITY_CARDINALITY: usize = 200;
pub const STATUS_VALUES: [&str; 12] = [
    "completed",
    "pending",
    "failed",
    "refunded",
    "shipped",
    "processing",
    "cancelled",
    "on_hold",
    "delivered",
    "returned",
    "paid",
    "unpaid",
];

fn city_pool() -> Vec<String> {
    let mut pool: Vec<String> = [
        "",          // empty string is a real value, not a NULL
        "Zürich",    // non-ASCII (2-byte UTF-8)
        "São Paulo", // multi-word + non-ASCII
        "Đà Nẵng",   // Vietnamese diacritics (3-byte UTF-8 sequences)
        "München",
        "New York",
        "San Francisco",
        "東京",          // CJK
        "naïve café ☕", // mixed scripts + symbol
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let mut i = 0;
    while pool.len() < CITY_CARDINALITY {
        pool.push(format!("City{i:03}"));
        i += 1;
    }
    pool
}

/// Deterministic text columns for `n` rows. City picks are bell-
/// distributed over the pool (average of two uniform draws), so a
/// few cities dominate and the tail is long — realistic skew, still
/// fully deterministic. Status is uniform over 12 values.
pub fn gen_text_dataset(n: usize) -> TextDataset {
    let base = gen_dataset(n);
    let pool = city_pool();
    let p = pool.len() as u64;
    let mut rng = SplitMix64(SEED ^ 0xC17E_0000_0000_0001);
    let mut cities: Vec<String> = Vec::with_capacity(n);
    let mut statuses: Vec<String> = Vec::with_capacity(n);
    for i in 0..n {
        // The first rows cycle the full pools once, so every distinct
        // value (incl. the tail specials) is guaranteed present; the
        // rest is bell-distributed (city) / uniform (status) draws.
        if i < pool.len() {
            cities.push(pool[i].clone());
        } else {
            let a = rng.next_u64() % p;
            let b = rng.next_u64() % p;
            cities.push(pool[((a + b) / 2) as usize].clone());
        }
        if i < STATUS_VALUES.len() {
            statuses.push(STATUS_VALUES[i].to_string());
        } else {
            statuses.push(STATUS_VALUES[(rng.next_u64() % 12) as usize].to_string());
        }
    }
    TextDataset {
        base,
        city: TextColumn::from_strings(&cities),
        status: TextColumn::from_strings(&statuses),
    }
}

// ---------------------------------------------------------------------------
// L2 — JOIN datasets (docs/compatibility_roadmap.md).
//
// Two joins over the base events table, both deterministic:
//
// 1. events ⋈ dim on category: `dim` is a classic dimension table —
//    one row per key, keys 0..20. Events categories are 0..15, so
//    dim keys 16..19 exist on the dim side only and an inner join
//    must drop them; every event row matches exactly once.
//    Attributes: `dim_bonus` (a value column) and `dim_tier`
//    (key / 5, a low-cardinality GROUP BY key from the dim side).
//
// 2. events ⋈ facts on bucket: a fan-out join. The events-side key
//    is `bucket` = id % 1000 (1,000 distinct keys, ~n/1000 events
//    each); the fact-like table has n/50 rows with non-unique keys
//    in 0..1200 — keys 1000..1199 exist on the fact side only
//    (dropped), and every matched key has duplicates on BOTH sides,
//    so the join fans out to ~n/50 × n/1000 / 1200 × 1000 ≈ 16.7M
//    pairs at n = 1M. Attributes: `fact_score` (value column) and
//    `fact_region` (key % 8, a GROUP BY key from the fact side).
// ---------------------------------------------------------------------------

pub struct JoinDataset {
    pub events: Dataset,
    /// Dimension table (one row per key): join key.
    pub dim_key: Vec<f64>,
    /// Dimension attribute: value column from the dim side.
    pub dim_bonus: Vec<f64>,
    /// Dimension attribute: GROUP BY key from the dim side (key / 5).
    pub dim_tier: Vec<f64>,
    /// Events-side fan-out join key: id % 1000.
    pub bucket: Vec<f64>,
    /// Fact table join key: uniform in 0..1200 (non-unique).
    pub fact_key: Vec<f64>,
    /// Fact attribute: value column from the fact side.
    pub fact_score: Vec<f64>,
    /// Fact attribute: GROUP BY key from the fact side (key % 8).
    pub fact_region: Vec<f64>,
}

pub const DIM_KEYS: usize = 20;
pub const BUCKET_COUNT: u64 = 1_000;
pub const FACT_KEY_RANGE: u64 = 1_200;

pub fn gen_join_dataset(n: usize) -> JoinDataset {
    let events = gen_dataset(n);
    let dim_key: Vec<f64> = (0..DIM_KEYS).map(|k| k as f64).collect();
    let dim_bonus: Vec<f64> = (0..DIM_KEYS).map(|k| ((k + 1) * 10) as f64).collect();
    let dim_tier: Vec<f64> = (0..DIM_KEYS).map(|k| (k / 5) as f64).collect();
    let bucket: Vec<f64> = events
        .id
        .iter()
        .map(|&id| (id as u64 % BUCKET_COUNT) as f64)
        .collect();
    let m = n / 50;
    let mut rng = SplitMix64(SEED ^ 0x2012_0000_0000_0001);
    let mut fact_key = Vec::with_capacity(m);
    let mut fact_score = Vec::with_capacity(m);
    let mut fact_region = Vec::with_capacity(m);
    for _ in 0..m {
        let k = rng.next_u64() % FACT_KEY_RANGE;
        fact_key.push(k as f64);
        fact_score.push((1 + rng.next_u64() % 5_000) as f64);
        fact_region.push((k % 8) as f64);
    }
    JoinDataset {
        events,
        dim_key,
        dim_bonus,
        dim_tier,
        bucket,
        fact_key,
        fact_score,
        fact_region,
    }
}

// ---------------------------------------------------------------------------
// Binary column files: 8-byte u64 row count + n * 8 bytes of f64 LE.
// ---------------------------------------------------------------------------

/// Write the legacy LE format without copying the payload on LE hosts.
pub fn write_raw(mut w: impl std::io::Write, col: &[f64]) -> std::io::Result<()> {
    w.write_all(&(col.len() as u64).to_le_bytes())?;
    #[cfg(target_endian = "little")]
    {
        use zerocopy::IntoBytes;
        w.write_all(col.as_bytes())?;
    }
    #[cfg(target_endian = "big")]
    for value in col {
        w.write_all(&value.to_le_bytes())?;
    }
    Ok(())
}

/// Open a checked raw column and position the file at the first value.
/// The header, file length and any supplied manifest count must agree.
pub fn open_raw_column(
    path: &Path,
    expected: Option<usize>,
) -> std::io::Result<(std::fs::File, usize)> {
    use std::io::{Error, ErrorKind, Read};
    let invalid = || Error::new(ErrorKind::InvalidData, "raw column length mismatch");
    let mut file = std::fs::File::open(path)?;
    let len = file.metadata()?.len();
    if len < 8 {
        return Err(invalid());
    }
    let mut header = [0; 8];
    file.read_exact(&mut header)?;
    let rows = u64::from_le_bytes(header);
    let n = usize::try_from(rows).map_err(|_| invalid())?;
    if expected.is_some_and(|v| v != n) || rows.checked_mul(8) != Some(len - 8) {
        return Err(invalid());
    }
    Ok((file, n))
}

/// Validate the file and optional manifest count before allocating the column.
pub fn try_read_col(path: &Path, expected: Option<usize>) -> std::io::Result<Vec<f64>> {
    use std::io::{Error, Read};
    use zerocopy::IntoBytes;
    let (mut file, n) = open_raw_column(path, expected)?;
    let mut out = Vec::<f64>::new();
    out.try_reserve_exact(n).map_err(Error::other)?;
    out.resize(n, 0.);
    file.read_exact(out.as_mut_bytes())?;
    #[cfg(target_endian = "big")]
    for v in &mut out {
        *v = f64::from_le_bytes(v.to_ne_bytes());
    }
    Ok(out)
}

pub fn write_col(path: &Path, col: &[f64]) {
    write_raw(
        std::fs::File::create(path).expect("create column file"),
        col,
    )
    .expect("write column file");
}

pub fn read_col(path: &Path) -> Vec<f64> {
    try_read_col(path, None).expect("read column file")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_column_requires_exact_length() {
        let path = std::env::temp_dir().join(format!("rulite-raw-{}.col", std::process::id()));
        let col = [1., -0., f64::from_bits(0x7ff8000000000011)];
        let mut bytes = 3u64.to_le_bytes().to_vec();
        for v in col {
            bytes.extend_from_slice(&v.to_le_bytes());
        }
        write_col(&path, &col);
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert_eq!(
            try_read_col(&path, Some(3))
                .unwrap()
                .iter()
                .map(|v| v.to_bits())
                .collect::<Vec<_>>(),
            col.map(f64::to_bits)
        );
        assert!(try_read_col(&path, Some(1)).is_err());
        for len in 0..bytes.len() {
            std::fs::write(&path, &bytes[..len]).unwrap();
            assert!(try_read_col(&path, None).is_err());
        }
        bytes.push(0);
        std::fs::write(&path, bytes).unwrap();
        assert!(try_read_col(&path, None).is_err());
        std::fs::write(&path, [255; 8]).unwrap();
        assert!(try_read_col(&path, Some(usize::MAX)).is_err());
        write_col(&path, &[]);
        assert!(read_col(&path).is_empty());
        std::fs::remove_file(path).unwrap();
    }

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
    fn dictionary_interns_and_looks_up() {
        let mut d = Dictionary::new();
        assert_eq!(d.code("x"), None);
        assert_eq!(d.intern("alpha"), 0);
        assert_eq!(d.intern("beta"), 1);
        assert_eq!(d.intern("alpha"), 0, "re-interning returns the same code");
        assert_eq!(d.intern(""), 2, "empty string is a normal dictionary value");
        assert_eq!(d.code("beta"), Some(1));
        assert_eq!(d.code("missing"), None);
        assert_eq!(d.value(0), Some("alpha"));
        assert_eq!(d.value(99), None);
        assert_eq!(d.len(), 3);
    }

    #[test]
    fn text_column_roundtrips_strings() {
        let vals: Vec<String> = ["a", "b", "a", "", "Zürich", "a", ""]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let col = TextColumn::from_strings(&vals);
        assert_eq!(col.len(), 7);
        assert_eq!(col.dict.len(), 4);
        assert_eq!(col.decode_all(), vals);
        assert_eq!(col.value_at(3), "");
        assert_eq!(col.value_at(4), "Zürich");
        assert_eq!(col.code_of("not there"), None);
        // codes are exact small integers in f64
        assert!(col.codes.iter().all(|&c| c == c.trunc() && c >= 0.0));
    }

    #[test]
    fn text_dataset_is_deterministic_with_realistic_cardinality() {
        let a = gen_text_dataset(50_000);
        let b = gen_text_dataset(50_000);
        assert_eq!(a.city, b.city);
        assert_eq!(a.status, b.status);
        assert_eq!(
            a.base.amount, b.base.amount,
            "base columns match gen_dataset"
        );
        assert_eq!(a.city.len(), 50_000);
        // cardinality in the roadmap's 50..=500 band for city; status duplicate-heavy
        assert!(
            (50..=500).contains(&a.city.dict.len()),
            "city cardinality {}",
            a.city.dict.len()
        );
        assert_eq!(a.status.dict.len(), 12);
        // specials are present in the dictionary
        for s in ["", "Zürich", "São Paulo", "Đà Nẵng"] {
            assert!(a.city.dict.code(s).is_some(), "missing special {s:?}");
        }
        // every row decodes through the dictionary
        for i in (0..50_000).step_by(997) {
            assert_eq!(a.city.value_at(i), a.city.decode_all()[i]);
        }
    }

    #[test]
    fn join_dataset_is_deterministic_and_shaped() {
        let a = gen_join_dataset(50_000);
        let b = gen_join_dataset(50_000);
        assert_eq!(a.events.amount, b.events.amount, "events match gen_dataset");
        assert_eq!(a.fact_key, b.fact_key);
        assert_eq!(a.dim_key.len(), DIM_KEYS);
        // dim keys 16..19 are dim-side only (events categories are 0..15)
        assert!(a.events.category.iter().all(|&c| c < 16.0));
        assert_eq!(
            *a.dim_key
                .iter()
                .max_by(|x, y| x.partial_cmp(y).unwrap())
                .unwrap(),
            19.0
        );
        // bucket is id % 1000, consistent with the events ids
        for i in (0..50_000).step_by(991) {
            assert_eq!(a.bucket[i], (i as u64 % BUCKET_COUNT) as f64);
        }
        // fact table: n/50 rows, keys in 0..1200 with duplicates,
        // region consistent with key
        assert_eq!(a.fact_key.len(), 1_000);
        let mut sorted = a.fact_key.clone();
        sorted.sort_by(|x, y| x.partial_cmp(y).unwrap());
        sorted.dedup();
        assert!(
            sorted.len() < a.fact_key.len(),
            "fact keys must be non-unique"
        );
        assert!(sorted
            .iter()
            .all(|&k| (0.0..FACT_KEY_RANGE as f64).contains(&k)));
        for i in 0..a.fact_key.len() {
            assert_eq!(a.fact_region[i], (a.fact_key[i] as u64 % 8) as f64);
            assert!((1.0..=5_000.0).contains(&a.fact_score[i]));
        }
        // some fact keys are fact-side only (> 999 can never match a bucket)
        assert!(a.fact_key.iter().any(|&k| k >= BUCKET_COUNT as f64));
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

#[test]
fn dictionary_corpus_boundaries() {
    let mut dict = Dictionary::new();
    let row = include_str!("../tests/fixtures/dictionary.rl")
        .lines()
        .next()
        .unwrap();
    let want: Vec<u32> = row
        .split_whitespace()
        .nth(2)
        .unwrap()
        .split(',')
        .map(|v| v.parse().unwrap())
        .collect();
    assert_eq!(
        ["", "é", "e\u{301}", "é"]
            .map(|s| dict.intern(s))
            .as_slice(),
        want
    );
    assert_eq!(dict.code("missing"), None);
    for i in 3..=65536 {
        let value = i.to_string();
        assert_eq!(dict.intern(&value), i);
        assert_eq!(dict.value(i), Some(value.as_str()));
        assert_eq!(dict.value(i + 1), None);
    }
    assert_eq!(dict.value(u32::MAX), None);
}
