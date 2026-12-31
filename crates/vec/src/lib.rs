//! rulite-vec — an embeddable vector database on rulite
//! (issue #102, Slice 1: crate + exact path; Slice 2: delta segment,
//! tombstones, upsert/delete, and atomic compaction).
//!
//! A [`VecStore`] is a directory managed by `rulite-store` (the L4
//! snapshot store: immutable column files + one atomic MANIFEST
//! publish per commit). Each collection uses up to three native store
//! tables sharing one atomic epoch:
//!
//! ```text
//! base  `vec_<l2|cos>_<name>`:  [0] id_hi : f64, [1] id_lo : f64,
//!                               [2] vec   : Vector(dim), [3..] metadata : f64
//! delta `vecd_<l2|cos>_<name>`: same layout (created lazily on first mutation)
//! tomb  `vect_<l2|cos>_<name>`: [0] id_hi : f64, [1] id_lo : f64 (dead/superseded base ids)
//! ```
//!
//! **Disjoint live-row invariant (Slice 2):** every live id resides in
//! either `(base \ tombstones)` or `delta`, never both, and
//! `tombstones ⊆ base_ids`. Flushing mutations onto a non-empty base
//! writes only `delta` + `tombstones` in one atomic `commit_tables`
//! epoch (O(|delta| + |staged|), never rewriting `base`). Compaction
//! (`Collection::compact`) merges `(base \ tombstones) ∪ delta` into a
//! fresh `base` and clears `delta` + `tombstones` in one atomic epoch,
//! reclaiming tombstones while preserving exact `(distance, logical_pos)`
//! tie-breaking.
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
//! | insert / upsert (staged) | O(D + M) | O(D + M) per row until flush |
//! | delete (staged) | O(1) | O(1) per id until flush |
//! | flush onto empty base (bulk path) | O(B·D + B·M) | O(B·D) — buffers move, nothing cloned |
//! | flush onto non-empty base (delta + tombstones) | O((|delta| + B)·(D + M)) | O((|delta| + B)·D) — base never rewritten |
//! | compact (`(base \ tomb) ∪ delta → base`) | O(N·(D + M)) | O(N·D) transient |
//! | search exact, unfiltered | O(N·D) kernel scan + O(k log k) | O(k) beyond the snapshot |
//! | search exact, filtered | O(N·P) Rul mask + O(N) gather + O(S·D) kernel | O(N) mask + O(S) selection |
//! | build_hnsw (opt-in Slice 3) | O(N · ef_c · log N · D) | ~142 B/vec at M=16 in RAM |
//! | search_ann (opt-in Slice 3) | O(ef · log N · D) + O(|delta|·D) | O(|visited|) dirty-word scratch |
//! | open / reopen (materialized / mmap) | O(N·(D+M)) / O(columns) | snapshot / ~0 payload RSS |
//! | on-disk size | — | O(N·(4D + 8·(M+2))) bytes per live snapshot |
//!
//! Search always reads exactly one store epoch: the reader is
//! pinned at call start, so a search never observes a torn
//! half-flush. Staged (unflushed) rows are NOT visible to search;
//! they become visible atomically at the flush's epoch.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::Instant;

use rulite_columns::{SplitMix64, TextColumn, VectorColumn, VectorError};
use rulite_frames::Pred;
use rulite_index::{
    nearest_k, nearest_k_by_row, nearest_k_le_bytes, plan_vector_search, probe_data_shape,
    probe_data_shape_le_bytes, write_bq1_sidecar, Bq1Index, HnswIndex, HnswParams,
    HnswSearchScratch, MappedBq1, MappedSq4, MappedSq8, NearestK, PlannerInput, RowFilter,
    Sq4Index, Sq8Index,
};
use rulite_store::{
    write_atomic_bytes_with, ColKind, ColumnDef, MmapBytes, MmapSnapshot, Store, StoreError,
};

pub mod hybrid;
mod hybrid_api;
pub mod meta_dict;

pub use hybrid::{
    exact_vector_distance, fuse_rrf_3way, rrf_contribution, HybridHit, HybridOutcome, HybridQuery,
    HybridTextIndex, RrfConfig, RrfHit, DEFAULT_MAX_COSINE_DISTANCE, DEFAULT_RRF_K,
};
pub use meta_dict::{
    canonicalize_uuid, normalize_dict_value, normalize_tags, DictCodeIndex, DictFilter,
    DictMetaKind, DictMetaSpec, SegmentDictCache, TagPostingIndex,
};
pub use rulite_frames::Pred as Predicate;
pub use rulite_index::{
    AnnPolicy, DataRegime, DataShapeProfile, HnswSidecarError, Neighbor, PlanReason, QualityTarget,
    QuantCodec, QuantScratch, QuantSidecarError, SearchBackend, SearchPlan, VectorMetric as Metric,
};

/// Opt-in HNSW configuration for [`Collection::build_hnsw`] (issue #102 Slice 3).
/// The distance metric is inherited from the collection so a metric mismatch
/// cannot occur by construction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HnswConfig {
    pub m: usize,
    pub ef_construction: usize,
    pub seed: u64,
}

impl Default for HnswConfig {
    fn default() -> Self {
        Self {
            m: 16,
            ef_construction: 200,
            seed: 0x4E57_5EED,
        }
    }
}

/// Summary returned by [`Collection::build_hnsw`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HnswBuildStats {
    pub nodes: usize,
    pub memory_bytes: usize,
    pub bytes_per_vector: f64,
    pub build_ms: f64,
}

/// Which quantized Direct-SIMD indexes [`Collection::build_ann`] constructs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuantBuildMode {
    /// Build only 1-bit mean-centered BQ1 (`ceil(dim/64)*8` B/vec; 32x smaller than `f32`).
    Bq1Only,
    /// Build only 8-bit SQ8 (`dim` B/vec; fastest build, `1.000` recall @ `R=32` on 128d).
    Sq8Only,
    /// Build only 4-bit Split-Nibble SQ4 (`ceil(dim/2)` B/vec; half RAM of SQ8).
    Sq4Only,
    /// Build both SQ4 and SQ8 so the planner can pick per-policy / per-dimension.
    Sq4AndSq8,
    /// Build BQ1, SQ4, and SQ8.
    All,
    /// Do not build any quantized index.
    None,
}

/// Whether [`Collection::build_ann`] constructs an HNSW graph index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HnswBuildMode {
    /// Build HNSW only when `probe_data_shape` detects clustered/moderately-structured
    /// geometry AND `base_len >= 8_192` (avoids wasting build time on uniform high-dim data).
    Auto,
    /// Always build HNSW over the committed `base` segment.
    Always,
    /// Never build HNSW (quantized + exact only).
    Never,
}

/// Configuration for [`Collection::build_ann`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AnnBuildConfig {
    pub quant: QuantBuildMode,
    pub hnsw: HnswBuildMode,
    pub hnsw_config: HnswConfig,
}

impl Default for AnnBuildConfig {
    fn default() -> Self {
        Self {
            quant: QuantBuildMode::Sq8Only,
            hnsw: HnswBuildMode::Auto,
            hnsw_config: HnswConfig::default(),
        }
    }
}

/// Build telemetry returned by [`Collection::build_ann`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AnnBuildStats {
    pub nodes: usize,
    pub shape: DataShapeProfile,
    pub bq1_bytes: usize,
    pub sq4_bytes: usize,
    pub sq8_bytes: usize,
    pub hnsw_bytes: usize,
    pub total_bytes: usize,
    pub probe_ms: f64,
    pub quant_ms: f64,
    pub hnsw_ms: f64,
    pub total_ms: f64,
}

/// Persistence telemetry returned by [`MmapCollection::persist_ann`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AnnPersistStats {
    pub nodes: usize,
    pub shape: DataShapeProfile,
    pub bq1_disk_bytes: usize,
    pub sq4_disk_bytes: usize,
    pub sq8_disk_bytes: usize,
    pub build_ms: f64,
    pub write_ms: f64,
    pub map_ms: f64,
    pub total_ms: f64,
}

/// Zero-copy sidecar load telemetry returned by [`MmapCollection::load_persisted_ann`]
/// and [`MmapCollection::open_or_build_ann`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AnnLoadStats {
    pub nodes: usize,
    pub shape: DataShapeProfile,
    pub loaded_from_disk: bool,
    pub is_mapped: bool,
    pub bq1_disk_bytes: usize,
    pub sq4_disk_bytes: usize,
    pub sq8_disk_bytes: usize,
    pub heap_bytes: usize,
    pub load_ms: f64,
}

/// Summary returned by [`MmapCollection::persist_hnsw`] (issues #35, #102, #357).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HnswPersistStats {
    pub nodes: usize,
    pub disk_bytes: usize,
    pub memory_bytes: usize,
    pub build_ms: f64,
    pub write_ms: f64,
    pub total_ms: f64,
}

/// Sidecar load telemetry returned by [`MmapCollection::load_persisted_hnsw`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HnswLoadStats {
    pub nodes: usize,
    pub disk_bytes: usize,
    pub memory_bytes: usize,
    pub load_ms: f64,
}

/// Result of [`Collection::search_with_policy`], pairing hits with the
/// explainable [`SearchPlan`] executed on `base` and exact `delta` rows scanned.
#[derive(Clone, Debug, PartialEq)]
pub struct SearchOutcome {
    pub hits: Vec<Hit>,
    pub plan: SearchPlan,
    pub delta_scanned: usize,
}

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
    /// A persisted `RULQ1` quantized ANN sidecar failed fail-closed validation.
    Sidecar(QuantSidecarError),
    /// A persisted `RULH1` HNSW sidecar failed fail-closed validation.
    HnswSidecar(HnswSidecarError),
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
            VecError::Sidecar(e) => write!(f, "quant sidecar: {e}"),
            VecError::HnswSidecar(e) => write!(f, "hnsw sidecar: {e}"),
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

impl From<QuantSidecarError> for VecError {
    fn from(e: QuantSidecarError) -> Self {
        VecError::Sidecar(e)
    }
}

impl From<HnswSidecarError> for VecError {
    fn from(e: HnswSidecarError) -> Self {
        VecError::HnswSidecar(e)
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
    next_tid: Arc<AtomicU64>,
    collections: HashMap<String, Arc<Collection>>,
}

impl VecStore {
    /// Open (or create) the store at `dir` and discover every
    /// collection in it. O(total rows · (D + M)) — the store
    /// verifies and loads every column file it references, and
    /// each collection's id sets are rebuilt from its id columns.
    pub fn open(dir: impl AsRef<Path>) -> Result<VecStore> {
        let store = Arc::new(Store::open(dir.as_ref())?);
        let reader = store.reader();
        let max_tid = store.table_ids().into_iter().max().unwrap_or(0);
        let next_tid = Arc::new(AtomicU64::new(max_tid + 1));

        // First pass: index optional Slice 2 delta (`vecd_`), tombstone (`vect_`),
        // dictionary schema (`vecschema_`), and multi-value tag (`vectag_`) tables.
        let mut delta_tables: HashMap<(&'static str, String), u64> = HashMap::new();
        let mut tomb_tables: HashMap<(&'static str, String), u64> = HashMap::new();
        let mut schema_tables: HashMap<(&'static str, String), u64> = HashMap::new();
        let mut tag_tables: HashMap<(&'static str, String), u64> = HashMap::new();
        for table_id in store.table_ids() {
            let Some(td) = reader.table(table_id) else {
                continue;
            };
            if let Some((m, n)) = parse_prefixed_table_name(&td.name, "vecd_") {
                if has_vec_layout(&td.defs) {
                    delta_tables.insert((metric_tag(m), n), table_id);
                }
            } else if let Some((m, n)) = parse_prefixed_table_name(&td.name, "vect_") {
                if has_tomb_layout(&td.defs) {
                    tomb_tables.insert((metric_tag(m), n), table_id);
                }
            } else if let Some((m, n)) = parse_prefixed_table_name(&td.name, "vecschema_") {
                if hybrid_api::has_schema_layout(&td.defs) {
                    schema_tables.insert((metric_tag(m), n), table_id);
                }
            } else if let Some((m, n)) = parse_prefixed_table_name(&td.name, "vectag_") {
                if hybrid_api::has_tag_layout(&td.defs) {
                    tag_tables.insert((metric_tag(m), n), table_id);
                }
            }
        }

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
            let delta_id = delta_tables
                .get(&(metric_tag(metric), name.clone()))
                .copied()
                .unwrap_or_else(|| next_tid.fetch_add(1, Ordering::Relaxed));
            let tomb_id = tomb_tables
                .get(&(metric_tag(metric), name.clone()))
                .copied()
                .unwrap_or_else(|| next_tid.fetch_add(1, Ordering::Relaxed));
            let schema_id = schema_tables
                .get(&(metric_tag(metric), name.clone()))
                .copied()
                .unwrap_or_else(|| next_tid.fetch_add(1, Ordering::Relaxed));
            let tag_id = tag_tables
                .get(&(metric_tag(metric), name.clone()))
                .copied()
                .unwrap_or_else(|| next_tid.fetch_add(1, Ordering::Relaxed));
            let schema_td = reader.table(schema_id);
            let tag_td = reader.table(tag_id);
            let (meta_names, dict_specs, tag_names) =
                hybrid_api::resolve_schema_from_defs(&td.defs, schema_td.as_deref());
            let delta_td = reader.table(delta_id);
            let tomb_td = reader.table(tomb_id);
            let col = Collection::from_snapshot(
                store.clone(),
                table_id,
                delta_id,
                tomb_id,
                tag_id,
                name.clone(),
                dim,
                metric,
                meta_names,
                dict_specs,
                tag_names,
                &td,
                delta_td.as_deref(),
                tomb_td.as_deref(),
                tag_td.as_deref(),
            );
            collections.insert(name, Arc::new(col));
        }
        Ok(VecStore {
            store,
            next_tid,
            collections,
        })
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
        let table_id = self.next_tid.fetch_add(1, Ordering::Relaxed);
        let delta_table = self.next_tid.fetch_add(1, Ordering::Relaxed);
        let tomb_table = self.next_tid.fetch_add(1, Ordering::Relaxed);
        let tag_table = self.next_tid.fetch_add(1, Ordering::Relaxed);
        let table_name = format!("vec_{}_{}", metric_tag(metric), name);
        self.store
            .create_table(table_id, &table_name, defs, Vec::new())?;
        let col = Collection::empty(
            self.store.clone(),
            table_id,
            delta_table,
            tomb_table,
            tag_table,
            name.to_string(),
            dim,
            metric,
            meta_names.iter().map(|s| s.to_string()).collect(),
            Vec::new(),
            Vec::new(),
        );
        let arc = Arc::new(col);
        self.collections.insert(name.to_string(), arc.clone());
        Ok(arc)
    }

    /// Create a collection with both numeric `f64` metadata columns and
    /// dictionary-encoded `String` / `UUID` / multi-value `Tag` columns (issue #370).
    ///
    /// Existing [`VecStore::create_collection`] stores remain 100% unchanged;
    /// `vecschema_` and `vectag_` companion tables are created only when needed.
    pub fn create_collection_with_dict(
        &mut self,
        name: &str,
        dim: usize,
        metric: Metric,
        meta_names: &[&str],
        dict_specs: &[DictMetaSpec],
    ) -> Result<Arc<Collection>> {
        self.create_collection_with_dict_impl(name, dim, metric, meta_names, dict_specs)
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

fn parse_prefixed_table_name(name: &str, prefix: &str) -> Option<(Metric, String)> {
    let rest = name.strip_prefix(prefix)?;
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

fn parse_table_name(name: &str) -> Option<(Metric, String)> {
    parse_prefixed_table_name(name, "vec_")
}

fn has_vec_layout(defs: &[ColumnDef]) -> bool {
    defs.len() >= 3
        && defs[0].name == COL_ID_HI
        && defs[0].kind == ColKind::F64
        && defs[1].name == COL_ID_LO
        && defs[1].kind == ColKind::F64
        && defs[2].name == COL_VEC
        && matches!(defs[2].kind, ColKind::Vector(_))
        && {
            let mut saw_text = false;
            defs[3..].iter().all(|d| match d.kind {
                ColKind::F64 => !saw_text,
                ColKind::Text => {
                    saw_text = true;
                    true
                }
                ColKind::Vector(_) => false,
            })
        }
}

fn has_tomb_layout(defs: &[ColumnDef]) -> bool {
    defs.len() == 2
        && defs[0].name == COL_ID_HI
        && defs[0].kind == ColKind::F64
        && defs[1].name == COL_ID_LO
        && defs[1].kind == ColKind::F64
}

fn tomb_defs() -> Vec<ColumnDef> {
    vec![
        ColumnDef {
            name: COL_ID_HI.to_string(),
            kind: ColKind::F64,
        },
        ColumnDef {
            name: COL_ID_LO.to_string(),
            kind: ColKind::F64,
        },
    ]
}

fn collect_id_set(hi: &[f64], lo: &[f64]) -> HashSet<u64> {
    let mut set = HashSet::with_capacity(hi.len());
    for i in 0..hi.len() {
        set.insert(join_id(hi[i], lo[i]));
    }
    set
}

fn build_tomb_table(
    id: u64,
    metric: Metric,
    name: &str,
    ids: &HashSet<u64>,
) -> rulite_store::TableData {
    let mut sorted: Vec<u64> = ids.iter().copied().collect();
    sorted.sort_unstable();
    let mut hi = Vec::with_capacity(sorted.len());
    let mut lo = Vec::with_capacity(sorted.len());
    for uid in sorted {
        let (h, l) = split_id(uid);
        hi.push(h);
        lo.push(l);
    }
    rulite_store::TableData {
        id,
        name: format!("vect_{}_{}", metric_tag(metric), name),
        defs: tomb_defs(),
        fks: Vec::new(),
        columns: vec![rulite_store::Column::F64(hi), rulite_store::Column::F64(lo)],
        aggs: Vec::new(),
    }
}

/// Merge base hits (logical pos `0..base_rows`) and delta hits (logical pos
/// `base_rows..base_rows + delta_rows`) under the normative `(distance, pos)`
/// total order.
fn merge_segment_hits(
    mut base_hits: Vec<(usize, Hit)>,
    delta_hits: Vec<(usize, Hit)>,
    k: usize,
) -> Vec<Hit> {
    base_hits.extend(delta_hits);
    base_hits.sort_by(|a, b| a.1.distance.total_cmp(&b.1.distance).then(a.0.cmp(&b.0)));
    base_hits.truncate(k);
    base_hits.into_iter().map(|(_, h)| h).collect()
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
    staged_alive: Vec<bool>,
    staged_flat: Vec<f32>,
    staged_meta: Vec<Vec<f64>>,
    staged_dict: Vec<Vec<String>>,
    staged_tags: Vec<Vec<Vec<String>>>,
    staged_pos: HashMap<u64, usize>,
    staged_deletes: HashSet<u64>,
    committed_base_ids: HashSet<u64>,
    committed_tomb_ids: HashSet<u64>,
    committed_delta_ids: HashSet<u64>,
    /// Live per-id multi-value tag sets (populated only when `tag_names` is non-empty).
    committed_tags: HashMap<u64, Vec<Vec<String>>>,
    /// Assembled, pre-verified (gate-passed) filter programs, keyed by
    /// (row count, resolved predicates). Programs are rebuilt when
    /// N changes because rul arenas carry the row count.
    programs: HashMap<String, Arc<rulite_rul::VerifiedHandle>>,
}

impl Inner {
    fn is_committed_live(&self, id: u64) -> bool {
        (self.committed_base_ids.contains(&id) && !self.committed_tomb_ids.contains(&id))
            || self.committed_delta_ids.contains(&id)
    }

    fn is_live(&self, id: u64) -> bool {
        if self.staged_pos.contains_key(&id) {
            true
        } else if self.staged_deletes.contains(&id) {
            false
        } else {
            self.is_committed_live(id)
        }
    }

    fn reset_staging(&mut self, meta_count: usize, dict_count: usize, tag_count: usize) {
        self.staged_ids.clear();
        self.staged_alive.clear();
        self.staged_flat.clear();
        self.staged_meta = (0..meta_count).map(|_| Vec::new()).collect();
        self.staged_dict = (0..dict_count).map(|_| Vec::new()).collect();
        self.staged_tags = (0..tag_count).map(|_| Vec::new()).collect();
        self.staged_pos.clear();
        self.staged_deletes.clear();
    }

    /// Take all live staged rows in insertion order. Uses zero-copy
    /// `std::mem::take` when no staged slots were overwritten or deleted.
    #[allow(clippy::type_complexity)]
    fn take_live_staged(
        &mut self,
        dim: usize,
        meta_count: usize,
        dict_count: usize,
        tag_count: usize,
    ) -> (
        Vec<u64>,
        Vec<f32>,
        Vec<Vec<f64>>,
        Vec<Vec<String>>,
        Vec<Vec<Vec<String>>>,
    ) {
        let live_count = self.staged_pos.len();
        if live_count == self.staged_ids.len() {
            let ids = std::mem::take(&mut self.staged_ids);
            let flat = std::mem::take(&mut self.staged_flat);
            let meta = std::mem::take(&mut self.staged_meta);
            let dict = std::mem::take(&mut self.staged_dict);
            let tags = std::mem::take(&mut self.staged_tags);
            self.staged_alive.clear();
            self.staged_pos.clear();
            self.staged_meta = (0..meta_count).map(|_| Vec::new()).collect();
            self.staged_dict = (0..dict_count).map(|_| Vec::new()).collect();
            self.staged_tags = (0..tag_count).map(|_| Vec::new()).collect();
            return (ids, flat, meta, dict, tags);
        }
        let mut ids = Vec::with_capacity(live_count);
        let mut flat = Vec::with_capacity(live_count * dim);
        let mut meta: Vec<Vec<f64>> = (0..meta_count)
            .map(|_| Vec::with_capacity(live_count))
            .collect();
        let mut dict: Vec<Vec<String>> = (0..dict_count)
            .map(|_| Vec::with_capacity(live_count))
            .collect();
        let mut tags: Vec<Vec<Vec<String>>> = (0..tag_count)
            .map(|_| Vec::with_capacity(live_count))
            .collect();
        for (slot, &alive) in self.staged_alive.iter().enumerate() {
            if !alive {
                continue;
            }
            ids.push(self.staged_ids[slot]);
            flat.extend_from_slice(&self.staged_flat[slot * dim..(slot + 1) * dim]);
            for (j, mc) in meta.iter_mut().enumerate() {
                mc.push(self.staged_meta[j][slot]);
            }
            for (j, dc) in dict.iter_mut().enumerate() {
                dc.push(std::mem::take(&mut self.staged_dict[j][slot]));
            }
            for (j, tc) in tags.iter_mut().enumerate() {
                tc.push(std::mem::take(&mut self.staged_tags[j][slot]));
            }
        }
        self.staged_ids.clear();
        self.staged_alive.clear();
        self.staged_flat.clear();
        self.staged_meta = (0..meta_count).map(|_| Vec::new()).collect();
        self.staged_dict = (0..dict_count).map(|_| Vec::new()).collect();
        self.staged_tags = (0..tag_count).map(|_| Vec::new()).collect();
        self.staged_pos.clear();
        (ids, flat, meta, dict, tags)
    }
}

struct CachedTombBitset {
    tomb_td: Weak<rulite_store::TableData>,
    words: Arc<Vec<u64>>,
    count: usize,
}

struct BaseAnn {
    base_td: Weak<rulite_store::TableData>,
    shape: DataShapeProfile,
    bq1: Option<Arc<Bq1Index>>,
    sq4: Option<Arc<Sq4Index>>,
    sq8: Option<Arc<Sq8Index>>,
    hnsw: Option<Arc<HnswIndex>>,
    hnsw_m: usize,
    tomb_cache: Mutex<Option<CachedTombBitset>>,
    scratch_pool: Mutex<Vec<HnswSearchScratch>>,
}

impl BaseAnn {
    fn is_fresh_for(&self, td: &Arc<rulite_store::TableData>) -> bool {
        self.base_td.upgrade().is_some_and(|b| Arc::ptr_eq(&b, td))
    }

    fn has_any_index(&self) -> bool {
        self.bq1.is_some() || self.sq4.is_some() || self.sq8.is_some() || self.hnsw.is_some()
    }

    fn take_scratch(&self, n: usize) -> HnswSearchScratch {
        self.scratch_pool
            .lock()
            .unwrap()
            .pop()
            .unwrap_or_else(|| HnswSearchScratch::new(n))
    }

    fn return_scratch(&self, scratch: HnswSearchScratch) {
        let mut pool = self.scratch_pool.lock().unwrap();
        if pool.len() < 16 {
            pool.push(scratch);
        }
    }

    /// Return cached zero-copy `(Arc<Vec<u64>>, excluded_count)` bitset over
    /// base rows for `tomb_td`, rebuilding at most once per tombstone epoch.
    fn tomb_bitset_for(
        &self,
        base_td: &rulite_store::TableData,
        tomb_td: &Arc<rulite_store::TableData>,
    ) -> (Arc<Vec<u64>>, usize) {
        let mut guard = self.tomb_cache.lock().unwrap();
        if let Some(cached) = guard.as_ref() {
            if cached
                .tomb_td
                .upgrade()
                .is_some_and(|t| Arc::ptr_eq(&t, tomb_td))
            {
                return (Arc::clone(&cached.words), cached.count);
            }
        }
        let tomb_ids = collect_id_set(tomb_td.columns[0].as_f64(), tomb_td.columns[1].as_f64());
        let n = base_td.rows();
        let hi = base_td.columns[0].as_f64();
        let lo = base_td.columns[1].as_f64();
        let mut words = vec![0u64; n.div_ceil(64)];
        let mut count = 0usize;
        for i in 0..n {
            if tomb_ids.contains(&join_id(hi[i], lo[i])) {
                words[i >> 6] |= 1u64 << (i & 63);
                count += 1;
            }
        }
        let words = Arc::new(words);
        *guard = Some(CachedTombBitset {
            tomb_td: Arc::downgrade(tomb_td),
            words: Arc::clone(&words),
            count,
        });
        (words, count)
    }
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
    delta_table: u64,
    tomb_table: u64,
    tag_table: u64,
    name: String,
    dim: usize,
    metric: Metric,
    meta_names: Vec<String>,
    dict_specs: Vec<(String, DictMetaKind)>,
    tag_names: Vec<String>,
    inner: Mutex<Inner>,
    /// Opt-in ANN bundle (`Sq4`/`Sq8`/`Hnsw` + `DataShapeProfile`) bound to the
    /// committed base `TableData` (#9, #35, #102 Slice 3). Separate `RwLock` so
    /// concurrent ANN searches never contend with staging.
    base_ann: RwLock<Option<Arc<BaseAnn>>>,
    /// Lazy packed `u32` dictionary + tag posting caches for `base`/`delta` (#370).
    dict_cache: RwLock<Option<Arc<hybrid_api::CollectionDictCache>>>,
    /// Optional in-RAM F9 FTS + Okapi BM25 index for [`Collection::hybrid_search`] (#370).
    text_index: RwLock<Option<Arc<HybridTextIndex>>>,
}

impl Collection {
    #[allow(clippy::too_many_arguments)]
    fn empty(
        store: Arc<Store>,
        table: u64,
        delta_table: u64,
        tomb_table: u64,
        tag_table: u64,
        name: String,
        dim: usize,
        metric: Metric,
        meta_names: Vec<String>,
        dict_specs: Vec<(String, DictMetaKind)>,
        tag_names: Vec<String>,
    ) -> Collection {
        let staged_meta = meta_names.iter().map(|_| Vec::new()).collect();
        let staged_dict = dict_specs.iter().map(|_| Vec::new()).collect();
        let staged_tags = tag_names.iter().map(|_| Vec::new()).collect();
        Collection {
            store,
            table,
            delta_table,
            tomb_table,
            tag_table,
            name,
            dim,
            metric,
            meta_names,
            dict_specs,
            tag_names,
            inner: Mutex::new(Inner {
                staged_meta,
                staged_dict,
                staged_tags,
                ..Inner::default()
            }),
            base_ann: RwLock::new(None),
            dict_cache: RwLock::new(None),
            text_index: RwLock::new(None),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn from_snapshot(
        store: Arc<Store>,
        table: u64,
        delta_table: u64,
        tomb_table: u64,
        tag_table: u64,
        name: String,
        dim: usize,
        metric: Metric,
        meta_names: Vec<String>,
        dict_specs: Vec<(String, DictMetaKind)>,
        tag_names: Vec<String>,
        base_td: &rulite_store::TableData,
        delta_td: Option<&rulite_store::TableData>,
        tomb_td: Option<&rulite_store::TableData>,
        tag_td: Option<&rulite_store::TableData>,
    ) -> Collection {
        let committed_base_ids =
            collect_id_set(base_td.columns[0].as_f64(), base_td.columns[1].as_f64());
        let committed_delta_ids = delta_td
            .map(|d| collect_id_set(d.columns[0].as_f64(), d.columns[1].as_f64()))
            .unwrap_or_default();
        let committed_tomb_ids = tomb_td
            .map(|t| collect_id_set(t.columns[0].as_f64(), t.columns[1].as_f64()))
            .unwrap_or_default();
        let committed_tags = if tag_names.is_empty() {
            HashMap::new()
        } else {
            tag_td
                .map(|t| hybrid_api::load_tag_map(t, &tag_names))
                .unwrap_or_default()
        };
        let staged_meta = meta_names.iter().map(|_| Vec::new()).collect();
        let staged_dict = dict_specs.iter().map(|_| Vec::new()).collect();
        let staged_tags = tag_names.iter().map(|_| Vec::new()).collect();
        Collection {
            store,
            table,
            delta_table,
            tomb_table,
            tag_table,
            name,
            dim,
            metric,
            meta_names,
            dict_specs,
            tag_names,
            inner: Mutex::new(Inner {
                staged_meta,
                staged_dict,
                staged_tags,
                committed_base_ids,
                committed_tomb_ids,
                committed_delta_ids,
                committed_tags,
                ..Inner::default()
            }),
            base_ann: RwLock::new(None),
            dict_cache: RwLock::new(None),
            text_index: RwLock::new(None),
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

    /// Live committed rows in the flushed snapshot (`(base - tombstones) + delta`).
    /// Staged (unflushed) mutations are not included. O(1) beyond pinning the reader.
    pub fn len(&self) -> usize {
        let r = self.store.reader();
        let base = r.rows(self.table).unwrap_or(0);
        let delta = r.rows(self.delta_table).unwrap_or(0);
        let tomb = r.rows(self.tomb_table).unwrap_or(0);
        base.saturating_sub(tomb) + delta
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Physical rows in the base segment (including tombstoned rows until [`Self::compact`]).
    pub fn base_len(&self) -> usize {
        self.store.reader().rows(self.table).unwrap_or(0)
    }

    /// Live rows currently stored in the delta segment (reclaimed into base on [`Self::compact`]).
    pub fn delta_len(&self) -> usize {
        self.store.reader().rows(self.delta_table).unwrap_or(0)
    }

    /// Tombstoned (deleted or superseded) base-segment ids waiting for [`Self::compact`].
    pub fn tombstone_len(&self) -> usize {
        self.store.reader().rows(self.tomb_table).unwrap_or(0)
    }

    /// Live insert/upsert rows staged but not yet flushed.
    pub fn staged_len(&self) -> usize {
        self.inner.lock().unwrap().staged_pos.len()
    }

    /// Delete operations staged but not yet flushed.
    pub fn staged_deletes_len(&self) -> usize {
        self.inner.lock().unwrap().staged_deletes.len()
    }

    fn validate_row(&self, vector: &[f32], meta: &[f64]) -> Result<()> {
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
        Ok(())
    }

    /// Stage a contiguous batch of new rows atomically. Validates dimensions,
    /// finiteness (vectors and metadata), metadata arity, and id uniqueness
    /// (including intra-batch duplicates) before mutating staging state.
    /// Re-inserting previously deleted ids is allowed. Rows become searchable
    /// only after [`Collection::flush`]. O(B · (D + M)).
    pub fn insert_batch(
        &self,
        ids: &[u64],
        flat_vectors: &[f32],
        meta_cols: &[&[f64]],
    ) -> Result<()> {
        if self.has_dict_schema() {
            return Err(VecError::Schema(
                "collection has dictionary/tag metadata; use insert_with_dict".into(),
            ));
        }
        let batch_len = ids.len();
        let expected_flat =
            batch_len
                .checked_mul(self.dim)
                .ok_or(VecError::Vector(VectorError::DimMismatch {
                    expected: usize::MAX,
                    got: flat_vectors.len(),
                }))?;
        if flat_vectors.len() != expected_flat {
            return Err(VecError::Vector(VectorError::DimMismatch {
                expected: expected_flat,
                got: flat_vectors.len(),
            }));
        }
        if meta_cols.len() != self.meta_names.len() {
            return Err(VecError::Schema(format!(
                "metadata arity {} does not match schema ({} columns)",
                meta_cols.len(),
                self.meta_names.len()
            )));
        }
        for &mc in meta_cols {
            if mc.len() != batch_len {
                return Err(VecError::Schema(format!(
                    "metadata column length {} does not match batch length {batch_len}",
                    mc.len()
                )));
            }
        }
        for (i, &v) in flat_vectors.iter().enumerate() {
            if !v.is_finite() {
                return Err(VecError::Vector(VectorError::NonFinite { index: i }));
            }
        }
        for &mc in meta_cols {
            for &v in mc {
                if !v.is_finite() {
                    return Err(VecError::Schema("metadata values must be finite".into()));
                }
            }
        }
        if batch_len == 0 {
            return Ok(());
        }

        let mut inner = self.inner.lock().unwrap();
        let base_slot = inner.staged_ids.len();
        inner.staged_pos.reserve(batch_len);
        for (off, &id) in ids.iter().enumerate() {
            if inner.is_committed_live(id) && !inner.staged_deletes.contains(&id) {
                for &prev_id in &ids[..off] {
                    inner.staged_pos.remove(&prev_id);
                }
                return Err(VecError::DuplicateId(id));
            }
            if let Some(existing_slot) = inner.staged_pos.insert(id, base_slot + off) {
                if existing_slot < base_slot {
                    inner.staged_pos.insert(id, existing_slot);
                }
                for &prev_id in &ids[..off] {
                    inner.staged_pos.remove(&prev_id);
                }
                return Err(VecError::DuplicateId(id));
            }
        }
        if !inner.staged_deletes.is_empty() {
            for &id in ids {
                inner.staged_deletes.remove(&id);
            }
        }
        inner.staged_ids.extend_from_slice(ids);
        inner.staged_alive.resize(base_slot + batch_len, true);
        inner.staged_flat.extend_from_slice(flat_vectors);
        for (dst, &src) in inner.staged_meta.iter_mut().zip(meta_cols.iter()) {
            dst.extend_from_slice(src);
        }
        Ok(())
    }

    /// Stage one new row. Validates dimension, finiteness (vector and
    /// metadata), metadata arity, and id uniqueness against currently
    /// live (staged + committed) rows. Re-inserting a previously deleted
    /// id is allowed. The row becomes searchable only after [`Collection::flush`].
    /// O(D + M).
    pub fn insert(&self, id: u64, vector: &[f32], meta: &[f64]) -> Result<()> {
        if self.has_dict_schema() {
            return Err(VecError::Schema(
                "collection has dictionary/tag metadata; use insert_with_dict".into(),
            ));
        }
        self.validate_row(vector, meta)?;
        let mut inner = self.inner.lock().unwrap();
        if inner.is_live(id) {
            return Err(VecError::DuplicateId(id));
        }
        inner.staged_deletes.remove(&id);
        let slot = inner.staged_ids.len();
        inner.staged_ids.push(id);
        inner.staged_alive.push(true);
        inner.staged_flat.extend_from_slice(vector);
        for (j, &v) in meta.iter().enumerate() {
            inner.staged_meta[j].push(v);
        }
        inner.staged_pos.insert(id, slot);
        Ok(())
    }

    /// Stage an insert-or-replace for `id` (issue #102 Slice 2).
    /// If `id` is already live (staged, in delta, or in base), the new
    /// vector and metadata replace it atomically on [`Collection::flush`].
    /// O(D + M).
    pub fn upsert(&self, id: u64, vector: &[f32], meta: &[f64]) -> Result<()> {
        if self.has_dict_schema() {
            return Err(VecError::Schema(
                "collection has dictionary/tag metadata; use upsert_with_dict".into(),
            ));
        }
        self.validate_row(vector, meta)?;
        let mut inner = self.inner.lock().unwrap();
        inner.staged_deletes.remove(&id);
        if let Some(old_slot) = inner.staged_pos.remove(&id) {
            inner.staged_alive[old_slot] = false;
        }
        let slot = inner.staged_ids.len();
        inner.staged_ids.push(id);
        inner.staged_alive.push(true);
        inner.staged_flat.extend_from_slice(vector);
        for (j, &v) in meta.iter().enumerate() {
            inner.staged_meta[j].push(v);
        }
        inner.staged_pos.insert(id, slot);
        Ok(())
    }

    /// Stage deletion of `id` (issue #102 Slice 2).
    /// Returns `Ok(true)` if `id` was live (staged or committed) and is now
    /// marked for deletion; returns `Ok(false)` if `id` was not live.
    /// Becomes visible to searches atomically on [`Collection::flush`];
    /// base-segment space is reclaimed on [`Collection::compact`]. O(1).
    pub fn delete(&self, id: u64) -> Result<bool> {
        let mut inner = self.inner.lock().unwrap();
        if !inner.is_live(id) {
            return Ok(false);
        }
        if let Some(old_slot) = inner.staged_pos.remove(&id) {
            inner.staged_alive[old_slot] = false;
        }
        if inner.is_committed_live(id) {
            inner.staged_deletes.insert(id);
        }
        Ok(true)
    }

    /// Publish all staged inserts, upserts, and deletes as one new atomic
    /// store epoch and return that epoch. An empty flush is a no-op returning
    /// the current epoch.
    ///
    /// - **Bulk path (empty base, no delta, no staged deletes):** writes
    ///   directly into the base segment (zero-copy move, identical to Slice 1).
    /// - **Delta path (non-empty base or deletes):** updates ONLY the delta
    ///   (`vecd_`) and tombstone (`vect_`) tables in one atomic `commit_tables`
    ///   epoch — O(|delta| + |staged|), never rewriting the base segment.
    ///
    /// All-or-nothing: a crash or error mid-flush leaves the store at the
    /// previous committed epoch.
    pub fn flush(&self) -> Result<u64> {
        let mut inner = self.inner.lock().unwrap();
        if inner.staged_pos.is_empty() && inner.staged_deletes.is_empty() {
            inner.reset_staging(
                self.meta_names.len(),
                self.dict_specs.len(),
                self.tag_names.len(),
            );
            return Ok(self.store.epoch());
        }
        let reader = self.store.reader();
        let cur_base = reader
            .table(self.table)
            .expect("collection table must exist");
        let cur_delta = reader.table(self.delta_table);
        let num_meta = self.meta_names.len();
        let num_dict = self.dict_specs.len();
        let num_tags = self.tag_names.len();

        // Bulk path onto empty base with no prior delta and no staged deletes.
        if cur_base.rows() == 0
            && cur_delta.as_ref().is_none_or(|d| d.rows() == 0)
            && inner.staged_deletes.is_empty()
        {
            let (batch_ids, flat, meta_cols, dict_cols, tag_cols) =
                inner.take_live_staged(self.dim, num_meta, num_dict, num_tags);
            let b = batch_ids.len();
            let mut id_hi = Vec::with_capacity(b);
            let mut id_lo = Vec::with_capacity(b);
            for &id in &batch_ids {
                let (hi, lo) = split_id(id);
                id_hi.push(hi);
                id_lo.push(lo);
            }
            let mut columns = Vec::with_capacity(3 + meta_cols.len() + dict_cols.len());
            columns.push(rulite_store::Column::F64(id_hi));
            columns.push(rulite_store::Column::F64(id_lo));
            columns.push(rulite_store::Column::Vector(VectorColumn::from_flat(
                self.dim, flat,
            )?));
            for mc in meta_cols {
                columns.push(rulite_store::Column::F64(mc));
            }
            for dc in dict_cols {
                columns.push(rulite_store::Column::Text(TextColumn::from_strings(&dc)));
            }
            let td = rulite_store::TableData {
                id: cur_base.id,
                name: cur_base.name.clone(),
                defs: cur_base.defs.clone(),
                fks: cur_base.fks.clone(),
                columns,
                aggs: cur_base.aggs.clone(),
            };
            let mut tables = vec![td];
            let new_tags = if num_tags > 0 {
                let mut m = inner.committed_tags.clone();
                for (idx, &id) in batch_ids.iter().enumerate() {
                    let row_tags: Vec<Vec<String>> =
                        tag_cols.iter().map(|tc| tc[idx].clone()).collect();
                    m.insert(id, row_tags);
                }
                tables.push(hybrid_api::build_tag_table(
                    self.tag_table,
                    self.metric,
                    &self.name,
                    &self.tag_names,
                    &m,
                ));
                Some(m)
            } else {
                None
            };
            return match self.store.commit_tables(tables) {
                Ok(epoch) => {
                    inner.committed_base_ids.reserve(batch_ids.len());
                    inner.committed_base_ids.extend(batch_ids);
                    if let Some(m) = new_tags {
                        inner.committed_tags = m;
                    }
                    *self.dict_cache.write().unwrap() = None;
                    let mut guard = self.base_ann.write().unwrap();
                    let cur = self.store.reader().table(self.table);
                    if !guard
                        .as_ref()
                        .is_some_and(|a| cur.as_ref().is_some_and(|c| a.is_fresh_for(c)))
                    {
                        *guard = None;
                    }
                    Ok(epoch)
                }
                Err(e) => Err(e.into()),
            };
        }

        // Delta + tombstones incremental path (never rewrites base!).
        let deleted_ids = std::mem::take(&mut inner.staged_deletes);
        let (batch_ids, batch_flat, batch_meta, batch_dict, batch_tags) =
            inner.take_live_staged(self.dim, num_meta, num_dict, num_tags);
        let written_set: HashSet<u64> = batch_ids.iter().copied().collect();

        // Update tombstones: any deleted or overwritten base id is tombstoned.
        let mut new_tomb_ids = inner.committed_tomb_ids.clone();
        for &id in deleted_ids.iter().chain(written_set.iter()) {
            if inner.committed_base_ids.contains(&id) {
                new_tomb_ids.insert(id);
            }
        }

        // Build new delta = surviving old delta rows (in order) + new staged rows (in order).
        let old_delta_rows = cur_delta.as_ref().map_or(0, |d| d.rows());
        let cap = old_delta_rows + batch_ids.len();
        let mut d_hi = Vec::with_capacity(cap);
        let mut d_lo = Vec::with_capacity(cap);
        let mut d_flat = Vec::with_capacity(cap * self.dim);
        let mut d_meta: Vec<Vec<f64>> = (0..num_meta).map(|_| Vec::with_capacity(cap)).collect();
        let mut d_dict: Vec<Vec<String>> = (0..num_dict).map(|_| Vec::with_capacity(cap)).collect();
        let mut new_delta_ids = HashSet::with_capacity(cap);

        if let Some(old_d) = &cur_delta {
            let o_hi = old_d.columns[0].as_f64();
            let o_lo = old_d.columns[1].as_f64();
            let o_vec = old_d.columns[2].as_vector().expect("delta vec column");
            let o_meta: Vec<&[f64]> = (0..num_meta)
                .map(|j| old_d.columns[3 + j].as_f64())
                .collect();
            for i in 0..old_d.rows() {
                let id = join_id(o_hi[i], o_lo[i]);
                if deleted_ids.contains(&id) || written_set.contains(&id) {
                    continue;
                }
                d_hi.push(o_hi[i]);
                d_lo.push(o_lo[i]);
                d_flat.extend_from_slice(o_vec.row(i));
                for (j, mc) in d_meta.iter_mut().enumerate() {
                    mc.push(o_meta[j][i]);
                }
                for (j, dc) in d_dict.iter_mut().enumerate() {
                    let rulite_store::Column::Text(tc) = &old_d.columns[3 + num_meta + j] else {
                        unreachable!("delta dict column must be Text");
                    };
                    dc.push(tc.value_at(i).to_string());
                }
                new_delta_ids.insert(id);
            }
        }
        for (idx, &id) in batch_ids.iter().enumerate() {
            let (hi, lo) = split_id(id);
            d_hi.push(hi);
            d_lo.push(lo);
            d_flat.extend_from_slice(&batch_flat[idx * self.dim..(idx + 1) * self.dim]);
            for (j, mc) in d_meta.iter_mut().enumerate() {
                mc.push(batch_meta[j][idx]);
            }
            for (j, dc) in d_dict.iter_mut().enumerate() {
                dc.push(batch_dict[j][idx].clone());
            }
            new_delta_ids.insert(id);
        }

        let mut delta_cols = Vec::with_capacity(3 + d_meta.len() + d_dict.len());
        delta_cols.push(rulite_store::Column::F64(d_hi));
        delta_cols.push(rulite_store::Column::F64(d_lo));
        delta_cols.push(rulite_store::Column::Vector(VectorColumn::from_flat(
            self.dim, d_flat,
        )?));
        for mc in d_meta {
            delta_cols.push(rulite_store::Column::F64(mc));
        }
        for dc in d_dict {
            delta_cols.push(rulite_store::Column::Text(TextColumn::from_strings(&dc)));
        }
        let delta_td = rulite_store::TableData {
            id: self.delta_table,
            name: format!("vecd_{}_{}", metric_tag(self.metric), self.name),
            defs: cur_base.defs.clone(),
            fks: Vec::new(),
            columns: delta_cols,
            aggs: Vec::new(),
        };
        let tomb_td = build_tomb_table(self.tomb_table, self.metric, &self.name, &new_tomb_ids);
        let mut tables = vec![delta_td, tomb_td];
        let new_tags = if num_tags > 0 {
            let mut m = inner.committed_tags.clone();
            for &id in &deleted_ids {
                m.remove(&id);
            }
            for (idx, &id) in batch_ids.iter().enumerate() {
                let row_tags: Vec<Vec<String>> =
                    batch_tags.iter().map(|tc| tc[idx].clone()).collect();
                m.insert(id, row_tags);
            }
            tables.push(hybrid_api::build_tag_table(
                self.tag_table,
                self.metric,
                &self.name,
                &self.tag_names,
                &m,
            ));
            Some(m)
        } else {
            None
        };

        match self.store.commit_tables(tables) {
            Ok(epoch) => {
                inner.committed_tomb_ids = new_tomb_ids;
                inner.committed_delta_ids = new_delta_ids;
                if let Some(m) = new_tags {
                    inner.committed_tags = m;
                }
                *self.dict_cache.write().unwrap() = None;
                Ok(epoch)
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Compact committed segments into a single clean base segment
    /// (issue #102 Slice 2): merges `(base \ tombstones) ∪ delta` in exact
    /// logical row order, clears `delta` and `tombstones`, and publishes all
    /// three tables in one atomic epoch. Reclaims all tombstones and
    /// superseded rows. Staged (unflushed) mutations remain staged and intact.
    /// No-op returning the current epoch when delta and tombstones are empty.
    pub fn compact(&self) -> Result<u64> {
        let mut inner = self.inner.lock().unwrap();
        let reader = self.store.reader();
        let cur_base = reader
            .table(self.table)
            .expect("collection table must exist");
        let cur_delta = reader.table(self.delta_table);
        let cur_tomb = reader.table(self.tomb_table);

        let delta_rows = cur_delta.as_ref().map_or(0, |d| d.rows());
        let tomb_rows = cur_tomb.as_ref().map_or(0, |t| t.rows());
        if delta_rows == 0 && tomb_rows == 0 {
            return Ok(self.store.epoch());
        }

        let num_meta = self.meta_names.len();
        let num_dict = self.dict_specs.len();
        let live_cap = cur_base.rows().saturating_sub(tomb_rows) + delta_rows;
        let mut hi = Vec::with_capacity(live_cap);
        let mut lo = Vec::with_capacity(live_cap);
        let mut flat = Vec::with_capacity(live_cap * self.dim);
        let mut meta: Vec<Vec<f64>> = (0..num_meta)
            .map(|_| Vec::with_capacity(live_cap))
            .collect();
        let mut dict: Vec<Vec<String>> = (0..num_dict)
            .map(|_| Vec::with_capacity(live_cap))
            .collect();
        let mut new_base_ids = HashSet::with_capacity(live_cap);

        let b_hi = cur_base.columns[0].as_f64();
        let b_lo = cur_base.columns[1].as_f64();
        let b_vec = cur_base.columns[2].as_vector().expect("base vec column");
        let b_meta: Vec<&[f64]> = (0..num_meta)
            .map(|j| cur_base.columns[3 + j].as_f64())
            .collect();
        for i in 0..cur_base.rows() {
            let id = join_id(b_hi[i], b_lo[i]);
            if inner.committed_tomb_ids.contains(&id) {
                continue;
            }
            hi.push(b_hi[i]);
            lo.push(b_lo[i]);
            flat.extend_from_slice(b_vec.row(i));
            for (j, mc) in meta.iter_mut().enumerate() {
                mc.push(b_meta[j][i]);
            }
            for (j, dc) in dict.iter_mut().enumerate() {
                let rulite_store::Column::Text(tc) = &cur_base.columns[3 + num_meta + j] else {
                    unreachable!("base dict column must be Text");
                };
                dc.push(tc.value_at(i).to_string());
            }
            new_base_ids.insert(id);
        }

        if let Some(d) = &cur_delta {
            let d_hi = d.columns[0].as_f64();
            let d_lo = d.columns[1].as_f64();
            let d_vec = d.columns[2].as_vector().expect("delta vec column");
            let d_meta: Vec<&[f64]> = (0..num_meta).map(|j| d.columns[3 + j].as_f64()).collect();
            for i in 0..d.rows() {
                let id = join_id(d_hi[i], d_lo[i]);
                hi.push(d_hi[i]);
                lo.push(d_lo[i]);
                flat.extend_from_slice(d_vec.row(i));
                for (j, mc) in meta.iter_mut().enumerate() {
                    mc.push(d_meta[j][i]);
                }
                for (j, dc) in dict.iter_mut().enumerate() {
                    let rulite_store::Column::Text(tc) = &d.columns[3 + num_meta + j] else {
                        unreachable!("delta dict column must be Text");
                    };
                    dc.push(tc.value_at(i).to_string());
                }
                new_base_ids.insert(id);
            }
        }

        let mut base_cols = Vec::with_capacity(3 + meta.len() + dict.len());
        base_cols.push(rulite_store::Column::F64(hi));
        base_cols.push(rulite_store::Column::F64(lo));
        base_cols.push(rulite_store::Column::Vector(VectorColumn::from_flat(
            self.dim, flat,
        )?));
        for mc in meta {
            base_cols.push(rulite_store::Column::F64(mc));
        }
        for dc in dict {
            base_cols.push(rulite_store::Column::Text(TextColumn::from_strings(&dc)));
        }
        let new_base = rulite_store::TableData {
            id: cur_base.id,
            name: cur_base.name.clone(),
            defs: cur_base.defs.clone(),
            fks: cur_base.fks.clone(),
            columns: base_cols,
            aggs: cur_base.aggs.clone(),
        };

        let mut empty_delta_cols = vec![
            rulite_store::Column::F64(Vec::new()),
            rulite_store::Column::F64(Vec::new()),
            rulite_store::Column::Vector(VectorColumn::from_flat(self.dim, Vec::new())?),
        ];
        for _ in 0..num_meta {
            empty_delta_cols.push(rulite_store::Column::F64(Vec::new()));
        }
        for _ in 0..num_dict {
            empty_delta_cols.push(rulite_store::Column::Text(TextColumn::from_strings(&[])));
        }
        let empty_delta = rulite_store::TableData {
            id: self.delta_table,
            name: format!("vecd_{}_{}", metric_tag(self.metric), self.name),
            defs: cur_base.defs.clone(),
            fks: Vec::new(),
            columns: empty_delta_cols,
            aggs: Vec::new(),
        };
        let empty_tomb =
            build_tomb_table(self.tomb_table, self.metric, &self.name, &HashSet::new());

        match self
            .store
            .commit_tables(vec![new_base, empty_delta, empty_tomb])
        {
            Ok(epoch) => {
                inner.committed_base_ids = new_base_ids;
                inner.committed_tomb_ids.clear();
                inner.committed_delta_ids.clear();
                *self.dict_cache.write().unwrap() = None;
                // Base segment was replaced; drop stale ANN indexes immediately so RAM is freed
                // while preserving any index freshly built concurrently for the new base snapshot.
                let mut guard = self.base_ann.write().unwrap();
                let cur = self.store.reader().table(self.table);
                if !guard
                    .as_ref()
                    .is_some_and(|a| cur.as_ref().is_some_and(|c| a.is_fresh_for(c)))
                {
                    *guard = None;
                }
                Ok(epoch)
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Build an opt-in in-RAM HNSW index over the current committed `base` segment
    /// (issue #102 Slice 3). Exact [`Collection::search`] remains the default and
    /// oracle; [`Collection::search_ann`] uses this index over `base` while
    /// excluding tombstones and merging exact `delta` results under one pinned epoch.
    pub fn build_hnsw(&self, config: HnswConfig) -> Result<HnswBuildStats> {
        let reader = self.store.reader();
        let td = reader
            .table(self.table)
            .expect("collection table must exist");
        let vec_col = td.columns[2]
            .as_vector()
            .expect("layout checked at open/create");
        let t0 = Instant::now();
        let index = HnswIndex::build(
            vec_col,
            HnswParams {
                m: config.m,
                ef_construction: config.ef_construction,
                seed: config.seed,
                metric: self.metric,
            },
        )?;
        let build_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let stats = HnswBuildStats {
            nodes: index.len(),
            memory_bytes: index.memory_bytes(),
            bytes_per_vector: index.bytes_per_vector(),
            build_ms,
        };
        let shape = {
            let cur = self.base_ann.read().unwrap();
            cur.as_ref()
                .filter(|a| a.is_fresh_for(&td))
                .map(|a| a.shape)
        }
        .unwrap_or_else(|| probe_data_shape(vec_col, self.metric));

        // Only install if `self.table` has not been replaced by a concurrent
        // `compact()` or bulk `flush()` while the graph was building.
        let mut guard = self.base_ann.write().unwrap();
        let still_current = self
            .store
            .reader()
            .table(self.table)
            .is_some_and(|cur| Arc::ptr_eq(&cur, &td));
        if still_current {
            let (prev_bq1, prev_sq4, prev_sq8) =
                match guard.as_ref().filter(|a| a.is_fresh_for(&td)) {
                    Some(prev) => (prev.bq1.clone(), prev.sq4.clone(), prev.sq8.clone()),
                    None => (None, None, None),
                };
            *guard = Some(Arc::new(BaseAnn {
                base_td: Arc::downgrade(&td),
                shape,
                bq1: prev_bq1,
                sq4: prev_sq4,
                sq8: prev_sq8,
                hnsw: Some(Arc::new(index)),
                hnsw_m: config.m,
                tomb_cache: Mutex::new(None),
                scratch_pool: Mutex::new(Vec::new()),
            }));
        }
        Ok(stats)
    }

    /// Build opt-in adaptive ANN indexes (`Sq8`/`Sq4` + optional regime-gated `Hnsw`)
    /// over the current committed `base` segment (issues #9, #35, #102).
    ///
    /// Runs [`probe_data_shape`] once (< 15 ms, O(1) in `N`). Under
    /// [`HnswBuildMode::Auto`], HNSW is built ONLY when the data exhibits
    /// clustered/structured geometry (`N >= 8_192`), skipping graph build on
    /// uniform high-dimensional data where Direct-SIMD SQ8/SQ4 dominates.
    pub fn build_ann(&self, config: AnnBuildConfig) -> Result<AnnBuildStats> {
        let t_total = Instant::now();
        let reader = self.store.reader();
        let td = reader
            .table(self.table)
            .expect("collection table must exist");
        let vec_col = td.columns[2]
            .as_vector()
            .expect("layout checked at open/create");
        let n = vec_col.len();

        let t_probe = Instant::now();
        let shape = probe_data_shape(vec_col, self.metric);
        let probe_ms = t_probe.elapsed().as_secs_f64() * 1000.0;

        let t_quant = Instant::now();
        let bq1 = match config.quant {
            QuantBuildMode::Bq1Only | QuantBuildMode::All => {
                Some(Bq1Index::build(vec_col, self.metric)?)
            }
            QuantBuildMode::Sq4Only
            | QuantBuildMode::Sq8Only
            | QuantBuildMode::Sq4AndSq8
            | QuantBuildMode::None => None,
        };
        let sq4 = match config.quant {
            QuantBuildMode::Sq4Only | QuantBuildMode::Sq4AndSq8 | QuantBuildMode::All => {
                Some(Sq4Index::build(vec_col, self.metric)?)
            }
            QuantBuildMode::Bq1Only | QuantBuildMode::Sq8Only | QuantBuildMode::None => None,
        };
        let sq8 = match config.quant {
            QuantBuildMode::Sq8Only | QuantBuildMode::Sq4AndSq8 | QuantBuildMode::All => {
                Some(Sq8Index::build(vec_col, self.metric)?)
            }
            QuantBuildMode::Bq1Only | QuantBuildMode::Sq4Only | QuantBuildMode::None => None,
        };
        let quant_ms = t_quant.elapsed().as_secs_f64() * 1000.0;

        let want_hnsw = match config.hnsw {
            HnswBuildMode::Always => true,
            HnswBuildMode::Never => false,
            HnswBuildMode::Auto => n >= 8_192 && shape.regime != DataRegime::UniformHighDim,
        };
        let t_hnsw = Instant::now();
        let hnsw = if want_hnsw {
            Some(HnswIndex::build(
                vec_col,
                HnswParams {
                    m: config.hnsw_config.m,
                    ef_construction: config.hnsw_config.ef_construction,
                    seed: config.hnsw_config.seed,
                    metric: self.metric,
                },
            )?)
        } else {
            None
        };
        let hnsw_ms = t_hnsw.elapsed().as_secs_f64() * 1000.0;

        let bq1_bytes = bq1.as_ref().map_or(0, Bq1Index::memory_bytes);
        let sq4_bytes = sq4.as_ref().map_or(0, Sq4Index::memory_bytes);
        let sq8_bytes = sq8.as_ref().map_or(0, Sq8Index::memory_bytes);
        let hnsw_bytes = hnsw.as_ref().map_or(0, HnswIndex::memory_bytes);
        let total_bytes = bq1_bytes + sq4_bytes + sq8_bytes + hnsw_bytes;

        let mut guard = self.base_ann.write().unwrap();
        let still_current = self
            .store
            .reader()
            .table(self.table)
            .is_some_and(|cur| Arc::ptr_eq(&cur, &td));
        if still_current {
            *guard = Some(Arc::new(BaseAnn {
                base_td: Arc::downgrade(&td),
                shape,
                bq1: bq1.map(Arc::new),
                sq4: sq4.map(Arc::new),
                sq8: sq8.map(Arc::new),
                hnsw: hnsw.map(Arc::new),
                hnsw_m: config.hnsw_config.m,
                tomb_cache: Mutex::new(None),
                scratch_pool: Mutex::new(Vec::new()),
            }));
        }
        let total_ms = t_total.elapsed().as_secs_f64() * 1000.0;
        Ok(AnnBuildStats {
            nodes: n,
            shape,
            bq1_bytes,
            sq4_bytes,
            sq8_bytes,
            hnsw_bytes,
            total_bytes,
            probe_ms,
            quant_ms,
            hnsw_ms,
            total_ms,
        })
    }

    /// Drop any built in-RAM HNSW graph (preserving built quantized indexes if present).
    pub fn drop_hnsw(&self) {
        let mut guard = self.base_ann.write().unwrap();
        if let Some(ann) = guard.as_ref() {
            if ann.bq1.is_none() && ann.sq4.is_none() && ann.sq8.is_none() {
                *guard = None;
            } else if ann.hnsw.is_some() {
                *guard = Some(Arc::new(BaseAnn {
                    base_td: ann.base_td.clone(),
                    shape: ann.shape,
                    bq1: ann.bq1.clone(),
                    sq4: ann.sq4.clone(),
                    sq8: ann.sq8.clone(),
                    hnsw: None,
                    hnsw_m: 0,
                    tomb_cache: Mutex::new(None),
                    scratch_pool: Mutex::new(Vec::new()),
                }));
            }
        }
    }

    /// Drop all built in-RAM ANN indexes (`Sq4`, `Sq8`, `Hnsw`) to release memory.
    pub fn drop_ann(&self) {
        *self.base_ann.write().unwrap() = None;
    }

    /// Returns `true` iff an in-RAM HNSW index is built and bound to the current
    /// committed `base` snapshot (stays `true` across incremental delta flushes;
    /// becomes `false` after [`Collection::compact`], [`Collection::drop_hnsw`],
    /// or [`Collection::drop_ann`]).
    pub fn has_fresh_hnsw(&self) -> bool {
        let reader = self.store.reader();
        let Some(td) = reader.table(self.table) else {
            return false;
        };
        self.base_ann
            .read()
            .unwrap()
            .as_ref()
            .is_some_and(|a| a.is_fresh_for(&td) && a.hnsw.is_some())
    }

    /// Returns `true` iff any fresh ANN index (`Sq4`, `Sq8`, or `Hnsw`) is bound
    /// to the current committed `base` snapshot.
    pub fn has_fresh_ann(&self) -> bool {
        let reader = self.store.reader();
        let Some(td) = reader.table(self.table) else {
            return false;
        };
        self.base_ann
            .read()
            .unwrap()
            .as_ref()
            .is_some_and(|a| a.is_fresh_for(&td) && a.has_any_index())
    }

    /// Cached [`DataShapeProfile`] from the current fresh ANN build, if any.
    pub fn data_shape(&self) -> Option<DataShapeProfile> {
        let reader = self.store.reader();
        let td = reader.table(self.table)?;
        self.base_ann
            .read()
            .unwrap()
            .as_ref()
            .filter(|a| a.is_fresh_for(&td))
            .map(|a| a.shape)
    }

    /// Preview the deterministic [`SearchPlan`] that [`Collection::search_with_policy`]
    /// would choose for `(k, policy, selectivity_hint)` against the current snapshot.
    pub fn explain_search(
        &self,
        k: usize,
        policy: AnnPolicy,
        selectivity_hint: Option<f64>,
    ) -> SearchPlan {
        let reader = self.store.reader();
        let td = reader
            .table(self.table)
            .expect("collection table must exist");
        let tomb_rows = reader.rows(self.tomb_table).unwrap_or(0);
        let base_n = td.rows();
        let live_base = base_n.saturating_sub(tomb_rows);
        let sel = selectivity_hint
            .filter(|v| v.is_finite())
            .unwrap_or(1.0)
            .clamp(0.0, 1.0);
        let allowed_rows = ((live_base as f64) * sel).round() as usize;
        let ann = self
            .base_ann
            .read()
            .unwrap()
            .as_ref()
            .filter(|a| a.is_fresh_for(&td))
            .cloned();
        plan_vector_search(&PlannerInput {
            total_rows: base_n,
            allowed_rows: allowed_rows.min(live_base),
            dim: self.dim,
            k,
            policy,
            shape: ann.as_ref().map(|a| a.shape),
            has_bq1: ann.as_ref().is_some_and(|a| a.bq1.is_some()),
            has_sq4: ann.as_ref().is_some_and(|a| a.sq4.is_some()),
            has_sq8: ann.as_ref().is_some_and(|a| a.sq8.is_some()),
            has_hnsw: ann.as_ref().is_some_and(|a| a.hnsw.is_some()),
            hnsw_m: ann.as_ref().map_or(16, |a| a.hnsw_m),
        })
    }

    /// Adaptive, explainable vector search over one pinned epoch (issues #9, #35, #102).
    ///
    /// - Evaluates metadata filters via the cached Rul `VerifiedHandle::execute_mask`
    ///   program ONCE to obtain the exact live candidate set `allowed_rows`.
    /// - Calls [`plan_vector_search`] to select `Exact`, `QuantizedScan(Sq8|Sq4)`,
    ///   or `Hnsw` based on `(N, allowed_rows, dim, k, DataShapeProfile, AnnPolicy)`.
    /// - Always reranks candidates with exact `f64` distances (bit-identical `Hit.distance`)
    ///   and merges exact `delta` results under the normative `(distance, logical_pos)` order.
    pub fn search_with_policy(
        &self,
        query: &[f32],
        k: usize,
        policy: AnnPolicy,
        filter: Option<&[MetaFilter]>,
    ) -> Result<SearchOutcome> {
        // Validate query + filter column names upfront so errors hold even on empty tables / k=0.
        if query.len() != self.dim {
            return Err(VecError::Vector(VectorError::DimMismatch {
                expected: self.dim,
                got: query.len(),
            }));
        }
        for (i, &v) in query.iter().enumerate() {
            if !v.is_finite() {
                return Err(VecError::Vector(VectorError::NonFinite { index: i }));
            }
        }
        let has_preds = filter.is_some_and(|p| !p.is_empty());
        if let Some(preds) = filter.filter(|p| !p.is_empty()) {
            for p in preds {
                if !self.meta_names.iter().any(|m| m == &p.column) {
                    return Err(VecError::UnknownMetaColumn(p.column.clone()));
                }
            }
        }

        let reader = self.store.reader();
        let td = reader
            .table(self.table)
            .expect("collection table must exist");
        let delta_td = reader.table(self.delta_table);
        let tomb_td = reader.table(self.tomb_table);
        let base_n = td.rows();
        let delta_rows = delta_td.as_ref().map_or(0, |d| d.rows());
        let tomb_rows = tomb_td.as_ref().map_or(0, |t| t.rows());

        let ann = {
            let guard = self.base_ann.read().unwrap();
            guard.as_ref().filter(|a| a.is_fresh_for(&td)).cloned()
        };

        // Fast exact shortcut when policy explicitly requests Exact100 or no ANN is fresh.
        if policy.quality == QualityTarget::Exact100
            || ann.as_ref().is_none_or(|a| !a.has_any_index())
        {
            let allowed_rows = if has_preds && base_n > 0 {
                let tomb_set = tomb_td
                    .as_ref()
                    .map(|t| collect_id_set(t.columns[0].as_f64(), t.columns[1].as_f64()))
                    .unwrap_or_default();
                let tomb_opt = (!tomb_set.is_empty()).then_some(&tomb_set);
                let sel = self.run_filter(&td, base_n, filter.unwrap(), tomb_opt)?;
                let allowed = sel.len();
                let plan = plan_vector_search(&PlannerInput {
                    total_rows: base_n,
                    allowed_rows: allowed,
                    dim: self.dim,
                    k,
                    policy,
                    shape: ann.as_ref().map(|a| a.shape),
                    has_bq1: ann.as_ref().is_some_and(|a| a.bq1.is_some()),
                    has_sq4: ann.as_ref().is_some_and(|a| a.sq4.is_some()),
                    has_sq8: ann.as_ref().is_some_and(|a| a.sq8.is_some()),
                    has_hnsw: ann.as_ref().is_some_and(|a| a.hnsw.is_some()),
                    hnsw_m: ann.as_ref().map_or(16, |a| a.hnsw_m),
                });
                let vec_col = td.columns[2].as_vector().expect("base vec");
                let hi = td.columns[0].as_f64();
                let lo = td.columns[1].as_f64();
                let base_nbs = nearest_k(
                    vec_col,
                    &NearestK {
                        vector_col: 2,
                        query: query.to_vec(),
                        k,
                        metric: self.metric,
                        filter: Some(sel),
                    },
                )?;
                let base_hits: Vec<(usize, Hit)> = base_nbs
                    .into_iter()
                    .map(|nb| {
                        let r = nb.row as usize;
                        (
                            r,
                            Hit {
                                id: join_id(hi[r], lo[r]),
                                distance: nb.distance,
                            },
                        )
                    })
                    .collect();
                let delta_hits = if let Some(d_td) = delta_td.as_deref().filter(|d| d.rows() > 0) {
                    let empty = HashSet::new();
                    self.search_segment(d_td, query, k, filter, &empty, base_n)?
                } else {
                    Vec::new()
                };
                return Ok(SearchOutcome {
                    hits: merge_segment_hits(base_hits, delta_hits, k),
                    plan,
                    delta_scanned: delta_rows,
                });
            } else {
                base_n.saturating_sub(tomb_rows)
            };
            let plan = plan_vector_search(&PlannerInput {
                total_rows: base_n,
                allowed_rows,
                dim: self.dim,
                k,
                policy,
                shape: ann.as_ref().map(|a| a.shape),
                has_bq1: ann.as_ref().is_some_and(|a| a.bq1.is_some()),
                has_sq4: ann.as_ref().is_some_and(|a| a.sq4.is_some()),
                has_sq8: ann.as_ref().is_some_and(|a| a.sq8.is_some()),
                has_hnsw: ann.as_ref().is_some_and(|a| a.hnsw.is_some()),
                hnsw_m: ann.as_ref().map_or(16, |a| a.hnsw_m),
            });
            let hits = self.search_with_reader(&reader, query, k, filter)?;
            return Ok(SearchOutcome {
                hits,
                plan,
                delta_scanned: delta_rows,
            });
        }

        let ann = ann.unwrap();
        let vec_col = td.columns[2]
            .as_vector()
            .expect("layout checked at open/create");
        let hi = td.columns[0].as_f64();
        let lo = td.columns[1].as_f64();

        // Evaluate Rul filter mask ONCE if filtered, combining with cached tombstone bitset.
        let (sel_opt, tomb_bits_opt, allowed_rows) = if has_preds && base_n > 0 {
            let mask = self.run_filter_mask(&td, base_n, filter.unwrap())?;
            let tomb_bits = if tomb_rows > 0 {
                Some(ann.tomb_bitset_for(&td, tomb_td.as_ref().unwrap()).0)
            } else {
                None
            };
            let mut sel = Vec::new();
            for (i, &m) in mask.iter().enumerate() {
                if !m {
                    continue;
                }
                if let Some(tb) = &tomb_bits {
                    if (tb[i >> 6] & (1u64 << (i & 63))) != 0 {
                        continue;
                    }
                }
                sel.push(i as u32);
            }
            let allowed = sel.len();
            (Some(sel), None, allowed)
        } else if tomb_rows > 0 && base_n > 0 {
            let (tb, exc) = ann.tomb_bitset_for(&td, tomb_td.as_ref().unwrap());
            (None, Some((tb, exc)), base_n.saturating_sub(exc))
        } else {
            (None, None, base_n)
        };

        let plan = plan_vector_search(&PlannerInput {
            total_rows: base_n,
            allowed_rows,
            dim: self.dim,
            k,
            policy,
            shape: Some(ann.shape),
            has_bq1: ann.bq1.is_some(),
            has_sq4: ann.sq4.is_some(),
            has_sq8: ann.sq8.is_some(),
            has_hnsw: ann.hnsw.is_some(),
            hnsw_m: ann.hnsw_m,
        });

        let base_hits: Vec<(usize, Hit)> = if base_n == 0 || k == 0 || allowed_rows == 0 {
            Vec::new()
        } else {
            match plan.backend {
                SearchBackend::Exact => {
                    if let Some(sel) = sel_opt {
                        let nbs = nearest_k(
                            vec_col,
                            &NearestK {
                                vector_col: 2,
                                query: query.to_vec(),
                                k,
                                metric: self.metric,
                                filter: Some(sel),
                            },
                        )?;
                        nbs.into_iter()
                            .map(|nb| {
                                let r = nb.row as usize;
                                (
                                    r,
                                    Hit {
                                        id: join_id(hi[r], lo[r]),
                                        distance: nb.distance,
                                    },
                                )
                            })
                            .collect()
                    } else {
                        let tomb_set = tomb_td
                            .as_ref()
                            .map(|t| collect_id_set(t.columns[0].as_f64(), t.columns[1].as_f64()))
                            .unwrap_or_default();
                        self.search_segment(&td, query, k, None, &tomb_set, 0)?
                    }
                }
                SearchBackend::QuantizedScan { codec } => {
                    let rerank_k = plan.rerank_k.unwrap_or_else(|| k.saturating_mul(6)).max(k);
                    let row_filter = match &tomb_bits_opt {
                        Some((tb, exc)) => RowFilter::ExcludeBitset {
                            words: tb,
                            excluded_count: *exc,
                        },
                        None => RowFilter::All,
                    };
                    let nbs = match codec {
                        QuantCodec::Bq1 => ann.bq1.as_ref().expect("planned Bq1").search_filtered(
                            vec_col,
                            query,
                            k,
                            self.metric,
                            rerank_k,
                            sel_opt.as_deref(),
                            row_filter,
                        )?,
                        QuantCodec::Sq4 => ann.sq4.as_ref().expect("planned Sq4").search_filtered(
                            vec_col,
                            query,
                            k,
                            self.metric,
                            rerank_k,
                            sel_opt.as_deref(),
                            row_filter,
                        )?,
                        QuantCodec::Sq8 => ann.sq8.as_ref().expect("planned Sq8").search_filtered(
                            vec_col,
                            query,
                            k,
                            self.metric,
                            rerank_k,
                            sel_opt.as_deref(),
                            row_filter,
                        )?,
                    };
                    nbs.into_iter()
                        .map(|nb| {
                            let r = nb.row as usize;
                            (
                                r,
                                Hit {
                                    id: join_id(hi[r], lo[r]),
                                    distance: nb.distance,
                                },
                            )
                        })
                        .collect()
                }
                SearchBackend::Hnsw => {
                    let hnsw = ann.hnsw.as_ref().expect("planned Hnsw");
                    let ef = plan
                        .ef
                        .unwrap_or_else(|| k.saturating_mul(8).clamp(64, 512));
                    let mut scratch = ann.take_scratch(base_n);
                    let res = if let Some(sel) = sel_opt {
                        let mut words = vec![0u64; base_n.div_ceil(64)];
                        for &r in &sel {
                            let ri = r as usize;
                            words[ri >> 6] |= 1u64 << (ri & 63);
                        }
                        hnsw.search_filtered_with_scratch(
                            vec_col,
                            query,
                            k,
                            self.metric,
                            ef,
                            RowFilter::IncludeBitset {
                                words: &words,
                                allowed_count: sel.len(),
                            },
                            &mut scratch,
                        )
                    } else if let Some((tb, exc)) = &tomb_bits_opt {
                        hnsw.search_filtered_with_scratch(
                            vec_col,
                            query,
                            k,
                            self.metric,
                            ef,
                            RowFilter::ExcludeBitset {
                                words: tb,
                                excluded_count: *exc,
                            },
                            &mut scratch,
                        )
                    } else {
                        hnsw.search_filtered_with_scratch(
                            vec_col,
                            query,
                            k,
                            self.metric,
                            ef,
                            RowFilter::All,
                            &mut scratch,
                        )
                    };
                    ann.return_scratch(scratch);
                    res?.into_iter()
                        .map(|nb| {
                            let r = nb.row as usize;
                            (
                                r,
                                Hit {
                                    id: join_id(hi[r], lo[r]),
                                    distance: nb.distance,
                                },
                            )
                        })
                        .collect()
                }
            }
        };

        let delta_hits = if let Some(d_td) = delta_td.as_deref().filter(|d| d.rows() > 0) {
            let empty_tomb = HashSet::new();
            self.search_segment(d_td, query, k, filter, &empty_tomb, base_n)?
        } else {
            Vec::new()
        };

        Ok(SearchOutcome {
            hits: merge_segment_hits(base_hits, delta_hits, k),
            plan,
            delta_scanned: delta_rows,
        })
    }

    /// Opt-in approximate nearest-neighbour search (issue #102 Slice 3).
    ///
    /// - Uses the built HNSW index over `base` (excluding tombstones via a cached
    ///   O(1) bitset and applying Rul metadata filters via `RowFilter::IncludeBitset`
    ///   with automatic exact fallback on sparse filters), merges exact `delta`
    ///   results under the same pinned epoch, and reranks all candidates with exact
    ///   `f64` distances (bit-identical `Hit.distance` contract).
    /// - If no fresh HNSW index exists for the current `base` snapshot (not yet
    ///   built, dropped, or after `compact()`), safely falls back to exact
    ///   [`Collection::search`] — never serves stale or tombstoned rows.
    pub fn search_ann(
        &self,
        query: &[f32],
        k: usize,
        ef: usize,
        filter: Option<&[MetaFilter]>,
    ) -> Result<Vec<Hit>> {
        let reader = self.store.reader();
        let td = reader
            .table(self.table)
            .expect("collection table must exist");
        let ann = {
            let guard = self.base_ann.read().unwrap();
            guard
                .as_ref()
                .filter(|a| a.is_fresh_for(&td) && a.hnsw.is_some())
                .cloned()
        };
        let Some(ann) = ann else {
            return self.search_with_reader(&reader, query, k, filter);
        };
        let hnsw_idx = ann.hnsw.as_ref().expect("checked is_some");

        let delta_td = reader.table(self.delta_table);
        let tomb_td = reader.table(self.tomb_table);
        let base_n = td.rows();
        let tomb_rows = tomb_td.as_ref().map_or(0, |t| t.rows());
        let vec_col = td.columns[2]
            .as_vector()
            .expect("layout checked at open/create");
        let hi = td.columns[0].as_f64();
        let lo = td.columns[1].as_f64();

        // Validate query + metadata column names even when `base_n == 0` or `k == 0`.
        let has_preds = filter.is_some_and(|p| !p.is_empty());
        if let Some(preds) = filter.filter(|p| !p.is_empty()) {
            for p in preds {
                if !self.meta_names.iter().any(|m| m == &p.column) {
                    return Err(VecError::UnknownMetaColumn(p.column.clone()));
                }
            }
        }

        let mut scratch = ann.take_scratch(base_n);
        let base_neighbors = if has_preds {
            let preds = filter.unwrap();
            if base_n == 0 {
                hnsw_idx.search_filtered_with_scratch(
                    vec_col,
                    query,
                    k,
                    self.metric,
                    ef,
                    RowFilter::All,
                    &mut scratch,
                )
            } else {
                let mask = self.run_filter_mask(&td, base_n, preds)?;
                let tomb_bits = if tomb_rows > 0 {
                    Some(ann.tomb_bitset_for(&td, tomb_td.as_ref().unwrap()).0)
                } else {
                    None
                };
                let mut words = vec![0u64; base_n.div_ceil(64)];
                let mut allowed = 0usize;
                for (i, &m) in mask.iter().enumerate() {
                    if !m {
                        continue;
                    }
                    if let Some(tb) = &tomb_bits {
                        if (tb[i >> 6] & (1u64 << (i & 63))) != 0 {
                            continue;
                        }
                    }
                    words[i >> 6] |= 1u64 << (i & 63);
                    allowed += 1;
                }
                hnsw_idx.search_filtered_with_scratch(
                    vec_col,
                    query,
                    k,
                    self.metric,
                    ef,
                    RowFilter::IncludeBitset {
                        words: &words,
                        allowed_count: allowed,
                    },
                    &mut scratch,
                )
            }
        } else if tomb_rows > 0 {
            let (tomb_words, excluded_count) = ann.tomb_bitset_for(&td, tomb_td.as_ref().unwrap());
            hnsw_idx.search_filtered_with_scratch(
                vec_col,
                query,
                k,
                self.metric,
                ef,
                RowFilter::ExcludeBitset {
                    words: &tomb_words,
                    excluded_count,
                },
                &mut scratch,
            )
        } else {
            hnsw_idx.search_filtered_with_scratch(
                vec_col,
                query,
                k,
                self.metric,
                ef,
                RowFilter::All,
                &mut scratch,
            )
        };
        ann.return_scratch(scratch);
        let base_neighbors = base_neighbors?;

        let base_hits: Vec<(usize, Hit)> = base_neighbors
            .into_iter()
            .map(|nb| {
                let row = nb.row as usize;
                (
                    row,
                    Hit {
                        id: join_id(hi[row], lo[row]),
                        distance: nb.distance,
                    },
                )
            })
            .collect();

        // Always scan `delta` exact and merge under normative `(distance, logical_pos)`.
        let delta_hits = if let Some(d_td) = delta_td.as_deref().filter(|d| d.rows() > 0) {
            let empty_tomb = HashSet::new();
            self.search_segment(d_td, query, k, filter, &empty_tomb, base_n)?
        } else {
            Vec::new()
        };

        Ok(merge_segment_hits(base_hits, delta_hits, k))
    }

    /// Exact top-k search over the flushed snapshot (merging base minus
    /// tombstones with delta under one pinned epoch), optionally filtered
    /// by metadata predicates (filter-then-search). Produces results
    /// bit-identical before and after [`Collection::compact`].
    pub fn search(
        &self,
        query: &[f32],
        k: usize,
        filter: Option<&[MetaFilter]>,
    ) -> Result<Vec<Hit>> {
        let reader = self.store.reader();
        self.search_with_reader(&reader, query, k, filter)
    }

    fn search_with_reader(
        &self,
        reader: &rulite_store::Reader,
        query: &[f32],
        k: usize,
        filter: Option<&[MetaFilter]>,
    ) -> Result<Vec<Hit>> {
        let td = reader
            .table(self.table)
            .expect("collection table must exist");
        let delta_td = reader.table(self.delta_table);
        let tomb_td = reader.table(self.tomb_table);

        let delta_rows = delta_td.as_ref().map_or(0, |d| d.rows());
        let tomb_rows = tomb_td.as_ref().map_or(0, |t| t.rows());

        // Fast path: single immutable segment (no delta, no tombstones — Slice 1 parity).
        if delta_rows == 0 && tomb_rows == 0 {
            let vec_col = td.columns[2]
                .as_vector()
                .expect("layout checked at open/create");
            let n = td.rows();
            let selection: Option<Vec<u32>> = match filter {
                None | Some([]) => None,
                Some(preds) => Some(self.run_filter(&td, n, preds, None)?),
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
            return Ok(neighbours
                .iter()
                .map(|nb| Hit {
                    id: join_id(hi[nb.row as usize], lo[nb.row as usize]),
                    distance: nb.distance,
                })
                .collect());
        }

        let tomb_set: HashSet<u64> = tomb_td
            .as_ref()
            .map(|t| collect_id_set(t.columns[0].as_f64(), t.columns[1].as_f64()))
            .unwrap_or_default();

        // 1. Search base segment (excluding tombstoned ids).
        let base_n = td.rows();
        let base_hits = self.search_segment(&td, query, k, filter, &tomb_set, 0)?;

        // 2. Search delta segment (all rows live; logical positions start at `base_n`).
        let delta_hits = if let Some(d_td) = delta_td.as_deref().filter(|d| d.rows() > 0) {
            let empty_tomb = HashSet::new();
            self.search_segment(d_td, query, k, filter, &empty_tomb, base_n)?
        } else {
            Vec::new()
        };

        Ok(merge_segment_hits(base_hits, delta_hits, k))
    }

    fn search_segment(
        &self,
        td: &rulite_store::TableData,
        query: &[f32],
        k: usize,
        filter: Option<&[MetaFilter]>,
        tomb_set: &HashSet<u64>,
        pos_offset: usize,
    ) -> Result<Vec<(usize, Hit)>> {
        let vec_col = td.columns[2]
            .as_vector()
            .expect("layout checked at open/create");
        let n = td.rows();
        let hi = td.columns[0].as_f64();
        let lo = td.columns[1].as_f64();

        // Validate query & filter even on empty segments so error contracts hold.
        let has_preds = filter.is_some_and(|p| !p.is_empty());
        if n == 0 {
            if let Some(preds) = filter.filter(|p| !p.is_empty()) {
                for p in preds {
                    if !self.meta_names.iter().any(|m| m == &p.column) {
                        return Err(VecError::UnknownMetaColumn(p.column.clone()));
                    }
                }
            }
            let _ = nearest_k(
                vec_col,
                &NearestK {
                    vector_col: 2,
                    query: query.to_vec(),
                    k,
                    metric: self.metric,
                    filter: None,
                },
            )?;
            return Ok(Vec::new());
        }

        if has_preds {
            let preds = filter.unwrap();
            let tomb_opt = (!tomb_set.is_empty()).then_some(tomb_set);
            let sel = self.run_filter(td, n, preds, tomb_opt)?;
            let neighbours = nearest_k(
                vec_col,
                &NearestK {
                    vector_col: 2,
                    query: query.to_vec(),
                    k,
                    metric: self.metric,
                    filter: Some(sel),
                },
            )?;
            return Ok(neighbours
                .into_iter()
                .map(|nb| {
                    let row = nb.row as usize;
                    (
                        pos_offset + row,
                        Hit {
                            id: join_id(hi[row], lo[row]),
                            distance: nb.distance,
                        },
                    )
                })
                .collect());
        }

        // Unfiltered segment search.
        if k == 0 {
            if query.len() != self.dim {
                return Err(VecError::Vector(VectorError::DimMismatch {
                    expected: self.dim,
                    got: query.len(),
                }));
            }
            for (i, &v) in query.iter().enumerate() {
                if !v.is_finite() {
                    return Err(VecError::Vector(VectorError::NonFinite { index: i }));
                }
            }
            return Ok(Vec::new());
        }
        let tomb_n = tomb_set.len();
        if tomb_n == 0 {
            let neighbours = nearest_k(
                vec_col,
                &NearestK {
                    vector_col: 2,
                    query: query.to_vec(),
                    k,
                    metric: self.metric,
                    filter: None,
                },
            )?;
            return Ok(neighbours
                .into_iter()
                .map(|nb| {
                    let row = nb.row as usize;
                    (
                        pos_offset + row,
                        Hit {
                            id: join_id(hi[row], lo[row]),
                            distance: nb.distance,
                        },
                    )
                })
                .collect());
        }

        // Adaptive exact pigeonhole overscan: fetch `k_try = k + min(tomb_n, max(k, 16))`
        // first so the L2 early-out heap stays tiny. If >= k live rows survive,
        // they are mathematically guaranteed bit-exact (every unreturned row is >=
        // the m-th row >= the k-th live row). Only if fewer than k survive (e.g.
        // adversarial deletion of the exact nearest neighbors) fall back to the
        // exact live-row gather below.
        let k_try = k.saturating_add(tomb_n.min(k.max(16)));
        if tomb_n.saturating_mul(4) < n && k_try <= 2_048 {
            let neighbours = nearest_k(
                vec_col,
                &NearestK {
                    vector_col: 2,
                    query: query.to_vec(),
                    k: k_try,
                    metric: self.metric,
                    filter: None,
                },
            )?;
            let mut out = Vec::with_capacity(k.min(neighbours.len()));
            for nb in &neighbours {
                let row = nb.row as usize;
                let id = join_id(hi[row], lo[row]);
                if tomb_set.contains(&id) {
                    continue;
                }
                out.push((
                    pos_offset + row,
                    Hit {
                        id,
                        distance: nb.distance,
                    },
                ));
                if out.len() == k {
                    return Ok(out);
                }
            }
            if neighbours.len() < k_try {
                // Exhausted the entire segment; `out` already contains all live rows.
                return Ok(out);
            }
        }

        // Larger tombstone ratio: gather live rows up front so dead rows skip distance work.
        let mut live = Vec::with_capacity(n.saturating_sub(tomb_n));
        for i in 0..n {
            if !tomb_set.contains(&join_id(hi[i], lo[i])) {
                live.push(i as u32);
            }
        }
        let neighbours = nearest_k(
            vec_col,
            &NearestK {
                vector_col: 2,
                query: query.to_vec(),
                k,
                metric: self.metric,
                filter: Some(live),
            },
        )?;
        Ok(neighbours
            .into_iter()
            .map(|nb| {
                let row = nb.row as usize;
                (
                    pos_offset + row,
                    Hit {
                        id: join_id(hi[row], lo[row]),
                        distance: nb.distance,
                    },
                )
            })
            .collect())
    }

    /// Execute the cached Rul filter mask program and return raw per-row booleans.
    fn run_filter_mask(
        &self,
        td: &rulite_store::TableData,
        n: usize,
        preds: &[MetaFilter],
    ) -> Result<Vec<bool>> {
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
        Ok(mask)
    }

    /// The filter half of a filtered search: compile the
    /// predicates to a Rul mask program (cached per (N, preds)),
    /// gate it through `VerifiedHandle::assemble`, run it with
    /// `verify_ns == 0`, and materialise the mask as live row ids.
    /// O(N·P) program work + O(N) gather.
    fn run_filter(
        &self,
        td: &rulite_store::TableData,
        n: usize,
        preds: &[MetaFilter],
        tomb_set: Option<&HashSet<u64>>,
    ) -> Result<Vec<u32>> {
        let mask = self.run_filter_mask(td, n, preds)?;
        match tomb_set {
            None => Ok(mask
                .iter()
                .enumerate()
                .filter_map(|(i, &m)| m.then_some(i as u32))
                .collect()),
            Some(tombs) => {
                let hi = td.columns[0].as_f64();
                let lo = td.columns[1].as_f64();
                Ok(mask
                    .iter()
                    .enumerate()
                    .filter_map(|(i, &m)| {
                        (m && !tombs.contains(&join_id(hi[i], lo[i]))).then_some(i as u32)
                    })
                    .collect())
            }
        }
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
        let mut delta_tables: HashMap<(&'static str, String), u64> = HashMap::new();
        let mut tomb_tables: HashMap<(&'static str, String), u64> = HashMap::new();
        let mut schema_tables: HashMap<(&'static str, String), u64> = HashMap::new();
        let mut tag_tables: HashMap<(&'static str, String), u64> = HashMap::new();
        for table_id in snapshot.table_ids() {
            let Some(mt) = snapshot.table(table_id) else {
                continue;
            };
            if let Some((m, n)) = parse_prefixed_table_name(&mt.name, "vecd_") {
                if has_vec_layout(&mt.defs) {
                    delta_tables.insert((metric_tag(m), n), table_id);
                }
            } else if let Some((m, n)) = parse_prefixed_table_name(&mt.name, "vect_") {
                if has_tomb_layout(&mt.defs) {
                    tomb_tables.insert((metric_tag(m), n), table_id);
                }
            } else if let Some((m, n)) = parse_prefixed_table_name(&mt.name, "vecschema_") {
                if hybrid_api::has_schema_layout(&mt.defs) {
                    schema_tables.insert((metric_tag(m), n), table_id);
                }
            } else if let Some((m, n)) = parse_prefixed_table_name(&mt.name, "vectag_") {
                if hybrid_api::has_tag_layout(&mt.defs) {
                    tag_tables.insert((metric_tag(m), n), table_id);
                }
            }
        }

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
            let schema_mt = schema_tables
                .get(&(metric_tag(metric), name.clone()))
                .and_then(|&id| snapshot.table(id));
            let (meta_names, dict_specs, tag_names) =
                hybrid_api::resolve_schema_from_mmap_defs(&mt.defs, schema_mt);
            let delta_table = delta_tables
                .get(&(metric_tag(metric), name.clone()))
                .copied();
            let tomb_table = tomb_tables
                .get(&(metric_tag(metric), name.clone()))
                .copied();
            let tag_table = tag_tables.get(&(metric_tag(metric), name.clone())).copied();
            collections.insert(
                name.clone(),
                Arc::new(MmapCollection {
                    snapshot: Arc::clone(&snapshot),
                    table: table_id,
                    delta_table,
                    tomb_table,
                    tag_table,
                    name,
                    dim,
                    metric,
                    meta_names,
                    dict_specs,
                    tag_names,
                    programs: Mutex::new(HashMap::new()),
                    mmap_ann: RwLock::new(None),
                    dict_cache: RwLock::new(None),
                    text_index: RwLock::new(None),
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

#[derive(Clone)]
enum MmapSq4Backing {
    InRam(Arc<Sq4Index>),
    Mapped(Arc<MappedSq4<MmapBytes>>),
}

impl MmapSq4Backing {
    fn is_mapped(&self) -> bool {
        matches!(self, Self::Mapped(_))
    }

    #[allow(clippy::too_many_arguments)]
    fn search_filtered(
        &self,
        col: &VectorColumn,
        query: &[f32],
        k: usize,
        metric: Metric,
        rerank_k: usize,
        rows_opt: Option<&[u32]>,
        filter: RowFilter<'_>,
    ) -> std::result::Result<Vec<Neighbor>, VectorError> {
        match self {
            Self::InRam(idx) => {
                idx.search_filtered(col, query, k, metric, rerank_k, rows_opt, filter)
            }
            Self::Mapped(idx) => {
                idx.search_filtered(col, query, k, metric, rerank_k, rows_opt, filter)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn search_filtered_le_bytes(
        &self,
        n: usize,
        dim: usize,
        raw_bytes: &[u8],
        query: &[f32],
        k: usize,
        metric: Metric,
        rerank_k: usize,
        rows_opt: Option<&[u32]>,
        filter: RowFilter<'_>,
    ) -> std::result::Result<Vec<Neighbor>, VectorError> {
        match self {
            Self::InRam(idx) => idx.search_filtered_le_bytes(
                n, dim, raw_bytes, query, k, metric, rerank_k, rows_opt, filter,
            ),
            Self::Mapped(idx) => idx.search_filtered_le_bytes(
                n, dim, raw_bytes, query, k, metric, rerank_k, rows_opt, filter,
            ),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn search_hot_with_scratch_le_bytes(
        &self,
        n: usize,
        dim: usize,
        raw_bytes: &[u8],
        query: &[f32],
        k: usize,
        metric: Metric,
        rerank_k: usize,
        filter: RowFilter<'_>,
        scratch: &mut QuantScratch,
        out: &mut Vec<Neighbor>,
    ) -> std::result::Result<(), VectorError> {
        match self {
            Self::InRam(idx) => idx.search_hot_with_scratch_le_bytes(
                n, dim, raw_bytes, query, k, metric, rerank_k, filter, scratch, out,
            ),
            Self::Mapped(idx) => idx.search_hot_with_scratch_le_bytes(
                n, dim, raw_bytes, query, k, metric, rerank_k, filter, scratch, out,
            ),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn search_hot_filtered_with_scratch_le_bytes(
        &self,
        n: usize,
        dim: usize,
        raw_bytes: &[u8],
        query: &[f32],
        k: usize,
        metric: Metric,
        rerank_k: usize,
        rows: &[u32],
        filter: RowFilter<'_>,
        scratch: &mut QuantScratch,
        out: &mut Vec<Neighbor>,
    ) -> std::result::Result<(), VectorError> {
        match self {
            Self::InRam(idx) => idx.search_hot_filtered_with_scratch_le_bytes(
                n, dim, raw_bytes, query, k, metric, rerank_k, rows, filter, scratch, out,
            ),
            Self::Mapped(idx) => idx.search_hot_filtered_with_scratch_le_bytes(
                n, dim, raw_bytes, query, k, metric, rerank_k, rows, filter, scratch, out,
            ),
        }
    }
}

#[derive(Clone)]
enum MmapSq8Backing {
    InRam(Arc<Sq8Index>),
    Mapped(Arc<MappedSq8<MmapBytes>>),
}

impl MmapSq8Backing {
    fn is_mapped(&self) -> bool {
        matches!(self, Self::Mapped(_))
    }

    #[allow(clippy::too_many_arguments)]
    fn search_filtered(
        &self,
        col: &VectorColumn,
        query: &[f32],
        k: usize,
        metric: Metric,
        rerank_k: usize,
        rows_opt: Option<&[u32]>,
        filter: RowFilter<'_>,
    ) -> std::result::Result<Vec<Neighbor>, VectorError> {
        match self {
            Self::InRam(idx) => {
                idx.search_filtered(col, query, k, metric, rerank_k, rows_opt, filter)
            }
            Self::Mapped(idx) => {
                idx.search_filtered(col, query, k, metric, rerank_k, rows_opt, filter)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn search_filtered_le_bytes(
        &self,
        n: usize,
        dim: usize,
        raw_bytes: &[u8],
        query: &[f32],
        k: usize,
        metric: Metric,
        rerank_k: usize,
        rows_opt: Option<&[u32]>,
        filter: RowFilter<'_>,
    ) -> std::result::Result<Vec<Neighbor>, VectorError> {
        match self {
            Self::InRam(idx) => idx.search_filtered_le_bytes(
                n, dim, raw_bytes, query, k, metric, rerank_k, rows_opt, filter,
            ),
            Self::Mapped(idx) => idx.search_filtered_le_bytes(
                n, dim, raw_bytes, query, k, metric, rerank_k, rows_opt, filter,
            ),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn search_hot_with_scratch_le_bytes(
        &self,
        n: usize,
        dim: usize,
        raw_bytes: &[u8],
        query: &[f32],
        k: usize,
        metric: Metric,
        rerank_k: usize,
        filter: RowFilter<'_>,
        scratch: &mut QuantScratch,
        out: &mut Vec<Neighbor>,
    ) -> std::result::Result<(), VectorError> {
        match self {
            Self::InRam(idx) => idx.search_hot_with_scratch_le_bytes(
                n, dim, raw_bytes, query, k, metric, rerank_k, filter, scratch, out,
            ),
            Self::Mapped(idx) => idx.search_hot_with_scratch_le_bytes(
                n, dim, raw_bytes, query, k, metric, rerank_k, filter, scratch, out,
            ),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn search_hot_filtered_with_scratch_le_bytes(
        &self,
        n: usize,
        dim: usize,
        raw_bytes: &[u8],
        query: &[f32],
        k: usize,
        metric: Metric,
        rerank_k: usize,
        rows: &[u32],
        filter: RowFilter<'_>,
        scratch: &mut QuantScratch,
        out: &mut Vec<Neighbor>,
    ) -> std::result::Result<(), VectorError> {
        match self {
            Self::InRam(idx) => idx.search_hot_filtered_with_scratch_le_bytes(
                n, dim, raw_bytes, query, k, metric, rerank_k, rows, filter, scratch, out,
            ),
            Self::Mapped(idx) => idx.search_hot_filtered_with_scratch_le_bytes(
                n, dim, raw_bytes, query, k, metric, rerank_k, rows, filter, scratch, out,
            ),
        }
    }
}

#[derive(Clone)]
enum MmapBq1Backing {
    InRam(Arc<Bq1Index>),
    Mapped(Arc<MappedBq1<MmapBytes>>),
}

impl MmapBq1Backing {
    fn is_mapped(&self) -> bool {
        matches!(self, Self::Mapped(_))
    }

    #[allow(clippy::too_many_arguments)]
    fn search_filtered(
        &self,
        col: &VectorColumn,
        query: &[f32],
        k: usize,
        metric: Metric,
        rerank_k: usize,
        rows_opt: Option<&[u32]>,
        filter: RowFilter<'_>,
    ) -> std::result::Result<Vec<Neighbor>, VectorError> {
        match self {
            Self::InRam(idx) => {
                idx.search_filtered(col, query, k, metric, rerank_k, rows_opt, filter)
            }
            Self::Mapped(idx) => {
                idx.search_filtered(col, query, k, metric, rerank_k, rows_opt, filter)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn search_filtered_le_bytes(
        &self,
        n: usize,
        dim: usize,
        raw_bytes: &[u8],
        query: &[f32],
        k: usize,
        metric: Metric,
        rerank_k: usize,
        rows_opt: Option<&[u32]>,
        filter: RowFilter<'_>,
    ) -> std::result::Result<Vec<Neighbor>, VectorError> {
        match self {
            Self::InRam(idx) => idx.search_filtered_le_bytes(
                n, dim, raw_bytes, query, k, metric, rerank_k, rows_opt, filter,
            ),
            Self::Mapped(idx) => idx.search_filtered_le_bytes(
                n, dim, raw_bytes, query, k, metric, rerank_k, rows_opt, filter,
            ),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn search_hot_with_scratch_le_bytes(
        &self,
        n: usize,
        dim: usize,
        raw_bytes: &[u8],
        query: &[f32],
        k: usize,
        metric: Metric,
        rerank_k: usize,
        filter: RowFilter<'_>,
        scratch: &mut QuantScratch,
        out: &mut Vec<Neighbor>,
    ) -> std::result::Result<(), VectorError> {
        match self {
            Self::InRam(idx) => idx.search_hot_with_scratch_le_bytes(
                n, dim, raw_bytes, query, k, metric, rerank_k, filter, scratch, out,
            ),
            Self::Mapped(idx) => idx.search_hot_with_scratch_le_bytes(
                n, dim, raw_bytes, query, k, metric, rerank_k, filter, scratch, out,
            ),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn search_hot_filtered_with_scratch_le_bytes(
        &self,
        n: usize,
        dim: usize,
        raw_bytes: &[u8],
        query: &[f32],
        k: usize,
        metric: Metric,
        rerank_k: usize,
        rows: &[u32],
        filter: RowFilter<'_>,
        scratch: &mut QuantScratch,
        out: &mut Vec<Neighbor>,
    ) -> std::result::Result<(), VectorError> {
        match self {
            Self::InRam(idx) => idx.search_hot_filtered_with_scratch_le_bytes(
                n, dim, raw_bytes, query, k, metric, rerank_k, rows, filter, scratch, out,
            ),
            Self::Mapped(idx) => idx.search_hot_filtered_with_scratch_le_bytes(
                n, dim, raw_bytes, query, k, metric, rerank_k, rows, filter, scratch, out,
            ),
        }
    }
}

struct MmapBaseAnn {
    shape: DataShapeProfile,
    bq1: Option<MmapBq1Backing>,
    sq4: Option<MmapSq4Backing>,
    sq8: Option<MmapSq8Backing>,
    hnsw: Option<Arc<HnswIndex>>,
    /// Pre-built tombstone bitset over the immutable mmap base snapshot (zero
    /// per-query lock contention).
    tomb_bits: Option<(Arc<Vec<u64>>, usize)>,
}

impl MmapBaseAnn {
    fn has_any_index(&self) -> bool {
        self.bq1.is_some() || self.sq4.is_some() || self.sq8.is_some() || self.hnsw.is_some()
    }

    fn is_mapped(&self) -> bool {
        self.bq1.as_ref().is_some_and(MmapBq1Backing::is_mapped)
            || self.sq4.as_ref().is_some_and(MmapSq4Backing::is_mapped)
            || self.sq8.as_ref().is_some_and(MmapSq8Backing::is_mapped)
    }
}

/// Read-only memory-mapped collection inside [`MmapVecStore`].
pub struct MmapCollection {
    snapshot: Arc<MmapSnapshot>,
    table: u64,
    delta_table: Option<u64>,
    tomb_table: Option<u64>,
    tag_table: Option<u64>,
    name: String,
    dim: usize,
    metric: Metric,
    meta_names: Vec<String>,
    dict_specs: Vec<(String, DictMetaKind)>,
    tag_names: Vec<String>,
    programs: Mutex<HashMap<String, Arc<rulite_rul::VerifiedHandle>>>,
    /// Opt-in zero-copy mmap quantized ANN bundle (`Sq8`/`Sq4` + `DataShapeProfile`).
    mmap_ann: RwLock<Option<Arc<MmapBaseAnn>>>,
    /// Lazy packed `u32` dictionary + tag posting caches for `base`/`delta` (#370).
    dict_cache: RwLock<Option<Arc<hybrid_api::MmapDictCache>>>,
    /// Optional in-RAM F9 FTS + Okapi BM25 index for [`MmapCollection::hybrid_search`] (#370).
    text_index: RwLock<Option<Arc<HybridTextIndex>>>,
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
        let base = self.snapshot.rows(self.table).unwrap_or(0);
        let delta = self
            .delta_table
            .and_then(|id| self.snapshot.rows(id))
            .unwrap_or(0);
        let tomb = self
            .tomb_table
            .and_then(|id| self.snapshot.rows(id))
            .unwrap_or(0);
        base.saturating_sub(tomb) + delta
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

    /// Build opt-in Direct-SIMD quantized ANN indexes (`Sq8`/`Sq4`) directly
    /// over the memory-mapped `.vec` file WITHOUT materializing the raw `f32`
    /// `VectorColumn` on the heap (issues #9, #102, #111).
    ///
    /// At `1M × 768` (`2,929.7 MiB` = `2.86 GiB` on disk), `QuantBuildMode::Sq8Only`
    /// holds only `732.4 MiB` (`Sq4Only`: `366.2 MiB`) in anonymous heap RAM and
    /// demand-pages only `<= rerank_k` rows (`~96 KiB`) from the mmap'd `.vec` during search.
    pub fn build_ann(&self, quant: QuantBuildMode) -> Result<AnnBuildStats> {
        let t_total = Instant::now();
        let mt = self
            .snapshot
            .table(self.table)
            .expect("collection table must exist");
        let vec_col = mt.columns[2].as_vector().expect("layout checked at open");
        let n = mt.rows();

        let t_probe = Instant::now();
        let shape = if let Some(raw_bytes) = vec_col.raw_le_bytes() {
            probe_data_shape_le_bytes(n, self.dim, raw_bytes, self.metric)
        } else if let Some(owned) = vec_col.as_owned() {
            probe_data_shape(owned, self.metric)
        } else {
            let owned = vec_col.to_vector_column()?;
            probe_data_shape(&owned, self.metric)
        };
        let probe_ms = t_probe.elapsed().as_secs_f64() * 1000.0;

        let t_quant = Instant::now();
        let (bq1, sq4, sq8) = if let Some(raw_bytes) = vec_col.raw_le_bytes() {
            let bq1 = match quant {
                QuantBuildMode::Bq1Only | QuantBuildMode::All => Some(Arc::new(
                    Bq1Index::build_from_le_bytes(n, self.dim, raw_bytes, self.metric)?,
                )),
                QuantBuildMode::Sq4Only
                | QuantBuildMode::Sq8Only
                | QuantBuildMode::Sq4AndSq8
                | QuantBuildMode::None => None,
            };
            let sq4 = match quant {
                QuantBuildMode::Sq4Only | QuantBuildMode::Sq4AndSq8 | QuantBuildMode::All => {
                    Some(Arc::new(Sq4Index::build_from_le_bytes(
                        n,
                        self.dim,
                        raw_bytes,
                        self.metric,
                    )?))
                }
                QuantBuildMode::Bq1Only | QuantBuildMode::Sq8Only | QuantBuildMode::None => None,
            };
            let sq8 = match quant {
                QuantBuildMode::Sq8Only | QuantBuildMode::Sq4AndSq8 | QuantBuildMode::All => {
                    Some(Arc::new(Sq8Index::build_from_le_bytes(
                        n,
                        self.dim,
                        raw_bytes,
                        self.metric,
                    )?))
                }
                QuantBuildMode::Bq1Only | QuantBuildMode::Sq4Only | QuantBuildMode::None => None,
            };
            (bq1, sq4, sq8)
        } else {
            let owned_ref;
            let owned = if let Some(o) = vec_col.as_owned() {
                o
            } else {
                owned_ref = vec_col.to_vector_column()?;
                &owned_ref
            };
            let bq1 = match quant {
                QuantBuildMode::Bq1Only | QuantBuildMode::All => {
                    Some(Arc::new(Bq1Index::build(owned, self.metric)?))
                }
                QuantBuildMode::Sq4Only
                | QuantBuildMode::Sq8Only
                | QuantBuildMode::Sq4AndSq8
                | QuantBuildMode::None => None,
            };
            let sq4 = match quant {
                QuantBuildMode::Sq4Only | QuantBuildMode::Sq4AndSq8 | QuantBuildMode::All => {
                    Some(Arc::new(Sq4Index::build(owned, self.metric)?))
                }
                QuantBuildMode::Bq1Only | QuantBuildMode::Sq8Only | QuantBuildMode::None => None,
            };
            let sq8 = match quant {
                QuantBuildMode::Sq8Only | QuantBuildMode::Sq4AndSq8 | QuantBuildMode::All => {
                    Some(Arc::new(Sq8Index::build(owned, self.metric)?))
                }
                QuantBuildMode::Bq1Only | QuantBuildMode::Sq4Only | QuantBuildMode::None => None,
            };
            (bq1, sq4, sq8)
        };
        let quant_ms = t_quant.elapsed().as_secs_f64() * 1000.0;

        let tomb_bits = self.build_tomb_bits(mt, n);

        let bq1_bytes = bq1.as_ref().map_or(0, |s| s.memory_bytes());
        let sq4_bytes = sq4.as_ref().map_or(0, |s| s.memory_bytes());
        let sq8_bytes = sq8.as_ref().map_or(0, |s| s.memory_bytes());
        let total_bytes = bq1_bytes + sq4_bytes + sq8_bytes;

        {
            let mut guard = self.mmap_ann.write().unwrap();
            let prev_hnsw = guard.as_ref().and_then(|a| a.hnsw.clone());
            *guard = Some(Arc::new(MmapBaseAnn {
                shape,
                bq1: bq1.map(MmapBq1Backing::InRam),
                sq4: sq4.map(MmapSq4Backing::InRam),
                sq8: sq8.map(MmapSq8Backing::InRam),
                hnsw: prev_hnsw,
                tomb_bits,
            }));
        }

        Ok(AnnBuildStats {
            nodes: n,
            shape,
            bq1_bytes,
            sq4_bytes,
            sq8_bytes,
            hnsw_bytes: 0,
            total_bytes,
            probe_ms,
            quant_ms,
            hnsw_ms: 0.0,
            total_ms: t_total.elapsed().as_secs_f64() * 1000.0,
        })
    }

    fn build_tomb_bits(
        &self,
        mt: &rulite_store::MmapTable,
        n: usize,
    ) -> Option<(Arc<Vec<u64>>, usize)> {
        let tomb_mt = self.tomb_table.and_then(|id| self.snapshot.table(id));
        if let Some(t_mt) = tomb_mt.filter(|t| t.rows() > 0) {
            let tomb_ids = collect_id_set(t_mt.columns[0].as_f64(), t_mt.columns[1].as_f64());
            let hi = mt.columns[0].as_f64();
            let lo = mt.columns[1].as_f64();
            let mut words = vec![0u64; n.div_ceil(64)];
            let mut count = 0usize;
            for i in 0..n {
                if tomb_ids.contains(&join_id(hi[i], lo[i])) {
                    words[i >> 6] |= 1u64 << (i & 63);
                    count += 1;
                }
            }
            Some((Arc::new(words), count))
        } else {
            None
        }
    }

    /// Deterministic epoch-bound sidecar path (`ann_t<table>_e<epoch>_<codec>.rulq`)
    /// inside the `rulite-store` directory. Sidecars are strictly derived artifacts;
    /// `MANIFEST` and `.vec`/`.col` files remain unchanged.
    pub fn sidecar_path(&self, codec: QuantCodec) -> PathBuf {
        let tag = match codec {
            QuantCodec::Bq1 => "bq1",
            QuantCodec::Sq4 => "sq4",
            QuantCodec::Sq8 => "sq8",
        };
        self.snapshot.dir().join(format!(
            "ann_t{}_e{}_{tag}.rulq",
            self.table,
            self.snapshot.epoch()
        ))
    }

    /// Build (if needed) and atomically persist `RULQ1` quantized ANN sidecar file(s)
    /// bound fail-closed to `(table, epoch, vec_checksum)`, then switch this collection
    /// onto zero-copy OS mmap backing (releasing anonymous heap RAM).
    ///
    /// - Rejects `QuantBuildMode::None` cleanly with `VecError::Schema`.
    /// - Already-`Mapped` codecs whose sidecar exists on disk are reused without
    ///   rebuilding or overwriting an active mmap.
    /// - Preserves any already-loaded sibling codec not requested in `quant`.
    pub fn persist_ann(&self, quant: QuantBuildMode) -> Result<AnnPersistStats> {
        let want_bq1 = matches!(quant, QuantBuildMode::Bq1Only | QuantBuildMode::All);
        let want_sq4 = matches!(
            quant,
            QuantBuildMode::Sq4Only | QuantBuildMode::Sq4AndSq8 | QuantBuildMode::All
        );
        let want_sq8 = matches!(
            quant,
            QuantBuildMode::Sq8Only | QuantBuildMode::Sq4AndSq8 | QuantBuildMode::All
        );
        if !want_bq1 && !want_sq4 && !want_sq8 {
            return Err(VecError::Schema(
                "persist_ann requires Bq1Only, Sq4Only, Sq8Only, Sq4AndSq8, or All".into(),
            ));
        }

        let t_total = Instant::now();
        let mt = self
            .snapshot
            .table(self.table)
            .expect("collection table must exist");
        let vec_col = mt.columns[2].as_vector().expect("layout checked at open");
        let n = mt.rows();
        let vec_checksum = vec_col.checksum();

        let p1 = self.sidecar_path(QuantCodec::Bq1);
        let p4 = self.sidecar_path(QuantCodec::Sq4);
        let p8 = self.sidecar_path(QuantCodec::Sq8);

        let cur = self.mmap_ann.read().unwrap().clone();
        let existing_bq1_mapped = match cur.as_ref().and_then(|a| a.bq1.as_ref()) {
            Some(MmapBq1Backing::Mapped(m)) if p1.try_exists().map_err(StoreError::Io)? => {
                Some(Arc::clone(m))
            }
            _ => None,
        };
        let existing_sq4_mapped = match cur.as_ref().and_then(|a| a.sq4.as_ref()) {
            Some(MmapSq4Backing::Mapped(m)) if p4.try_exists().map_err(StoreError::Io)? => {
                Some(Arc::clone(m))
            }
            _ => None,
        };
        let existing_sq8_mapped = match cur.as_ref().and_then(|a| a.sq8.as_ref()) {
            Some(MmapSq8Backing::Mapped(m)) if p8.try_exists().map_err(StoreError::Io)? => {
                Some(Arc::clone(m))
            }
            _ => None,
        };

        let t_build = Instant::now();
        let shape = if let Some(a) = &cur {
            a.shape
        } else if let Some(raw_bytes) = vec_col.raw_le_bytes() {
            probe_data_shape_le_bytes(n, self.dim, raw_bytes, self.metric)
        } else if let Some(owned) = vec_col.as_owned() {
            probe_data_shape(owned, self.metric)
        } else {
            let owned = vec_col.to_vector_column()?;
            probe_data_shape(&owned, self.metric)
        };

        let bq1_to_write: Option<Arc<Bq1Index>> = if want_bq1 && existing_bq1_mapped.is_none() {
            if let Some(MmapBq1Backing::InRam(idx)) = cur.as_ref().and_then(|a| a.bq1.as_ref()) {
                Some(Arc::clone(idx))
            } else if let Some(raw_bytes) = vec_col.raw_le_bytes() {
                Some(Arc::new(Bq1Index::build_from_le_bytes(
                    n,
                    self.dim,
                    raw_bytes,
                    self.metric,
                )?))
            } else if let Some(owned) = vec_col.as_owned() {
                Some(Arc::new(Bq1Index::build(owned, self.metric)?))
            } else {
                let owned = vec_col.to_vector_column()?;
                Some(Arc::new(Bq1Index::build(&owned, self.metric)?))
            }
        } else {
            None
        };

        let sq4_to_write: Option<Arc<Sq4Index>> = if want_sq4 && existing_sq4_mapped.is_none() {
            if let Some(MmapSq4Backing::InRam(idx)) = cur.as_ref().and_then(|a| a.sq4.as_ref()) {
                Some(Arc::clone(idx))
            } else if let Some(raw_bytes) = vec_col.raw_le_bytes() {
                Some(Arc::new(Sq4Index::build_from_le_bytes(
                    n,
                    self.dim,
                    raw_bytes,
                    self.metric,
                )?))
            } else if let Some(owned) = vec_col.as_owned() {
                Some(Arc::new(Sq4Index::build(owned, self.metric)?))
            } else {
                let owned = vec_col.to_vector_column()?;
                Some(Arc::new(Sq4Index::build(&owned, self.metric)?))
            }
        } else {
            None
        };

        let sq8_to_write: Option<Arc<Sq8Index>> = if want_sq8 && existing_sq8_mapped.is_none() {
            if let Some(MmapSq8Backing::InRam(idx)) = cur.as_ref().and_then(|a| a.sq8.as_ref()) {
                Some(Arc::clone(idx))
            } else if let Some(raw_bytes) = vec_col.raw_le_bytes() {
                Some(Arc::new(Sq8Index::build_from_le_bytes(
                    n,
                    self.dim,
                    raw_bytes,
                    self.metric,
                )?))
            } else if let Some(owned) = vec_col.as_owned() {
                Some(Arc::new(Sq8Index::build(owned, self.metric)?))
            } else {
                let owned = vec_col.to_vector_column()?;
                Some(Arc::new(Sq8Index::build(&owned, self.metric)?))
            }
        } else {
            None
        };
        let build_ms = t_build.elapsed().as_secs_f64() * 1000.0;

        let t_write = Instant::now();
        if let Some(idx) = &bq1_to_write {
            write_atomic_bytes_with(&p1, |w| write_bq1_sidecar(w, idx, vec_checksum, shape))?;
        }
        if let Some(idx) = &sq4_to_write {
            write_atomic_bytes_with(&p4, |w| idx.write_sidecar(w, vec_checksum, shape))?;
        }
        if let Some(idx) = &sq8_to_write {
            write_atomic_bytes_with(&p8, |w| idx.write_sidecar(w, vec_checksum, shape))?;
        }
        let write_ms = t_write.elapsed().as_secs_f64() * 1000.0;

        let t_map = Instant::now();
        let mut bq1_disk_bytes = 0usize;
        let mut sq4_disk_bytes = 0usize;
        let mut sq8_disk_bytes = 0usize;
        let new_bq1 = if want_bq1 {
            if let Some(existing) = existing_bq1_mapped {
                bq1_disk_bytes = existing.backing_bytes();
                Some(MmapBq1Backing::Mapped(existing))
            } else {
                let bytes = MmapBytes::open(&p1)?;
                bq1_disk_bytes = bytes.len();
                Some(MmapBq1Backing::Mapped(Arc::new(MappedBq1::from_backing(
                    bytes,
                    n,
                    self.dim,
                    self.metric,
                    vec_checksum,
                )?)))
            }
        } else {
            None
        };
        let new_sq4 = if want_sq4 {
            if let Some(existing) = existing_sq4_mapped {
                sq4_disk_bytes = existing.backing_bytes();
                Some(MmapSq4Backing::Mapped(existing))
            } else {
                let bytes = MmapBytes::open(&p4)?;
                sq4_disk_bytes = bytes.len();
                Some(MmapSq4Backing::Mapped(Arc::new(MappedSq4::from_backing(
                    bytes,
                    n,
                    self.dim,
                    self.metric,
                    vec_checksum,
                )?)))
            }
        } else {
            None
        };
        let new_sq8 = if want_sq8 {
            if let Some(existing) = existing_sq8_mapped {
                sq8_disk_bytes = existing.backing_bytes();
                Some(MmapSq8Backing::Mapped(existing))
            } else {
                let bytes = MmapBytes::open(&p8)?;
                sq8_disk_bytes = bytes.len();
                Some(MmapSq8Backing::Mapped(Arc::new(MappedSq8::from_backing(
                    bytes,
                    n,
                    self.dim,
                    self.metric,
                    vec_checksum,
                )?)))
            }
        } else {
            None
        };
        let tomb_bits = self.build_tomb_bits(mt, n);
        {
            let mut guard = self.mmap_ann.write().unwrap();
            let prev = guard.as_ref();
            let merged_bq1 = new_bq1.or_else(|| prev.and_then(|a| a.bq1.clone()));
            let merged_sq4 = new_sq4.or_else(|| prev.and_then(|a| a.sq4.clone()));
            let merged_sq8 = new_sq8.or_else(|| prev.and_then(|a| a.sq8.clone()));
            let merged_hnsw = prev.and_then(|a| a.hnsw.clone());
            *guard = Some(Arc::new(MmapBaseAnn {
                shape,
                bq1: merged_bq1,
                sq4: merged_sq4,
                sq8: merged_sq8,
                hnsw: merged_hnsw,
                tomb_bits,
            }));
        }
        let map_ms = t_map.elapsed().as_secs_f64() * 1000.0;

        Ok(AnnPersistStats {
            nodes: n,
            shape,
            bq1_disk_bytes,
            sq4_disk_bytes,
            sq8_disk_bytes,
            build_ms,
            write_ms,
            map_ms,
            total_ms: t_total.elapsed().as_secs_f64() * 1000.0,
        })
    }

    /// Zero-copy load persisted `RULQ1` sidecar(s) from disk (`< 1 ms` cold open,
    /// ~0 MiB dirty heap for `codes`).
    ///
    /// - Returns `Ok(None)` cleanly if any requested sidecar file does not exist yet.
    /// - Returns `Err(VecError::Sidecar(...))` fail-closed if a sidecar exists but is
    ///   corrupt, truncated, or stale (`vec_checksum` / `dim` / `n` / `metric` mismatch).
    pub fn load_persisted_ann(&self, quant: QuantBuildMode) -> Result<Option<AnnLoadStats>> {
        let t_load = Instant::now();
        let want_bq1 = matches!(quant, QuantBuildMode::Bq1Only | QuantBuildMode::All);
        let want_sq4 = matches!(
            quant,
            QuantBuildMode::Sq4Only | QuantBuildMode::Sq4AndSq8 | QuantBuildMode::All
        );
        let want_sq8 = matches!(
            quant,
            QuantBuildMode::Sq8Only | QuantBuildMode::Sq4AndSq8 | QuantBuildMode::All
        );
        if !want_bq1 && !want_sq4 && !want_sq8 {
            return Ok(None);
        }
        let p1 = self.sidecar_path(QuantCodec::Bq1);
        let p4 = self.sidecar_path(QuantCodec::Sq4);
        let p8 = self.sidecar_path(QuantCodec::Sq8);
        if (want_bq1 && !p1.try_exists().map_err(StoreError::Io)?)
            || (want_sq4 && !p4.try_exists().map_err(StoreError::Io)?)
            || (want_sq8 && !p8.try_exists().map_err(StoreError::Io)?)
        {
            return Ok(None);
        }

        let mt = self
            .snapshot
            .table(self.table)
            .expect("collection table must exist");
        let vec_col = mt.columns[2].as_vector().expect("layout checked at open");
        let n = mt.rows();
        let vec_checksum = vec_col.checksum();

        let mut shape_opt = None;
        let mut bq1_disk_bytes = 0usize;
        let mut sq4_disk_bytes = 0usize;
        let mut sq8_disk_bytes = 0usize;
        let mut heap_bytes = 0usize;
        let mut is_mapped = false;

        let bq1 = if want_bq1 {
            let bytes = MmapBytes::open(&p1)?;
            is_mapped |= bytes.is_mapped();
            bq1_disk_bytes = bytes.len();
            let mapped = MappedBq1::from_backing(bytes, n, self.dim, self.metric, vec_checksum)?;
            shape_opt = Some(mapped.shape());
            heap_bytes += mapped.heap_bytes();
            Some(MmapBq1Backing::Mapped(Arc::new(mapped)))
        } else {
            None
        };

        let sq4 = if want_sq4 {
            let bytes = MmapBytes::open(&p4)?;
            is_mapped |= bytes.is_mapped();
            sq4_disk_bytes = bytes.len();
            let mapped = MappedSq4::from_backing(bytes, n, self.dim, self.metric, vec_checksum)?;
            shape_opt = Some(mapped.shape());
            heap_bytes += mapped.heap_bytes();
            Some(MmapSq4Backing::Mapped(Arc::new(mapped)))
        } else {
            None
        };

        let sq8 = if want_sq8 {
            let bytes = MmapBytes::open(&p8)?;
            is_mapped |= bytes.is_mapped();
            sq8_disk_bytes = bytes.len();
            let mapped = MappedSq8::from_backing(bytes, n, self.dim, self.metric, vec_checksum)?;
            if let Some(prev_shape) = shape_opt {
                if prev_shape != mapped.shape() {
                    return Err(VecError::Sidecar(QuantSidecarError::InvalidShape));
                }
            }
            shape_opt = Some(mapped.shape());
            heap_bytes += mapped.heap_bytes();
            Some(MmapSq8Backing::Mapped(Arc::new(mapped)))
        } else {
            None
        };

        let shape = shape_opt.expect("at least one codec requested");
        let tomb_bits = self.build_tomb_bits(mt, n);
        {
            let mut guard = self.mmap_ann.write().unwrap();
            let prev = guard.as_ref();
            let merged_bq1 = bq1.or_else(|| prev.and_then(|a| a.bq1.clone()));
            let merged_sq4 = sq4.or_else(|| prev.and_then(|a| a.sq4.clone()));
            let merged_sq8 = sq8.or_else(|| prev.and_then(|a| a.sq8.clone()));
            let merged_hnsw = prev.and_then(|a| a.hnsw.clone());
            *guard = Some(Arc::new(MmapBaseAnn {
                shape,
                bq1: merged_bq1,
                sq4: merged_sq4,
                sq8: merged_sq8,
                hnsw: merged_hnsw,
                tomb_bits,
            }));
        }

        Ok(Some(AnnLoadStats {
            nodes: n,
            shape,
            loaded_from_disk: true,
            is_mapped,
            bq1_disk_bytes,
            sq4_disk_bytes,
            sq8_disk_bytes,
            heap_bytes,
            load_ms: t_load.elapsed().as_secs_f64() * 1000.0,
        }))
    }

    /// Load persisted zero-copy sidecar(s) if present on disk, otherwise build,
    /// atomically persist, and mmap them in one call.
    pub fn open_or_build_ann(&self, quant: QuantBuildMode) -> Result<AnnLoadStats> {
        if let Some(stats) = self.load_persisted_ann(quant)? {
            return Ok(stats);
        }
        let persisted = self.persist_ann(quant)?;
        let ann = self.mmap_ann.read().unwrap().clone();
        let is_mapped = ann.as_ref().is_some_and(|a| a.is_mapped());
        let heap_bytes = ann.as_ref().map_or(0, |a| {
            let h1 = match &a.bq1 {
                Some(MmapBq1Backing::Mapped(m)) => m.heap_bytes(),
                Some(MmapBq1Backing::InRam(i)) => i.memory_bytes(),
                None => 0,
            };
            let h4 = match &a.sq4 {
                Some(MmapSq4Backing::Mapped(m)) => m.heap_bytes(),
                Some(MmapSq4Backing::InRam(i)) => i.memory_bytes(),
                None => 0,
            };
            let h8 = match &a.sq8 {
                Some(MmapSq8Backing::Mapped(m)) => m.heap_bytes(),
                Some(MmapSq8Backing::InRam(i)) => i.memory_bytes(),
                None => 0,
            };
            h1 + h4 + h8
        });
        Ok(AnnLoadStats {
            nodes: persisted.nodes,
            shape: persisted.shape,
            loaded_from_disk: false,
            is_mapped,
            bq1_disk_bytes: persisted.bq1_disk_bytes,
            sq4_disk_bytes: persisted.sq4_disk_bytes,
            sq8_disk_bytes: persisted.sq8_disk_bytes,
            heap_bytes,
            load_ms: persisted.total_ms,
        })
    }

    /// Explicitly verify full-payload FNV-1a checksums on any loaded persisted
    /// `RULQ1` sidecar files (touches all mapped sidecar pages).
    pub fn verify_ann_checksums(&self) -> Result<()> {
        let ann = self.mmap_ann.read().unwrap().clone();
        if let Some(a) = ann {
            if let Some(MmapBq1Backing::Mapped(m)) = &a.bq1 {
                m.verify_checksum()?;
            }
            if let Some(MmapSq4Backing::Mapped(m)) = &a.sq4 {
                m.verify_checksum()?;
            }
            if let Some(MmapSq8Backing::Mapped(m)) = &a.sq8 {
                m.verify_checksum()?;
            }
        }
        Ok(())
    }

    /// Returns `true` iff any currently loaded ANN index on this collection is
    /// zero-copy OS mmap-backed from a persisted `.rulq` sidecar on disk.
    pub fn is_ann_mapped(&self) -> bool {
        self.mmap_ann
            .read()
            .unwrap()
            .as_ref()
            .is_some_and(|a| a.is_mapped())
    }

    /// Zero-allocation deterministic single-thread hot-path search over this
    /// mmap collection (issue #357: low-jitter trading / sliding-window regime search).
    ///
    /// - Fails closed with `VecError::Schema` if the requested `codec` is not loaded.
    /// - When `delta_rows == 0`, the collection is `.vec`-mapped, `scratch` is pre-sized
    ///   via `QuantScratch::with_capacity(dim, rerank_k.max(k))`, and `out_nbs`/`out_hits`
    ///   have capacity `>= k`, queries run with **0 heap allocations** and **0 thread spawns**.
    /// - If a non-empty Slice 2 `delta` segment exists (or `.cvec` fallback), delegates to
    ///   `search_with_policy` using the same verified codec and exact delta merge.
    #[allow(clippy::too_many_arguments)]
    pub fn search_hot_with_scratch(
        &self,
        query: &[f32],
        k: usize,
        codec: QuantCodec,
        rerank_k: usize,
        scratch: &mut QuantScratch,
        out_nbs: &mut Vec<Neighbor>,
        out_hits: &mut Vec<Hit>,
    ) -> Result<()> {
        out_nbs.clear();
        out_hits.clear();
        if query.len() != self.dim {
            return Err(VecError::Vector(VectorError::DimMismatch {
                expected: self.dim,
                got: query.len(),
            }));
        }
        for (i, &v) in query.iter().enumerate() {
            if !v.is_finite() {
                return Err(VecError::Vector(VectorError::NonFinite { index: i }));
            }
        }
        let mt = self
            .snapshot
            .table(self.table)
            .expect("collection table must exist");
        let delta_rows = self
            .delta_table
            .and_then(|id| self.snapshot.rows(id))
            .unwrap_or(0);
        let ann =
            self.mmap_ann.read().unwrap().clone().ok_or_else(|| {
                VecError::Schema("no quantized ANN loaded on MmapCollection".into())
            })?;
        let has_codec = match codec {
            QuantCodec::Bq1 => ann.bq1.is_some(),
            QuantCodec::Sq4 => ann.sq4.is_some(),
            QuantCodec::Sq8 => ann.sq8.is_some(),
        };
        if !has_codec {
            return Err(VecError::Schema(format!(
                "{codec:?} index not loaded on MmapCollection"
            )));
        }
        let vec_col = mt.columns[2].as_vector().expect("layout checked at open");
        if delta_rows > 0 || vec_col.raw_le_bytes().is_none() {
            let outcome = self.search_with_policy(
                query,
                k,
                AnnPolicy::high_99()
                    .force(SearchBackend::QuantizedScan { codec })
                    .with_rerank(rerank_k),
                None,
            )?;
            out_hits.extend_from_slice(&outcome.hits);
            return Ok(());
        }
        let raw_bytes = vec_col.raw_le_bytes().expect("checked is_some");
        let base_n = mt.rows();
        let row_filter = match &ann.tomb_bits {
            Some((tb, exc)) => RowFilter::ExcludeBitset {
                words: tb,
                excluded_count: *exc,
            },
            None => RowFilter::All,
        };
        match codec {
            QuantCodec::Bq1 => {
                let idx = ann.bq1.as_ref().ok_or_else(|| {
                    VecError::Schema("Bq1 index not loaded on MmapCollection".into())
                })?;
                idx.search_hot_with_scratch_le_bytes(
                    base_n,
                    self.dim,
                    raw_bytes,
                    query,
                    k,
                    self.metric,
                    rerank_k,
                    row_filter,
                    scratch,
                    out_nbs,
                )?;
            }
            QuantCodec::Sq4 => {
                let idx = ann.sq4.as_ref().ok_or_else(|| {
                    VecError::Schema("Sq4 index not loaded on MmapCollection".into())
                })?;
                idx.search_hot_with_scratch_le_bytes(
                    base_n,
                    self.dim,
                    raw_bytes,
                    query,
                    k,
                    self.metric,
                    rerank_k,
                    row_filter,
                    scratch,
                    out_nbs,
                )?;
            }
            QuantCodec::Sq8 => {
                let idx = ann.sq8.as_ref().ok_or_else(|| {
                    VecError::Schema("Sq8 index not loaded on MmapCollection".into())
                })?;
                idx.search_hot_with_scratch_le_bytes(
                    base_n,
                    self.dim,
                    raw_bytes,
                    query,
                    k,
                    self.metric,
                    rerank_k,
                    row_filter,
                    scratch,
                    out_nbs,
                )?;
            }
        }
        let hi = mt.columns[0].as_f64();
        let lo = mt.columns[1].as_f64();
        for nb in out_nbs.iter() {
            let r = nb.row as usize;
            out_hits.push(Hit {
                id: join_id(hi[r], lo[r]),
                distance: nb.distance,
            });
        }
        Ok(())
    }

    /// Zero-allocation, deterministic single-thread pre-filtered hot-path search
    /// over caller-supplied base row indices `rows` (issue #357 / #102).
    ///
    /// - Automatically applies tombstones (`ExcludeBitset`), deduplicates unsorted
    ///   row lists in `scratch`, and switches to direct exact `f64` when
    ///   `active_rows.len() <= rerank_k`.
    /// - Fails closed if `delta_rows > 0`, `.vec` is not raw-mapped, or the
    ///   requested `codec` is not loaded (for delta-bearing collections use
    ///   [`MmapCollection::search_hot_filtered_with_scratch`] or
    ///   [`MmapCollection::search_with_policy`]).
    #[allow(clippy::too_many_arguments)]
    pub fn search_hot_rows_with_scratch(
        &self,
        query: &[f32],
        k: usize,
        codec: QuantCodec,
        rerank_k: usize,
        rows: &[u32],
        scratch: &mut QuantScratch,
        out_nbs: &mut Vec<Neighbor>,
        out_hits: &mut Vec<Hit>,
    ) -> Result<()> {
        out_nbs.clear();
        out_hits.clear();
        if query.len() != self.dim {
            return Err(VecError::Vector(VectorError::DimMismatch {
                expected: self.dim,
                got: query.len(),
            }));
        }
        for (i, &v) in query.iter().enumerate() {
            if !v.is_finite() {
                return Err(VecError::Vector(VectorError::NonFinite { index: i }));
            }
        }
        let mt = self
            .snapshot
            .table(self.table)
            .expect("collection table must exist");
        let delta_rows = self
            .delta_table
            .and_then(|id| self.snapshot.rows(id))
            .unwrap_or(0);
        if delta_rows > 0 {
            return Err(VecError::Schema(
                "search_hot_rows_with_scratch requires compacted base (delta_rows == 0)".into(),
            ));
        }
        let ann =
            self.mmap_ann.read().unwrap().clone().ok_or_else(|| {
                VecError::Schema("no quantized ANN loaded on MmapCollection".into())
            })?;
        let vec_col = mt.columns[2].as_vector().expect("layout checked at open");
        let raw_bytes = vec_col.raw_le_bytes().ok_or_else(|| {
            VecError::Schema("search_hot_rows_with_scratch requires raw .vec mmap".into())
        })?;
        let base_n = mt.rows();
        let row_filter = match &ann.tomb_bits {
            Some((tb, exc)) => RowFilter::ExcludeBitset {
                words: tb,
                excluded_count: *exc,
            },
            None => RowFilter::All,
        };
        match codec {
            QuantCodec::Bq1 => {
                let idx = ann.bq1.as_ref().ok_or_else(|| {
                    VecError::Schema("Bq1 index not loaded on MmapCollection".into())
                })?;
                idx.search_hot_filtered_with_scratch_le_bytes(
                    base_n,
                    self.dim,
                    raw_bytes,
                    query,
                    k,
                    self.metric,
                    rerank_k,
                    rows,
                    row_filter,
                    scratch,
                    out_nbs,
                )?;
            }
            QuantCodec::Sq4 => {
                let idx = ann.sq4.as_ref().ok_or_else(|| {
                    VecError::Schema("Sq4 index not loaded on MmapCollection".into())
                })?;
                idx.search_hot_filtered_with_scratch_le_bytes(
                    base_n,
                    self.dim,
                    raw_bytes,
                    query,
                    k,
                    self.metric,
                    rerank_k,
                    rows,
                    row_filter,
                    scratch,
                    out_nbs,
                )?;
            }
            QuantCodec::Sq8 => {
                let idx = ann.sq8.as_ref().ok_or_else(|| {
                    VecError::Schema("Sq8 index not loaded on MmapCollection".into())
                })?;
                idx.search_hot_filtered_with_scratch_le_bytes(
                    base_n,
                    self.dim,
                    raw_bytes,
                    query,
                    k,
                    self.metric,
                    rerank_k,
                    rows,
                    row_filter,
                    scratch,
                    out_nbs,
                )?;
            }
        }
        let hi = mt.columns[0].as_f64();
        let lo = mt.columns[1].as_f64();
        for nb in out_nbs.iter() {
            let r = nb.row as usize;
            out_hits.push(Hit {
                id: join_id(hi[r], lo[r]),
                distance: nb.distance,
            });
        }
        Ok(())
    }

    /// Zero-allocation, deterministic single-thread pre-filtered hot-path search
    /// with metadata [`MetaFilter`] predicates (issue #357 / #102).
    ///
    /// - Evaluates `MetaFilter` predicates (bit-identical IEEE-754 `{Gt, Lt, Eq, Ge, Le}`
    ///   semantics to `Rul::execute_mask`) directly into `rows_buf` with **0 allocations**
    ///   (for up to 8 predicates when `rows_buf` is pre-sized), then executes zero-alloc
    ///   `QuantScratch` search with automatic exact `f64` crossover when
    ///   `rows_buf.len() <= rerank_k`.
    /// - Falls back to `search_with_policy` if `delta_rows > 0` or `.cvec` is used.
    #[allow(clippy::too_many_arguments)]
    pub fn search_hot_filtered_with_scratch(
        &self,
        query: &[f32],
        k: usize,
        codec: QuantCodec,
        rerank_k: usize,
        filter: Option<&[MetaFilter]>,
        rows_buf: &mut Vec<u32>,
        scratch: &mut QuantScratch,
        out_nbs: &mut Vec<Neighbor>,
        out_hits: &mut Vec<Hit>,
    ) -> Result<()> {
        out_nbs.clear();
        out_hits.clear();
        rows_buf.clear();
        if query.len() != self.dim {
            return Err(VecError::Vector(VectorError::DimMismatch {
                expected: self.dim,
                got: query.len(),
            }));
        }
        for (i, &v) in query.iter().enumerate() {
            if !v.is_finite() {
                return Err(VecError::Vector(VectorError::NonFinite { index: i }));
            }
        }
        let Some(preds) = filter.filter(|p| !p.is_empty()) else {
            return self
                .search_hot_with_scratch(query, k, codec, rerank_k, scratch, out_nbs, out_hits);
        };
        for p in preds {
            if !self.meta_names.iter().any(|m| m == &p.column) {
                return Err(VecError::UnknownMetaColumn(p.column.clone()));
            }
        }
        let mt = self
            .snapshot
            .table(self.table)
            .expect("collection table must exist");
        let delta_rows = self
            .delta_table
            .and_then(|id| self.snapshot.rows(id))
            .unwrap_or(0);
        let ann =
            self.mmap_ann.read().unwrap().clone().ok_or_else(|| {
                VecError::Schema("no quantized ANN loaded on MmapCollection".into())
            })?;
        let has_codec = match codec {
            QuantCodec::Bq1 => ann.bq1.is_some(),
            QuantCodec::Sq4 => ann.sq4.is_some(),
            QuantCodec::Sq8 => ann.sq8.is_some(),
        };
        if !has_codec {
            return Err(VecError::Schema(format!(
                "{codec:?} index not loaded on MmapCollection"
            )));
        }
        let vec_col = mt.columns[2].as_vector().expect("layout checked at open");
        if delta_rows > 0 || vec_col.raw_le_bytes().is_none() {
            let outcome = self.search_with_policy(
                query,
                k,
                AnnPolicy::high_99()
                    .force(SearchBackend::QuantizedScan { codec })
                    .with_rerank(rerank_k),
                Some(preds),
            )?;
            out_hits.extend_from_slice(&outcome.hits);
            return Ok(());
        }
        let raw_bytes = vec_col.raw_le_bytes().expect("checked is_some");
        let base_n = mt.rows();
        let tomb_words = ann.tomb_bits.as_ref().map(|(tb, _)| tb.as_slice());
        self.run_filter_into(mt, base_n, preds, tomb_words, rows_buf)?;
        // `rows_buf` is strictly ascending, in-bounds, and already tombstone-free.
        match codec {
            QuantCodec::Bq1 => {
                let idx = ann.bq1.as_ref().expect("checked is_some");
                idx.search_hot_filtered_with_scratch_le_bytes(
                    base_n,
                    self.dim,
                    raw_bytes,
                    query,
                    k,
                    self.metric,
                    rerank_k,
                    rows_buf,
                    RowFilter::All,
                    scratch,
                    out_nbs,
                )?;
            }
            QuantCodec::Sq4 => {
                let idx = ann.sq4.as_ref().expect("checked is_some");
                idx.search_hot_filtered_with_scratch_le_bytes(
                    base_n,
                    self.dim,
                    raw_bytes,
                    query,
                    k,
                    self.metric,
                    rerank_k,
                    rows_buf,
                    RowFilter::All,
                    scratch,
                    out_nbs,
                )?;
            }
            QuantCodec::Sq8 => {
                let idx = ann.sq8.as_ref().expect("checked is_some");
                idx.search_hot_filtered_with_scratch_le_bytes(
                    base_n,
                    self.dim,
                    raw_bytes,
                    query,
                    k,
                    self.metric,
                    rerank_k,
                    rows_buf,
                    RowFilter::All,
                    scratch,
                    out_nbs,
                )?;
            }
        }
        let hi = mt.columns[0].as_f64();
        let lo = mt.columns[1].as_f64();
        for nb in out_nbs.iter() {
            let r = nb.row as usize;
            out_hits.push(Hit {
                id: join_id(hi[r], lo[r]),
                distance: nb.distance,
            });
        }
        Ok(())
    }

    /// Deterministic epoch-bound HNSW sidecar path (`ann_t<table>_e<epoch>_hnsw.rulh`)
    /// inside the `rulite-store` directory.
    pub fn sidecar_hnsw_path(&self) -> PathBuf {
        self.snapshot.dir().join(format!(
            "ann_t{}_e{}_hnsw.rulh",
            self.table,
            self.snapshot.epoch()
        ))
    }

    /// Build (via wave-parallel deterministic HNSW) and atomically persist a
    /// `RULH1` HNSW sidecar bound fail-closed to `(table, epoch, vec_checksum)`,
    /// then attach it to this [`MmapCollection`] for zero-copy `.vec` searches.
    pub fn persist_hnsw(&self, config: HnswConfig) -> Result<HnswPersistStats> {
        let t_total = Instant::now();
        let mt = self
            .snapshot
            .table(self.table)
            .expect("collection table must exist");
        let vec_col = mt.columns[2].as_vector().expect("layout checked at open");
        let n = mt.rows();
        let vec_checksum = vec_col.checksum();

        let cached_shape = self.mmap_ann.read().unwrap().as_ref().map(|a| a.shape);

        let t_build = Instant::now();
        let owned = vec_col.to_vector_column()?;
        let shape = cached_shape.unwrap_or_else(|| probe_data_shape(&owned, self.metric));
        let hnsw = Arc::new(HnswIndex::build(
            &owned,
            HnswParams {
                m: config.m,
                ef_construction: config.ef_construction,
                seed: config.seed,
                metric: self.metric,
            },
        )?);
        drop(owned);
        let build_ms = t_build.elapsed().as_secs_f64() * 1000.0;

        let path = self.sidecar_hnsw_path();
        let t_write = Instant::now();
        write_atomic_bytes_with(&path, |w| hnsw.write_sidecar(w, vec_checksum))?;
        let write_ms = t_write.elapsed().as_secs_f64() * 1000.0;
        let disk_bytes = std::fs::metadata(&path).map_err(StoreError::from)?.len() as usize;
        let memory_bytes = hnsw.memory_bytes();

        let tomb_bits = self.build_tomb_bits(mt, n);
        {
            let mut guard = self.mmap_ann.write().unwrap();
            let prev = guard.as_ref();
            *guard = Some(Arc::new(MmapBaseAnn {
                shape: prev.map_or(shape, |a| a.shape),
                bq1: prev.and_then(|a| a.bq1.clone()),
                sq4: prev.and_then(|a| a.sq4.clone()),
                sq8: prev.and_then(|a| a.sq8.clone()),
                hnsw: Some(hnsw),
                tomb_bits,
            }));
        }

        Ok(HnswPersistStats {
            nodes: n,
            disk_bytes,
            memory_bytes,
            build_ms,
            write_ms,
            total_ms: t_total.elapsed().as_secs_f64() * 1000.0,
        })
    }

    /// Load a previously persisted `RULH1` HNSW sidecar for this collection's exact
    /// `(table, epoch, vec_checksum)`.
    ///
    /// - Returns `Ok(None)` if no `.rulh` sidecar exists for the current epoch.
    /// - Fails closed with `Err(VecError::HnswSidecar(_))` on any header, checksum,
    ///   metric, dimension, row-count, or graph-structure corruption.
    pub fn load_persisted_hnsw(&self) -> Result<Option<HnswLoadStats>> {
        let path = self.sidecar_hnsw_path();
        if !path.try_exists().map_err(StoreError::from)? {
            return Ok(None);
        }
        let t_load = Instant::now();
        let mt = self
            .snapshot
            .table(self.table)
            .expect("collection table must exist");
        let vec_col = mt.columns[2].as_vector().expect("layout checked at open");
        let n = mt.rows();
        let vec_checksum = vec_col.checksum();

        let mmap = MmapBytes::open(&path)?;
        let disk_bytes = mmap.len();
        let hnsw = Arc::new(HnswIndex::from_sidecar_bytes(
            mmap.as_ref(),
            n,
            self.dim,
            self.metric,
            vec_checksum,
            false,
        )?);
        let memory_bytes = hnsw.memory_bytes();
        let tomb_bits = self.build_tomb_bits(mt, n);

        // Compute shape OUTSIDE the write lock so concurrent readers are never blocked.
        let cached_shape = self.mmap_ann.read().unwrap().as_ref().map(|a| a.shape);
        let shape = match cached_shape {
            Some(s) => s,
            None => {
                if let Some(raw) = vec_col.raw_le_bytes() {
                    probe_data_shape_le_bytes(n, self.dim, raw, self.metric)
                } else {
                    let owned = vec_col.to_vector_column()?;
                    probe_data_shape(&owned, self.metric)
                }
            }
        };

        {
            let mut guard = self.mmap_ann.write().unwrap();
            let prev = guard.as_ref();
            *guard = Some(Arc::new(MmapBaseAnn {
                shape: prev.map_or(shape, |a| a.shape),
                bq1: prev.and_then(|a| a.bq1.clone()),
                sq4: prev.and_then(|a| a.sq4.clone()),
                sq8: prev.and_then(|a| a.sq8.clone()),
                hnsw: Some(hnsw),
                tomb_bits,
            }));
        }

        Ok(Some(HnswLoadStats {
            nodes: n,
            disk_bytes,
            memory_bytes,
            load_ms: t_load.elapsed().as_secs_f64() * 1000.0,
        }))
    }

    /// Explicitly verify the full FNV-1a header + payload checksum AND
    /// collection binding `(n, dim, metric, vec_checksum)` + graph invariants
    /// of this collection's persisted `RULH1` HNSW sidecar on disk.
    pub fn verify_hnsw_checksum(&self) -> Result<()> {
        let path = self.sidecar_hnsw_path();
        if !path.try_exists().map_err(StoreError::from)? {
            return Err(VecError::Schema("no persisted HNSW sidecar on disk".into()));
        }
        let mt = self
            .snapshot
            .table(self.table)
            .expect("collection table must exist");
        let vec_col = mt.columns[2].as_vector().expect("layout checked at open");
        let mmap = MmapBytes::open(&path)?;
        let _ = HnswIndex::from_sidecar_bytes(
            mmap.as_ref(),
            mt.rows(),
            self.dim,
            self.metric,
            vec_col.checksum(),
            true,
        )?;
        Ok(())
    }

    /// Returns `true` iff an HNSW graph index is currently loaded on this mmap collection.
    pub fn has_fresh_hnsw(&self) -> bool {
        self.mmap_ann
            .read()
            .unwrap()
            .as_ref()
            .is_some_and(|a| a.hnsw.is_some())
    }

    /// Drop any built or loaded ANN indexes (`Sq4`, `Sq8`, `Hnsw`) on this mmap collection.
    pub fn drop_ann(&self) {
        *self.mmap_ann.write().unwrap() = None;
    }

    /// Returns `true` iff a quantized ANN index is currently built on this mmap collection.
    pub fn has_fresh_ann(&self) -> bool {
        self.mmap_ann
            .read()
            .unwrap()
            .as_ref()
            .is_some_and(|a| a.has_any_index())
    }

    /// Cached [`DataShapeProfile`] from [`MmapCollection::build_ann`], if built.
    pub fn data_shape(&self) -> Option<DataShapeProfile> {
        self.mmap_ann.read().unwrap().as_ref().map(|a| a.shape)
    }

    /// Preview the deterministic [`SearchPlan`] that [`MmapCollection::search_with_policy`]
    /// would execute for `(k, policy, selectivity_hint)`.
    pub fn explain_search(
        &self,
        k: usize,
        policy: AnnPolicy,
        selectivity_hint: Option<f64>,
    ) -> SearchPlan {
        let base_n = self.snapshot.rows(self.table).unwrap_or(0);
        let tomb_rows = self
            .tomb_table
            .and_then(|id| self.snapshot.rows(id))
            .unwrap_or(0);
        let live_base = base_n.saturating_sub(tomb_rows);
        let sel = selectivity_hint
            .filter(|v| v.is_finite())
            .unwrap_or(1.0)
            .clamp(0.0, 1.0);
        let allowed_rows = ((live_base as f64) * sel).round() as usize;
        let ann = self.mmap_ann.read().unwrap().clone();
        plan_vector_search(&PlannerInput {
            total_rows: base_n,
            allowed_rows: allowed_rows.min(live_base),
            dim: self.dim,
            k,
            policy,
            shape: ann.as_ref().map(|a| a.shape),
            has_bq1: ann.as_ref().is_some_and(|a| a.bq1.is_some()),
            has_sq4: ann.as_ref().is_some_and(|a| a.sq4.is_some()),
            has_sq8: ann.as_ref().is_some_and(|a| a.sq8.is_some()),
            has_hnsw: ann.as_ref().is_some_and(|a| a.hnsw.is_some()),
            hnsw_m: ann
                .as_ref()
                .and_then(|a| a.hnsw.as_ref())
                .map_or(16, |h| h.m()),
        })
    }

    /// Adaptive, explainable vector search over this memory-mapped collection
    /// (issues #9, #102, #111).
    ///
    /// - Evaluates metadata filters ONCE through Rul `VerifiedHandle::execute_mask`.
    /// - Routes via [`plan_vector_search`] between exact mmap scan and zero-copy
    ///   Direct-SIMD `QuantizedScan(Sq8|Sq4)` (which demand-pages ONLY `<= rerank_k`
    ///   rows from the `.vec` file for bit-exact `f64` reranking).
    /// - Always scans `delta` exact and merges under normative `(distance, logical_pos)`.
    pub fn search_with_policy(
        &self,
        query: &[f32],
        k: usize,
        policy: AnnPolicy,
        filter: Option<&[MetaFilter]>,
    ) -> Result<SearchOutcome> {
        if query.len() != self.dim {
            return Err(VecError::Vector(VectorError::DimMismatch {
                expected: self.dim,
                got: query.len(),
            }));
        }
        for (i, &v) in query.iter().enumerate() {
            if !v.is_finite() {
                return Err(VecError::Vector(VectorError::NonFinite { index: i }));
            }
        }
        let has_preds = filter.is_some_and(|p| !p.is_empty());
        if let Some(preds) = filter.filter(|p| !p.is_empty()) {
            for p in preds {
                if !self.meta_names.iter().any(|m| m == &p.column) {
                    return Err(VecError::UnknownMetaColumn(p.column.clone()));
                }
            }
        }

        let mt = self
            .snapshot
            .table(self.table)
            .expect("collection table must exist");
        let delta_mt = self.delta_table.and_then(|id| self.snapshot.table(id));
        let tomb_mt = self.tomb_table.and_then(|id| self.snapshot.table(id));
        let base_n = mt.rows();
        let delta_rows = delta_mt.map_or(0, |d| d.rows());
        let tomb_rows = tomb_mt.map_or(0, |t| t.rows());

        let ann = self.mmap_ann.read().unwrap().clone();

        if policy.quality == QualityTarget::Exact100
            || ann.as_ref().is_none_or(|a| !a.has_any_index())
        {
            let allowed_rows = if has_preds && base_n > 0 {
                let tomb_set = tomb_mt
                    .map(|t| collect_id_set(t.columns[0].as_f64(), t.columns[1].as_f64()))
                    .unwrap_or_default();
                let tomb_opt = (!tomb_set.is_empty()).then_some(&tomb_set);
                let sel = self.run_filter(mt, base_n, filter.unwrap(), tomb_opt)?;
                let allowed = sel.len();
                let plan = plan_vector_search(&PlannerInput {
                    total_rows: base_n,
                    allowed_rows: allowed,
                    dim: self.dim,
                    k,
                    policy,
                    shape: ann.as_ref().map(|a| a.shape),
                    has_bq1: ann.as_ref().is_some_and(|a| a.bq1.is_some()),
                    has_sq4: ann.as_ref().is_some_and(|a| a.sq4.is_some()),
                    has_sq8: ann.as_ref().is_some_and(|a| a.sq8.is_some()),
                    has_hnsw: false,
                    hnsw_m: 16,
                });
                let vec_col = mt.columns[2].as_vector().expect("base vec");
                let hi = mt.columns[0].as_f64();
                let lo = mt.columns[1].as_f64();
                let req = NearestK {
                    vector_col: 2,
                    query: query.to_vec(),
                    k,
                    metric: self.metric,
                    filter: Some(sel),
                };
                let base_nbs = self.run_mmap_nearest(vec_col, base_n, &req)?;
                let base_hits: Vec<(usize, Hit)> = base_nbs
                    .into_iter()
                    .map(|nb| {
                        let r = nb.row as usize;
                        (
                            r,
                            Hit {
                                id: join_id(hi[r], lo[r]),
                                distance: nb.distance,
                            },
                        )
                    })
                    .collect();
                let delta_hits = if let Some(d_mt) = delta_mt.filter(|d| d.rows() > 0) {
                    let empty = HashSet::new();
                    self.search_segment(d_mt, query, k, filter, &empty, base_n)?
                } else {
                    Vec::new()
                };
                return Ok(SearchOutcome {
                    hits: merge_segment_hits(base_hits, delta_hits, k),
                    plan,
                    delta_scanned: delta_rows,
                });
            } else {
                base_n.saturating_sub(tomb_rows)
            };
            let plan = plan_vector_search(&PlannerInput {
                total_rows: base_n,
                allowed_rows,
                dim: self.dim,
                k,
                policy,
                shape: ann.as_ref().map(|a| a.shape),
                has_bq1: ann.as_ref().is_some_and(|a| a.bq1.is_some()),
                has_sq4: ann.as_ref().is_some_and(|a| a.sq4.is_some()),
                has_sq8: ann.as_ref().is_some_and(|a| a.sq8.is_some()),
                has_hnsw: false,
                hnsw_m: 16,
            });
            let hits = self.search(query, k, filter)?;
            return Ok(SearchOutcome {
                hits,
                plan,
                delta_scanned: delta_rows,
            });
        }

        let ann = ann.unwrap();
        let vec_col = mt.columns[2].as_vector().expect("layout checked at open");
        let hi = mt.columns[0].as_f64();
        let lo = mt.columns[1].as_f64();

        let (sel_opt, allowed_rows) = if has_preds && base_n > 0 {
            let mask = self.run_filter_mask(mt, base_n, filter.unwrap())?;
            let tomb_words = ann.tomb_bits.as_ref().map(|(w, _)| w.as_slice());
            let mut sel = Vec::new();
            for (i, &m) in mask.iter().enumerate() {
                if !m {
                    continue;
                }
                if let Some(tb) = tomb_words {
                    if (tb[i >> 6] & (1u64 << (i & 63))) != 0 {
                        continue;
                    }
                }
                sel.push(i as u32);
            }
            let allowed = sel.len();
            (Some(sel), allowed)
        } else if let Some((_, exc)) = &ann.tomb_bits {
            (None, base_n.saturating_sub(*exc))
        } else {
            (None, base_n)
        };

        let plan = plan_vector_search(&PlannerInput {
            total_rows: base_n,
            allowed_rows,
            dim: self.dim,
            k,
            policy,
            shape: Some(ann.shape),
            has_bq1: ann.bq1.is_some(),
            has_sq4: ann.sq4.is_some(),
            has_sq8: ann.sq8.is_some(),
            has_hnsw: ann.hnsw.is_some(),
            hnsw_m: ann.hnsw.as_ref().map_or(16, |h| h.m()),
        });

        let base_hits: Vec<(usize, Hit)> = if base_n == 0 || k == 0 || allowed_rows == 0 {
            Vec::new()
        } else {
            match plan.backend {
                SearchBackend::Exact => {
                    if let Some(sel) = sel_opt {
                        let req = NearestK {
                            vector_col: 2,
                            query: query.to_vec(),
                            k,
                            metric: self.metric,
                            filter: Some(sel),
                        };
                        self.run_mmap_nearest(vec_col, base_n, &req)?
                            .into_iter()
                            .map(|nb| {
                                let r = nb.row as usize;
                                (
                                    r,
                                    Hit {
                                        id: join_id(hi[r], lo[r]),
                                        distance: nb.distance,
                                    },
                                )
                            })
                            .collect()
                    } else {
                        let tomb_set = tomb_mt
                            .map(|t| collect_id_set(t.columns[0].as_f64(), t.columns[1].as_f64()))
                            .unwrap_or_default();
                        self.search_segment(mt, query, k, None, &tomb_set, 0)?
                    }
                }
                SearchBackend::QuantizedScan { codec } => {
                    let rerank_k = plan.rerank_k.unwrap_or_else(|| k.saturating_mul(6)).max(k);
                    let row_filter = match (&sel_opt, &ann.tomb_bits) {
                        (None, Some((tb, exc))) => RowFilter::ExcludeBitset {
                            words: tb,
                            excluded_count: *exc,
                        },
                        _ => RowFilter::All,
                    };
                    let nbs = if let Some(raw_bytes) = vec_col.raw_le_bytes() {
                        match codec {
                            QuantCodec::Bq1 => ann
                                .bq1
                                .as_ref()
                                .expect("planned Bq1")
                                .search_filtered_le_bytes(
                                    base_n,
                                    self.dim,
                                    raw_bytes,
                                    query,
                                    k,
                                    self.metric,
                                    rerank_k,
                                    sel_opt.as_deref(),
                                    row_filter,
                                )?,
                            QuantCodec::Sq4 => ann
                                .sq4
                                .as_ref()
                                .expect("planned Sq4")
                                .search_filtered_le_bytes(
                                    base_n,
                                    self.dim,
                                    raw_bytes,
                                    query,
                                    k,
                                    self.metric,
                                    rerank_k,
                                    sel_opt.as_deref(),
                                    row_filter,
                                )?,
                            QuantCodec::Sq8 => ann
                                .sq8
                                .as_ref()
                                .expect("planned Sq8")
                                .search_filtered_le_bytes(
                                    base_n,
                                    self.dim,
                                    raw_bytes,
                                    query,
                                    k,
                                    self.metric,
                                    rerank_k,
                                    sel_opt.as_deref(),
                                    row_filter,
                                )?,
                        }
                    } else if let Some(owned) = vec_col.as_owned() {
                        match codec {
                            QuantCodec::Bq1 => {
                                ann.bq1.as_ref().expect("planned Bq1").search_filtered(
                                    owned,
                                    query,
                                    k,
                                    self.metric,
                                    rerank_k,
                                    sel_opt.as_deref(),
                                    row_filter,
                                )?
                            }
                            QuantCodec::Sq4 => {
                                ann.sq4.as_ref().expect("planned Sq4").search_filtered(
                                    owned,
                                    query,
                                    k,
                                    self.metric,
                                    rerank_k,
                                    sel_opt.as_deref(),
                                    row_filter,
                                )?
                            }
                            QuantCodec::Sq8 => {
                                ann.sq8.as_ref().expect("planned Sq8").search_filtered(
                                    owned,
                                    query,
                                    k,
                                    self.metric,
                                    rerank_k,
                                    sel_opt.as_deref(),
                                    row_filter,
                                )?
                            }
                        }
                    } else {
                        let owned = vec_col.to_vector_column()?;
                        match codec {
                            QuantCodec::Bq1 => {
                                ann.bq1.as_ref().expect("planned Bq1").search_filtered(
                                    &owned,
                                    query,
                                    k,
                                    self.metric,
                                    rerank_k,
                                    sel_opt.as_deref(),
                                    row_filter,
                                )?
                            }
                            QuantCodec::Sq4 => {
                                ann.sq4.as_ref().expect("planned Sq4").search_filtered(
                                    &owned,
                                    query,
                                    k,
                                    self.metric,
                                    rerank_k,
                                    sel_opt.as_deref(),
                                    row_filter,
                                )?
                            }
                            QuantCodec::Sq8 => {
                                ann.sq8.as_ref().expect("planned Sq8").search_filtered(
                                    &owned,
                                    query,
                                    k,
                                    self.metric,
                                    rerank_k,
                                    sel_opt.as_deref(),
                                    row_filter,
                                )?
                            }
                        }
                    };
                    nbs.into_iter()
                        .map(|nb| {
                            let r = nb.row as usize;
                            (
                                r,
                                Hit {
                                    id: join_id(hi[r], lo[r]),
                                    distance: nb.distance,
                                },
                            )
                        })
                        .collect()
                }
                SearchBackend::Hnsw => {
                    let hnsw = ann.hnsw.as_ref().expect("planned Hnsw");
                    let ef = plan.ef.unwrap_or_else(|| k.saturating_mul(6).max(64));
                    let mut scratch = HnswSearchScratch::new(base_n);
                    let include_words = sel_opt.as_ref().map(|sel| {
                        let mut words = vec![0u64; base_n.div_ceil(64)];
                        for &r in sel {
                            words[(r as usize) >> 6] |= 1u64 << (r & 63);
                        }
                        words
                    });
                    let row_filter = match (&include_words, &ann.tomb_bits) {
                        (Some(words), _) => RowFilter::IncludeBitset {
                            words,
                            allowed_count: allowed_rows,
                        },
                        (None, Some((tb, exc))) => RowFilter::ExcludeBitset {
                            words: tb,
                            excluded_count: *exc,
                        },
                        (None, None) => RowFilter::All,
                    };
                    let nbs = if let Some(raw_bytes) = vec_col.raw_le_bytes() {
                        hnsw.search_filtered_le_bytes_with_scratch(
                            base_n,
                            self.dim,
                            raw_bytes,
                            query,
                            k,
                            self.metric,
                            ef,
                            row_filter,
                            &mut scratch,
                        )?
                    } else if let Some(owned) = vec_col.as_owned() {
                        hnsw.search_filtered_with_scratch(
                            owned,
                            query,
                            k,
                            self.metric,
                            ef,
                            row_filter,
                            &mut scratch,
                        )?
                    } else {
                        let owned = vec_col.to_vector_column()?;
                        hnsw.search_filtered_with_scratch(
                            &owned,
                            query,
                            k,
                            self.metric,
                            ef,
                            row_filter,
                            &mut scratch,
                        )?
                    };
                    nbs.into_iter()
                        .map(|nb| {
                            let r = nb.row as usize;
                            (
                                r,
                                Hit {
                                    id: join_id(hi[r], lo[r]),
                                    distance: nb.distance,
                                },
                            )
                        })
                        .collect()
                }
            }
        };

        let delta_hits = if let Some(d_mt) = delta_mt.filter(|d| d.rows() > 0) {
            let empty_tomb = HashSet::new();
            self.search_segment(d_mt, query, k, filter, &empty_tomb, base_n)?
        } else {
            Vec::new()
        };

        Ok(SearchOutcome {
            hits: merge_segment_hits(base_hits, delta_hits, k),
            plan,
            delta_scanned: delta_rows,
        })
    }

    /// Exact top-k search directly over memory-mapped columns (including
    /// any Slice 2 delta + tombstone segments), returning results bit-identical
    /// to [`Collection::search`].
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
        let delta_mt = self.delta_table.and_then(|id| self.snapshot.table(id));
        let tomb_mt = self.tomb_table.and_then(|id| self.snapshot.table(id));
        let delta_rows = delta_mt.map_or(0, |d| d.rows());
        let tomb_rows = tomb_mt.map_or(0, |t| t.rows());

        if delta_rows == 0 && tomb_rows == 0 {
            let vec_col = mt.columns[2].as_vector().expect("layout checked at open");
            let n = mt.rows();
            let selection: Option<Vec<u32>> = match filter {
                None | Some([]) => None,
                Some(preds) => Some(self.run_filter(mt, n, preds, None)?),
            };
            let req = NearestK {
                vector_col: 2,
                query: query.to_vec(),
                k,
                metric: self.metric,
                filter: selection,
            };
            let neighbours = self.run_mmap_nearest(vec_col, n, &req)?;
            let hi = mt.columns[0].as_f64();
            let lo = mt.columns[1].as_f64();
            return Ok(neighbours
                .iter()
                .map(|nb| Hit {
                    id: join_id(hi[nb.row as usize], lo[nb.row as usize]),
                    distance: nb.distance,
                })
                .collect());
        }

        let tomb_set: HashSet<u64> = tomb_mt
            .map(|t| collect_id_set(t.columns[0].as_f64(), t.columns[1].as_f64()))
            .unwrap_or_default();
        let base_n = mt.rows();
        let base_hits = self.search_segment(mt, query, k, filter, &tomb_set, 0)?;
        let delta_hits = if let Some(d_mt) = delta_mt.filter(|d| d.rows() > 0) {
            let empty_tomb = HashSet::new();
            self.search_segment(d_mt, query, k, filter, &empty_tomb, base_n)?
        } else {
            Vec::new()
        };
        Ok(merge_segment_hits(base_hits, delta_hits, k))
    }

    fn run_mmap_nearest(
        &self,
        vec_col: &rulite_store::MmapVecColumn,
        n: usize,
        req: &NearestK,
    ) -> Result<Vec<rulite_index::Neighbor>> {
        if let Some(raw_bytes) = vec_col.raw_le_bytes() {
            Ok(nearest_k_le_bytes(n, self.dim, raw_bytes, req)?)
        } else if let Some(owned) = vec_col.as_owned() {
            Ok(nearest_k(owned, req)?)
        } else {
            Ok(nearest_k_by_row(n, self.dim, req, |row, dst| {
                vec_col.read_row_into(row, dst)
            })?)
        }
    }

    fn search_segment(
        &self,
        mt: &rulite_store::MmapTable,
        query: &[f32],
        k: usize,
        filter: Option<&[MetaFilter]>,
        tomb_set: &HashSet<u64>,
        pos_offset: usize,
    ) -> Result<Vec<(usize, Hit)>> {
        let vec_col = mt.columns[2].as_vector().expect("layout checked at open");
        let n = mt.rows();
        let hi = mt.columns[0].as_f64();
        let lo = mt.columns[1].as_f64();

        let has_preds = filter.is_some_and(|p| !p.is_empty());
        if n == 0 {
            if let Some(preds) = filter.filter(|p| !p.is_empty()) {
                for p in preds {
                    if !self.meta_names.iter().any(|m| m == &p.column) {
                        return Err(VecError::UnknownMetaColumn(p.column.clone()));
                    }
                }
            }
            let req = NearestK {
                vector_col: 2,
                query: query.to_vec(),
                k,
                metric: self.metric,
                filter: None,
            };
            let _ = self.run_mmap_nearest(vec_col, 0, &req)?;
            return Ok(Vec::new());
        }

        if has_preds {
            let preds = filter.unwrap();
            let tomb_opt = (!tomb_set.is_empty()).then_some(tomb_set);
            let sel = self.run_filter(mt, n, preds, tomb_opt)?;
            let req = NearestK {
                vector_col: 2,
                query: query.to_vec(),
                k,
                metric: self.metric,
                filter: Some(sel),
            };
            let neighbours = self.run_mmap_nearest(vec_col, n, &req)?;
            return Ok(neighbours
                .into_iter()
                .map(|nb| {
                    let row = nb.row as usize;
                    (
                        pos_offset + row,
                        Hit {
                            id: join_id(hi[row], lo[row]),
                            distance: nb.distance,
                        },
                    )
                })
                .collect());
        }

        if k == 0 {
            if query.len() != self.dim {
                return Err(VecError::Vector(VectorError::DimMismatch {
                    expected: self.dim,
                    got: query.len(),
                }));
            }
            for (i, &v) in query.iter().enumerate() {
                if !v.is_finite() {
                    return Err(VecError::Vector(VectorError::NonFinite { index: i }));
                }
            }
            return Ok(Vec::new());
        }
        let tomb_n = tomb_set.len();
        if tomb_n == 0 {
            let req = NearestK {
                vector_col: 2,
                query: query.to_vec(),
                k,
                metric: self.metric,
                filter: None,
            };
            let neighbours = self.run_mmap_nearest(vec_col, n, &req)?;
            return Ok(neighbours
                .into_iter()
                .map(|nb| {
                    let row = nb.row as usize;
                    (
                        pos_offset + row,
                        Hit {
                            id: join_id(hi[row], lo[row]),
                            distance: nb.distance,
                        },
                    )
                })
                .collect());
        }

        let k_try = k.saturating_add(tomb_n.min(k.max(16)));
        if tomb_n.saturating_mul(4) < n && k_try <= 2_048 {
            let req = NearestK {
                vector_col: 2,
                query: query.to_vec(),
                k: k_try,
                metric: self.metric,
                filter: None,
            };
            let neighbours = self.run_mmap_nearest(vec_col, n, &req)?;
            let mut out = Vec::with_capacity(k.min(neighbours.len()));
            for nb in &neighbours {
                let row = nb.row as usize;
                let id = join_id(hi[row], lo[row]);
                if tomb_set.contains(&id) {
                    continue;
                }
                out.push((
                    pos_offset + row,
                    Hit {
                        id,
                        distance: nb.distance,
                    },
                ));
                if out.len() == k {
                    return Ok(out);
                }
            }
            if neighbours.len() < k_try {
                return Ok(out);
            }
        }

        let mut live = Vec::with_capacity(n.saturating_sub(tomb_n));
        for i in 0..n {
            if !tomb_set.contains(&join_id(hi[i], lo[i])) {
                live.push(i as u32);
            }
        }
        let req = NearestK {
            vector_col: 2,
            query: query.to_vec(),
            k,
            metric: self.metric,
            filter: Some(live),
        };
        let neighbours = self.run_mmap_nearest(vec_col, n, &req)?;
        Ok(neighbours
            .into_iter()
            .map(|nb| {
                let row = nb.row as usize;
                (
                    pos_offset + row,
                    Hit {
                        id: join_id(hi[row], lo[row]),
                        distance: nb.distance,
                    },
                )
            })
            .collect())
    }

    fn run_filter_mask(
        &self,
        mt: &rulite_store::MmapTable,
        n: usize,
        preds: &[MetaFilter],
    ) -> Result<Vec<bool>> {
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
        Ok(mask)
    }

    fn run_filter(
        &self,
        mt: &rulite_store::MmapTable,
        n: usize,
        preds: &[MetaFilter],
        tomb_set: Option<&HashSet<u64>>,
    ) -> Result<Vec<u32>> {
        let mask = self.run_filter_mask(mt, n, preds)?;
        match tomb_set {
            None => Ok(mask
                .iter()
                .enumerate()
                .filter_map(|(i, &m)| m.then_some(i as u32))
                .collect()),
            Some(tombs) => {
                let hi = mt.columns[0].as_f64();
                let lo = mt.columns[1].as_f64();
                Ok(mask
                    .iter()
                    .enumerate()
                    .filter_map(|(i, &m)| {
                        (m && !tombs.contains(&join_id(hi[i], lo[i]))).then_some(i as u32)
                    })
                    .collect())
            }
        }
    }

    /// Zero-allocation metadata filter evaluation directly into caller's `out_rows`.
    /// Semantics are bit-identical IEEE-754 comparisons (`{Gt, Lt, Eq, Ge, Le}`,
    /// where `NaN` always evaluates `false`) to `Rul::execute_mask`.
    fn run_filter_into(
        &self,
        mt: &rulite_store::MmapTable,
        n: usize,
        preds: &[MetaFilter],
        tomb_bits: Option<&[u64]>,
        out_rows: &mut Vec<u32>,
    ) -> Result<()> {
        #[inline]
        fn eval_pred(v: f64, pred: Pred, t: f64) -> bool {
            match pred {
                Pred::Gt => v > t,
                Pred::Lt => v < t,
                Pred::Eq => v == t,
                Pred::Ge => v >= t,
                Pred::Le => v <= t,
            }
        }

        out_rows.clear();
        if n == 0 || preds.is_empty() {
            return Ok(());
        }
        // Fast 1-predicate specialization (0 heap allocations, tight linear scan).
        if preds.len() == 1 {
            let p = &preds[0];
            let Some(ord) = self.meta_names.iter().position(|m| m == &p.column) else {
                return Err(VecError::UnknownMetaColumn(p.column.clone()));
            };
            let col = mt.columns[3 + ord].as_f64();
            let pred = p.pred;
            let t = p.threshold;
            match tomb_bits {
                None => {
                    for (r, &v) in col.iter().take(n).enumerate() {
                        if eval_pred(v, pred, t) {
                            out_rows.push(r as u32);
                        }
                    }
                }
                Some(tb) => {
                    for (r, &v) in col.iter().take(n).enumerate() {
                        if (tb.get(r >> 6).copied().unwrap_or(0) >> (r & 63)) & 1 == 0
                            && eval_pred(v, pred, t)
                        {
                            out_rows.push(r as u32);
                        }
                    }
                }
            }
            return Ok(());
        }

        // Stack-buffered up to 8 predicates (0 heap allocations).
        let mut stack_cols: [(&[f64], Pred, f64); 8] = [(&[], Pred::Eq, 0.0); 8];
        if preds.len() <= 8 {
            for (idx, p) in preds.iter().enumerate() {
                let Some(ord) = self.meta_names.iter().position(|m| m == &p.column) else {
                    return Err(VecError::UnknownMetaColumn(p.column.clone()));
                };
                let col = mt.columns[3 + ord].as_f64();
                debug_assert!(col.len() >= n);
                stack_cols[idx] = (col, p.pred, p.threshold);
            }
            let active = &stack_cols[..preds.len()];
            for r in 0..n {
                if let Some(tb) = tomb_bits {
                    if (tb.get(r >> 6).copied().unwrap_or(0) >> (r & 63)) & 1 != 0 {
                        continue;
                    }
                }
                let mut ok = true;
                for &(col, pred, t) in active {
                    if !eval_pred(col[r], pred, t) {
                        ok = false;
                        break;
                    }
                }
                if ok {
                    out_rows.push(r as u32);
                }
            }
            return Ok(());
        }

        // General >8 predicate fallback.
        let mut dyn_cols: Vec<(&[f64], Pred, f64)> = Vec::with_capacity(preds.len());
        for p in preds {
            let Some(ord) = self.meta_names.iter().position(|m| m == &p.column) else {
                return Err(VecError::UnknownMetaColumn(p.column.clone()));
            };
            let col = mt.columns[3 + ord].as_f64();
            debug_assert!(col.len() >= n);
            dyn_cols.push((col, p.pred, p.threshold));
        }
        for r in 0..n {
            if let Some(tb) = tomb_bits {
                if (tb.get(r >> 6).copied().unwrap_or(0) >> (r & 63)) & 1 != 0 {
                    continue;
                }
            }
            let mut ok = true;
            for &(col, pred, t) in &dyn_cols {
                if !eval_pred(col[r], pred, t) {
                    ok = false;
                    break;
                }
            }
            if ok {
                out_rows.push(r as u32);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_segment_k_zero_with_tombstones_returns_empty() {
        let dir = std::env::temp_dir().join(format!(
            "rulite-vec-k0-test-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let mut store = VecStore::open(&dir).unwrap();
        let col = store
            .create_collection("k0", 2, Metric::L2Squared, &[])
            .unwrap();
        for i in 0..10u64 {
            col.insert(i + 1, &[i as f32, 0.0], &[]).unwrap();
        }
        col.flush().unwrap();
        let reader = store.store.reader();
        let td = reader.table(col.table).unwrap();
        let tombs: HashSet<u64> = [1].into_iter().collect();
        let hits = col
            .search_segment(&td, &[0.0, 0.0], 0, None, &tombs, 0)
            .unwrap();
        assert!(
            hits.is_empty(),
            "k=0 with tombstones must return 0 hits, got {}",
            hits.len()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
