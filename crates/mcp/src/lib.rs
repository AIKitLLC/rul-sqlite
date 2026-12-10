//! rulite-mcp — the MCP frame extension for rul-sqlite (issue #93,
//! Slice 1).
//!
//! A stdio JSON-RPC 2.0 MCP server that exposes ONE rulite snapshot
//! to external agents. Ten tools in a fixed set:
//!
//! - `rulite.describe` — snapshot schema (table/columns) + epoch.
//! - `rulite.run_frame` — base64 of the 16-byte frame stream
//!   (crates/frames codec), decoded to a typed `Query`, executed
//!   through the existing engine/rul-adapter path.
//! - `rulite.run_rul` — user-supplied `.rls` source, assembled and
//!   verified in `rulite-rul` (CAP_NONE-only gate) and run on the
//!   snapshot columns the caller names.
//! - The three channels (#108 P1, see [`channels`]): `rulite.sql_query`
//!   (SQL), `rulite.vector_search` (vector), and `rulite.graph_ingest`
//!   / `rulite.graph_expand` / `rulite.graph_blast_radius` /
//!   `rulite.arcade_report` (graph).
//!
//! The snapshot is the in-process generated demo dataset (the same
//! deterministic generator the bench uses), clearly labelled as
//! such in `describe`. Persistence is out of scope for Slice 1;
//! rulite holds derived snapshots only — the D1/doc store stays the
//! source of truth.
//!
//! Exactness firewall: `run_frame` serves EXACT shapes only. The
//! F4 approximate shapes decode at the frame layer but are refused
//! here — an estimate must never travel back labelled as an exact
//! result. Text shapes are refused too: this snapshot has no text
//! columns. Every refusal is a clean error, never a panic.

pub mod base64;
pub mod channels;
pub mod json;

use std::cell::RefCell;

use rulite_engine::{assemble_rul, gen_dataset, run_assembled, run_scalar, Dataset, Engine};
use rulite_frames::{layout, Frame, Query};
use rulite_index::VectorMetric;
use rulite_sql::SqlDb;

use channels::GraphRegistry;
use json::Value;

/// Column names of the snapshot table, in dataset column order.
pub const COLUMN_NAMES: [&str; 3] = ["id", "category", "amount"];
pub const TABLE_NAME: &str = "events";

/// Maximum frames accepted in one `run_frame` stream (issue #108
/// P0 / PR #105 finding F2). A multi-filter stream costs
/// O(frames × rows) to execute; uncapped, a 20k-frame stream stalls
/// the single-threaded server for over a minute. 512 frames is far
/// beyond any legitimate single query (a range pair is 2, a
/// multi-filter query is one frame per predicate) and bounds the
/// worst case to ~512 × rows kernel work per call.
pub const MAX_FRAMES_PER_CALL: usize = 512;

pub struct McpServer {
    engine: Engine,
    rows: usize,
    /// SQL-channel bridge over the snapshot, built lazily on the
    /// first `rulite.sql_query` (#108 P1).
    sqldb: RefCell<Option<SqlDb>>,
    /// Graph-channel registry: handle → ingested code graph
    /// (#108 P1). Interior mutability because the JSON-RPC surface
    /// is `&self`; the stdio loop is single-threaded.
    graphs: RefCell<GraphRegistry>,
}

impl McpServer {
    /// Build a server over a freshly generated snapshot of `rows`
    /// rows (deterministic: same generator + seed as the bench).
    pub fn new(rows: usize) -> McpServer {
        McpServer {
            engine: Engine::new(gen_dataset(rows)),
            rows,
            sqldb: RefCell::new(None),
            graphs: RefCell::new(GraphRegistry::default()),
        }
    }

    pub fn engine(&self) -> &Engine {
        &self.engine
    }

    fn epoch_fields(&self) -> Vec<(&'static str, Value)> {
        vec![
            ("epoch", json::num(self.engine.epoch() as f64)),
            ("schema_epoch", json::num(self.engine.schema_epoch() as f64)),
            (
                "dataset_version",
                json::num(self.engine.dataset_version() as f64),
            ),
        ]
    }

    fn result_obj(&self, mut fields: Vec<(&'static str, Value)>) -> Value {
        fields.extend(self.epoch_fields());
        json::obj(fields)
    }

    /// `rulite.describe` — schema + epoch of the snapshot.
    pub fn describe(&self) -> Value {
        let cols: Vec<Value> = COLUMN_NAMES
            .iter()
            .enumerate()
            .map(|(i, name)| {
                json::obj(vec![
                    ("name", Value::Str(name.to_string())),
                    ("index", json::num(i as f64)),
                    ("type", Value::Str("f64".to_string())),
                ])
            })
            .collect();
        self.result_obj(vec![
            ("snapshot", Value::Str("rulite-mcp demo snapshot: in-process generated dataset (bench generator, deterministic seed), NOT persistent".to_string())),
            ("table", Value::Str(TABLE_NAME.to_string())),
            ("columns", Value::Arr(cols)),
            ("rows", json::num(self.rows as f64)),
        ])
    }

    /// `rulite.run_frame` — execute one frame stream. The stream is
    /// the base64 of the concatenated 16-byte frames of ONE query
    /// (a range query is its lo/hi frame pair, a multi-filter query
    /// one frame per predicate — exactly `Query::encode`'s output).
    pub fn run_frame(&self, frames_b64: &str) -> Result<Value, String> {
        let bytes = base64::decode(frames_b64).map_err(|e| format!("frames_b64: {e}"))?;
        if bytes.is_empty() || bytes.len() % 16 != 0 {
            return Err(format!(
                "frame stream length {} is not a positive multiple of 16",
                bytes.len()
            ));
        }
        if bytes.len() / 16 > MAX_FRAMES_PER_CALL {
            return Err(format!(
                "frame stream has {} frames, over the per-call cap of {MAX_FRAMES_PER_CALL} \
                 (execution cost is O(frames × rows); split the query)",
                bytes.len() / 16
            ));
        }
        let mut frames = Vec::with_capacity(bytes.len() / 16);
        for chunk in bytes.chunks_exact(16) {
            frames.push(Frame::from_bytes(chunk).ok_or("frame chunk did not parse")?);
        }
        let q = Query::decode(&frames).ok_or("frame stream does not decode to a known query")?;
        let value = execute_query(&self.engine, &q)?;
        Ok(self.result_obj(vec![("value", value)]))
    }

    /// `rulite.run_rul` — assemble + verify + run user `.rls` source.
    /// `columns` names the snapshot columns fed to the program's
    /// arenas, in arena order (one entry per arena).
    pub fn run_rul(&self, source: &str, columns: &[String]) -> Result<Value, String> {
        let ds = self.engine.dataset();
        let mut inputs: Vec<&[f64]> = Vec::with_capacity(columns.len());
        for name in columns {
            inputs.push(
                column_by_name(ds, name)
                    .ok_or_else(|| format!("unknown snapshot column {name:?}"))?,
            );
        }
        let prog = assemble_rul(source)?;
        let v = run_assembled(&prog, &inputs)?;
        Ok(self.result_obj(vec![("value", json::num(v))]))
    }

    // -----------------------------------------------------------------
    // JSON-RPC 2.0 / MCP plumbing. One request per line on stdio.
    // Returns `None` for notifications (no response is sent).
    // -----------------------------------------------------------------

    pub fn handle(&self, line: &str) -> Option<String> {
        let req = match json::parse(line) {
            Ok(v) => v,
            Err(e) => {
                return Some(json::stringify(&json::obj(vec![
                    ("jsonrpc", Value::Str("2.0".into())),
                    ("id", Value::Null),
                    (
                        "error",
                        json::obj(vec![
                            ("code", json::num(-32700.0)),
                            ("message", Value::Str(format!("parse error: {e}"))),
                        ]),
                    ),
                ])));
            }
        };
        // F4: a top-level array is a JSON-RPC batch. MCP stdio does
        // not use batches; answer -32600 instead of silently
        // swallowing it as a notification.
        if matches!(req, Value::Arr(_)) {
            return Some(json::stringify(&json::obj(vec![
                ("jsonrpc", Value::Str("2.0".into())),
                ("id", Value::Null),
                (
                    "error",
                    json::obj(vec![
                        ("code", json::num(-32600.0)),
                        (
                            "message",
                            Value::Str(
                                "batch requests are not supported (one request per line)"
                                    .to_string(),
                            ),
                        ),
                    ]),
                ),
            ])));
        }
        let id = req.get("id").cloned();
        let method = req.get("method").and_then(Value::as_str).unwrap_or("");
        if id.is_none() {
            return None; // notification
        }
        let id = id.unwrap();
        let result = match method {
            "initialize" => Ok(json::obj(vec![
                ("protocolVersion", Value::Str("2024-11-05".into())),
                (
                    "capabilities",
                    json::obj(vec![("tools", json::obj(vec![]))]),
                ),
                (
                    "serverInfo",
                    json::obj(vec![
                        ("name", Value::Str("rulite-mcp".into())),
                        ("version", Value::Str("0.1.0".into())),
                    ]),
                ),
            ])),
            "ping" => Ok(json::obj(vec![])),
            "tools/list" => Ok(json::obj(vec![("tools", Value::Arr(tool_defs()))])),
            "tools/call" => self.tools_call(req.get("params")),
            _ => Err((-32601.0, format!("method not found: {method}"))),
        };
        let resp = match result {
            Ok(v) => json::obj(vec![
                ("jsonrpc", Value::Str("2.0".into())),
                ("id", id),
                ("result", v),
            ]),
            Err((code, msg)) => json::obj(vec![
                ("jsonrpc", Value::Str("2.0".into())),
                ("id", id),
                (
                    "error",
                    json::obj(vec![
                        ("code", json::num(code)),
                        ("message", Value::Str(msg)),
                    ]),
                ),
            ]),
        };
        Some(json::stringify(&resp))
    }

    fn tools_call(&self, params: Option<&Value>) -> Result<Value, (f64, String)> {
        let params = params.ok_or((-32602.0, "missing params".to_string()))?;
        let name = params
            .get("name")
            .and_then(Value::as_str)
            .ok_or((-32602.0, "missing tool name".to_string()))?;
        let args = params
            .get("arguments")
            .cloned()
            .unwrap_or(Value::Obj(vec![]));
        // arcade_report returns the report JSON verbatim as its
        // text content (byte-canonical form), so it wraps itself.
        if name == "rulite.arcade_report" {
            let handle = channels::arg_str(&args, "handle").map_err(|e| (-32602.0, e))?;
            return Ok(match self.arcade_report(handle) {
                Ok(report) => json::obj(vec![
                    (
                        "content",
                        Value::Arr(vec![json::obj(vec![
                            ("type", Value::Str("text".into())),
                            ("text", Value::Str(report.clone())),
                        ])]),
                    ),
                    (
                        "structuredContent",
                        json::obj(vec![
                            ("handle", Value::Str(handle.to_string())),
                            ("report_json", Value::Str(report)),
                        ]),
                    ),
                    ("isError", Value::Bool(false)),
                ]),
                Err(msg) => wrap_tool_error(&msg),
            });
        }
        let out: Result<Value, String> = match name {
            "rulite.describe" => Ok(self.describe()),
            "rulite.sql_query" => match args.get("sql").and_then(Value::as_str) {
                Some(sql) => self.sql_query(sql),
                None => Err("missing string argument sql".to_string()),
            },
            "rulite.graph_ingest" => match args.get("path").and_then(Value::as_str) {
                Some(p) => self.graph_ingest(p),
                None => Err("missing string argument path".to_string()),
            },
            "rulite.vector_search" => (|| {
                let handle = channels::arg_str(&args, "handle")?;
                let k = channels::arg_usize(&args, "k", 5, channels::MAX_K)?;
                let kinds = channels::arg_node_kinds(&args, "kind")?;
                let metric = match args.get("metric").and_then(Value::as_str) {
                    None | Some("cosine") => VectorMetric::Cosine,
                    Some("l2") => VectorMetric::L2Squared,
                    Some(other) => {
                        return Err(format!(
                            "unknown metric {other:?} (cosine|l2)"
                        ))
                    }
                };
                let query = match (
                    args.get("query_text").and_then(Value::as_str),
                    args.get("query_vec"),
                ) {
                    (Some(text), None) => {
                        rulite_codegraph::CodeGraph::embed_text(text)
                    }
                    (None, Some(_)) => channels::arg_query_vec(&args, "query_vec")?,
                    (Some(_), Some(_)) => {
                        return Err(
                            "give exactly one of query_text / query_vec".to_string()
                        )
                    }
                    (None, None) => {
                        return Err(
                            "missing query_text or query_vec argument".to_string()
                        )
                    }
                };
                self.vector_search(handle, &query, k, kinds.as_deref(), metric)
            })(),
            "rulite.graph_lookup" => (|| {
                let handle = channels::arg_str(&args, "handle")?;
                let name = args.get("name").and_then(Value::as_str);
                let exact = matches!(args.get("exact"), Some(Value::Bool(true)));
                let id = match args.get("id") {
                    None => None,
                    Some(Value::Num(v))
                        if *v >= 0.0 && v.fract() == 0.0 && *v <= u32::MAX as f64 =>
                    {
                        Some(*v as u32)
                    }
                    Some(_) => {
                        return Err(
                            "argument id must be a non-negative integer".to_string()
                        )
                    }
                };
                self.graph_lookup(handle, name, exact, id)
            })(),
            "rulite.graph_expand" => (|| {
                let handle = channels::arg_str(&args, "handle")?;
                let seeds = channels::arg_seed_ids(&args, "seeds")?;
                let hops = channels::arg_usize(&args, "hops", 1, channels::MAX_HOPS)?;
                let kinds = channels::arg_edge_kinds(&args, "edge_kinds")?;
                self.graph_expand(handle, &seeds, hops, kinds.as_deref())
            })(),
            "rulite.graph_blast_radius" => (|| {
                let handle = channels::arg_str(&args, "handle")?;
                let text = channels::arg_str(&args, "query_text")?;
                let k = channels::arg_usize(&args, "k", 5, channels::MAX_K)?;
                let hops = channels::arg_usize(&args, "hops", 2, channels::MAX_HOPS)?;
                self.graph_blast_radius(handle, text, k, hops)
            })(),
            "rulite.run_frame" => match args.get("frames_b64").and_then(Value::as_str) {
                Some(b64) => self.run_frame(b64),
                None => Err("missing string argument frames_b64".to_string()),
            },
            "rulite.run_rul" => {
                let source = args.get("source").and_then(Value::as_str);
                // F5: validate `columns` strictly — a wrong-typed
                // value or non-string entry is an explicit argument
                // error, never a silent default/filter that would
                // misreport the cause downstream.
                let columns: Result<Vec<String>, String> = match args.get("columns") {
                    None => Ok(Vec::new()),
                    Some(Value::Arr(a)) => a
                        .iter()
                        .enumerate()
                        .map(|(i, v)| {
                            v.as_str()
                                .map(str::to_string)
                                .ok_or_else(|| format!("columns[{i}] must be a string"))
                        })
                        .collect(),
                    Some(_) => Err("columns must be an array of strings".to_string()),
                };
                match (source, columns) {
                    (Some(src), Ok(cols)) => self.run_rul(src, &cols),
                    (None, _) => Err("missing string argument source".to_string()),
                    (_, Err(e)) => Err(e),
                }
            }
            other => return Err((-32602.0, format!("unknown tool: {other}"))),
        };
        Ok(match out {
            Ok(v) => json::obj(vec![
                (
                    "content",
                    Value::Arr(vec![json::obj(vec![
                        ("type", Value::Str("text".into())),
                        ("text", Value::Str(json::stringify(&v))),
                    ])]),
                ),
                ("structuredContent", v),
                ("isError", Value::Bool(false)),
            ]),
            Err(msg) => wrap_tool_error(&msg),
        })
    }
}

/// The MCP tool-error envelope: the message as text content with
/// `isError: true` (a tool failure, not a protocol error).
fn wrap_tool_error(msg: &str) -> Value {
    json::obj(vec![
        (
            "content",
            Value::Arr(vec![json::obj(vec![
                ("type", Value::Str("text".into())),
                ("text", Value::Str(msg.to_string())),
            ])]),
        ),
        ("isError", Value::Bool(true)),
    ])
}

fn tool_defs() -> Vec<Value> {
    let tool = |name: &str, desc: &str, props: Vec<(&str, Value)>, required: Vec<&str>| {
        json::obj(vec![
            ("name", Value::Str(name.to_string())),
            ("description", Value::Str(desc.to_string())),
            (
                "inputSchema",
                json::obj(vec![
                    ("type", Value::Str("object".into())),
                    ("properties", json::obj(props)),
                    (
                        "required",
                        Value::Arr(required.iter().map(|r| Value::Str(r.to_string())).collect()),
                    ),
                ]),
            ),
        ])
    };
    let str_prop = |desc: &str| {
        json::obj(vec![
            ("type", Value::Str("string".into())),
            ("description", Value::Str(desc.to_string())),
        ])
    };
    let num_prop = |desc: &str| {
        json::obj(vec![
            ("type", Value::Str("number".into())),
            ("description", Value::Str(desc.to_string())),
        ])
    };
    let str_arr_prop = |desc: &str| {
        json::obj(vec![
            ("type", Value::Str("array".into())),
            ("items", json::obj(vec![("type", Value::Str("string".into()))])),
            ("description", Value::Str(desc.to_string())),
        ])
    };
    let num_arr_prop = |desc: &str| {
        json::obj(vec![
            ("type", Value::Str("array".into())),
            ("items", json::obj(vec![("type", Value::Str("number".into()))])),
            ("description", Value::Str(desc.to_string())),
        ])
    };
    vec![
        tool("rulite.describe", "Schema (table/columns) and epoch of the rulite snapshot.", vec![], vec![]),
        tool(
            "rulite.run_frame",
            "Run one exact query given as base64 of its 16-byte frame stream (crates/frames codec). Returns the scalar result + epoch.",
            vec![("frames_b64", str_prop("base64 of the concatenated 16-byte query frames"))],
            vec!["frames_b64"],
        ),
        tool(
            "rulite.run_rul",
            "Assemble, verify (CAP_NONE only) and run a rul .rls program on the snapshot. columns names the snapshot columns fed to the program arenas, in arena order.",
            vec![
                ("source", str_prop("rul .rls source text")),
                ("columns", json::obj(vec![
                    ("type", Value::Str("array".into())),
                    ("items", json::obj(vec![("type", Value::Str("string".into()))])),
                    ("description", Value::Str("snapshot column names, one per program arena".into())),
                ])),
            ],
            vec!["source", "columns"],
        ),
        // ---- #108 P1: the three channels over the same server ----
        tool(
            "rulite.sql_query",
            "SQL channel: run one statement of the L3 SQL subset over the snapshot table events(id, category, amount) via rulite-sql. Returns rows / affected count.",
            vec![("sql", str_prop("one SQL statement"))],
            vec!["sql"],
        ),
        tool(
            "rulite.graph_ingest",
            "Graph channel: ingest a Rust repo directory into a code graph (rulite-codegraph). Returns a handle naming the immutable graph + its ingest epoch.",
            vec![("path", str_prop("path to a Rust repo directory"))],
            vec!["path"],
        ),
        tool(
            "rulite.vector_search",
            "Vector channel: exact nearest neighbours over an ingested graph's embedding column. Give query_text (embedded with the ingest embedding) or query_vec (128-dim). kind filters node kinds (filter-then-search); metric is cosine (default) or l2.",
            vec![
                ("handle", str_prop("graph handle from rulite.graph_ingest")),
                ("query_text", str_prop("free-text query (embedded like ingest)")),
                ("query_vec", num_arr_prop("raw 128-dim query vector")),
                ("k", num_prop("max neighbours (default 5, cap 100)")),
                ("kind", str_arr_prop("node kinds to keep: file|module|function|type|trait")),
                ("metric", str_prop("cosine (default) or l2")),
            ],
            vec!["handle"],
        ),
        tool(
            "rulite.graph_lookup",
            "Graph channel: find nodes by id, exact name, or partial name (case-insensitive substring; exact:true for exact name match). Each match carries kind, path, fan_in and fan_out. At most 100 matches.",
            vec![
                ("handle", str_prop("graph handle from rulite.graph_ingest")),
                ("name", str_prop("node name (exact or partial)")),
                ("id", num_prop("node id")),
                ("exact", json::obj(vec![
                    ("type", Value::Str("boolean".into())),
                    ("description", Value::Str("true = exact name match (default partial)".into())),
                ])),
            ],
            vec!["handle"],
        ),
        tool(
            "rulite.graph_expand",
            "Graph channel: BFS expansion from seed node ids over an ingested graph (Rul port), both edge directions, up to hops (default 1, cap 16), optionally restricted to edge_kinds.",
            vec![
                ("handle", str_prop("graph handle from rulite.graph_ingest")),
                ("seeds", num_arr_prop("seed node ids")),
                ("hops", num_prop("expansion hops (default 1, cap 16)")),
                ("edge_kinds", str_arr_prop("edge kinds to follow: calls|imports|uses|inherits")),
            ],
            vec!["handle", "seeds"],
        ),
        tool(
            "rulite.graph_blast_radius",
            "Graph channel hybrid: text query -> k semantic seed nodes (Rul nearest) -> BFS expansion hops deep (Rul port), in one call against one graph epoch.",
            vec![
                ("handle", str_prop("graph handle from rulite.graph_ingest")),
                ("query_text", str_prop("free-text semantic query")),
                ("k", num_prop("seed count (default 5, cap 100)")),
                ("hops", num_prop("expansion hops (default 2, cap 16)")),
            ],
            vec!["handle", "query_text"],
        ),
        tool(
            "rulite.arcade_report",
            "Graph channel: the ARCADE metrics report (fan-in/out, module coupling, SCC, stats + complexity + provenance blocks) for an ingested graph, computed by the Rul port. Text content is the byte-canonical report JSON.",
            vec![("handle", str_prop("graph handle from rulite.graph_ingest"))],
            vec!["handle"],
        ),
    ]
}

/// Resolve a snapshot column by name.
pub fn column_by_name<'a>(ds: &'a Dataset, name: &str) -> Option<&'a [f64]> {
    match name {
        "id" => Some(&ds.id),
        "category" => Some(&ds.category),
        "amount" => Some(&ds.amount),
        _ => None,
    }
}

/// Execute a decoded query on the base engine, returning the result
/// as a JSON value: a number for scalar shapes, `null` for SQLite
/// NULL semantics (empty-selection SUM/MIN/MAX/AVG), and an object
/// with a `groups` array for the multi-column group-by shape.
pub fn execute_query(engine: &Engine, q: &Query) -> Result<Value, String> {
    // Exactness / snapshot-shape firewall, checked BEFORE any engine
    // call (several of these shapes would otherwise reach code that
    // assumes the full text dataset or returns estimates).
    match q {
        Query::ApproxCountDistinct { .. } | Query::ApproxQuantile { .. } => {
            return Err(
                "approximate shapes are not served by rulite.run_frame (exact-only path)"
                    .to_string(),
            );
        }
        Query::TextEqAgg { .. }
        | Query::TextInAgg { .. }
        | Query::TextGroupBy { .. }
        | Query::TextPoint { .. } => {
            return Err(
                "text shapes are not served on this snapshot (v1 snapshot has no text columns)"
                    .to_string(),
            );
        }
        _ => {}
    }
    if layout(q).iter().any(|&c| c >= COLUMN_NAMES.len()) {
        return Err(format!(
            "query references a column outside the snapshot's {} columns",
            COLUMN_NAMES.len()
        ));
    }
    let opt = |v: Option<f64>| v.map(json::num).unwrap_or(Value::Null);
    match q {
        Query::FilterReduce { .. } | Query::MultiFilterAgg { .. } => {
            Ok(opt(engine.filter_reduce(q)))
        }
        Query::MinMaxAll { value_col, max } => Ok(opt(engine.minmax_all(*value_col, *max))),
        Query::AvgAll { value_col } => Ok(opt(engine.avg_all(*value_col))),
        Query::CountDistinct { col } => Ok(json::num(engine.count_distinct(*col) as f64)),
        Query::GroupMulti { .. } => {
            let groups: Vec<Value> = engine
                .group_by_multi(&match q {
                    Query::GroupMulti { group_cols } => group_cols.clone(),
                    _ => unreachable!(),
                })
                .into_iter()
                .map(|(keys, cnt, sum)| {
                    Value::Arr(vec![
                        Value::Arr(keys.iter().map(|&k| json::num(k)).collect()),
                        json::num(cnt as f64),
                        json::num(sum),
                    ])
                })
                .collect();
            Ok(json::obj(vec![("groups", Value::Arr(groups))]))
        }
        _ => {
            // Single-program shapes: SumAll, FilterAgg, RangeAgg,
            // GroupAgg, PointLookup. prepare_cached returns the
            // program in exactly one of the two slots.
            let (sum_p, cnt_p) = engine.prepare_cached(q, false);
            let prog = sum_p
                .or(cnt_p)
                .ok_or_else(|| format!("query shape {q:?} builds no rul program"))?;
            let inp = engine.inputs(q, None);
            Ok(json::num(run_scalar(&prog, &inp)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rulite_engine::{build_program, program_to_rls, Pred};
    use rulite_frames::Agg;

    const N: usize = 100_000;
    const THR: f64 = 9900.0;

    fn server() -> McpServer {
        McpServer::new(N)
    }

    fn frames_b64(q: &Query) -> String {
        let bytes: Vec<u8> = q.encode().iter().flat_map(|f| f.to_bytes()).collect();
        base64::encode(&bytes)
    }

    /// Brute-force Rust oracle over the raw dataset columns.
    fn oracle(ds: &Dataset, what: &str, group: f64) -> f64 {
        match what {
            "q1_sum" => ds.amount.iter().sum(),
            "q1_count" => ds.n as f64,
            "q2_sum" => ds.amount.iter().filter(|&&a| a > THR).sum(),
            "q2_count" => ds.amount.iter().filter(|&&a| a > THR).count() as f64,
            "q5_sum" => ds
                .category
                .iter()
                .zip(ds.amount.iter())
                .filter(|(&c, _)| c == group)
                .map(|(_, &a)| a)
                .sum(),
            "q5_count" => ds.category.iter().filter(|&&c| c == group).count() as f64,
            _ => unreachable!(),
        }
    }

    /// Direct engine path (the BEFORE path): prepare + run_scalar.
    fn direct(engine: &Engine, q: &Query) -> f64 {
        let (s, c) = engine.prepare(q, false);
        let prog = s.or(c).expect("program");
        let inp = engine.inputs(q, None);
        run_scalar(&prog, &inp)
    }

    fn q1() -> (Query, Query) {
        (
            Query::SumAll { value_col: 2 },
            Query::FilterAgg {
                filter_col: 2,
                pred: Pred::Gt,
                thr: 0.0,
                count: true,
            },
        )
    }
    fn q2() -> (Query, Query) {
        (
            Query::FilterAgg {
                filter_col: 2,
                pred: Pred::Gt,
                thr: THR,
                count: false,
            },
            Query::FilterAgg {
                filter_col: 2,
                pred: Pred::Gt,
                thr: THR,
                count: true,
            },
        )
    }
    fn q5(g: f64) -> (Query, Query) {
        (
            Query::GroupAgg {
                group: g,
                count: false,
            },
            Query::GroupAgg {
                group: g,
                count: true,
            },
        )
    }

    #[test]
    fn exact_gate_run_frame_q1_q2_q5() {
        let srv = server();
        let ds = srv.engine().dataset();
        let check = |q: &Query, want: f64, label: &str| {
            // direct engine path == brute-force oracle (sanity)
            assert_eq!(direct(srv.engine(), q), want, "{label} direct vs oracle");
            // MCP run_frame == both, exactly
            let out = srv.run_frame(&frames_b64(q)).expect("run_frame");
            assert_eq!(
                out.get("value").and_then(Value::as_f64),
                Some(want),
                "{label} run_frame"
            );
            assert_eq!(
                out.get("epoch").and_then(Value::as_f64),
                Some(0.0),
                "{label} epoch"
            );
        };
        let (s, c) = q1();
        check(&s, oracle(ds, "q1_sum", 0.0), "Q1 sum");
        check(&c, oracle(ds, "q1_count", 0.0), "Q1 count");
        let (s, c) = q2();
        check(&s, oracle(ds, "q2_sum", 0.0), "Q2 sum");
        check(&c, oracle(ds, "q2_count", 0.0), "Q2 count");
        for g in 0..16 {
            let (s, c) = q5(g as f64);
            check(&s, oracle(ds, "q5_sum", g as f64), "Q5 sum");
            check(&c, oracle(ds, "q5_count", g as f64), "Q5 count");
        }
    }

    #[test]
    fn exact_gate_run_rul_q1_q2_q5() {
        let srv = server();
        let ds = srv.engine().dataset();
        // .rls source for a query = decompile of its frame-built
        // program; arena columns in layout order.
        let run = |q: &Query, cols: &[&str], want: f64, label: &str| {
            let (s, c) = build_program(ds.n, q, false);
            let prog = s.or(c).expect("program");
            let src = program_to_rls(&prog);
            let colnames: Vec<String> = cols.iter().map(|c| c.to_string()).collect();
            let out = srv.run_rul(&src, &colnames).expect("run_rul");
            assert_eq!(
                out.get("value").and_then(Value::as_f64),
                Some(want),
                "{label}"
            );
        };
        let (s, c) = q1();
        run(&s, &["amount"], oracle(ds, "q1_sum", 0.0), "Q1 sum");
        run(&c, &["amount"], oracle(ds, "q1_count", 0.0), "Q1 count");
        let (s, c) = q2();
        run(&s, &["amount"], oracle(ds, "q2_sum", 0.0), "Q2 sum");
        run(&c, &["amount"], oracle(ds, "q2_count", 0.0), "Q2 count");
        for g in 0..16 {
            let (s, c) = q5(g as f64);
            run(
                &s,
                &["category", "amount"],
                oracle(ds, "q5_sum", g as f64),
                "Q5 sum",
            );
            run(
                &c,
                &["category", "amount"],
                oracle(ds, "q5_count", g as f64),
                "Q5 count",
            );
        }
    }

    #[test]
    fn rejections_are_clean_errors() {
        let srv = server();
        // garbage base64
        assert!(srv.run_frame("!!!not-base64!!!").is_err());
        // valid base64, not a multiple of 16 bytes
        assert!(srv.run_frame(&base64::encode(&[1u8, 2, 3])).is_err());
        // 16 bytes of garbage (unknown frame kind 99)
        let mut junk = vec![0u8; 16];
        junk[0] = 99;
        assert!(srv.run_frame(&base64::encode(&junk)).is_err());
        // all-zero 16 bytes (kind 0)
        assert!(srv.run_frame(&base64::encode(&[0u8; 16])).is_err());
        // truncated range pair (one frame of a two-frame query)
        let range = Query::RangeAgg {
            lo: 1.0,
            hi: 2.0,
            count: false,
        };
        let one: Vec<u8> = range.encode()[..1]
            .iter()
            .flat_map(|f| f.to_bytes())
            .collect();
        assert!(srv.run_frame(&base64::encode(&one)).is_err());
        // approximate shape: decodes, but refused by the exact-only firewall
        let approx = Query::ApproxCountDistinct { col: 2 };
        let err = srv
            .run_frame(&frames_b64(&approx))
            .expect_err("approx must be refused");
        assert!(err.contains("approximate"), "{err}");
        // invalid rul source
        assert!(srv
            .run_rul("this is not rls $$$", &["amount".into()])
            .is_err());
        // non-CAP_NONE rul source (cap directive flipped to CAP_FS_READ)
        let ds = srv.engine().dataset();
        let (p, _) = build_program(ds.n, &Query::SumAll { value_col: 2 }, false);
        let src = program_to_rls(&p.unwrap());
        let cap_src = src.replacen("cap 0x0", "cap 0x10", 1);
        let err = srv
            .run_rul(&cap_src, &["amount".into()])
            .expect_err("capability program must be rejected");
        assert!(err.contains("CAP_NONE"), "{err}");
        // unknown column name
        assert!(srv.run_rul(&src, &["nope".into()]).is_err());
        // wrong arena count
        assert!(srv.run_rul(&src, &[]).is_err());
    }

    #[test]
    fn p0_review_fixes() {
        let srv = server();
        let call =
            |line: &str| json::parse(&srv.handle(line).expect("response")).expect("json response");

        // F1: deeply nested input is a clean parse error, and the
        // server keeps serving afterwards (was: stack-overflow abort).
        let deep = format!(
            "{}{}",
            "[".repeat(5_000),
            "]".repeat(5_000)
        );
        let r = call(&format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"x","arguments":{{"a":{deep}}}}}}}"#
        ));
        assert_eq!(
            r.get("error")
                .and_then(|e| e.get("code"))
                .and_then(Value::as_f64),
            Some(-32700.0),
            "deep nesting must be a parse error: {r:?}"
        );
        assert!(json::parse(&deep).is_err());
        // nesting within the cap still parses
        let ok_depth = format!("{}{}", "[".repeat(64), "]".repeat(64));
        assert!(json::parse(&ok_depth).is_ok());
        let pong = call(r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#);
        assert!(pong.get("result").is_some(), "server alive after F1 input");

        // F2: a frame stream over the cap is refused before decode.
        let big = base64::encode(&vec![0u8; (MAX_FRAMES_PER_CALL + 1) * 16]);
        let err = srv.run_frame(&big).expect_err("over-cap stream refused");
        assert!(err.contains("cap"), "{err}");

        // F3: non-finite numbers never enter or leave as JSON.
        assert!(json::parse(r#"{"id":1e400}"#).is_err());
        let r = call(r#"{"jsonrpc":"2.0","id":1e400,"method":"ping"}"#);
        assert_eq!(
            r.get("error")
                .and_then(|e| e.get("code"))
                .and_then(Value::as_f64),
            Some(-32700.0)
        );
        assert_eq!(json::stringify(&json::num(f64::INFINITY)), "null");
        assert_eq!(json::stringify(&json::num(f64::NAN)), "null");

        // F4: a batch array gets -32600, not silence.
        let r = srv
            .handle(r#"[{"jsonrpc":"2.0","id":1,"method":"ping"}]"#)
            .expect("batch must be answered");
        let r = json::parse(&r).unwrap();
        assert_eq!(
            r.get("error")
                .and_then(|e| e.get("code"))
                .and_then(Value::as_f64),
            Some(-32600.0)
        );

        // F5: mistyped `columns` is an explicit argument error.
        let bad = call(
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"rulite.run_rul","arguments":{"source":"x","columns":[1,2]}}}"#,
        );
        let sc = bad.get("result").unwrap();
        assert_eq!(sc.get("isError"), Some(&Value::Bool(true)));
        let text = sc
            .get("content")
            .and_then(Value::as_arr)
            .unwrap()[0]
            .get("text")
            .and_then(Value::as_str)
            .unwrap()
            .to_string();
        assert!(text.contains("columns[0]"), "{text}");
        let bad2 = call(
            r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"rulite.run_rul","arguments":{"source":"x","columns":"amount"}}}"#,
        );
        assert_eq!(
            bad2.get("result").unwrap().get("isError"),
            Some(&Value::Bool(true))
        );
    }

    #[test]
    fn protocol_roundtrip() {
        let srv = server();
        let call =
            |line: &str| json::parse(&srv.handle(line).expect("response")).expect("json response");
        let init = call(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#);
        assert_eq!(
            init.get("result")
                .unwrap()
                .get("serverInfo")
                .unwrap()
                .get("name")
                .and_then(Value::as_str),
            Some("rulite-mcp")
        );
        let list = call(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#);
        let tools = list
            .get("result")
            .unwrap()
            .get("tools")
            .unwrap()
            .as_arr()
            .unwrap();
        assert_eq!(tools.len(), 10);
        // describe over the wire
        let d = call(
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"rulite.describe","arguments":{}}}"#,
        );
        let sc = d
            .get("result")
            .unwrap()
            .get("structuredContent")
            .unwrap()
            .clone();
        assert_eq!(sc.get("table").and_then(Value::as_str), Some("events"));
        assert_eq!(sc.get("rows").and_then(Value::as_f64), Some(N as f64));
        assert_eq!(sc.get("epoch").and_then(Value::as_f64), Some(0.0));
        // run_frame over the wire == oracle
        let ds = srv.engine().dataset();
        let (qs, _) = q1();
        let req = json::obj(vec![
            ("jsonrpc", Value::Str("2.0".into())),
            ("id", json::num(4.0)),
            ("method", Value::Str("tools/call".into())),
            (
                "params",
                json::obj(vec![
                    ("name", Value::Str("rulite.run_frame".into())),
                    (
                        "arguments",
                        json::obj(vec![("frames_b64", Value::Str(frames_b64(&qs)))]),
                    ),
                ]),
            ),
        ]);
        let r = call(&json::stringify(&req));
        let sc = r
            .get("result")
            .unwrap()
            .get("structuredContent")
            .unwrap()
            .clone();
        assert_eq!(
            sc.get("value").and_then(Value::as_f64),
            Some(oracle(ds, "q1_sum", 0.0))
        );
        // a failing tool call comes back isError, not a protocol error
        let bad = call(
            r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"rulite.run_frame","arguments":{"frames_b64":"%%%"}}}"#,
        );
        assert_eq!(
            bad.get("result").unwrap().get("isError"),
            Some(&Value::Bool(true))
        );
        // notification: no response
        assert!(srv
            .handle(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
            .is_none());
        // unknown method: JSON-RPC error
        let unk = call(r#"{"jsonrpc":"2.0","id":6,"method":"nope"}"#);
        assert!(unk.get("error").is_some());
        // reduce shape with SQLite NULL semantics over the wire path
        let empty = Query::FilterReduce {
            filter_col: 2,
            pred: Pred::Gt,
            thr: 99_999.0,
            agg: Agg::Sum,
        };
        let out = srv.run_frame(&frames_b64(&empty)).unwrap();
        assert_eq!(out.get("value"), Some(&Value::Null));
    }
}
