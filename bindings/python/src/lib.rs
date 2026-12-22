//! PyO3 Python bindings for `rulite-vec` (issue #371).
//!
//! Exposes `VecStore`, `Collection`, `MmapVecStore`, `MmapCollection`,
//! `HotSearcher`, and `SearchResult` with:
//! - Zero-copy contiguous `float32` NumPy input (`PyReadonlyArray1`/`2<f32>`)
//! - GIL released (`py.detach`) during search, flush, compact, and index build
//! - Full codec coverage: `exact`, `bq1`, `sq4`, `sq8`, `hnsw`
//! - `CAP_NONE` metadata pre-filters (`==`/`eq`, `>`/`gt`, `<`/`lt`, `>=`/`ge`, `<=`/`le`)
//! - Persistent `RULQ1` (`bq1`/`sq4`/`sq8`) and `RULH1` (`hnsw`) mmap sidecars
//! - Single-thread zero-allocation hot search via `HotSearcher` (`QuantScratch`)

use std::sync::{Arc, Mutex};

use numpy::{
    ndarray::Array2, IntoPyArray, PyArray2, PyReadonlyArray1, PyReadonlyArray2,
    PyUntypedArrayMethods,
};
use pyo3::exceptions::{PyRuntimeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyList};
use rulite_frames::Pred;
use rulite_index::{
    AnnPolicy, DataRegime, DataShapeProfile, Neighbor, QuantCodec, QuantScratch, SearchBackend,
    SearchPlan,
};
use rulite_vec::{
    AnnBuildConfig, AnnBuildStats, AnnLoadStats, AnnPersistStats, Collection, Hit, HnswBuildMode,
    HnswBuildStats, HnswConfig, HnswLoadStats, HnswPersistStats, MetaFilter, Metric,
    MmapCollection, MmapVecStore, QuantBuildMode, VecError, VecStore,
};

fn vec_err(err: VecError) -> PyErr {
    match err {
        VecError::Schema(_) | VecError::DuplicateId(_) | VecError::UnknownMetaColumn(_) => {
            PyValueError::new_err(err.to_string())
        }
        VecError::Vector(_) => PyValueError::new_err(err.to_string()),
        _ => PyRuntimeError::new_err(err.to_string()),
    }
}

fn parse_metric(s: &str) -> PyResult<Metric> {
    match s.to_ascii_lowercase().as_str() {
        "l2" | "l2_squared" | "l2squared" | "euclid" | "euclidean" => Ok(Metric::L2Squared),
        "cosine" | "cos" => Ok(Metric::Cosine),
        other => Err(PyValueError::new_err(format!(
            "unknown metric {other:?} (expected 'l2' or 'cosine')"
        ))),
    }
}

fn metric_name(m: Metric) -> &'static str {
    match m {
        Metric::L2Squared => "l2",
        Metric::Cosine => "cosine",
    }
}

fn parse_pred(s: &str) -> PyResult<Pred> {
    match s.to_ascii_lowercase().as_str() {
        "==" | "=" | "eq" => Ok(Pred::Eq),
        ">" | "gt" => Ok(Pred::Gt),
        "<" | "lt" => Ok(Pred::Lt),
        ">=" | "ge" => Ok(Pred::Ge),
        "<=" | "le" => Ok(Pred::Le),
        other => Err(PyValueError::new_err(format!(
            "unknown filter op {other:?} (expected '==', '>', '<', '>=', '<=')"
        ))),
    }
}

fn parse_filters(filters: Option<Vec<(String, String, f64)>>) -> PyResult<Option<Vec<MetaFilter>>> {
    match filters {
        None => Ok(None),
        Some(list) if list.is_empty() => Ok(None),
        Some(list) => {
            let mut out = Vec::with_capacity(list.len());
            for (column, op, threshold) in list {
                out.push(MetaFilter {
                    column,
                    pred: parse_pred(&op)?,
                    threshold,
                });
            }
            Ok(Some(out))
        }
    }
}

fn parse_codec(s: &str) -> PyResult<QuantCodec> {
    match s.to_ascii_lowercase().as_str() {
        "bq1" => Ok(QuantCodec::Bq1),
        "sq4" => Ok(QuantCodec::Sq4),
        "sq8" => Ok(QuantCodec::Sq8),
        other => Err(PyValueError::new_err(format!(
            "unknown codec {other:?} (expected 'bq1', 'sq4', or 'sq8')"
        ))),
    }
}

fn parse_quant_mode(s: &str) -> PyResult<QuantBuildMode> {
    match s.to_ascii_lowercase().as_str() {
        "bq1" | "bq1_only" => Ok(QuantBuildMode::Bq1Only),
        "sq4" | "sq4_only" => Ok(QuantBuildMode::Sq4Only),
        "sq8" | "sq8_only" => Ok(QuantBuildMode::Sq8Only),
        "sq4_sq8" | "sq4_and_sq8" => Ok(QuantBuildMode::Sq4AndSq8),
        "all" => Ok(QuantBuildMode::All),
        "none" => Ok(QuantBuildMode::None),
        other => Err(PyValueError::new_err(format!(
            "unknown quant mode {other:?} (expected 'bq1', 'sq4', 'sq8', 'sq4_sq8', 'all', or 'none')"
        ))),
    }
}

fn parse_hnsw_mode(s: &str) -> PyResult<HnswBuildMode> {
    match s.to_ascii_lowercase().as_str() {
        "auto" => Ok(HnswBuildMode::Auto),
        "always" => Ok(HnswBuildMode::Always),
        "never" => Ok(HnswBuildMode::Never),
        other => Err(PyValueError::new_err(format!(
            "unknown hnsw mode {other:?} (expected 'auto', 'always', or 'never')"
        ))),
    }
}

fn parse_backend(s: &str) -> PyResult<SearchBackend> {
    match s.to_ascii_lowercase().as_str() {
        "exact" => Ok(SearchBackend::Exact),
        "bq1" => Ok(SearchBackend::QuantizedScan {
            codec: QuantCodec::Bq1,
        }),
        "sq4" => Ok(SearchBackend::QuantizedScan {
            codec: QuantCodec::Sq4,
        }),
        "sq8" => Ok(SearchBackend::QuantizedScan {
            codec: QuantCodec::Sq8,
        }),
        "hnsw" => Ok(SearchBackend::Hnsw),
        other => Err(PyValueError::new_err(format!(
            "unknown backend {other:?} (expected 'exact', 'bq1', 'sq4', 'sq8', or 'hnsw')"
        ))),
    }
}

fn backend_name(b: SearchBackend) -> &'static str {
    match b {
        SearchBackend::Exact => "exact",
        SearchBackend::QuantizedScan {
            codec: QuantCodec::Bq1,
        } => "bq1",
        SearchBackend::QuantizedScan {
            codec: QuantCodec::Sq4,
        } => "sq4",
        SearchBackend::QuantizedScan {
            codec: QuantCodec::Sq8,
        } => "sq8",
        SearchBackend::Hnsw => "hnsw",
    }
}

fn regime_name(r: DataRegime) -> &'static str {
    match r {
        DataRegime::Clustered => "clustered",
        DataRegime::ModeratelyStructured => "moderately_structured",
        DataRegime::UniformHighDim => "uniform_high_dim",
    }
}

fn parse_policy(
    quality: &str,
    backend: Option<&str>,
    ef: Option<usize>,
    rerank_k: Option<usize>,
) -> PyResult<AnnPolicy> {
    let mut policy = match quality.to_ascii_lowercase().as_str() {
        "exact" | "exact100" => AnnPolicy::exact(),
        "high99" | "high_99" => AnnPolicy::high_99(),
        "fast95" | "fast_95" => AnnPolicy::fast_95(),
        other => {
            return Err(PyValueError::new_err(format!(
                "unknown quality {other:?} (expected 'exact', 'high99', or 'fast95')"
            )));
        }
    };
    if let Some(b) = backend {
        policy = policy.force(parse_backend(b)?);
    }
    if let Some(e) = ef {
        policy = policy.with_ef(e);
    }
    if let Some(r) = rerank_k {
        policy = policy.with_rerank(r);
    }
    Ok(policy)
}

fn shape_to_dict<'py>(py: Python<'py>, shape: DataShapeProfile) -> PyResult<Bound<'py, PyDict>> {
    let d = PyDict::new(py);
    d.set_item("sample_rows", shape.sample_rows)?;
    d.set_item("probe_queries", shape.probe_queries)?;
    d.set_item("cluster_contrast", shape.cluster_contrast)?;
    d.set_item("contrast_p25", shape.contrast_p25)?;
    d.set_item("est_lid", shape.est_lid)?;
    d.set_item("outlier_ratio", shape.outlier_ratio)?;
    d.set_item("regime", regime_name(shape.regime))?;
    Ok(d)
}

fn plan_to_dict<'py>(py: Python<'py>, plan: SearchPlan) -> PyResult<Bound<'py, PyDict>> {
    let d = PyDict::new(py);
    d.set_item("backend", backend_name(plan.backend))?;
    d.set_item("reason", format!("{:?}", plan.reason))?;
    d.set_item("ef", plan.ef)?;
    d.set_item("rerank_k", plan.rerank_k)?;
    d.set_item("total_rows", plan.total_rows)?;
    d.set_item("allowed_rows", plan.allowed_rows)?;
    d.set_item("dim", plan.dim)?;
    d.set_item("k", plan.k)?;
    d.set_item("selectivity", plan.selectivity)?;
    if let Some(shape) = plan.shape {
        d.set_item("shape", shape_to_dict(py, shape)?)?;
    } else {
        d.set_item("shape", py.None())?;
    }
    Ok(d)
}

fn build_stats_dict<'py>(py: Python<'py>, s: AnnBuildStats) -> PyResult<Bound<'py, PyDict>> {
    let d = PyDict::new(py);
    d.set_item("nodes", s.nodes)?;
    d.set_item("shape", shape_to_dict(py, s.shape)?)?;
    d.set_item("bq1_bytes", s.bq1_bytes)?;
    d.set_item("sq4_bytes", s.sq4_bytes)?;
    d.set_item("sq8_bytes", s.sq8_bytes)?;
    d.set_item("hnsw_bytes", s.hnsw_bytes)?;
    d.set_item("total_bytes", s.total_bytes)?;
    d.set_item("probe_ms", s.probe_ms)?;
    d.set_item("quant_ms", s.quant_ms)?;
    d.set_item("hnsw_ms", s.hnsw_ms)?;
    d.set_item("total_ms", s.total_ms)?;
    Ok(d)
}

fn persist_stats_dict<'py>(py: Python<'py>, s: AnnPersistStats) -> PyResult<Bound<'py, PyDict>> {
    let d = PyDict::new(py);
    d.set_item("nodes", s.nodes)?;
    d.set_item("shape", shape_to_dict(py, s.shape)?)?;
    d.set_item("bq1_disk_bytes", s.bq1_disk_bytes)?;
    d.set_item("sq4_disk_bytes", s.sq4_disk_bytes)?;
    d.set_item("sq8_disk_bytes", s.sq8_disk_bytes)?;
    d.set_item("build_ms", s.build_ms)?;
    d.set_item("write_ms", s.write_ms)?;
    d.set_item("map_ms", s.map_ms)?;
    d.set_item("total_ms", s.total_ms)?;
    Ok(d)
}

fn load_stats_dict<'py>(py: Python<'py>, s: AnnLoadStats) -> PyResult<Bound<'py, PyDict>> {
    let d = PyDict::new(py);
    d.set_item("nodes", s.nodes)?;
    d.set_item("shape", shape_to_dict(py, s.shape)?)?;
    d.set_item("loaded_from_disk", s.loaded_from_disk)?;
    d.set_item("is_mapped", s.is_mapped)?;
    d.set_item("bq1_disk_bytes", s.bq1_disk_bytes)?;
    d.set_item("sq4_disk_bytes", s.sq4_disk_bytes)?;
    d.set_item("sq8_disk_bytes", s.sq8_disk_bytes)?;
    d.set_item("heap_bytes", s.heap_bytes)?;
    d.set_item("load_ms", s.load_ms)?;
    Ok(d)
}

fn hnsw_build_stats_dict<'py>(py: Python<'py>, s: HnswBuildStats) -> PyResult<Bound<'py, PyDict>> {
    let d = PyDict::new(py);
    d.set_item("nodes", s.nodes)?;
    d.set_item("memory_bytes", s.memory_bytes)?;
    d.set_item("bytes_per_vector", s.bytes_per_vector)?;
    d.set_item("build_ms", s.build_ms)?;
    Ok(d)
}

fn hnsw_persist_stats_dict<'py>(
    py: Python<'py>,
    s: HnswPersistStats,
) -> PyResult<Bound<'py, PyDict>> {
    let d = PyDict::new(py);
    d.set_item("nodes", s.nodes)?;
    d.set_item("disk_bytes", s.disk_bytes)?;
    d.set_item("memory_bytes", s.memory_bytes)?;
    d.set_item("build_ms", s.build_ms)?;
    d.set_item("write_ms", s.write_ms)?;
    d.set_item("total_ms", s.total_ms)?;
    Ok(d)
}

fn hnsw_load_stats_dict<'py>(py: Python<'py>, s: HnswLoadStats) -> PyResult<Bound<'py, PyDict>> {
    let d = PyDict::new(py);
    d.set_item("nodes", s.nodes)?;
    d.set_item("disk_bytes", s.disk_bytes)?;
    d.set_item("memory_bytes", s.memory_bytes)?;
    d.set_item("load_ms", s.load_ms)?;
    Ok(d)
}

/// Extract a zero-copy contiguous `f32` slice from a 1-D NumPy array, rejecting
/// non-contiguous inputs explicitly so hidden copies cannot happen silently.
fn vec_slice_f32<'a>(arr: &'a PyReadonlyArray1<'_, f32>) -> PyResult<&'a [f32]> {
    arr.as_slice().map_err(|_| {
        PyValueError::new_err(
            "expected a C-contiguous float32 1-D numpy array (call np.ascontiguousarray(..., dtype=np.float32))",
        )
    })
}

fn hits_to_list(hits: Vec<Hit>) -> Vec<(u64, f64)> {
    hits.into_iter().map(|h| (h.id, h.distance)).collect()
}

/// Search output including hits and the explainable `SearchPlan` metadata.
#[pyclass(name = "SearchResult", from_py_object)]
#[derive(Clone)]
pub struct PySearchResult {
    #[pyo3(get)]
    pub hits: Vec<(u64, f64)>,
    #[pyo3(get)]
    pub backend: String,
    #[pyo3(get)]
    pub reason: String,
    #[pyo3(get)]
    pub ef: Option<usize>,
    #[pyo3(get)]
    pub rerank_k: Option<usize>,
    #[pyo3(get)]
    pub delta_scanned: usize,
    #[pyo3(get)]
    pub selectivity: f64,
}

#[pymethods]
impl PySearchResult {
    #[getter]
    fn ids(&self) -> Vec<u64> {
        self.hits.iter().map(|&(id, _)| id).collect()
    }

    #[getter]
    fn distances(&self) -> Vec<f64> {
        self.hits.iter().map(|&(_, d)| d).collect()
    }

    fn __repr__(&self) -> String {
        format!(
            "SearchResult(n={}, backend={:?}, rerank_k={:?}, ef={:?})",
            self.hits.len(),
            self.backend,
            self.rerank_k,
            self.ef
        )
    }
}

/// Read-write `rulite-vec` store handle.
#[pyclass(name = "VecStore")]
pub struct PyVecStore {
    inner: Mutex<VecStore>,
}

#[pymethods]
impl PyVecStore {
    #[staticmethod]
    fn open(path: &str) -> PyResult<Self> {
        let store = VecStore::open(path).map_err(vec_err)?;
        Ok(Self {
            inner: Mutex::new(store),
        })
    }

    #[staticmethod]
    fn open_mmap(path: &str) -> PyResult<PyMmapVecStore> {
        let store = VecStore::open_mmap(path).map_err(vec_err)?;
        Ok(PyMmapVecStore { inner: store })
    }

    fn epoch(&self) -> PyResult<u64> {
        let guard = self
            .inner
            .lock()
            .map_err(|_| PyRuntimeError::new_err("VecStore mutex poisoned"))?;
        Ok(guard.epoch())
    }

    fn collection_names(&self) -> PyResult<Vec<String>> {
        let guard = self
            .inner
            .lock()
            .map_err(|_| PyRuntimeError::new_err("VecStore mutex poisoned"))?;
        Ok(guard.collection_names())
    }

    #[pyo3(signature = (name, dim, metric = "l2", meta_names = None))]
    fn create_collection(
        &self,
        name: &str,
        dim: usize,
        metric: &str,
        meta_names: Option<Vec<String>>,
    ) -> PyResult<PyCollection> {
        let m = parse_metric(metric)?;
        let names = meta_names.unwrap_or_default();
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| PyRuntimeError::new_err("VecStore mutex poisoned"))?;
        let col = guard
            .create_collection(name, dim, m, &refs)
            .map_err(vec_err)?;
        Ok(PyCollection { inner: col })
    }

    fn collection(&self, name: &str) -> PyResult<Option<PyCollection>> {
        let guard = self
            .inner
            .lock()
            .map_err(|_| PyRuntimeError::new_err("VecStore mutex poisoned"))?;
        Ok(guard.collection(name).map(|inner| PyCollection { inner }))
    }
}

/// Read-write collection handle backed by `Arc<Collection>`.
#[pyclass(name = "Collection")]
pub struct PyCollection {
    inner: Arc<Collection>,
}

#[pymethods]
impl PyCollection {
    #[getter]
    fn name(&self) -> &str {
        self.inner.name()
    }

    #[getter]
    fn dim(&self) -> usize {
        self.inner.dim()
    }

    #[getter]
    fn metric(&self) -> &'static str {
        metric_name(self.inner.metric())
    }

    #[getter]
    fn meta_names(&self) -> Vec<String> {
        self.inner.meta_names().to_vec()
    }

    fn __len__(&self) -> usize {
        self.inner.len()
    }

    #[getter]
    fn base_len(&self) -> usize {
        self.inner.base_len()
    }

    #[getter]
    fn delta_len(&self) -> usize {
        self.inner.delta_len()
    }

    #[getter]
    fn tombstone_len(&self) -> usize {
        self.inner.tombstone_len()
    }

    #[getter]
    fn has_fresh_hnsw(&self) -> bool {
        self.inner.has_fresh_hnsw()
    }

    #[getter]
    fn has_fresh_ann(&self) -> bool {
        self.inner.has_fresh_ann()
    }

    #[pyo3(signature = (id, vector, meta = None))]
    fn insert(
        &self,
        id: u64,
        vector: PyReadonlyArray1<'_, f32>,
        meta: Option<Vec<f64>>,
    ) -> PyResult<()> {
        let slice = vec_slice_f32(&vector)?;
        let m = meta.unwrap_or_default();
        self.inner.insert(id, slice, &m).map_err(vec_err)
    }

    /// Bulk insert a contiguous `(N, dim)` float32 NumPy matrix with optional `(N, M)` float64 metadata.
    #[pyo3(signature = (ids, vectors, meta = None))]
    fn insert_batch(
        &self,
        py: Python<'_>,
        ids: PyReadonlyArray1<'_, u64>,
        vectors: PyReadonlyArray2<'_, f32>,
        meta: Option<PyReadonlyArray2<'_, f64>>,
    ) -> PyResult<()> {
        let id_slice = ids
            .as_slice()
            .map_err(|_| PyValueError::new_err("ids must be a C-contiguous uint64 1-D array"))?;
        let vec_shape = vectors.shape();
        let n = vec_shape[0];
        let dim = vec_shape[1];
        if id_slice.len() != n {
            return Err(PyValueError::new_err(format!(
                "ids length {} does not match vectors rows {n}",
                id_slice.len()
            )));
        }
        if dim != self.inner.dim() {
            return Err(PyValueError::new_err(format!(
                "expected vector dim {}, got {dim}",
                self.inner.dim()
            )));
        }
        let vec_slice = vectors.as_slice().map_err(|_| {
            PyValueError::new_err("vectors must be a C-contiguous float32 2-D array")
        })?;
        let (meta_slice, meta_cols) = match &meta {
            Some(m) => {
                let sh = m.shape();
                if sh[0] != n {
                    return Err(PyValueError::new_err(format!(
                        "meta rows {} does not match vectors rows {n}",
                        sh[0]
                    )));
                }
                let s = m.as_slice().map_err(|_| {
                    PyValueError::new_err("meta must be a C-contiguous float64 2-D array")
                })?;
                (Some(s), sh[1])
            }
            None => (None, 0),
        };
        let col = Arc::clone(&self.inner);
        py.detach(|| {
            let empty_meta: [f64; 0] = [];
            for i in 0..n {
                let v = &vec_slice[i * dim..(i + 1) * dim];
                let m = match meta_slice {
                    Some(ms) => &ms[i * meta_cols..(i + 1) * meta_cols],
                    None => &empty_meta,
                };
                col.insert(id_slice[i], v, m)?;
            }
            Ok::<(), VecError>(())
        })
        .map_err(vec_err)
    }

    #[pyo3(signature = (id, vector, meta = None))]
    fn upsert(
        &self,
        id: u64,
        vector: PyReadonlyArray1<'_, f32>,
        meta: Option<Vec<f64>>,
    ) -> PyResult<()> {
        let slice = vec_slice_f32(&vector)?;
        let m = meta.unwrap_or_default();
        self.inner.upsert(id, slice, &m).map_err(vec_err)
    }

    fn delete(&self, id: u64) -> PyResult<bool> {
        self.inner.delete(id).map_err(vec_err)
    }

    fn flush(&self, py: Python<'_>) -> PyResult<u64> {
        let col = Arc::clone(&self.inner);
        py.detach(|| col.flush()).map_err(vec_err)
    }

    fn compact(&self, py: Python<'_>) -> PyResult<u64> {
        let col = Arc::clone(&self.inner);
        py.detach(|| col.compact()).map_err(vec_err)
    }

    #[pyo3(signature = (quant = "sq8", hnsw = "auto", m = 16, ef_construction = 200, seed = 0x4E57_5EED))]
    fn build_ann<'py>(
        &self,
        py: Python<'py>,
        quant: &str,
        hnsw: &str,
        m: usize,
        ef_construction: usize,
        seed: u64,
    ) -> PyResult<Bound<'py, PyDict>> {
        let cfg = AnnBuildConfig {
            quant: parse_quant_mode(quant)?,
            hnsw: parse_hnsw_mode(hnsw)?,
            hnsw_config: HnswConfig {
                m,
                ef_construction,
                seed,
            },
        };
        let col = Arc::clone(&self.inner);
        let stats = py.detach(|| col.build_ann(cfg)).map_err(vec_err)?;
        build_stats_dict(py, stats)
    }

    #[pyo3(signature = (m = 16, ef_construction = 200, seed = 0x4E57_5EED))]
    fn build_hnsw<'py>(
        &self,
        py: Python<'py>,
        m: usize,
        ef_construction: usize,
        seed: u64,
    ) -> PyResult<Bound<'py, PyDict>> {
        let cfg = HnswConfig {
            m,
            ef_construction,
            seed,
        };
        let col = Arc::clone(&self.inner);
        let stats = py.detach(|| col.build_hnsw(cfg)).map_err(vec_err)?;
        hnsw_build_stats_dict(py, stats)
    }

    fn drop_ann(&self) {
        self.inner.drop_ann();
    }

    fn drop_hnsw(&self) {
        self.inner.drop_hnsw();
    }

    #[pyo3(signature = (k = 10, quality = "high99", backend = None, ef = None, rerank_k = None, selectivity_hint = None))]
    fn explain_search<'py>(
        &self,
        py: Python<'py>,
        k: usize,
        quality: &str,
        backend: Option<&str>,
        ef: Option<usize>,
        rerank_k: Option<usize>,
        selectivity_hint: Option<f64>,
    ) -> PyResult<Bound<'py, PyDict>> {
        let policy = parse_policy(quality, backend, ef, rerank_k)?;
        let plan = self.inner.explain_search(k, policy, selectivity_hint);
        plan_to_dict(py, plan)
    }

    #[pyo3(signature = (query, k = 10, filters = None))]
    fn search(
        &self,
        py: Python<'_>,
        query: PyReadonlyArray1<'_, f32>,
        k: usize,
        filters: Option<Vec<(String, String, f64)>>,
    ) -> PyResult<Vec<(u64, f64)>> {
        let q = vec_slice_f32(&query)?;
        let flt = parse_filters(filters)?;
        let col = Arc::clone(&self.inner);
        let hits = py
            .detach(|| col.search(q, k, flt.as_deref()))
            .map_err(vec_err)?;
        Ok(hits_to_list(hits))
    }

    #[pyo3(signature = (query, k = 10, quality = "high99", backend = None, ef = None, rerank_k = None, filters = None))]
    fn search_with_policy(
        &self,
        py: Python<'_>,
        query: PyReadonlyArray1<'_, f32>,
        k: usize,
        quality: &str,
        backend: Option<&str>,
        ef: Option<usize>,
        rerank_k: Option<usize>,
        filters: Option<Vec<(String, String, f64)>>,
    ) -> PyResult<PySearchResult> {
        let q = vec_slice_f32(&query)?;
        let policy = parse_policy(quality, backend, ef, rerank_k)?;
        let flt = parse_filters(filters)?;
        let col = Arc::clone(&self.inner);
        let out = py
            .detach(|| col.search_with_policy(q, k, policy, flt.as_deref()))
            .map_err(vec_err)?;
        Ok(PySearchResult {
            hits: hits_to_list(out.hits),
            backend: backend_name(out.plan.backend).to_owned(),
            reason: format!("{:?}", out.plan.reason),
            ef: out.plan.ef,
            rerank_k: out.plan.rerank_k,
            delta_scanned: out.delta_scanned,
            selectivity: out.plan.selectivity,
        })
    }
}

/// Read-only zero-copy mmap `rulite-vec` store handle.
#[pyclass(name = "MmapVecStore")]
pub struct PyMmapVecStore {
    inner: MmapVecStore,
}

#[pymethods]
impl PyMmapVecStore {
    #[staticmethod]
    fn open(path: &str) -> PyResult<Self> {
        let store = MmapVecStore::open(path).map_err(vec_err)?;
        Ok(Self { inner: store })
    }

    fn epoch(&self) -> u64 {
        self.inner.epoch()
    }

    fn collection_names(&self) -> Vec<String> {
        self.inner.collection_names()
    }

    fn verify_checksums(&self) -> PyResult<()> {
        self.inner.verify_checksums().map_err(vec_err)
    }

    fn collection(&self, name: &str) -> Option<PyMmapCollection> {
        self.inner
            .collection(name)
            .map(|inner| PyMmapCollection { inner })
    }
}

/// Read-only zero-copy mmap collection handle backed by `Arc<MmapCollection>`.
#[pyclass(name = "MmapCollection")]
pub struct PyMmapCollection {
    inner: Arc<MmapCollection>,
}

#[pymethods]
impl PyMmapCollection {
    #[getter]
    fn name(&self) -> &str {
        self.inner.name()
    }

    #[getter]
    fn dim(&self) -> usize {
        self.inner.dim()
    }

    #[getter]
    fn metric(&self) -> &'static str {
        metric_name(self.inner.metric())
    }

    #[getter]
    fn meta_names(&self) -> Vec<String> {
        self.inner.meta_names().to_vec()
    }

    fn __len__(&self) -> usize {
        self.inner.len()
    }

    #[getter]
    fn is_vec_mapped(&self) -> bool {
        self.inner.is_vec_mapped()
    }

    #[getter]
    fn is_ann_mapped(&self) -> bool {
        self.inner.is_ann_mapped()
    }

    #[getter]
    fn has_fresh_ann(&self) -> bool {
        self.inner.has_fresh_ann()
    }

    #[getter]
    fn has_fresh_hnsw(&self) -> bool {
        self.inner.has_fresh_hnsw()
    }

    #[pyo3(signature = (quant = "sq8"))]
    fn build_ann<'py>(&self, py: Python<'py>, quant: &str) -> PyResult<Bound<'py, PyDict>> {
        let mode = parse_quant_mode(quant)?;
        let col = Arc::clone(&self.inner);
        let stats = py.detach(|| col.build_ann(mode)).map_err(vec_err)?;
        build_stats_dict(py, stats)
    }

    #[pyo3(signature = (quant = "sq8"))]
    fn persist_ann<'py>(&self, py: Python<'py>, quant: &str) -> PyResult<Bound<'py, PyDict>> {
        let mode = parse_quant_mode(quant)?;
        let col = Arc::clone(&self.inner);
        let stats = py.detach(|| col.persist_ann(mode)).map_err(vec_err)?;
        persist_stats_dict(py, stats)
    }

    #[pyo3(signature = (quant = "sq8"))]
    fn load_persisted_ann<'py>(
        &self,
        py: Python<'py>,
        quant: &str,
    ) -> PyResult<Option<Bound<'py, PyDict>>> {
        let mode = parse_quant_mode(quant)?;
        let col = Arc::clone(&self.inner);
        let stats = py
            .detach(|| col.load_persisted_ann(mode))
            .map_err(vec_err)?;
        match stats {
            Some(s) => Ok(Some(load_stats_dict(py, s)?)),
            None => Ok(None),
        }
    }

    #[pyo3(signature = (quant = "sq8"))]
    fn open_or_build_ann<'py>(&self, py: Python<'py>, quant: &str) -> PyResult<Bound<'py, PyDict>> {
        let mode = parse_quant_mode(quant)?;
        let col = Arc::clone(&self.inner);
        let stats = py.detach(|| col.open_or_build_ann(mode)).map_err(vec_err)?;
        load_stats_dict(py, stats)
    }

    #[pyo3(signature = (m = 16, ef_construction = 200, seed = 0x4E57_5EED))]
    fn persist_hnsw<'py>(
        &self,
        py: Python<'py>,
        m: usize,
        ef_construction: usize,
        seed: u64,
    ) -> PyResult<Bound<'py, PyDict>> {
        let cfg = HnswConfig {
            m,
            ef_construction,
            seed,
        };
        let col = Arc::clone(&self.inner);
        let stats = py.detach(|| col.persist_hnsw(cfg)).map_err(vec_err)?;
        hnsw_persist_stats_dict(py, stats)
    }

    fn load_persisted_hnsw<'py>(&self, py: Python<'py>) -> PyResult<Option<Bound<'py, PyDict>>> {
        let col = Arc::clone(&self.inner);
        let stats = py.detach(|| col.load_persisted_hnsw()).map_err(vec_err)?;
        match stats {
            Some(s) => Ok(Some(hnsw_load_stats_dict(py, s)?)),
            None => Ok(None),
        }
    }

    fn verify_ann_checksums(&self) -> PyResult<()> {
        self.inner.verify_ann_checksums().map_err(vec_err)
    }

    fn verify_hnsw_checksum(&self) -> PyResult<()> {
        self.inner.verify_hnsw_checksum().map_err(vec_err)
    }

    fn drop_ann(&self) {
        self.inner.drop_ann();
    }

    #[pyo3(signature = (k = 10, quality = "high99", backend = None, ef = None, rerank_k = None, selectivity_hint = None))]
    fn explain_search<'py>(
        &self,
        py: Python<'py>,
        k: usize,
        quality: &str,
        backend: Option<&str>,
        ef: Option<usize>,
        rerank_k: Option<usize>,
        selectivity_hint: Option<f64>,
    ) -> PyResult<Bound<'py, PyDict>> {
        let policy = parse_policy(quality, backend, ef, rerank_k)?;
        let plan = self.inner.explain_search(k, policy, selectivity_hint);
        plan_to_dict(py, plan)
    }

    #[pyo3(signature = (query, k = 10, filters = None))]
    fn search(
        &self,
        py: Python<'_>,
        query: PyReadonlyArray1<'_, f32>,
        k: usize,
        filters: Option<Vec<(String, String, f64)>>,
    ) -> PyResult<Vec<(u64, f64)>> {
        let q = vec_slice_f32(&query)?;
        let flt = parse_filters(filters)?;
        let col = Arc::clone(&self.inner);
        let hits = py
            .detach(|| col.search(q, k, flt.as_deref()))
            .map_err(vec_err)?;
        Ok(hits_to_list(hits))
    }

    #[pyo3(signature = (query, k = 10, quality = "high99", backend = None, ef = None, rerank_k = None, filters = None))]
    fn search_with_policy(
        &self,
        py: Python<'_>,
        query: PyReadonlyArray1<'_, f32>,
        k: usize,
        quality: &str,
        backend: Option<&str>,
        ef: Option<usize>,
        rerank_k: Option<usize>,
        filters: Option<Vec<(String, String, f64)>>,
    ) -> PyResult<PySearchResult> {
        let q = vec_slice_f32(&query)?;
        let policy = parse_policy(quality, backend, ef, rerank_k)?;
        let flt = parse_filters(filters)?;
        let col = Arc::clone(&self.inner);
        let out = py
            .detach(|| col.search_with_policy(q, k, policy, flt.as_deref()))
            .map_err(vec_err)?;
        Ok(PySearchResult {
            hits: hits_to_list(out.hits),
            backend: backend_name(out.plan.backend).to_owned(),
            reason: format!("{:?}", out.plan.reason),
            ef: out.plan.ef,
            rerank_k: out.plan.rerank_k,
            delta_scanned: out.delta_scanned,
            selectivity: out.plan.selectivity,
        })
    }

    /// Create a reusable single-thread zero-allocation hot searcher (`QuantScratch`).
    #[pyo3(signature = (codec = "sq8", rerank_k = 96, max_rows = None))]
    fn hot_searcher(
        &self,
        codec: &str,
        rerank_k: usize,
        max_rows: Option<usize>,
    ) -> PyResult<PyHotSearcher> {
        let c = parse_codec(codec)?;
        let rows_cap = max_rows.unwrap_or_else(|| self.inner.len());
        let state = HotState {
            rows_buf: Vec::with_capacity(rows_cap),
            scratch: QuantScratch::with_capacity_and_rows(self.inner.dim(), rerank_k, rows_cap),
            out_nbs: Vec::with_capacity(rerank_k.max(16)),
            out_hits: Vec::with_capacity(rerank_k.max(16)),
        };
        Ok(PyHotSearcher {
            col: Arc::clone(&self.inner),
            codec: c,
            rerank_k,
            state: Mutex::new(state),
        })
    }

    /// Run a batch of `(Q, dim)` float32 queries in Rust with the GIL released once,
    /// returning `(ids[Q, k] uint64, distances[Q, k] float64)`.
    #[pyo3(signature = (queries, k = 10, quality = "exact", backend = None, ef = None, rerank_k = None, filters = None))]
    fn search_batch<'py>(
        &self,
        py: Python<'py>,
        queries: PyReadonlyArray2<'_, f32>,
        k: usize,
        quality: &str,
        backend: Option<&str>,
        ef: Option<usize>,
        rerank_k: Option<usize>,
        filters: Option<Vec<(String, String, f64)>>,
    ) -> PyResult<(Bound<'py, PyArray2<u64>>, Bound<'py, PyArray2<f64>>)> {
        let shape = queries.shape();
        let nq = shape[0];
        let dim = shape[1];
        if dim != self.inner.dim() {
            return Err(PyValueError::new_err(format!(
                "expected query dim {}, got {dim}",
                self.inner.dim()
            )));
        }
        let q_slice = queries.as_slice().map_err(|_| {
            PyValueError::new_err("queries must be a C-contiguous float32 2-D array")
        })?;
        let policy = parse_policy(quality, backend, ef, rerank_k)?;
        let flt = parse_filters(filters)?;
        let col = Arc::clone(&self.inner);

        let (ids, dists) = py
            .detach(|| {
                let mut ids_buf = vec![u64::MAX; nq * k];
                let mut dist_buf = vec![f64::NAN; nq * k];
                for qi in 0..nq {
                    let q = &q_slice[qi * dim..(qi + 1) * dim];
                    let hits = if policy.quality == rulite_index::QualityTarget::Exact100
                        && policy.force_backend.is_none()
                    {
                        col.search(q, k, flt.as_deref())?
                    } else {
                        col.search_with_policy(q, k, policy, flt.as_deref())?.hits
                    };
                    for (j, h) in hits.into_iter().take(k).enumerate() {
                        ids_buf[qi * k + j] = h.id;
                        dist_buf[qi * k + j] = h.distance;
                    }
                }
                Ok::<_, VecError>((ids_buf, dist_buf))
            })
            .map_err(vec_err)?;

        let ids_arr = Array2::from_shape_vec((nq, k), ids)
            .map_err(|e| PyRuntimeError::new_err(e.to_string()))?;
        let dist_arr = Array2::from_shape_vec((nq, k), dists)
            .map_err(|e| PyRuntimeError::new_err(e.to_string()))?;
        Ok((ids_arr.into_pyarray(py), dist_arr.into_pyarray(py)))
    }
}

struct HotState {
    rows_buf: Vec<u32>,
    scratch: QuantScratch,
    out_nbs: Vec<Neighbor>,
    out_hits: Vec<Hit>,
}

/// Reusable single-thread zero-allocation quantized hot-path searcher.
#[pyclass(name = "HotSearcher")]
pub struct PyHotSearcher {
    col: Arc<MmapCollection>,
    codec: QuantCodec,
    rerank_k: usize,
    state: Mutex<HotState>,
}

#[pymethods]
impl PyHotSearcher {
    #[getter]
    fn scratch_capacity_bytes(&self) -> PyResult<usize> {
        let g = self
            .state
            .lock()
            .map_err(|_| PyRuntimeError::new_err("HotSearcher mutex poisoned"))?;
        Ok(g.scratch.capacity_bytes() + g.rows_buf.capacity() * std::mem::size_of::<u32>())
    }

    #[pyo3(signature = (query, k = 10, filters = None))]
    fn search(
        &self,
        py: Python<'_>,
        query: PyReadonlyArray1<'_, f32>,
        k: usize,
        filters: Option<Vec<(String, String, f64)>>,
    ) -> PyResult<Vec<(u64, f64)>> {
        let q = vec_slice_f32(&query)?;
        let flt = parse_filters(filters)?;
        let col = Arc::clone(&self.col);
        let codec = self.codec;
        let rerank_k = self.rerank_k;
        py.detach(|| {
            let mut g = self
                .state
                .lock()
                .map_err(|_| PyRuntimeError::new_err("HotSearcher mutex poisoned"))?;
            let st = &mut *g;
            col.search_hot_filtered_with_scratch(
                q,
                k,
                codec,
                rerank_k,
                flt.as_deref(),
                &mut st.rows_buf,
                &mut st.scratch,
                &mut st.out_nbs,
                &mut st.out_hits,
            )
            .map_err(vec_err)?;
            Ok(st.out_hits.iter().map(|h| (h.id, h.distance)).collect())
        })
    }

    /// Run a batch of `(Q, dim)` float32 queries with the GIL released once and
    /// return `(ids[Q, k] uint64, distances[Q, k] float64)`.
    #[pyo3(signature = (queries, k = 10, filters = None))]
    fn search_batch<'py>(
        &self,
        py: Python<'py>,
        queries: PyReadonlyArray2<'_, f32>,
        k: usize,
        filters: Option<Vec<(String, String, f64)>>,
    ) -> PyResult<(Bound<'py, PyArray2<u64>>, Bound<'py, PyArray2<f64>>)> {
        let shape = queries.shape();
        let nq = shape[0];
        let dim = shape[1];
        if dim != self.col.dim() {
            return Err(PyValueError::new_err(format!(
                "expected query dim {}, got {dim}",
                self.col.dim()
            )));
        }
        let q_slice = queries.as_slice().map_err(|_| {
            PyValueError::new_err("queries must be a C-contiguous float32 2-D array")
        })?;
        let flt = parse_filters(filters)?;
        let col = Arc::clone(&self.col);
        let codec = self.codec;
        let rerank_k = self.rerank_k;

        let (ids, dists) = py.detach(|| {
            let mut g = self
                .state
                .lock()
                .map_err(|_| PyRuntimeError::new_err("HotSearcher mutex poisoned"))?;
            let st = &mut *g;
            let mut ids_buf = vec![u64::MAX; nq * k];
            let mut dist_buf = vec![f64::NAN; nq * k];
            for qi in 0..nq {
                let q = &q_slice[qi * dim..(qi + 1) * dim];
                col.search_hot_filtered_with_scratch(
                    q,
                    k,
                    codec,
                    rerank_k,
                    flt.as_deref(),
                    &mut st.rows_buf,
                    &mut st.scratch,
                    &mut st.out_nbs,
                    &mut st.out_hits,
                )
                .map_err(vec_err)?;
                for (j, h) in st.out_hits.iter().take(k).enumerate() {
                    ids_buf[qi * k + j] = h.id;
                    dist_buf[qi * k + j] = h.distance;
                }
            }
            Ok::<_, PyErr>((ids_buf, dist_buf))
        })?;

        let ids_arr = Array2::from_shape_vec((nq, k), ids)
            .map_err(|e| PyRuntimeError::new_err(e.to_string()))?;
        let dist_arr = Array2::from_shape_vec((nq, k), dists)
            .map_err(|e| PyRuntimeError::new_err(e.to_string()))?;
        Ok((ids_arr.into_pyarray(py), dist_arr.into_pyarray(py)))
    }
}

/// Open a read-write `VecStore` at `path`.
#[pyfunction]
fn open_store(path: &str) -> PyResult<PyVecStore> {
    PyVecStore::open(path)
}

/// Open a zero-copy read-only `MmapVecStore` at `path`.
#[pyfunction]
fn open_mmap(path: &str) -> PyResult<PyMmapVecStore> {
    PyVecStore::open_mmap(path)
}

/// Supported codec names exposed by this build.
#[pyfunction]
fn codecs<'py>(py: Python<'py>) -> PyResult<Bound<'py, PyList>> {
    PyList::new(py, ["exact", "bq1", "sq4", "sq8", "hnsw"])
}

#[pymodule]
fn rulite(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add("__version__", env!("CARGO_PKG_VERSION"))?;
    m.add_class::<PyVecStore>()?;
    m.add_class::<PyCollection>()?;
    m.add_class::<PyMmapVecStore>()?;
    m.add_class::<PyMmapCollection>()?;
    m.add_class::<PyHotSearcher>()?;
    m.add_class::<PySearchResult>()?;
    m.add_function(wrap_pyfunction!(open_store, m)?)?;
    m.add_function(wrap_pyfunction!(open_mmap, m)?)?;
    m.add_function(wrap_pyfunction!(codecs, m)?)?;
    Ok(())
}
