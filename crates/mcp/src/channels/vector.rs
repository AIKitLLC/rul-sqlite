//! Vector channel — the `vector_search` operation, exact NearestK
//! over a registered graph's embedding column (module
//! boundary: vector channel; see `super` for the shared
//! registry/helpers).

use rulite_codegraph::NodeKind;
use rulite_index::VectorMetric;

use super::neighbor_json;

use crate::json;
use crate::json::Value;
use crate::McpServer;

impl McpServer {
    // Vector channel
    // -------------------------------------------------------------

    /// the `vector_search` operation — exact nearest neighbours over the
    /// graph's embedding column (native exact path, the F2 oracle),
    /// optionally filtered to node kinds (filter-then-search).
    pub fn vector_search(
        &self,
        handle: &str,
        query: &[f32],
        k: usize,
        kinds: Option<&[NodeKind]>,
        metric: VectorMetric,
    ) -> Result<Value, String> {
        self.with_graph(handle, |e| {
            let hits = e
                .graph
                .nearest_with_metric(query, k, kinds, metric)
                .map_err(|err| format!("vector_search: {err:?}"))?;
            Ok(json::obj(vec![
                ("handle", Value::Str(handle.to_string())),
                ("graph_epoch", json::num(e.epoch as f64)),
                (
                    "neighbors",
                    Value::Arr(
                        hits.iter()
                            .map(|n| neighbor_json(&e.graph, n.row, n.distance))
                            .collect(),
                    ),
                ),
            ]))
        })
    }
}
