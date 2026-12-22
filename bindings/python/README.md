# `rulite-vec` Python Bindings (PyO3 + `maturin`)

Detached PyO3 crate exposing `rulite-vec` (`VecStore`, `Collection`, `MmapVecStore`, `MmapCollection`, `HotSearcher`, `SearchResult`) with:

- Zero-copy C-contiguous `float32` NumPy input (non-contiguous arrays raise `ValueError` rather than copying silently)
- GIL released (`py.detach`) during batch insert, flush, compact, index build, and search
- Exact `f64` distance calculation and reranking across `exact`, `bq1`, `sq4`, `sq8`, and `hnsw`
- `CAP_NONE` metadata pre-filters (`==`, `>`, `<`, `>=`, `<=`)
- Persisted `RULQ1` (`bq1`/`sq4`/`sq8`) and `RULH1` (`hnsw`) zero-copy mmap sidecars

## Local build & test

```bash
uv venv --python python3.12 .venv
uv pip install --python .venv/bin/python maturin pytest numpy
RUSTFLAGS="-C target-cpu=native" .venv/bin/maturin develop --release --manifest-path bindings/python/Cargo.toml
.venv/bin/pytest bindings/python/tests/
```

## Quickstart

```python
import numpy as np
import rulite

store = rulite.open_store("./my_vectors")
col = store.create_collection("emb", dim=128, metric="cosine", meta_names=["segment"])
col.insert_batch(np.arange(1000, dtype=np.uint64), vectors_f32, segments_f64[:, None])
col.flush()

mstore = rulite.open_mmap("./my_vectors")
mcol = mstore.collection("emb")
mcol.persist_ann(quant="sq8")  # also supports "bq1", "sq4", "sq4_sq8", "all"

res = mcol.search_with_policy(
    query_f32,
    k=10,
    quality="high99",
    backend="sq8",
    rerank_k=96,
    filters=[("segment", "==", 3.0)],
)
print(res.hits, res.backend, res.reason)
```
