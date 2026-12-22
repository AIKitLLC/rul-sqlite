"""Exact-equality and codec contract tests for the `rulite` PyO3 binding."""

from __future__ import annotations

import numpy as np
import pytest
import rulite


def _oracle_topk(
    data: np.ndarray,
    query: np.ndarray,
    k: int,
    metric: str,
    mask: np.ndarray | None = None,
) -> tuple[list[int], list[float]]:
    """Independent float64 NumPy oracle matching rulite-index normative tie-break."""
    d64 = data.astype(np.float64)
    q64 = query.astype(np.float64)
    if metric == "l2":
        diff = d64 - q64
        dists = np.sum(diff * diff, axis=1)
    elif metric == "cosine":
        dn = np.linalg.norm(d64, axis=1)
        qn = float(np.linalg.norm(q64))
        dots = d64 @ q64
        with np.errstate(divide="ignore", invalid="ignore"):
            cos = np.where((dn == 0.0) | (qn == 0.0), 0.0, dots / (dn * qn))
        dists = np.where((dn == 0.0) | (qn == 0.0), 1.0, 1.0 - cos)
    else:
        raise ValueError(metric)
    ids = np.arange(len(data), dtype=np.int64)
    if mask is not None:
        ids = ids[mask]
        dists = dists[mask]
    order = np.lexsort((ids, dists))[:k]
    return ids[order].tolist(), dists[order].tolist()


def _recall_at_k(oracle: list[int], got: list[int]) -> float:
    return len(set(oracle) & set(got)) / max(1, len(oracle))


@pytest.mark.parametrize("metric", ["l2", "cosine"])
def test_exact_sq8_sq4_bq1_mmap_and_hot_search(tmp_path, metric: str) -> None:
    rng = np.random.default_rng(42)
    n, dim, nq, k = 4096, 128, 12, 10
    data = rng.uniform(-1.0, 1.0, size=(n, dim)).astype(np.float32)
    queries = rng.uniform(-1.0, 1.0, size=(nq, dim)).astype(np.float32)
    ids = np.arange(n, dtype=np.uint64)
    segs = (ids % 8).astype(np.float64)[:, None]

    store_dir = str(tmp_path / f"store_{metric}")
    store = rulite.open_store(store_dir)
    col = store.create_collection("emb", dim, metric=metric, meta_names=["segment"])
    col.insert_batch(ids, data, segs)
    col.flush()
    assert len(col) == n
    assert col.base_len == n

    # In-RAM build_ann covering all three quantized codecs (bq1, sq4, sq8).
    bstats = col.build_ann(quant="all", hnsw="never")
    assert bstats["bq1_bytes"] > 0
    assert bstats["sq4_bytes"] > 0
    assert bstats["sq8_bytes"] > 0

    mstore = rulite.open_mmap(store_dir)
    mcol = mstore.collection("emb")
    assert mcol is not None
    assert mcol.is_vec_mapped
    mstore.verify_checksums()

    pstats = mcol.persist_ann(quant="all")
    assert pstats["bq1_disk_bytes"] > 0
    assert pstats["sq4_disk_bytes"] > 0
    assert pstats["sq8_disk_bytes"] > 0
    assert mcol.is_ann_mapped
    mcol.verify_ann_checksums()

    # Cold reopen loads persisted RULQ1 sidecars from disk.
    mstore2 = rulite.open_mmap(store_dir)
    mcol2 = mstore2.collection("emb")
    assert mcol2 is not None
    lstats = mcol2.load_persisted_ann(quant="all")
    assert lstats is not None
    assert lstats["loaded_from_disk"] is True
    assert lstats["is_mapped"] is True

    hot_sq8 = mcol2.hot_searcher(codec="sq8", rerank_k=128)
    cap_before = hot_sq8.scratch_capacity_bytes

    flt = [("segment", "==", 3.0)]
    mask = (ids % 8) == 3

    for variant_flt, variant_mask in [(None, None), (flt, mask)]:
        sq8_recalls = []
        sq4_recalls = []
        bq1_recalls = []
        for qi in range(nq):
            q = queries[qi]
            or_ids, or_dists = _oracle_topk(data, q, k, metric, variant_mask)

            # Exact search on Collection and MmapCollection
            hits_col = col.search(q, k=k, filters=variant_flt)
            hits_mmap = mcol2.search(q, k=k, filters=variant_flt)
            assert [h[0] for h in hits_col] == or_ids
            assert [h[0] for h in hits_mmap] == or_ids
            np.testing.assert_allclose(
                [h[1] for h in hits_mmap], or_dists, rtol=1e-12, atol=1e-12
            )

            # Sq8 + exact rerank (policy and hot zero-alloc scratch)
            r_sq8 = mcol2.search_with_policy(
                q, k=k, quality="high99", backend="sq8", rerank_k=128, filters=variant_flt
            )
            assert r_sq8.backend == "sq8"
            sq8_recalls.append(_recall_at_k(or_ids, r_sq8.ids))

            h_sq8 = hot_sq8.search(q, k=k, filters=variant_flt)
            assert [h[0] for h in h_sq8] == r_sq8.ids

            # Sq4 + exact rerank
            r_sq4 = mcol2.search_with_policy(
                q, k=k, quality="high99", backend="sq4", rerank_k=256, filters=variant_flt
            )
            assert r_sq4.backend == "sq4"
            sq4_recalls.append(_recall_at_k(or_ids, r_sq4.ids))

            # Bq1 + exact rerank (high rerank_k verifies exact f64 rerank + wiring)
            r_bq1 = mcol2.search_with_policy(
                q, k=k, quality="fast95", backend="bq1", rerank_k=1024, filters=variant_flt
            )
            assert r_bq1.backend == "bq1"
            bq1_recalls.append(_recall_at_k(or_ids, r_bq1.ids))

        assert np.mean(sq8_recalls) == 1.0, f"{metric}: sq8 recall={np.mean(sq8_recalls)}"
        assert np.mean(sq4_recalls) >= 0.98, f"{metric}: sq4 recall={np.mean(sq4_recalls)}"
        assert np.mean(bq1_recalls) >= 0.90, f"{metric}: bq1 recall={np.mean(bq1_recalls)}"

    # Zero scratch growth after warmup
    assert hot_sq8.scratch_capacity_bytes == cap_before

    # Batch API parity vs single-query exact
    b_ids, b_dists = mcol2.search_batch(queries, k=k, quality="exact", filters=flt)
    assert b_ids.shape == (nq, k)
    assert b_dists.shape == (nq, k)
    for qi in range(nq):
        or_ids, or_dists = _oracle_topk(data, queries[qi], k, metric, mask)
        assert b_ids[qi].tolist() == or_ids
        np.testing.assert_allclose(b_dists[qi], or_dists, rtol=1e-12, atol=1e-12)


def test_hnsw_clustered_persist_and_reload(tmp_path) -> None:
    rng = np.random.default_rng(7)
    n, dim, k_clusters, nq, k = 2048, 64, 16, 8, 10
    centers = rng.uniform(-1.0, 1.0, size=(k_clusters, dim)).astype(np.float32)
    labels = np.arange(n) % k_clusters
    data = centers[labels] + 0.15 * rng.normal(size=(n, dim)).astype(np.float32)
    q_labels = np.arange(nq) % k_clusters
    queries = centers[q_labels] + 0.15 * rng.normal(size=(nq, dim)).astype(np.float32)

    store_dir = str(tmp_path / "clustered")
    store = rulite.open_store(store_dir)
    col = store.create_collection("emb", dim, metric="l2")
    col.insert_batch(np.arange(n, dtype=np.uint64), data)
    col.flush()

    mstore = rulite.open_mmap(store_dir)
    mcol = mstore.collection("emb")
    assert mcol is not None
    hp = mcol.persist_hnsw(m=16, ef_construction=100)
    assert hp["disk_bytes"] > 0
    mcol.verify_hnsw_checksum()

    mstore2 = rulite.open_mmap(store_dir)
    mcol2 = mstore2.collection("emb")
    assert mcol2 is not None
    hl = mcol2.load_persisted_hnsw()
    assert hl is not None

    recalls = []
    for qi in range(nq):
        or_ids, _ = _oracle_topk(data, queries[qi], k, "l2")
        res = mcol2.search_with_policy(
            queries[qi], k=k, quality="high99", backend="hnsw", ef=64
        )
        assert res.backend == "hnsw"
        recalls.append(_recall_at_k(or_ids, res.ids))
    assert np.mean(recalls) >= 0.95


def test_zero_copy_rejects_non_contiguous_and_wrong_dtype(tmp_path) -> None:
    store = rulite.open_store(str(tmp_path / "s"))
    col = store.create_collection("emb", 4, metric="l2")
    col.insert(0, np.zeros(4, dtype=np.float32))
    col.flush()

    strided = np.arange(8, dtype=np.float32)[::2]
    assert not strided.flags["C_CONTIGUOUS"]
    with pytest.raises(ValueError, match="C-contiguous"):
        col.search(strided, k=1)

    with pytest.raises(TypeError):
        col.search(np.zeros(4, dtype=np.float64), k=1)

    with pytest.raises(ValueError, match="unknown metric"):
        store.create_collection("bad", 4, metric="dot")

    with pytest.raises(ValueError, match="unknown filter op"):
        col.search(np.zeros(4, dtype=np.float32), k=1, filters=[("x", "~=", 1.0)])


def test_codecs_list() -> None:
    assert rulite.codecs() == ["exact", "bq1", "sq4", "sq8", "hnsw"]
