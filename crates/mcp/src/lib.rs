//! rulite-mcp — the MCP frame extension for rul-sqlite (issue #93,
//! Slice 1).
//!
//! A stdio JSON-RPC 2.0 MCP server that exposes ONE rulite snapshot
//! to external agents. The tool surface is the search/execute
//! meta-tool pair (owner decision 2026-12-10 — one MCP tool shape
//! across AI Kit, cf. Studio MCP v2 and rul-mcp-wasm):
//!
//! - `rulite.search` — ranked search over the operation catalog
//!   (see [`catalog`]); an empty query returns the full catalog.
//! - `rulite.execute` — run one catalog operation by name with
//!   schema-validated arguments.
//!
//! The operations themselves are the ones Slice 1 + #108 P1 built:
//! the core frame engine (`describe`, `run_frame` — base64 of the
//! 16-byte frame stream, decoded to a typed `Query`, executed
//! through the existing engine/rul-adapter path — and `run_rul`,
//! user `.rul` source assembled and verified in `rulite-rul`
//! under the CAP_NONE-only gate) plus the three channels (SQL
//! `sql_query`, vector `vector_search`, graph `graph_ingest` /
//! `graph_lookup` / `graph_expand` / `graph_blast_radius` /
//! `arcade_report` / `arcade_delta`; see [`channels`]). The catalog in
//! [`catalog`] is the single place that maps op names to those
//! handlers.
//!
//! The snapshot is the in-process generated demo dataset (the same
//! deterministic generator the bench uses), clearly labelled as
//! such in `describe`. Slice 1 had no persistence: rulite holds
//! derived snapshots only — the D1/doc store stays the source of
//! truth.
//!
//! Issue #141 adds the external snapshot loader ([`packs`]): the
//! server can additionally load verified rulite-store snapshots
//! it did not create (the Offline WASM data packs — mime-db/PSL,
//! NHTSA vPIC, …) from `pack.json` manifests, verify them
//! (sha256 over the store MANIFEST + table/row-count match, on
//! top of the store's own per-file checksums), and serve each
//! one read-only through the same search/execute pair as
//! namespaced `<name>.describe` / `<name>.lookup` operations.
//! Demo mode is unchanged when no pack is configured.
//!
//! Exactness firewall: `run_frame` serves EXACT shapes only. The
//! F4 approximate shapes decode at the frame layer but are refused
//! here — an estimate must never travel back labelled as an exact
//! result. Text shapes are refused too: this snapshot has no text
//! columns. Every refusal is a clean error, never a panic.

pub mod base64;
pub mod catalog;
pub mod channels;
pub mod json;
pub mod packs;
pub mod principles;
mod recovery;
pub mod sha256;

/// Short Git SHA embedded at build time (or `"unknown"` outside a git checkout).
pub const GIT_SHA: &str = env!("RULITE_GIT_SHA");
/// Short `rul` dependency revision parsed from the workspace `Cargo.toml`.
pub const RUL_REV: &str = env!("RULITE_RUL_REV");

/// SemVer version string with `+git_sha` build metadata when available.
pub fn server_version() -> String {
    if GIT_SHA.is_empty() || GIT_SHA == "unknown" {
        env!("CARGO_PKG_VERSION").to_string()
    } else {
        format!("{}+{}", env!("CARGO_PKG_VERSION"), GIT_SHA)
    }
}

use std::cell::{OnceCell, RefCell};

use rulite_engine::{gen_dataset, run_verified_scalar, Dataset, Engine, VerifiedHandle};
use rulite_frames::{layout, Frame, Query};
use rulite_sql::SqlDb;

use channels::{BestPracticesRegistry, DocRegistry, GraphRegistry};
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
/// Maximum base64 length matching `MAX_FRAMES_PER_CALL * 16` raw bytes.
pub const MAX_FRAMES_B64_LEN: usize = (MAX_FRAMES_PER_CALL * 16).div_ceil(3) * 4;
/// Maximum `.rul` source size accepted by `run_rul` before assembly.
pub const MAX_RUL_SOURCE_BYTES: usize = 256 * 1024;
/// Maximum column bindings accepted by `run_rul` before allocation.
const MAX_RUL_COLUMNS: usize = 64;
/// Maximum MCP Resource URI length accepted by `resources/read`.
pub const MAX_RESOURCE_URI_BYTES: usize = 256;

pub struct McpServer {
    engine: OnceCell<Engine>,
    rows: usize,
    /// SQL-channel bridge over the snapshot, built lazily on the
    /// first `sql_query` operation (#108 P1).
    sqldb: RefCell<Option<SqlDb>>,
    /// Graph-channel registry: handle → ingested code graph
    /// (#108 P1). Interior mutability because the JSON-RPC surface
    /// is `&self`; the stdio loop is single-threaded.
    graphs: RefCell<GraphRegistry>,
    /// Doc-channel registry: handle -> F9 FTS + Rul BM25 + F2 vector index.
    docs: RefCell<DocRegistry>,
    /// Vitals best-practices registry with hot-reloaded external JSON overlay.
    best_practices: RefCell<BestPracticesRegistry>,
    /// External snapshots loaded + verified via [`packs`]
    /// (issue #141). Empty in demo-only mode.
    packs: Vec<packs::LoadedPack>,
    /// Optional direct tool exposure alongside `rulite.search`/`rulite.execute` (#234 P1-3).
    direct_tools: catalog::DirectToolsMode,
}

impl McpServer {
    /// Build a server over a freshly generated snapshot of `rows`
    /// rows (deterministic: same generator + seed as the bench).
    pub fn new(rows: usize) -> McpServer {
        McpServer::new_with_packs(rows, Vec::new())
    }

    /// Build a server over the demo snapshot PLUS the given
    /// external packs (already loaded + verified by
    /// [`packs::load_packs`]). With `rows == 0` and at least one
    /// pack this is effectively a pack-only server: the demo
    /// engine serves an empty `events` table.
    pub fn new_with_packs(rows: usize, packs: Vec<packs::LoadedPack>) -> McpServer {
        McpServer {
            engine: OnceCell::new(),
            rows,
            sqldb: RefCell::new(None),
            graphs: RefCell::new(GraphRegistry::default()),
            docs: RefCell::new(DocRegistry::default()),
            best_practices: RefCell::new(BestPracticesRegistry::default()),
            packs,
            direct_tools: catalog::DirectToolsMode::Off,
        }
    }

    /// Enable or configure direct MCP tool exposure alongside `rulite.search`
    /// and `rulite.execute` (`--expose-direct-tools`, issue #234 P1-3).
    pub fn with_direct_tools(mut self, mode: catalog::DirectToolsMode) -> Self {
        self.direct_tools = mode;
        self
    }

    /// Configure the external user-editable best-practices JSON overlay path
    /// (`--best-practices` or `RULITE_BEST_PRACTICES`).
    pub fn with_best_practices_path(self, path: std::path::PathBuf) -> Self {
        self.best_practices.borrow_mut().set_default_path(path);
        self
    }

    pub fn direct_tools_mode(&self) -> catalog::DirectToolsMode {
        self.direct_tools
    }

    /// Materialize the deterministic demo only on the first data access.
    pub fn engine(&self) -> &Engine {
        self.engine
            .get_or_init(|| Engine::new(gen_dataset(self.rows)))
    }

    /// The loaded external snapshots (issue #141).
    pub fn packs(&self) -> &[packs::LoadedPack] {
        &self.packs
    }

    /// Search entries for the packs' dynamic operations
    /// (used by `catalog::search_server`).
    pub fn pack_search_items(&self) -> Vec<catalog::SearchItem> {
        packs::search_items(&self.packs)
    }

    /// Channel names the packs' operations add to the catalog.
    pub fn pack_channels(&self) -> Vec<String> {
        packs::extra_channels(&self.packs)
    }

    /// Dispatch a dynamic pack operation by name, if this
    /// server has one with that name (validation included).
    /// `None` = no such dynamic operation on this server.
    pub fn execute_dyn(
        &self,
        op_name: &str,
        args: &Value,
    ) -> Option<Result<catalog::Dispatch, String>> {
        let op = packs::dyn_ops(&self.packs)
            .into_iter()
            .find(|op| op.name == op_name)?;
        Some((|| {
            // DocOnly entries carry no argument schema (they
            // are discovery entries); everything else goes
            // through the same strict validator as built-ins.
            if !matches!(op.action, packs::DynAction::DocOnly { .. }) {
                packs::validate_dyn_args(&op, args)?;
            }
            packs::run_dyn_op(&self.packs, &op, args)
        })())
    }

    /// True when a loaded pack serves an operation with this name.
    pub(crate) fn has_dyn_op(&self, op_name: &str) -> bool {
        packs::dyn_ops(&self.packs)
            .iter()
            .any(|op| op.name == op_name)
    }

    fn epoch_fields(&self) -> Vec<(&'static str, Value)> {
        // The immutable demo starts at generation zero. Metadata and pack
        // requests must not allocate its rows or build a primary key index.
        let engine = self.engine.get();
        vec![
            ("epoch", json::num(engine.map_or(0, Engine::epoch) as f64)),
            (
                "schema_epoch",
                json::num(engine.map_or(0, Engine::schema_epoch) as f64),
            ),
            (
                "dataset_version",
                json::num(engine.map_or(0, Engine::dataset_version) as f64),
            ),
        ]
    }

    fn result_obj(&self, mut fields: Vec<(&'static str, Value)>) -> Value {
        fields.extend(self.epoch_fields());
        json::obj(fields)
    }

    /// the `describe` operation — schema + epoch of the snapshot.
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
        let mut fields = vec![
            ("snapshot", Value::Str("rulite-mcp demo snapshot: in-process generated dataset (bench generator, deterministic seed), NOT persistent".to_string())),
            ("table", Value::Str(TABLE_NAME.to_string())),
            ("columns", Value::Arr(cols)),
            ("rows", json::num(self.rows as f64)),
            (
                "build",
                json::obj(vec![
                    ("version", Value::Str(server_version())),
                    ("git_sha", Value::Str(GIT_SHA.to_string())),
                    ("rul_rev", Value::Str(RUL_REV.to_string())),
                ]),
            ),
        ];
        if !self.packs.is_empty() {
            // External snapshots loaded via the #141 loader:
            // name/version/row totals; the full per-snapshot
            // schema + provenance is the `<name>.describe` op.
            let snaps: Vec<Value> = self
                .packs
                .iter()
                .map(|p| {
                    json::obj(vec![
                        ("name", Value::Str(p.name.clone())),
                        ("version", Value::Str(p.version.clone())),
                        ("tables", json::num(p.tables.len() as f64)),
                        ("rows", json::num(p.total_rows() as f64)),
                    ])
                })
                .collect();
            fields.push(("external_snapshots", Value::Arr(snaps)));
        }
        self.result_obj(fields)
    }

    /// the `run_frame` operation — execute one frame stream. The stream is
    /// the base64 of the concatenated 16-byte frames of ONE query
    /// (a range query is its lo/hi frame pair, a multi-filter query
    /// one frame per predicate — exactly `Query::encode`'s output).
    pub fn run_frame(&self, frames_b64: &str) -> Result<Value, String> {
        if frames_b64.len() > MAX_FRAMES_B64_LEN {
            return Err(format!(
                "frame stream encoded length {} exceeds per-call cap of {MAX_FRAMES_PER_CALL} \
                 frames ({MAX_FRAMES_B64_LEN} base64 chars); split the query",
                frames_b64.len()
            ));
        }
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
        for chunk in bytes.as_chunks::<16>().0 {
            frames.push(Frame::from_bytes(chunk).ok_or("frame chunk did not parse")?);
        }
        let q = Query::decode(&frames).ok_or("frame stream does not decode to a known query")?;
        let value = execute_query(self.engine(), &q)?;
        Ok(self.result_obj(vec![("value", value)]))
    }

    /// the `run_rul` operation — assemble + verify once + run user `.rul` source.
    /// `columns` names the snapshot columns fed to the program's
    /// arenas, in arena order (one entry per arena).
    pub fn run_rul(&self, source: &str, columns: &[String]) -> Result<Value, String> {
        if source.len() > MAX_RUL_SOURCE_BYTES {
            return Err(format!(
                "[RUL-H010] rul source length {} exceeds cap of {MAX_RUL_SOURCE_BYTES} bytes",
                source.len()
            ));
        }
        if columns.len() > MAX_RUL_COLUMNS {
            return Err(format!(
                "[RUL-H010] rul column count {} exceeds cap of {MAX_RUL_COLUMNS}",
                columns.len()
            ));
        }
        let ds = self.engine().dataset();
        let mut inputs: Vec<&[f64]> = Vec::with_capacity(columns.len());
        for name in columns {
            inputs.push(
                column_by_name(ds, name)
                    .ok_or_else(|| format!("[RUL-H009] unknown snapshot column {name:?}"))?,
            );
        }
        let handle = VerifiedHandle::assemble(source)?;
        let v = handle.execute_assembled_scalar(&inputs)?;
        if !v.is_finite() {
            return Err("[RUL-H011] non-finite scalar output".into());
        }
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
        // No id = a notification: no response is sent.
        let id = id?;
        // JSON-RPC 2.0 §4: request `id` must be string, number, or null.
        if !matches!(id, Value::Null | Value::Num(_) | Value::Str(_)) {
            return Some(json::stringify(&json::obj(vec![
                ("jsonrpc", Value::Str("2.0".into())),
                ("id", Value::Null),
                (
                    "error",
                    json::obj(vec![
                        ("code", json::num(-32600.0)),
                        ("message", Value::Str("invalid request id".into())),
                    ]),
                ),
            ])));
        }
        // A fragment of a damaged message, or a request merged with a
        // response, must not run as a request (#468).
        let invalid = if req.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            Some("jsonrpc must be \"2.0\"")
        } else if req.get("result").is_some() || req.get("error").is_some() {
            Some("a request cannot carry result or error")
        } else {
            None
        };
        if let Some(msg) = invalid {
            return Some(json::stringify(&json::obj(vec![
                ("jsonrpc", Value::Str("2.0".into())),
                ("id", id),
                (
                    "error",
                    json::obj(vec![
                        ("code", json::num(-32600.0)),
                        ("message", Value::Str(msg.into())),
                    ]),
                ),
            ])));
        }
        const MODERN: &str = "2026-07-28";
        const LEGACY: &str = "2024-11-05";
        let meta = req.get("params").and_then(|params| params.get("_meta"));
        let version = meta.and_then(|m| m.get("io.modelcontextprotocol/protocolVersion"));
        let modern = version.is_some() || method == "server/discover";
        let versions = || Value::Arr(vec![Value::Str(MODERN.into()), Value::Str(LEGACY.into())]);
        let info = || {
            json::obj(vec![
                ("name", Value::Str("rulite-mcp".into())),
                ("version", Value::Str(server_version())),
            ])
        };
        let capabilities = || {
            json::obj(vec![
                ("tools", json::obj(vec![])),
                ("resources", json::obj(vec![])),
            ])
        };
        // Negotiate on each line. Never apply a previous caller's version.
        if let Some(requested) = version.and_then(Value::as_str) {
            if requested != MODERN {
                let echoed = truncate_requested_version(requested);
                return Some(json::stringify(&json::obj(vec![
                    ("jsonrpc", Value::Str("2.0".into())),
                    ("id", id),
                    (
                        "error",
                        json::obj(vec![
                            ("code", json::num(-32022.0)),
                            ("message", Value::Str("Unsupported protocol version".into())),
                            (
                                "data",
                                json::obj(vec![
                                    ("supported", versions()),
                                    ("requested", Value::Str(echoed)),
                                ]),
                            ),
                        ]),
                    ),
                ])));
            }
        }
        let result = match method {
            _ if modern
                && !meta.is_some_and(|m| {
                    let client = m.get("io.modelcontextprotocol/clientInfo");
                    version.and_then(Value::as_str) == Some(MODERN)
                        && ["name", "version"].iter().all(|key| {
                            client
                                .and_then(|v| v.get(key))
                                .and_then(Value::as_str)
                                .is_some()
                        })
                        && matches!(
                            m.get("io.modelcontextprotocol/clientCapabilities"),
                            Some(Value::Obj(_))
                        )
                }) =>
            {
                Err((-32602.0, "invalid MCP request metadata".into()))
            }
            "server/discover" => Ok(json::obj(vec![
                ("supportedVersions", versions()),
                ("capabilities", capabilities()),
                (
                    "instructions",
                    Value::Str(principles::instructions().into()),
                ),
            ])),
            "initialize" if !modern => {
                let requested = req
                    .get("params")
                    .and_then(|p| p.get("protocolVersion"))
                    .and_then(Value::as_str);
                let negotiated = negotiate_legacy_protocol_version(requested);
                Ok(json::obj(vec![
                    ("protocolVersion", Value::Str(negotiated.into())),
                    ("capabilities", capabilities()),
                    ("serverInfo", info()),
                    (
                        "instructions",
                        Value::Str(principles::instructions().into()),
                    ),
                ]))
            }
            "ping" if !modern => Ok(json::obj(vec![])),
            "tools/list" => Ok(json::obj(vec![("tools", Value::Arr(self.tool_defs()))])),
            "tools/call" => self.tools_call(req.get("params")),
            "resources/list" => self.resources_list(req.get("params")),
            "resources/read" => self.resources_read(req.get("params")),
            _ => Err((-32601.0, format!("method not found: {method}"))),
        }
        .map(|mut value| {
            if let (true, Value::Obj(fields)) = (modern, &mut value) {
                fields.push(("resultType".into(), Value::Str("complete".into())));
                fields.push((
                    "_meta".into(),
                    json::obj(vec![("io.modelcontextprotocol/serverInfo", info())]),
                ));
                if matches!(method, "tools/list" | "resources/list" | "server/discover") {
                    fields.push(("ttlMs".into(), json::num(0.0)));
                    fields.push(("cacheScope".into(), Value::Str("private".into())));
                }
            }
            value
        });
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

    fn context(&self, budget: usize, source: Option<&str>) -> Result<Value, String> {
        let (digest, truncated) = if let Some(source) = source {
            rulite_engine::program_context(source, budget)?
        } else {
            // The dataset has one BFS level under the table root.
            let root = format!("{TABLE_NAME} rows={}\n", self.rows);
            let mut digest = String::new();
            let mut truncated = false;
            for row in
                std::iter::once(root).chain(COLUMN_NAMES.iter().map(|name| format!("{name} f64\n")))
            {
                if digest.len() + row.len() > budget {
                    truncated = true;
                    break;
                }
                digest.push_str(&row);
            }
            (digest, truncated)
        };
        Ok(self.result_obj(vec![
            ("digest", Value::Str(digest)),
            ("truncated", Value::Bool(truncated)),
        ]))
    }

    pub fn tools_call(&self, params: Option<&Value>) -> Result<Value, (f64, String)> {
        let params = params.ok_or_else(|| (-32602.0, "missing params".to_string()))?;
        let name = params
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| (-32602.0, "missing tool name".to_string()))?;
        let empty = Value::Obj(Vec::new());
        let args = params.get("arguments").unwrap_or(&empty);
        // Exactly two tools exist (see `catalog`): search the
        // operation catalog, or execute one operation from it.
        // Everything else is an unknown tool.
        let out: Result<catalog::Dispatch, String> = match name {
            "rulite.search" => (|| {
                reject_unknown_fields(name, args, &["query", "channel", "limit"])?;
                let query = channels::arg_str(args, "query")?;
                let channel = match args.get("channel") {
                    None => None,
                    Some(v) => Some(v.as_str().ok_or("argument channel must be a string")?),
                };
                let limit = channels::arg_usize(
                    args,
                    "limit",
                    catalog::MAX_SEARCH_RESULTS,
                    catalog::MAX_SEARCH_RESULTS,
                )?;
                let results = catalog::search_server(self, query, channel, limit)?;
                let count = results.len();
                Ok(catalog::Dispatch::Payload(self.result_obj(vec![
                    ("query", Value::Str(query.to_string())),
                    ("count", json::num(count as f64)),
                    ("results", Value::Arr(results)),
                ])))
            })(),
            "rulite.execute" => (|| {
                reject_unknown_fields(name, args, &["op", "arguments"])?;
                let op = channels::arg_str(args, "op")?;
                let op_args = args.get("arguments").unwrap_or(&empty);
                catalog::execute(self, op, op_args)
            })(),
            other if self.direct_tools.allows_direct(other) => catalog::execute(self, other, args),
            other => {
                let hint = recovery::unknown_tool_hint(other);
                return Err((-32602.0, format!("unknown tool: {other}{hint}")));
            }
        };
        Ok(match out {
            Ok(catalog::Dispatch::Payload(v)) => json::obj(vec![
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
            // Verbatim text content (the ARCADE report: its text
            // form is the byte-canonical report JSON).
            Ok(catalog::Dispatch::Verbatim { text, structured }) => json::obj(vec![
                (
                    "content",
                    Value::Arr(vec![json::obj(vec![
                        ("type", Value::Str("text".into())),
                        ("text", Value::Str(text)),
                    ])]),
                ),
                ("structuredContent", structured),
                ("isError", Value::Bool(false)),
            ]),
            Err(msg) => wrap_tool_error(msg, || recovery::diagnose(self, name, args)),
        })
    }
    /// Compact JSON summary served at `rulite://catalog/summary` for
    /// zero-extra-turn agent discovery. Never materializes the demo engine
    /// and never exposes filesystem paths.
    pub fn catalog_summary_json(&self) -> String {
        let stats = static_catalog_stats();
        let (mode_name, exposed_direct) = match self.direct_tools {
            catalog::DirectToolsMode::Off => ("off", 0usize),
            catalog::DirectToolsMode::Codegraph => ("codegraph", stats.direct_codegraph_count),
            catalog::DirectToolsMode::All => ("all", stats.builtin_op_count),
        };
        let mut channels_json: Vec<Value> = stats
            .channel_counts
            .iter()
            .map(|&(name, count)| {
                json::obj(vec![
                    ("name", Value::Str(name.into())),
                    ("ops", json::num(count as f64)),
                ])
            })
            .collect();
        let pack_ops_count = if self.packs.is_empty() {
            0usize
        } else {
            let items = self.pack_search_items();
            for ch in self.pack_channels() {
                let count = items.iter().filter(|it| it.channel == ch).count();
                channels_json.push(json::obj(vec![
                    ("name", Value::Str(ch)),
                    ("ops", json::num(count as f64)),
                ]));
            }
            items.len()
        };
        json::stringify(&json::obj(vec![
            ("server", Value::Str("rulite-mcp".into())),
            ("version", Value::Str(server_version())),
            ("git_sha", Value::Str(GIT_SHA.into())),
            ("rul_rev", Value::Str(RUL_REV.into())),
            ("principles_version", Value::Str(principles::VERSION.into())),
            (
                "principles_anchor",
                Value::Str(principles::ANCHOR_URL.into()),
            ),
            (
                "principles_uri",
                Value::Str(principles::CORE_PRINCIPLES_URI.into()),
            ),
            (
                "principles_sha256",
                Value::Str(principles::sha256_digest().into()),
            ),
            (
                "meta_tools",
                Value::Arr(vec![
                    Value::Str("rulite.search".into()),
                    Value::Str("rulite.execute".into()),
                ]),
            ),
            ("direct_tools_mode", Value::Str(mode_name.into())),
            (
                "exposed_tools_count",
                json::num((2 + exposed_direct) as f64),
            ),
            (
                "builtin_ops_count",
                json::num(stats.builtin_op_count as f64),
            ),
            ("pack_count", json::num(self.packs.len() as f64)),
            ("pack_ops_count", json::num(pack_ops_count as f64)),
            ("channels", Value::Arr(channels_json)),
            (
                "snapshot",
                json::obj(vec![
                    ("table", Value::Str(TABLE_NAME.into())),
                    ("rows", json::num(self.rows as f64)),
                    (
                        "columns",
                        Value::Arr(
                            COLUMN_NAMES
                                .iter()
                                .map(|c| Value::Str((*c).into()))
                                .collect(),
                        ),
                    ),
                    ("materialized", Value::Bool(self.engine.get().is_some())),
                ]),
            ),
            (
                "read_only_resources",
                Value::Arr(vec![
                    Value::Str(principles::CORE_PRINCIPLES_URI.into()),
                    Value::Str(principles::CATALOG_SUMMARY_URI.into()),
                ]),
            ),
        ]))
    }

    /// MCP `resources/list` handler: advertises the two read-only static resources.
    pub fn resources_list(&self, params: Option<&Value>) -> Result<Value, (f64, String)> {
        if !matches!(params, None | Some(Value::Null) | Some(Value::Obj(_))) {
            return Err((-32602.0, "invalid params".into()));
        }
        let core_len = principles::core_principles_json().len();
        let summary_len = self.catalog_summary_json().len();
        Ok(json::obj(vec![(
            "resources",
            Value::Arr(vec![
                json::obj(vec![
                    ("uri", Value::Str(principles::CORE_PRINCIPLES_URI.into())),
                    ("name", Value::Str("core-principles".into())),
                    (
                        "description",
                        Value::Str(format!(
                            "Core Principles v{} Single Source of Truth ({}) with FIPS 180-4 SHA-256 digest.",
                            principles::VERSION,
                            principles::ANCHOR_URL
                        )),
                    ),
                    ("mimeType", Value::Str("application/json".into())),
                    ("size", json::num(core_len as f64)),
                ]),
                json::obj(vec![
                    ("uri", Value::Str(principles::CATALOG_SUMMARY_URI.into())),
                    ("name", Value::Str("catalog-summary".into())),
                    (
                        "description",
                        Value::Str(
                            "Compact capability, channel, operation count, and tool mode summary for zero-extra-turn discovery."
                                .into(),
                        ),
                    ),
                    ("mimeType", Value::Str("application/json".into())),
                    ("size", json::num(summary_len as f64)),
                ]),
            ]),
        )]))
    }

    /// MCP `resources/read` handler: serves read-only in-memory JSON resources and
    /// fails closed with `-32602` (invalid/oversized/traversal/scheme) or `-32002`
    /// (unknown `rulite://` URI). Zero filesystem reads, zero panics.
    pub fn resources_read(&self, params: Option<&Value>) -> Result<Value, (f64, String)> {
        let params = match params {
            Some(v @ Value::Obj(_)) => v,
            _ => return Err((-32602.0, "missing or invalid params".into())),
        };
        let uri = match params.get("uri") {
            Some(Value::Str(s)) => s.as_str(),
            _ => return Err((-32602.0, "missing or invalid resource uri".into())),
        };
        validate_resource_uri(uri)?;
        let text = match uri {
            principles::CORE_PRINCIPLES_URI => principles::core_principles_json().to_string(),
            principles::CATALOG_SUMMARY_URI => self.catalog_summary_json(),
            _ => {
                return Err((
                    -32002.0,
                    format!("resource not found: {}", truncate_requested_version(uri)),
                ));
            }
        };
        Ok(json::obj(vec![(
            "contents",
            Value::Arr(vec![json::obj(vec![
                ("uri", Value::Str(uri.into())),
                ("mimeType", Value::Str("application/json".into())),
                ("text", Value::Str(text)),
            ])]),
        )]))
    }

    fn tool_defs(&self) -> Vec<Value> {
        let mut defs = meta_tool_defs();
        for op in self.direct_tools.direct_ops() {
            defs.push(json::obj(vec![
                ("name", Value::Str(op.name.to_string())),
                ("description", Value::Str(op.description.to_string())),
                ("inputSchema", op.schema()),
                (
                    "annotations",
                    json::obj(vec![(
                        "readOnlyHint",
                        Value::Bool(tool_read_only_hint(op.name)),
                    )]),
                ),
            ]));
        }
        defs
    }
}

/// Legacy MCP protocol versions negotiable via `initialize`, oldest first (cf. `rul#121`).
const LEGACY_PROTOCOL_VERSIONS: [&str; 4] =
    ["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"];
const DEFAULT_LEGACY_PROTOCOL_VERSION: &str = "2024-11-05";
const LATEST_LEGACY_PROTOCOL_VERSION: &str = "2025-11-25";
const MAX_ECHOED_VERSION_CHARS: usize = 64;

/// Picks the legacy `initialize` protocol version: echoes supported legacy versions, falls back
/// to `2024-11-05` when omitted (historical behavior), and answers `2025-11-25` for any other
/// version string (never returning stateless `2026-07-28` from `initialize`).
fn negotiate_legacy_protocol_version(requested: Option<&str>) -> &'static str {
    let Some(requested) = requested else {
        return DEFAULT_LEGACY_PROTOCOL_VERSION;
    };
    LEGACY_PROTOCOL_VERSIONS
        .iter()
        .copied()
        .find(|v| *v == requested)
        .unwrap_or(LATEST_LEGACY_PROTOCOL_VERSION)
}

/// Truncates client-supplied unsupported protocol version strings in `-32022` errors to at most
/// 64 Unicode scalar values so untrusted requests cannot force oversized error echoes.
fn truncate_requested_version(requested: &str) -> String {
    requested.chars().take(MAX_ECHOED_VERSION_CHARS).collect()
}

struct StaticCatalogStats {
    builtin_op_count: usize,
    channel_counts: Vec<(&'static str, usize)>,
    direct_codegraph_count: usize,
}

fn static_catalog_stats() -> &'static StaticCatalogStats {
    use std::sync::OnceLock;
    static STATS: OnceLock<StaticCatalogStats> = OnceLock::new();
    STATS.get_or_init(|| {
        let ops = catalog::catalog();
        let channel_counts = catalog::CHANNELS
            .iter()
            .map(|&ch| (ch, ops.iter().filter(|op| op.channel == ch).count()))
            .collect();
        let direct_codegraph_count = ops
            .iter()
            .filter(|op| catalog::DIRECT_CODEGRAPH_OPS.contains(&op.name))
            .count();
        StaticCatalogStats {
            builtin_op_count: ops.len(),
            channel_counts,
            direct_codegraph_count,
        }
    })
}

/// Fail-closed validation for MCP `resources/read` URIs: only bounded `rulite://`
/// static URIs without traversal, control bytes, whitespace, backslashes, percent
/// escapes, query strings, or fragments pass through to the static match arm.
fn validate_resource_uri(uri: &str) -> Result<(), (f64, String)> {
    if uri.is_empty() {
        return Err((-32602.0, "empty resource uri".into()));
    }
    if uri.len() > MAX_RESOURCE_URI_BYTES {
        return Err((
            -32602.0,
            format!("resource uri exceeds cap of {MAX_RESOURCE_URI_BYTES} bytes"),
        ));
    }
    if uri
        .bytes()
        .any(|b| b <= b' ' || b == 0x7f || matches!(b, b'\\' | b'%' | b'?' | b'#'))
    {
        return Err((
            -32602.0,
            format!("invalid resource uri: {}", truncate_requested_version(uri)),
        ));
    }
    let Some(rest) = uri.strip_prefix("rulite://") else {
        return Err((
            -32602.0,
            format!(
                "unsupported resource scheme: {}",
                truncate_requested_version(uri)
            ),
        ));
    };
    if rest.is_empty()
        || rest.starts_with('/')
        || rest
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        return Err((
            -32602.0,
            format!("invalid resource uri: {}", truncate_requested_version(uri)),
        ));
    }
    Ok(())
}

/// Fail-closed `annotations.readOnlyHint` classification (cf. `rul#121`).
///
/// Only tools that neither mutate persistent/session state nor write files return `true`.
/// Notably `rulite.execute` (dispatches arbitrary catalog ops), `sql_query` (executes against
/// the mutable per-session `SqlDb` bridge), `graph_ingest`/`graph_federate`/`graph_load` (mutate
/// server handle state), `graph_save`/`bp_upsert`/`bp_template` (write disk files), and any
/// unknown tool name all fail closed to `false`.
pub fn tool_read_only_hint(tool_name: &str) -> bool {
    matches!(
        tool_name,
        "rulite.search"
            | "context"
            | "describe"
            | "run_frame"
            | "run_rul"
            | "vector_search"
            | "graph_hotspots"
            | "graph_explore"
            | "graph_lookup"
            | "graph_expand"
            | "graph_blast_radius"
            | "graph_dep_impact"
            | "arcade_report"
            | "arcade_delta"
            | "arcade_analyze"
            | "arcade_guard"
            | "arcade_context"
            | "arcade_changelog"
            | "doc_search"
            | "bp_search"
    )
}

/// The MCP tool-error envelope: the message as text content with
/// `isError: true` (a tool failure, not a protocol error).
///
/// A message that carries its own code is already precise. Any other one asks
/// `diagnose` for the code and for what the caller should do next.
fn wrap_tool_error(msg: String, diagnose: impl FnOnce() -> Option<recovery::Recovery>) -> Value {
    let own_code = msg
        .strip_prefix('[')
        .and_then(|m| m.split_once(']'))
        .map(|pair| pair.0)
        .filter(|code| catalog_entry(code).is_some());
    let recovery = if own_code.is_none() { diagnose() } else { None };
    let code = own_code.unwrap_or(recovery.as_ref().map_or("RUL-H010", |r| r.code));
    let mut structured = vec![
        ("code", Value::Str(code.into())),
        ("message", Value::Str(msg.clone())),
    ];
    let mut text = msg.clone();
    if let Some(recovery) = &recovery {
        structured.push(("recovery", recovery.to_json()));
        text.push_str(&recovery.to_text());
    }
    json::obj(vec![
        ("structuredContent", json::obj(structured)),
        (
            "content",
            Value::Arr(vec![json::obj(vec![
                ("type", Value::Str("text".into())),
                ("text", Value::Str(text)),
            ])]),
        ),
        ("isError", Value::Bool(true)),
    ])
}

/// Fails closed on a meta-tool field that is not in its schema. Ignoring one would
/// run the call with defaults and report success (#468).
fn reject_unknown_fields(tool: &str, args: &Value, allowed: &[&str]) -> Result<(), String> {
    let Value::Obj(fields) = args else {
        return Err("arguments must be an object".to_string());
    };
    match fields.iter().find(|(k, _)| !allowed.contains(&k.as_str())) {
        Some((k, _)) => Err(format!(
            "unknown argument {k:?} for tool {tool:?} (allowed: {})",
            allowed.join(", ")
        )),
        None => Ok(()),
    }
}

/// Base `tools/list`: the two meta-tools (`rulite.search` and `rulite.execute`).
fn meta_tool_defs() -> Vec<Value> {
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
            (
                "annotations",
                json::obj(vec![(
                    "readOnlyHint",
                    Value::Bool(tool_read_only_hint(name)),
                )]),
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
    vec![
        tool(
            "rulite.search",
            "Search the rulite operation catalog (built-in channels: core, sql, vector, graph, doc; plus one channel per loaded external snapshot pack, issue #141). Returns ranked operations with one-line descriptions and argument schemas; an empty query returns the full catalog. Run an operation with rulite.execute.",
            vec![
                ("query", str_prop("free-text query over operation names and descriptions; empty string = full catalog")),
                ("channel", str_prop("restrict to one channel (see the catalog for the full list, including pack channels)")),
                ("limit", num_prop("max results (default 32, cap 32)")),
            ],
            vec!["query"],
        ),
        tool(
            "rulite.execute",
            "Execute one operation from the rulite catalog by name (see rulite.search). Arguments are validated against the operation's schema before dispatch.",
            vec![
                ("op", str_prop("operation name from rulite.search")),
                (
                    "arguments",
                    json::obj(vec![
                        ("type", Value::Str("object".into())),
                        ("description", Value::Str("arguments for the operation, per its catalog schema".into())),
                    ]),
                ),
            ],
            vec!["op"],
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
                "approximate shapes are not served by the run_frame operation (exact-only path)"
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
        Query::MultiFilterAgg { preds, .. } if preds.is_empty() => {
            Err("empty MultiFilterAgg predicate list is not supported by run_frame".to_string())
        }
        Query::FilterReduce { .. } | Query::MultiFilterAgg { .. } => {
            Ok(opt(engine.filter_reduce(q)))
        }
        Query::MinMaxAll { value_col, max } => Ok(opt(engine.minmax_all(*value_col, *max))),
        Query::AvgAll { value_col } => Ok(opt(engine.avg_all(*value_col))),
        Query::CountDistinct { col } => Ok(json::num(engine.count_distinct(*col) as f64)),
        Query::GroupMulti { group_cols } => {
            // Deduplicate in first-appearance order before calling `group_by_multi`
            // so duplicate wire frames cannot trigger O(MAX_FRAMES_PER_CALL * rows) DoS.
            let mut dedup_cols = Vec::with_capacity(group_cols.len().min(COLUMN_NAMES.len()));
            for &c in group_cols {
                if !dedup_cols.contains(&c) {
                    dedup_cols.push(c);
                }
            }
            let groups: Vec<Value> = engine
                .group_by_multi(&dedup_cols)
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
            // GroupAgg, PointLookup. prepare_verified returns the
            // verified handle in exactly one of the two slots (`verify_ns == 0`).
            let (sum_p, cnt_p) = engine.prepare_verified(q, false);
            let prog = sum_p
                .or(cnt_p)
                .ok_or_else(|| format!("query shape {q:?} builds no rul program"))?;
            let inp = engine.inputs(q, None);
            Ok(json::num(run_verified_scalar(&prog, &inp)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rulite_engine::{build_program, program_to_rul, run_scalar, Pred};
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
        // .rul source for a query = decompile of its frame-built
        // program; arena columns in layout order.
        let run = |q: &Query, cols: &[&str], want: f64, label: &str| {
            let (s, c) = build_program(ds.n, q, false);
            let prog = s.or(c).expect("program");
            let src = program_to_rul(&prog);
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
            .run_rul("this is not rul $$$", &["amount".into()])
            .is_err());
        // non-CAP_NONE rul source (cap directive flipped to CAP_FS_READ)
        let ds = srv.engine().dataset();
        let (p, _) = build_program(ds.n, &Query::SumAll { value_col: 2 }, false);
        let src = program_to_rul(&p.unwrap());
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
        let deep = format!("{}{}", "[".repeat(5_000), "]".repeat(5_000));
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

        // F5: mistyped `columns` is an explicit argument error
        // (now raised by the catalog schema validator on the
        // execute path, same message shape).
        let bad = call(
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"rulite.execute","arguments":{"op":"run_rul","arguments":{"source":"x","columns":[1,2]}}}}"#,
        );
        let sc = bad.get("result").unwrap();
        assert_eq!(sc.get("isError"), Some(&Value::Bool(true)));
        let text = sc.get("content").and_then(Value::as_arr).unwrap()[0]
            .get("text")
            .and_then(Value::as_str)
            .unwrap()
            .to_string();
        assert!(text.contains("columns[0]"), "{text}");
        let bad2 = call(
            r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"rulite.execute","arguments":{"op":"run_rul","arguments":{"source":"x","columns":"amount"}}}}"#,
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
        // exactly the two meta-tools, nothing else
        let tool_names: Vec<&str> = tools
            .iter()
            .map(|t| t.get("name").and_then(Value::as_str).unwrap())
            .collect();
        assert_eq!(tool_names, ["rulite.search", "rulite.execute"]);
        // search with an empty query returns the full catalog
        let s = call(
            r#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"rulite.search","arguments":{"query":""}}}"#,
        );
        let sc = s
            .get("result")
            .unwrap()
            .get("structuredContent")
            .unwrap()
            .clone();
        assert_eq!(
            sc.get("count").and_then(Value::as_f64),
            Some(catalog::catalog().len() as f64)
        );
        // search ranks an exact op name first
        let s = call(
            r#"{"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"rulite.search","arguments":{"query":"graph expand"}}}"#,
        );
        let first = s
            .get("result")
            .unwrap()
            .get("structuredContent")
            .unwrap()
            .get("results")
            .and_then(Value::as_arr)
            .unwrap()[0]
            .get("name")
            .and_then(Value::as_str)
            .unwrap()
            .to_string();
        assert_eq!(first, "graph_expand");
        // execute with an unknown op is a clean tool error
        let bad_op = call(
            r#"{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"rulite.execute","arguments":{"op":"nope","arguments":{}}}}"#,
        );
        assert_eq!(
            bad_op.get("result").unwrap().get("isError"),
            Some(&Value::Bool(true))
        );
        // the old typed tool names are gone: unknown tool error
        let gone = call(
            r#"{"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"rulite.describe","arguments":{}}}"#,
        );
        assert!(gone.get("error").is_some());
        // describe over the wire, via execute
        let d = call(
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"rulite.execute","arguments":{"op":"describe","arguments":{}}}}"#,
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
        // run_frame over the wire (search -> execute) == oracle
        let ds = srv.engine().dataset();
        let (qs, _) = q1();
        let req = json::obj(vec![
            ("jsonrpc", Value::Str("2.0".into())),
            ("id", json::num(4.0)),
            ("method", Value::Str("tools/call".into())),
            (
                "params",
                json::obj(vec![
                    ("name", Value::Str("rulite.execute".into())),
                    (
                        "arguments",
                        json::obj(vec![
                            ("op", Value::Str("run_frame".into())),
                            (
                                "arguments",
                                json::obj(vec![("frames_b64", Value::Str(frames_b64(&qs)))]),
                            ),
                        ]),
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
            r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"rulite.execute","arguments":{"op":"run_frame","arguments":{"frames_b64":"%%%"}}}}"#,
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

fn catalog_entry(code: &str) -> Option<&'static [&'static str; 4]> {
    use std::{collections::HashMap, sync::OnceLock};
    static INDEX: OnceLock<HashMap<&str, [&str; 4]>> = OnceLock::new();
    INDEX
        .get_or_init(|| {
            rulite_engine::ERROR_CATALOG
                .lines()
                .map(|line| {
                    let (id, row) = line.split_once('|').unwrap();
                    (id, row.split('|').collect::<Vec<_>>().try_into().unwrap())
                })
                .collect()
        })
        .get(code)
}

/// State examples illustrate the contract. Only the tested source pair is a repair.
pub fn explain(code: &str) -> Option<Value> {
    let &[name, cause, bad, good] = catalog_entry(code)?;
    let repair = if code == "RUL-H001" {
        let source = include_str!("../SKILL.md")
            .split_once("```rul\n")?
            .1
            .split_once("```")?
            .0;
        json::obj(vec![
            ("before", Value::Str(source.replace("cap 0x0", "cap 0x1"))),
            ("after", Value::Str(source.into())),
        ])
    } else {
        Value::Null
    };
    Some(json::obj(vec![
        ("code", Value::Str(code.into())),
        ("description", Value::Str(name.into())),
        ("cause", Value::Str(cause.into())),
        ("invalid", Value::Str(bad.into())),
        ("valid", Value::Str(good.into())),
        ("verified_repair", repair),
    ]))
}

#[test]
fn metadata_does_not_materialize_the_demo() {
    let s = McpServer::new(8);
    let description = s.describe();
    let _ = s
        .handle(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#)
        .unwrap();
    assert!(s.engine.get().is_none());
    assert_eq!(s.engine().dataset().amount.iter().sum::<f64>(), 42668.);
    assert!(std::ptr::eq(s.engine(), s.engine()));
    assert_eq!(s.describe(), description);
}
