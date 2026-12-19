//! Aggressive exactness, early-out boundary, tie-breaking, and filtered
//! parallelism tests for `nearest_k` (#51).

use rulite_columns::{gen_embeddings, VectorColumn, EMBED_SEED};
use rulite_index::{nearest_k, NearestK, Neighbor, VectorMetric as Metric};

fn reference(
    col: &VectorColumn,
    query: &[f32],
    metric: Metric,
    k: usize,
    filter: Option<&[u32]>,
) -> Vec<Neighbor> {
    let rows: Vec<u32> = match filter {
        Some(f) => {
            let mut v = f.to_vec();
            v.sort_unstable();
            v.dedup();
            v
        }
        None => (0..col.len() as u32).collect(),
    };
    let mut scored: Vec<Neighbor> = rows
        .into_iter()
        .map(|r| {
            let row = col.row(r as usize);
            let d = match metric {
                Metric::L2Squared => {
                    let mut acc = 0.0f64;
                    for d in 0..row.len() {
                        let diff = row[d] as f64 - query[d] as f64;
                        acc += diff * diff;
                    }
                    acc
                }
                Metric::Cosine => {
                    let mut dot = 0.0f64;
                    let mut na = 0.0f64;
                    let mut nb = 0.0f64;
                    for d in 0..row.len() {
                        let (a, b) = (row[d] as f64, query[d] as f64);
                        dot += a * b;
                        na += a * a;
                        nb += b * b;
                    }
                    if na == 0.0 || nb == 0.0 {
                        1.0
                    } else {
                        1.0 - dot / (na.sqrt() * nb.sqrt())
                    }
                }
            };
            Neighbor {
                row: r,
                distance: d,
            }
        })
        .collect();
    scored.sort_by(|a, b| a.distance.total_cmp(&b.distance).then(a.row.cmp(&b.row)));
    scored.truncate(k);
    scored
}

fn assert_neighbors_bit_eq(got: &[Neighbor], want: &[Neighbor], label: &str) {
    assert_eq!(got.len(), want.len(), "{label}: len mismatch");
    for (i, (a, b)) in got.iter().zip(want).enumerate() {
        assert_eq!(a.row, b.row, "{label}: row[{i}] mismatch");
        assert_eq!(
            a.distance.to_bits(),
            b.distance.to_bits(),
            "{label}: dist[{i}] bit mismatch ({} vs {})",
            a.distance,
            b.distance
        );
    }
}

#[test]
fn nearestk_high_dim_768_unfiltered_and_filtered_bit_exact() {
    let n = 40_000usize; // > 16_384 parallel threshold for both unfiltered & filtered
    let dim = 768usize;
    let col = gen_embeddings(n, dim, EMBED_SEED ^ 0x51);
    let query = gen_embeddings(1, dim, EMBED_SEED ^ 0x51_999)
        .row(0)
        .to_vec();

    // Unfiltered across multiple k values and both metrics.
    for metric in [Metric::L2Squared, Metric::Cosine] {
        for k in [1usize, 10, 50] {
            let q = NearestK {
                vector_col: 0,
                query: query.clone(),
                k,
                metric,
                filter: None,
            };
            let got = nearest_k(&col, &q).unwrap();
            let want = reference(&col, &query, metric, k, None);
            assert_neighbors_bit_eq(&got, &want, &format!("768d-unfilt-{metric:?}-k{k}"));
        }
    }

    // Large shuffled filter with duplicates crossing parallel chunk boundaries.
    let mut filter: Vec<u32> = (0..n as u32).filter(|r| r % 2 == 0).collect();
    filter.reverse();
    let dup_tail = filter[..500].to_vec();
    filter.extend_from_slice(&dup_tail);

    for metric in [Metric::L2Squared, Metric::Cosine] {
        let q = NearestK {
            vector_col: 0,
            query: query.clone(),
            k: 10,
            metric,
            filter: Some(filter.clone()),
        };
        let got = nearest_k(&col, &q).unwrap();
        let want = reference(&col, &query, metric, 10, Some(&filter));
        assert_neighbors_bit_eq(&got, &want, &format!("768d-filt-{metric:?}"));
    }
}

#[test]
fn nearestk_l2_exact_tie_on_late_dims_and_large_values() {
    // Rows that tie at dim 0..767 and only differ in the final dimension, plus
    // rows that cross cutoff early, ensuring early-out never drops a tie or
    // mis-orders a candidate.
    let dim = 256usize;
    let mut data = Vec::with_capacity(20_000 * dim);
    for r in 0..20_000usize {
        for d in 0..dim {
            let v = if r % 100 == 0 && d < dim - 1 {
                1.0f32
            } else if r % 100 == 0 {
                // Exact tie across many rows (dist 0.25), except r=5000 exact match (dist 0.0).
                if r == 5000 {
                    1.0f32
                } else {
                    0.5f32
                }
            } else {
                1.0f32 + (r % 7 + d % 3) as f32
            };
            data.push(v);
        }
    }
    let col = VectorColumn::from_flat(dim, data).unwrap();
    let query = vec![1.0f32; dim];
    let q = NearestK {
        vector_col: 0,
        query: query.clone(),
        k: 15,
        metric: Metric::L2Squared,
        filter: None,
    };
    let got = nearest_k(&col, &q).unwrap();
    let want = reference(&col, &query, Metric::L2Squared, 15, None);
    assert_neighbors_bit_eq(&got, &want, "l2-late-dim-tie");
    assert_eq!(got[0].row, 5000);
    // Next 14 ties must be ascending row ids starting at 0, 100, 200, ...
    for (idx, item) in got[1..].iter().enumerate() {
        assert_eq!(item.row, (idx * 100) as u32);
    }
}
