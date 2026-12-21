//! rulite-vec — an embeddable vector database on rulite
//! (issue #102, Slice 1: crate + exact path).
//!
//! A [`VecStore`] is a directory managed by `rulite-store` (the L4
//! snapshot store: immutable column files + one atomic MANIFEST
//! publish per commit). Each collection is one store table:
//!
//! ```text
//! columns: [0] id_hi : f64   ┐ external u64 id, split into two
//!          [1] id_lo : f64   ┘ exact f64 halves (see ADR-001)
//!          [2] vec   : Vector(dim)   row-major f32, rulite_columns
//!          [3..]     : f64 metadata columns, in schema order
//! ```
//!
//! The table name encodes what the store schema cannot: metric and
//! collection name as `vec_<l2|cos>_<name>` (the store's name
//! charset is `[A-Za-z0-9_-]`, and collection names are validated
//! against it). Dimension and metadata names come back from the
//! table defs on reopen — a store directory is self-describing.
//!
//! ## Rul-first split (Amendment 1 to #102, Tony 2026-12-10)
//!
//! - **Filter evaluation is a Rul program.** A metadata filter is
//!   compiled by `rulite_rul::build_filter_mask_program`, decompiled
//!   to `.rul`, re-assembled through the external-program gate
//!   (`VerifiedHandle::assemble`: CAP_NONE check + `VerifiedProgram::verify`),
//!   and run via `VerifiedHandle::execute_mask` (`verify_ns == 0` on
//!   cached executions). The program's AND-of-predicates mask
//!   IS the selection logic; the host only materialises the mask
//!   into row ids (a gather — no decisions).
//! - **Distance + top-k is a kernel primitive.**
//!   `rulite_index::nearest_k` is called with the Rul-produced
//!   selection as its `filter`. Rul cannot express this today: it
//!   has no f32 vector arena type and no top-k/heap node. That
//!   boundary is recorded in ADR-001, not silently crossed.
//! - **Rust is host harness + oracle**: staging, persistence via
//!   the store, id mapping, and (in tests) the naive reference.
//!
//! ## Complexity (Amendment 2 to #102 — N = vectors in the
//! collection, D = dimension, B = staged batch, M = metadata
//! columns, P = filter predicates, k = requested neighbours,
//! S = selected rows; segment count is 1 in Slice 1)
//!
//! | operation | time | extra space |
//! |---|---|---|
//! | insert (staged) | O(D + M) | O(D + M) per row until flush |
//! | flush onto empty collection (bulk path) | O(B·D + B·M) | O(B·D) — batch moves into the snapshot, no clone of existing data |
//! | flush onto non-empty collection | O((N+B)·(D+M)) | O((N+B)·D) transient — the store's append clones the snapshot (bottleneck #1, ADR-001) |
//! | search, unfiltered | O(N·D) kernel scan + O(k log k) | O(k) beyond the snapshot |
//! | search, filtered | O(N·P) Rul mask + O(N) gather + O(S·D) kernel | O(N) mask + O(S) selection |
//! | open / reopen | O(N·(D+M)) — the store verifies + loads every column | the snapshot itself |
//! | on-disk size | — | O(N·(4D + 8·(M+2))) bytes per live snapshot |
//!
//! Search always reads exactly one store epoch: the reader is
//! pinned at call start, so a search never observes a torn
//! half-flush. Staged (unflushed) rows are NOT visible to search;
//! they become visible atomically at the flush's epoch.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};

use rulite_columns::{SplitMix64, VectorColumn, VectorError};
use rulite_frames::Pred;
use rulite_index::{nearest_k, nearest_k_by_row, nearest_k_le_bytes, NearestK};
use rulite_store::{ColKind, ColumnBatch, ColumnDef, MmapSnapshot, Store, StoreError};

pub use rulite_frames::Pred as Predicate;
pub use rulite_index::VectorMetric as Metric;

/// One metadata predicate: `column <pred> threshold`, ANDed with
/// the other predicates of the same search. Predicates evaluate in
/// a Rul program over the metadata columns (see crate docs).
#[derive(Clone, Debug, PartialEq)]
pub struct MetaFilter {
    pub column: String,
    pub pred: Pred,
    pub threshold: f64,
}

/// One search result: the caller's external id and the exact
/// distance under the collection's metric (L2Squared is the
/// squared-L2 value, per the `rulite-index` convention — monotone
/// in L2, so the neighbour order is the L2 order).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Hit {
    pub id: u64,
    pub distance: f64,
}

#[derive(Debug)]
pub enum VecError {
    Store(StoreError),
    Vector(VectorError),
    /// A Rul-program failure (assemble / verify / run) on the
    /// filter path — always a clean error, never a panic.
    Rul(String),
    Schema(String),
    DuplicateId(u64),
    UnknownCollection(String),
    UnknownMetaColumn(String),
}

impl std::fmt::Display for VecError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            VecError::Store(e) => write!(f, "store: {e}"),
            VecError::Vector(e) => write!(f, "vector: {e}"),
            VecError::Rul(m) => write!(f, "rul filter program: {m}"),
            VecError::Schema(m) => write!(f, "schema: {m}"),
            VecError::DuplicateId(id) => write!(f, "duplicate id {id}"),
            VecError::UnknownCollection(n) => write!(f, "unknown collection {n:?}"),
            VecError::UnknownMetaColumn(n) => write!(f, "unknown metadata column {n:?}"),
        }
    }
}

impl std::error::Error for VecError {}

impl From<StoreError> for VecError {
    fn from(e: StoreError) -> Self {
        VecError::Store(e)
    }
}

impl From<VectorError> for VecError {
    fn from(e: VectorError) -> Self {
        VecError::Vector(e)
    }
}

pub type Result<T> = std::result::Result<T, VecError>;

const COL_ID_HI: &str = "id_hi";
const COL_ID_LO: &str = "id_lo";
const COL_VEC: &str = "vec";

fn metric_tag(m: Metric) -> &'static str {
    match m {
        Metric::L2Squared => "l2",
        Metric::Cosine => "cos",
    }
}

fn valid_collection_name(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

fn split_id(id: u64) -> (f64, f64) {
    ((id >> 32) as f64, (id & 0xFFFF_FFFF) as f64)
}

fn join_id(hi: f64, lo: f64) -> u64 {
    ((hi as u64) << 32) | (lo as u64)
}

/// Deterministic per-seed vector (splitmix64 stream, components in
/// [-1, 1) — the same construction as
/// `rulite_columns::gen_embeddings`, streamed one row at a time).
/// Used by the bench and the kill-recovery test worker so data can
/// be regenerated exactly without holding the whole dataset.
pub fn splitmix_vector(seed: u64, dim: usize) -> Vec<f32> {
    let mut rng = SplitMix64(seed);
    (0..dim)
        .map(|_| {
            let u = (rng.next_u64() >> 40) as f32; // 24-bit, exact in f32
            u / 16_777_216.0 * 2.0 - 1.0
        })
        .collect()
}

/// One deterministic synthetic row for global index `g`:
/// `(id, vector, meta0)` with id = g + 1, the vector from
/// [`splitmix_vector`] seeded by `g`, and meta0 = g % 7. Shared by
/// the flush worker and the kill-recovery test so both sides
/// regenerate the identical dataset from indices alone.
pub fn gen_row(g: u64, dim: usize) -> (u64, Vec<f32>, f64) {
    (
        g + 1,
        splitmix_vector(0x5EED_0001u64.wrapping_add(g), dim),
        (g % 7) as f64,
    )
}

/// An open vector store: a `rulite-store` directory plus the
/// collections discovered in it.
pub struct VecStore {
    store: Arc<Store>,
    collections: HashMap<String, Arc<Collection>>,
}

impl VecStore {
    /// Open (or create) the store at `dir` and discover every
    /// collection in it. O(total rows · (D + M)) — the store
    /// verifies and loads every column file it references, and
    /// each collection's id set is rebuilt from its id columns.
    pub fn open(dir: impl AsRef<Path>) -> Result<VecStore> {
        let store = Arc::new(Store::open(dir.as_ref())?);
        let reader = store.reader();
        let mut collections = HashMap::new();
        for table_id in store.table_ids() {
            let Some(td) = reader.table(table_id) else {
                continue;
            };
            let Some((metric, name)) = parse_table_name(&td.name) else {
                continue;
            };
            if !has_vec_layout(&td.defs) {
                continue; // a foreign table sharing the directory
            }
            let dim = match td.defs[2].kind {
                ColKind::Vector(d) => d as usize,
                _ => continue,
            };
            let meta_names: Vec<String> = td.defs[3..].iter().map(|d| d.name.clone()).collect();
            let col = Collection::from_snapshot(
                store.clone(),
                table_id,
                name.clone(),
                dim,
                metric,
                meta_names,
                &td,
            );
            collections.insert(name, Arc::new(col));
        }
        Ok(VecStore { store, collections })
    }

    /// Open an existing store directory read-only using memory-mapped `.col`
    /// and `.vec` columns (#111 Slice 3). Open is O(collections × columns)
    /// without materializing the vector matrix or id HashSet on the heap, and
    /// selective searches fault only the OS pages of matched rows.
    pub fn open_mmap(dir: impl AsRef<Path>) -> Result<MmapVecStore> {
        MmapVecStore::open(dir)
    }

    /// Create a collection. `meta_names` are the f64 metadata
    /// columns filters may reference (order is the schema order;
    /// insert supplies values in this order). Names must match the
    /// store charset `[A-Za-z0-9_-]+`; the names `id_hi`, `id_lo`
    /// and `vec` are taken by the layout.
    pub fn create_collection(
        &mut self,
        name: &str,
        dim: usize,
        metric: Metric,
        meta_names: &[&str],
    ) -> Result<Arc<Collection>> {
        if !valid_collection_name(name) {
            return Err(VecError::Schema(format!(
                "collection name {name:?} must match [A-Za-z0-9_-]+"
            )));
        }
        if self.collections.contains_key(name) {
            return Err(VecError::Schema(format!(
                "collection {name:?} already exists"
            )));
        }
        if dim == 0 {
            return Err(VecError::Vector(VectorError::ZeroDim));
        }
        let mut seen = HashSet::new();
        for m in meta_names {
            if !valid_collection_name(m)
                || [COL_ID_HI, COL_ID_LO, COL_VEC].contains(m)
                || !seen.insert(*m)
            {
                return Err(VecError::Schema(format!(
                    "invalid or duplicate metadata column name {m:?}"
                )));
            }
        }
        let mut defs = vec![
            ColumnDef {
                name: COL_ID_HI.to_string(),
                kind: ColKind::F64,
            },
            ColumnDef {
                name: COL_ID_LO.to_string(),
                kind: ColKind::F64,
            },
            ColumnDef {
                name: COL_VEC.to_string(),
                kind: ColKind::Vector(dim as u32),
            },
        ];
        for m in meta_names {
            defs.push(ColumnDef {
                name: m.to_string(),
                kind: ColKind::F64,
            });
        }
        let table_id = self.store.table_ids().into_iter().max().unwrap_or(0) + 1;
        let table_name = format!("vec_{}_{}", metric_tag(metric), name);
        self.store
            .create_table(table_id, &table_name, defs, Vec::new())?;
        let col = Collection::empty(
            self.store.clone(),
            table_id,
            name.to_string(),
            dim,
            metric,
            meta_names.iter().map(|s| s.to_string()).collect(),
        );
        let arc = Arc::new(col);
        self.collections.insert(name.to_string(), arc.clone());
        Ok(arc)
    }

    /// Look up a collection discovered at open or created since.
    pub fn collection(&self, name: &str) -> Option<Arc<Collection>> {
        self.collections.get(name).cloned()
    }

    /// Names of all collections in this store.
    pub fn collection_names(&self) -> Vec<String> {
        let mut v: Vec<String> = self.collections.keys().cloned().collect();
        v.sort();
        v
    }

    /// The store's current global epoch.
    pub fn epoch(&self) -> u64 {
        self.store.epoch()
    }
}

fn parse_table_name(name: &str) -> Option<(Metric, String)> {
    let rest = name.strip_prefix("vec_")?;
    let (tag, coll) = rest.split_once('_')?;
    let metric = match tag {
        "l2" => Metric::L2Squared,
        "cos" => Metric::Cosine,
        _ => return None,
    };
    if coll.is_empty() {
        return None;
    }
    Some((metric, coll.to_string()))
}

fn has_vec_layout(defs: &[ColumnDef]) -> bool {
    defs.len() >= 3
        && defs[0].name == COL_ID_HI
        && defs[0].kind == ColKind::F64
        && defs[1].name == COL_ID_LO
        && defs[1].kind == ColKind::F64
        && defs[2].name == COL_VEC
        && matches!(defs[2].kind, ColKind::Vector(_))
        && defs[3..].iter().all(|d| d.kind == ColKind::F64)
}

/// Staging is COLUMNAR — one flat f32 buffer for the vectors, one
/// f64 buffer per metadata column, one u64 buffer for the ids —
/// i.e. exactly the segment layout. A flush therefore MOVES the
/// staging buffers into the batch instead of copying row-by-row
/// out of per-row allocations (measured on the Slice 1 bench: the
/// per-row staging design peaked at ~6 GB RSS flushing 1M×768 —
/// freed small allocations linger in allocator arenas while the
/// flat batch grows beside them — vs ~3.1 GB columnar).
#[derive(Default)]
struct Inner {
    staged_ids: Vec<u64>,
    staged_flat: Vec<f32>,
    staged_meta: Vec<Vec<f64>>,
    ids: HashSet<u64>,
    /// Assembled, pre-verified (gate-passed) filter programs, keyed by
    /// (row count, resolved predicates). Programs are rebuilt when
    /// N changes because rul arenas carry the row count.
    programs: HashMap<String, Arc<rulite_rul::VerifiedHandle>>,
}

/// One collection: a fixed dimension + metric, a set of named f64
/// metadata columns, and rows keyed by external u64 ids.
///
/// Single-writer, like the store beneath it: methods take `&self`
/// and serialise staging through a mutex, but the intended use is
/// one writer per collection (the store enforces one writer per
/// table regardless).
pub struct Collection {
    store: Arc<Store>,
    table: u64,
    name: String,
    dim: usize,
    metric: Metric,
    meta_names: Vec<String>,
    inner: Mutex<Inner>,
}

impl Collection {
    fn empty(
        store: Arc<Store>,
        table: u64,
        name: String,
        dim: usize,
        metric: Metric,
        meta_names: Vec<String>,
    ) -> Collection {
        let staged_meta = meta_names.iter().map(|_| Vec::new()).collect();
        Collection {
            store,
            table,
            name,
            dim,
            metric,
            meta_names,
            inner: Mutex::new(Inner {
                staged_meta,
                ..Inner::default()
            }),
        }
    }

    fn from_snapshot(
        store: Arc<Store>,
        table: u64,
        name: String,
        dim: usize,
        metric: Metric,
        meta_names: Vec<String>,
        td: &rulite_store::TableData,
    ) -> Collection {
        let mut ids = HashSet::with_capacity(td.rows());
        let hi = td.columns[0].as_f64();
        let lo = td.columns[1].as_f64();
        for i in 0..td.rows() {
            ids.insert(join_id(hi[i], lo[i]));
        }
        let staged_meta = meta_names.iter().map(|_| Vec::new()).collect();
        Collection {
            store,
            table,
            name,
            dim,
            metric,
            meta_names,
            inner: Mutex::new(Inner {
                staged_ids: Vec::new(),
                staged_flat: Vec::new(),
                staged_meta,
                ids,
                programs: HashMap::new(),
            }),
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }
    pub fn dim(&self) -> usize {
        self.dim
    }
    pub fn metric(&self) -> Metric {
        self.metric
    }
    pub fn meta_names(&self) -> &[String] {
        &self.meta_names
    }

    /// Rows in the flushed snapshot (staged rows not included).
    /// O(1) beyond pinning the reader.
    pub fn len(&self) -> usize {
        self.store.reader().rows(self.table).unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Rows staged but not yet flushed.
    pub fn staged_len(&self) -> usize {
        self.inner.lock().unwrap().staged_ids.len()
    }

    /// Stage one row. Validates dimension, finiteness (vector and
    /// metadata), metadata arity, and id uniqueness against both
    /// staged and flushed rows. The row becomes searchable only
    /// after [`Collection::flush`]. O(D + M).
    pub fn insert(&self, id: u64, vector: &[f32], meta: &[f64]) -> Result<()> {
        if vector.len() != self.dim {
            return Err(VecError::Vector(VectorError::DimMismatch {
                expected: self.dim,
                got: vector.len(),
            }));
        }
        for (i, &v) in vector.iter().enumerate() {
            if !v.is_finite() {
                return Err(VecError::Vector(VectorError::NonFinite { index: i }));
            }
        }
        if meta.len() != self.meta_names.len() {
            return Err(VecError::Schema(format!(
                "metadata arity {} does not match schema ({} columns)",
                meta.len(),
                self.meta_names.len()
            )));
        }
        for &v in meta {
            if !v.is_finite() {
                return Err(VecError::Schema("metadata values must be finite".into()));
            }
        }
        let mut inner = self.inner.lock().unwrap();
        if !inner.ids.insert(id) {
            return Err(VecError::DuplicateId(id));
        }
        inner.staged_ids.push(id);
        inner.staged_flat.extend_from_slice(vector);
        for (j, &v) in meta.iter().enumerate() {
            inner.staged_meta[j].push(v);
        }
        Ok(())
    }

    /// Publish all staged rows as one new store epoch and return
    /// that epoch. An empty flush is a no-op returning the current
    /// epoch. All-or-nothing: if the store rejects the commit, the
    /// batch is discarded (its ids are released), the snapshot
    /// stays at the previous epoch, and the error is returned.
    ///
    /// Onto an EMPTY snapshot this takes the bulk path: the batch
    /// is built as one `TableData` and committed with
    /// `commit_tables`, so the batch buffer MOVES into the snapshot
    /// (no clone of existing data — there is none). Onto a
    /// non-empty snapshot it uses the store's append, whose
    /// snapshot clone is bottleneck #1 in ADR-001. Either way the
    /// publish is the store's single atomic MANIFEST rename: a
    /// crash mid-flush reopens at the previous committed epoch.
    ///
    /// Memory: staging is already columnar (see [`Inner`]), so the
    /// batch buffers are MOVED out of staging, not copied — the
    /// flush peak is O(batch) on top of the existing snapshot, not
    /// O(staged + batch).
    pub fn flush(&self) -> Result<u64> {
        let mut inner = self.inner.lock().unwrap();
        if inner.staged_ids.is_empty() {
            return Ok(self.store.epoch());
        }
        let batch_ids = std::mem::take(&mut inner.staged_ids);
        let flat = std::mem::take(&mut inner.staged_flat);
        let meta_cols = std::mem::take(&mut inner.staged_meta);
        let b = batch_ids.len();
        let mut id_hi = Vec::with_capacity(b);
        let mut id_lo = Vec::with_capacity(b);
        for &id in &batch_ids {
            let (hi, lo) = split_id(id);
            id_hi.push(hi);
            id_lo.push(lo);
        }
        let cur = self
            .store
            .reader()
            .table(self.table)
            .expect("collection table must exist");
        let committed = if cur.rows() == 0 {
            // Bulk path: replace the empty snapshot wholesale.
            let mut columns = Vec::with_capacity(3 + meta_cols.len());
            columns.push(rulite_store::Column::F64(id_hi));
            columns.push(rulite_store::Column::F64(id_lo));
            columns.push(rulite_store::Column::Vector(VectorColumn::from_flat(
                self.dim, flat,
            )?));
            for mc in meta_cols {
                columns.push(rulite_store::Column::F64(mc));
            }
            let td = rulite_store::TableData {
                id: cur.id,
                name: cur.name.clone(),
                defs: cur.defs.clone(),
                fks: cur.fks.clone(),
                columns,
                aggs: cur.aggs.clone(),
            };
            self.store.commit_tables(vec![td])
        } else {
            let mut batch = vec![
                ColumnBatch::F64(id_hi),
                ColumnBatch::F64(id_lo),
                ColumnBatch::Vector(flat),
            ];
            for mc in meta_cols {
                batch.push(ColumnBatch::F64(mc));
            }
            self.store.append(self.table, batch)
        };
        // Whatever happened, staging restarts empty with one
        // buffer per metadata column (the taken buffers are gone:
        // committed into the snapshot, or discarded on failure).
        inner.staged_meta = self.meta_names.iter().map(|_| Vec::new()).collect();
        match committed {
            Ok(epoch) => Ok(epoch),
            Err(e) => {
                for id in batch_ids {
                    inner.ids.remove(&id);
                }
                Err(e.into())
            }
        }
    }

    /// Exact top-k search over the flushed snapshot, optionally
    /// filtered by metadata predicates (filter-then-search, one
    /// pinned epoch). See the crate docs for the Rul-first split
    /// and the complexity table.
    pub fn search(
        &self,
        query: &[f32],
        k: usize,
        filter: Option<&[MetaFilter]>,
    ) -> Result<Vec<Hit>> {
        let reader = self.store.reader();
        let td = reader
            .table(self.table)
            .expect("collection table must exist");
        let vec_col = td.columns[2]
            .as_vector()
            .expect("layout checked at open/create");
        let n = td.rows();

        let selection: Option<Vec<u32>> = match filter {
            None | Some([]) => None,
            Some(preds) => Some(self.run_filter(&td, n, preds)?),
        };

        let neighbours = nearest_k(
            vec_col,
            &NearestK {
                vector_col: 2,
                query: query.to_vec(),
                k,
                metric: self.metric,
                filter: selection,
            },
        )?;
        let hi = td.columns[0].as_f64();
        let lo = td.columns[1].as_f64();
        Ok(neighbours
            .iter()
            .map(|nb| Hit {
                id: join_id(hi[nb.row as usize], lo[nb.row as usize]),
                distance: nb.distance,
            })
            .collect())
    }

    /// The filter half of a filtered search: compile the
    /// predicates to a Rul mask program (cached per (N, preds)),
    /// gate it through `VerifiedHandle::assemble`, run it with
    /// `verify_ns == 0`, and materialise the mask as row ids.
    /// O(N·P) program work + O(N) gather.
    fn run_filter(
        &self,
        td: &rulite_store::TableData,
        n: usize,
        preds: &[MetaFilter],
    ) -> Result<Vec<u32>> {
        // Resolve names to table column indices (3 + schema ordinal).
        let mut layout_cols: Vec<usize> = Vec::new();
        let mut resolved: Vec<(usize, Pred, f64)> = Vec::with_capacity(preds.len());
        for p in preds {
            let Some(ord) = self.meta_names.iter().position(|m| m == &p.column) else {
                return Err(VecError::UnknownMetaColumn(p.column.clone()));
            };
            let col_idx = 3 + ord;
            if !layout_cols.contains(&col_idx) {
                layout_cols.push(col_idx);
            }
            resolved.push((col_idx, p.pred, p.threshold));
        }
        let key = format!(
            "{}|{}",
            n,
            resolved
                .iter()
                .map(|(c, p, t)| format!("{c}:{p:?}:{}", t.to_bits()))
                .collect::<Vec<_>>()
                .join(",")
        );
        let prog = {
            let mut inner = self.inner.lock().unwrap();
            match inner.programs.get(&key) {
                Some(p) => Arc::clone(p),
                None => {
                    let built = rulite_rul::build_filter_mask_program(n, &layout_cols, &resolved);
                    let src = rulite_rul::program_to_rul(&built);
                    let assembled = Arc::new(
                        rulite_rul::VerifiedHandle::assemble(&src).map_err(VecError::Rul)?,
                    );
                    inner.programs.insert(key.clone(), Arc::clone(&assembled));
                    assembled
                }
            }
        };
        let inputs: Vec<&[f64]> = layout_cols
            .iter()
            .map(|&ci| td.columns[ci].as_f64())
            .collect();
        let mask = prog.execute_mask(&inputs).map_err(VecError::Rul)?;
        if mask.len() != n {
            return Err(VecError::Rul(format!(
                "mask length {} != row count {n}",
                mask.len()
            )));
        }
        Ok(mask
            .iter()
            .enumerate()
            .filter_map(|(i, &m)| m.then_some(i as u32))
            .collect())
    }
}

/// Read-only memory-mapped vector store (`#111` Slice 3) over an existing
/// `rulite-store` directory. Open validates headers in O(columns) with ~0
/// payload RSS, and filtered searches touch only the OS pages of matched rows.
pub struct MmapVecStore {
    snapshot: Arc<MmapSnapshot>,
    collections: HashMap<String, Arc<MmapCollection>>,
}

impl MmapVecStore {
    pub fn open(dir: impl AsRef<Path>) -> Result<MmapVecStore> {
        let snapshot = Arc::new(Store::open_mmap(dir.as_ref())?);
        let mut collections = HashMap::new();
        for table_id in snapshot.table_ids() {
            let Some(mt) = snapshot.table(table_id) else {
                continue;
            };
            let Some((metric, name)) = parse_table_name(&mt.name) else {
                continue;
            };
            if !has_vec_layout(&mt.defs) {
                continue;
            }
            let dim = match mt.defs[2].kind {
                ColKind::Vector(d) => d as usize,
                _ => continue,
            };
            let meta_names: Vec<String> = mt.defs[3..].iter().map(|d| d.name.clone()).collect();
            collections.insert(
                name.clone(),
                Arc::new(MmapCollection {
                    snapshot: Arc::clone(&snapshot),
                    table: table_id,
                    name,
                    dim,
                    metric,
                    meta_names,
                    programs: Mutex::new(HashMap::new()),
                }),
            );
        }
        Ok(MmapVecStore {
            snapshot,
            collections,
        })
    }

    pub fn collection(&self, name: &str) -> Option<Arc<MmapCollection>> {
        self.collections.get(name).cloned()
    }

    pub fn collection_names(&self) -> Vec<String> {
        let mut v: Vec<String> = self.collections.keys().cloned().collect();
        v.sort();
        v
    }

    pub fn epoch(&self) -> u64 {
        self.snapshot.epoch()
    }

    /// Explicitly verify FNV-1a checksums across all mapped columns.
    pub fn verify_checksums(&self) -> Result<()> {
        self.snapshot.verify_checksums()?;
        Ok(())
    }
}

/// Read-only memory-mapped collection inside [`MmapVecStore`].
pub struct MmapCollection {
    snapshot: Arc<MmapSnapshot>,
    table: u64,
    name: String,
    dim: usize,
    metric: Metric,
    meta_names: Vec<String>,
    programs: Mutex<HashMap<String, Arc<rulite_rul::VerifiedHandle>>>,
}

impl MmapCollection {
    pub fn name(&self) -> &str {
        &self.name
    }
    pub fn dim(&self) -> usize {
        self.dim
    }
    pub fn metric(&self) -> Metric {
        self.metric
    }
    pub fn meta_names(&self) -> &[String] {
        &self.meta_names
    }
    pub fn len(&self) -> usize {
        self.snapshot.rows(self.table).unwrap_or(0)
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    pub fn is_vec_mapped(&self) -> bool {
        self.snapshot
            .table(self.table)
            .and_then(|t| t.columns[2].as_vector())
            .is_some_and(|v| v.is_mapped())
    }

    /// Exact top-k search directly over memory-mapped columns, returning
    /// results bit-identical to [`Collection::search`].
    pub fn search(
        &self,
        query: &[f32],
        k: usize,
        filter: Option<&[MetaFilter]>,
    ) -> Result<Vec<Hit>> {
        let mt = self
            .snapshot
            .table(self.table)
            .expect("collection table must exist");
        let vec_col = mt.columns[2].as_vector().expect("layout checked at open");
        let n = mt.rows();

        let selection: Option<Vec<u32>> = match filter {
            None | Some([]) => None,
            Some(preds) => Some(self.run_filter(mt, n, preds)?),
        };

        let req = NearestK {
            vector_col: 2,
            query: query.to_vec(),
            k,
            metric: self.metric,
            filter: selection,
        };
        let neighbours = if let Some(raw_bytes) = vec_col.raw_le_bytes() {
            nearest_k_le_bytes(n, self.dim, raw_bytes, &req)?
        } else if let Some(owned) = vec_col.as_owned() {
            nearest_k(owned, &req)?
        } else {
            nearest_k_by_row(n, self.dim, &req, |row, dst| {
                vec_col.read_row_into(row, dst)
            })?
        };

        let hi = mt.columns[0].as_f64();
        let lo = mt.columns[1].as_f64();
        Ok(neighbours
            .iter()
            .map(|nb| Hit {
                id: join_id(hi[nb.row as usize], lo[nb.row as usize]),
                distance: nb.distance,
            })
            .collect())
    }

    fn run_filter(
        &self,
        mt: &rulite_store::MmapTable,
        n: usize,
        preds: &[MetaFilter],
    ) -> Result<Vec<u32>> {
        let mut layout_cols: Vec<usize> = Vec::new();
        let mut resolved: Vec<(usize, Pred, f64)> = Vec::with_capacity(preds.len());
        for p in preds {
            let Some(ord) = self.meta_names.iter().position(|m| m == &p.column) else {
                return Err(VecError::UnknownMetaColumn(p.column.clone()));
            };
            let col_idx = 3 + ord;
            if !layout_cols.contains(&col_idx) {
                layout_cols.push(col_idx);
            }
            resolved.push((col_idx, p.pred, p.threshold));
        }
        let key = format!(
            "{}|{}",
            n,
            resolved
                .iter()
                .map(|(c, p, t)| format!("{c}:{p:?}:{}", t.to_bits()))
                .collect::<Vec<_>>()
                .join(",")
        );
        let prog = {
            let mut progs = self.programs.lock().unwrap();
            match progs.get(&key) {
                Some(p) => Arc::clone(p),
                None => {
                    let built = rulite_rul::build_filter_mask_program(n, &layout_cols, &resolved);
                    let src = rulite_rul::program_to_rul(&built);
                    let assembled = Arc::new(
                        rulite_rul::VerifiedHandle::assemble(&src).map_err(VecError::Rul)?,
                    );
                    progs.insert(key.clone(), Arc::clone(&assembled));
                    assembled
                }
            }
        };
        let inputs: Vec<&[f64]> = layout_cols
            .iter()
            .map(|&ci| mt.columns[ci].as_f64())
            .collect();
        let mask = prog.execute_mask(&inputs).map_err(VecError::Rul)?;
        if mask.len() != n {
            return Err(VecError::Rul(format!(
                "mask length {} != row count {n}",
                mask.len()
            )));
        }
        Ok(mask
            .iter()
            .enumerate()
            .filter_map(|(i, &m)| m.then_some(i as u32))
            .collect())
    }
}
