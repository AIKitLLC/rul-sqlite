//! Operation catalog + dispatch — the search/execute meta-tool
//! surface (owner decision 2026-12-10: ONE MCP tool shape across
//! AI Kit — Studio MCP v2's `studio_search` / `studio_execute`,
//! rul-mcp-wasm's `functions.search` / `functions.execute`, and
//! now `rulite.search` / `rulite.execute` here).
//!
//! `tools/list` exposes exactly TWO tools. Everything the server
//! offers is a catalog entry in this module: op name, channel
//! (`core` | `sql` | `vector` | `graph`), a one-line description,
//! and the argument schema. `rulite.search` ranks entries for a
//! query; `rulite.execute` validates the caller's arguments
//! against the entry's schema — strictly, the F5 discipline:
//! unknown arguments, missing required arguments and wrong types
//! are explicit errors, never silent defaults — and then
//! dispatches to the SAME handler the old typed tool called.
//!
//! Module boundary: the channel handlers (`channels::{sql,
//! vector, graph}` and the core handlers on `McpServer`) keep
//! their behaviour and their modules; only their EXPOSURE changes,
//! and it changes here, in this one module. Channels never learn
//! that the catalog exists.

use rulite_index::VectorMetric;

use crate::channels;
use crate::json;
use crate::json::Value;
use crate::McpServer;

/// The channels an operation can belong to.
pub const CHANNELS: [&str; 5] = ["core", "sql", "vector", "graph", "doc"];

/// Core codegraph operations exposed directly alongside `rulite.search` /
/// `rulite.execute` when `--expose-direct-tools` is enabled (#234 P1-3).
pub const DIRECT_CODEGRAPH_OPS: [&str; 11] = [
    "graph_ingest",
    "graph_explore",
    "graph_lookup",
    "graph_expand",
    "graph_blast_radius",
    "graph_hotspots",
    "arcade_report",
    "arcade_delta",
    "arcade_analyze",
    "arcade_guard",
    "arcade_context",
];

/// Opt-in direct tool exposure mode for `tools/list` and `tools/call` (#234 P1-3).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DirectToolsMode {
    /// Default: expose ONLY the two meta-tools (`rulite.search`, `rulite.execute`).
    #[default]
    Off,
    /// Expose [`DIRECT_CODEGRAPH_OPS`] directly alongside the two meta-tools.
    Codegraph,
    /// Expose every built-in catalog operation directly alongside the two meta-tools.
    All,
}

impl DirectToolsMode {
    pub fn parse_flag(value: &str) -> Result<Self, String> {
        match value.trim().to_ascii_lowercase().as_str() {
            "" | "0" | "false" | "off" | "none" => Ok(Self::Off),
            "1" | "true" | "codegraph" | "graph" => Ok(Self::Codegraph),
            "all" => Ok(Self::All),
            other => Err(format!(
                "invalid --expose-direct-tools mode {other:?} (expected off|codegraph|all)"
            )),
        }
    }

    pub fn allows_direct(self, op_name: &str) -> bool {
        match self {
            Self::Off => false,
            Self::Codegraph => DIRECT_CODEGRAPH_OPS.contains(&op_name),
            Self::All => catalog().iter().any(|op| op.name == op_name),
        }
    }

    pub fn direct_ops(self) -> Vec<OpDef> {
        match self {
            Self::Off => Vec::new(),
            Self::Codegraph => catalog()
                .into_iter()
                .filter(|op| DIRECT_CODEGRAPH_OPS.contains(&op.name))
                .collect(),
            Self::All => catalog(),
        }
    }
}

/// Upper bound on `rulite.search` results per call (the catalog
/// is small; the cap keeps the meta-tool contract bounded as the
/// catalog grows).
pub const MAX_SEARCH_RESULTS: usize = 32;

/// One catalog operation: the unit `rulite.search` returns and
/// `rulite.execute` dispatches on.
#[derive(Clone)]
pub struct OpDef {
    pub name: &'static str,
    pub channel: &'static str,
    pub description: &'static str,
    /// JSON-schema `properties` of the arguments object.
    pub properties: Vec<(&'static str, Value)>,
    pub required: &'static [&'static str],
}

impl OpDef {
    /// The arguments JSON schema (same shape the typed tools used
    /// to publish as their `inputSchema`).
    pub fn schema(&self) -> Value {
        json::obj(vec![
            ("type", Value::Str("object".into())),
            (
                "properties",
                Value::Obj(
                    self.properties
                        .iter()
                        .map(|(k, v)| (k.to_string(), v.clone()))
                        .collect(),
                ),
            ),
            (
                "required",
                Value::Arr(
                    self.required
                        .iter()
                        .map(|r| Value::Str(r.to_string()))
                        .collect(),
                ),
            ),
        ])
    }

    /// The `rulite.search` result entry for this operation.
    pub fn entry_json(&self) -> Value {
        json::obj(vec![
            ("name", Value::Str(self.name.to_string())),
            ("channel", Value::Str(self.channel.to_string())),
            ("description", Value::Str(self.description.to_string())),
            ("input_schema", self.schema()),
        ])
    }
}

// ---------------------------------------------------------------------
// Schema property builders (the JSON-schema-lite dialect the typed
// tools already published).
// ---------------------------------------------------------------------

fn str_prop(desc: &str) -> Value {
    json::obj(vec![
        ("type", Value::Str("string".into())),
        ("description", Value::Str(desc.to_string())),
    ])
}

fn num_prop(desc: &str) -> Value {
    json::obj(vec![
        ("type", Value::Str("number".into())),
        ("description", Value::Str(desc.to_string())),
    ])
}

fn bool_prop(desc: &str) -> Value {
    json::obj(vec![
        ("type", Value::Str("boolean".into())),
        ("description", Value::Str(desc.to_string())),
    ])
}

fn str_arr_prop(desc: &str) -> Value {
    json::obj(vec![
        ("type", Value::Str("array".into())),
        (
            "items",
            json::obj(vec![("type", Value::Str("string".into()))]),
        ),
        ("description", Value::Str(desc.to_string())),
    ])
}

fn num_arr_prop(desc: &str) -> Value {
    json::obj(vec![
        ("type", Value::Str("array".into())),
        (
            "items",
            json::obj(vec![("type", Value::Str("number".into()))]),
        ),
        ("description", Value::Str(desc.to_string())),
    ])
}

fn obj_arr_prop(desc: &str) -> Value {
    json::obj(vec![
        ("type", Value::Str("array".into())),
        (
            "items",
            json::obj(vec![("type", Value::Str("object".into()))]),
        ),
        ("description", Value::Str(desc.to_string())),
    ])
}

/// THE CATALOG. Every operation the server offers, grouped by
/// channel. Adding an operation = adding one entry here plus its
/// dispatch arm in [`execute`]; the meta-tools pick it up with no
/// further surface change.
pub fn catalog() -> Vec<OpDef> {
    vec![
        // ---- core frame engine ----
        OpDef {
            name: "context",
            channel:"core",
            description:"Bounded BFS digest of the demo dataset or a verified column program. One UTF-8 byte per token as a conservative bound.",
            properties:vec![("budget",num_prop("integer token limit, 0..65536")),("source",str_prop("optional .rul source"))],
            required:&["budget"],
        },
        OpDef {
            name: "describe",
            channel: "core",
            description: "Schema (table/columns) and epoch of the rulite snapshot.",
            properties: vec![],
            required: &[],
        },
        OpDef {
            name: "run_frame",
            channel: "core",
            description: "Run one exact query given as base64 of its 16-byte frame stream (crates/frames codec). Returns the scalar result + epoch.",
            properties: vec![(
                "frames_b64",
                str_prop("base64 of the concatenated 16-byte query frames"),
            )],
            required: &["frames_b64"],
        },
        OpDef {
            name: "run_rul",
            channel: "core",
            description: "Assemble, verify (CAP_NONE only) and run a rul .rul program on the snapshot. columns names the snapshot columns fed to the program arenas, in arena order.",
            properties: vec![
                ("source", str_prop("rul .rul source text")),
                ("columns", str_arr_prop("snapshot column names, one per program arena")),
            ],
            required: &["source", "columns"],
        },
        // ---- SQL channel ----
        OpDef {
            name: "sql_query",
            channel: "sql",
            description: "SQL channel: run one statement of the L3 SQL subset over the snapshot table events(id, category, amount) via rulite-sql. Returns rows / affected count.",
            properties: vec![("sql", str_prop("one SQL statement"))],
            required: &["sql"],
        },
        // ---- vector channel ----
        OpDef {
            name: "vector_search",
            channel: "vector",
            description: "Vector channel: exact nearest neighbours over an ingested graph's embedding column. Give query_text (embedded with the ingest embedding) or query_vec (128-dim). kind filters node kinds (filter-then-search); metric is cosine (default) or l2.",
            properties: vec![
                ("handle", str_prop("graph handle from the graph_ingest operation")),
                ("query_text", str_prop("free-text query (embedded like ingest)")),
                ("query_vec", num_arr_prop("raw 128-dim query vector")),
                ("k", num_prop("max neighbours (default 5, cap 100)")),
                (
                    "kind",
                    str_arr_prop("node kinds to keep: file|module|function|type|trait"),
                ),
                ("metric", str_prop("cosine (default) or l2")),
            ],
            required: &["handle"],
        },
        // ---- graph channel ----
        OpDef {
            name: "graph_ingest",
            channel: "graph",
            description: "Graph channel: ingest a repo directory (or .scip compiler index) into a code graph (rulite-codegraph). lang selects the frontend: rust (default, .rs), ts (.ts/.tsx/.js/.jsx via oxc AST), jvm/kotlin/java (.kt/.java), python/py (.py), go (.go), c (.c/.h), cpp/c++/cxx (.c/.h/.cpp/.hpp/.cc/.cxx/.cu), php (.php), alien/aln (.aln), scip (.scip compiler-resolved index), or auto (polyglot). Pass cache: true (or cache_dir) for disk-cached incremental ingest via Compact Store v3. Returns a handle naming the immutable graph + its ingest epoch.",
            properties: vec![
                ("path", str_prop("path to a repo directory or .scip file")),
                (
                    "lang",
                    str_prop(
                        "ingest frontend: rust | ts | jvm | python | go | c | cpp | php | alien | scip | auto (default rust)",
                    ),
                ),
                (
                    "cache",
                    bool_prop(
                        "optional: reuse/refresh a disk-cached Compact Store v3 snapshot keyed by file mtime/size (default false)",
                    ),
                ),
                (
                    "cache_dir",
                    str_prop(
                        "optional: explicit disk cache directory (implies cache: true); defaults outside the repo under RULITE_CACHE_DIR / ~/.cache",
                    ),
                ),
            ],
            required: &["path"],
        },
        OpDef {
            name: "graph_federate",
            channel: "graph",
            description: "Graph channel: load a rulite-codegraph.json cross-repo federation manifest (verifying optional SHA-256 store pins, namespacing per repo, and linking cross-repo symbols) into one local multi-repo handle.",
            properties: vec![(
                "manifest_path",
                str_prop("path to a rulite-codegraph.json federation manifest"),
            )],
            required: &["manifest_path"],
        },
        OpDef {
            name: "graph_save",
            channel: "graph",
            description: "Graph channel: persist an ingested code graph to a compressed rulite-store directory (atomic multi-generation swap, LZ4 .cvec/.ccol columns, line numbers, complexity, embeddings, and dictionaries) for zero-cold-start reload via graph_load.",
            properties: vec![
                ("handle", str_prop("graph handle from graph_ingest or graph_load")),
                ("store_path", str_prop("target rulite-store directory path")),
            ],
            required: &["handle", "store_path"],
        },
        OpDef {
            name: "graph_load",
            channel: "graph",
            description: "Graph channel: load a persisted code graph from a rulite-store directory (zero re-parsing, exact structural equality) and register it under a fresh handle.",
            properties: vec![
                ("store_path", str_prop("existing rulite-store directory containing a saved code graph")),
            ],
            required: &["store_path"],
        },
        OpDef {
            name: "graph_hotspots",
            channel: "graph",
            description: "Graph channel: filterable performance & structural risk hotspots ranked by the deterministic rul/perf_hotspot.rl score (fan_in + 1) * (cyclomatic + cognitive + 8 * max_loop_depth^2), enriched with declaration line, fan_out, and SCC membership.",
            properties: vec![
                ("handle", str_prop("graph handle from graph_ingest or graph_load")),
                ("min_cyclomatic", num_prop("minimum cyclomatic complexity (default 1)")),
                ("min_loop_depth", num_prop("minimum nested loop depth (default 0)")),
                ("min_fan_in", num_prop("minimum fan-in caller count (default 0)")),
                ("path_prefix", str_prop("optional file path prefix filter")),
                ("in_scc_only", bool_prop("true = only functions in a dependency cycle / self-loop (default false)")),
                ("limit", num_prop("max hotspots returned (default 20, cap 100)")),
            ],
            required: &["handle"],
        },
        OpDef {
            name: "graph_explore",
            channel: "graph",
            description: "Graph channel: unified compact single-call exploration (exact/prefix/path/substring + semantic fallback, direct callers & callees with edge kinds, optional 2-3 hop blast preview, complexity, and SCC risk) strictly bounded by budget_bytes. budget_bytes caps the text block; structuredContent.matches mirrors exactly the same budget-truncated match list (issue #454).",
            properties: vec![
                ("handle", str_prop("graph handle from graph_ingest or graph_load")),
                ("query", str_prop("symbol name, file path suffix, or natural-language query")),
                ("depth", num_prop("neighborhood depth: 1 = direct callers/callees (default), 2..=3 adds blast preview")),
                ("max_matches", num_prop("max ranked matches returned (default 5, cap 25)")),
                ("max_neighbors", num_prop("max callers/callees per match (default 8, cap 50)")),
                ("budget_bytes", num_prop("hard byte cap of the JSON text block (default 8192, range 512..=65536); structuredContent carries the same matches plus a few counters")),
                ("kind", str_arr_prop("optional node kinds filter: file|module|function|type|trait")),
            ],
            required: &["handle", "query"],
        },
        OpDef {
            name: "graph_lookup",
            channel: "graph",
            description: "Graph channel: find nodes by id, exact name, or partial name (case-insensitive substring; exact:true for exact name match). Each match carries kind, path, fan_in, fan_out, and (for function nodes) cyclomatic, cognitive, max_loop_depth, loc. At most 100 matches.",
            properties: vec![
                ("handle", str_prop("graph handle from the graph_ingest operation")),
                ("name", str_prop("node name (exact or partial)")),
                ("id", num_prop("node id")),
                (
                    "exact",
                    bool_prop("true = exact name match (default partial)"),
                ),
            ],
            required: &["handle"],
        },
        OpDef {
            name: "graph_expand",
            channel: "graph",
            description: "Graph channel: BFS expansion from seed node ids over an ingested graph (Rul port), both edge directions, up to hops (default 1, cap 16), optionally restricted to edge_kinds.",
            properties: vec![
                ("handle", str_prop("graph handle from the graph_ingest operation")),
                ("seeds", num_arr_prop("seed node ids")),
                ("hops", num_prop("expansion hops (default 1, cap 16)")),
                (
                    "edge_kinds",
                    str_arr_prop("edge kinds to follow: calls|imports|uses|inherits"),
                ),
            ],
            required: &["handle", "seeds"],
        },
        OpDef {
            name: "graph_blast_radius",
            channel: "graph",
            description: "Graph channel hybrid: text query -> k semantic seed nodes (Rul nearest) -> BFS expansion hops deep (Rul port), in one call against one graph epoch.",
            properties: vec![
                ("handle", str_prop("graph handle from the graph_ingest operation")),
                ("query_text", str_prop("free-text semantic query")),
                ("k", num_prop("seed count (default 5, cap 100)")),
                ("hops", num_prop("expansion hops (default 2, cap 16)")),
            ],
            required: &["handle", "query_text"],
        },
        OpDef {
            name: "graph_dep_impact",
            channel: "graph",
            description: "Graph channel: impact of an external package (bump/remove/replace) — exact direct usage lines (path:line, per-language import rule: Rust X::, TS/JS from 'X', Python import X, Go import path, Java import X., C #include <X, PHP use X\\) plus every upstream file reaching them through incoming edges within hops, rolled up per module. Use before dependency upgrades.",
            properties: vec![
                ("handle", str_prop("graph handle from the graph_ingest operation")),
                ("name", str_prop("package / crate / module name, e.g. rusqlite, zod, numpy")),
                ("hops", num_prop("reverse dependent hops (default 2, cap 16)")),
            ],
            required: &["handle", "name"],
        },
        OpDef {
            name: "arcade_report",
            channel: "graph",
            description: "Graph channel: the ARCADE metrics report (fan-in/out, per-function complexity, perf_hotspots, module coupling, SCC, stats + complexity + provenance blocks) for an ingested graph, computed by the Rul port. mode=summary returns headline blocks + top-50 fans + perf_hotspots (compact). Text content is the byte-canonical report JSON.",
            properties: vec![
                ("handle", str_prop("graph handle from the graph_ingest operation")),
                (
                    "mode",
                    str_prop("full (default, byte-canonical) or summary (headline blocks + top-50 fans)"),
                ),
            ],
            required: &["handle"],
        },
        OpDef {
            name: "arcade_delta",
            channel: "graph",
            description: "Graph channel: the ARCADE delta between two ingested graphs (base/head handles) — only changed metrics: summary counters, added/removed nodes, fan movers, complexity_movers, coupling/module changes, added/removed SCCs. Text content is the delta JSON.",
            properties: vec![
                ("base", str_prop("base graph handle from the graph_ingest operation")),
                ("head", str_prop("head graph handle from the graph_ingest operation")),
            ],
            required: &["base", "head"],
        },
        OpDef {
            name: "arcade_analyze",
            channel: "graph",
            description: "ARCADE Agent full analysis: architecture recovery (pkg|wca|acdc|arc|limbo), architectural smells (cycles, concern overload, scattered functionality, link overload, unused interface), RCI/TurboMQ/BasicMQ/connectivity, and BalancedArchitectureScore with score_drivers.",
            properties: vec![
                ("handle", str_prop("handle from graph_ingest")),
                (
                    "algorithm",
                    str_prop("recovery algorithm: pkg (default) | wca | acdc | arc | limbo"),
                ),
                ("k", num_prop("optional target component count (1..=256)")),
            ],
            required: &["handle"],
        },
        OpDef {
            name: "arcade_guard",
            channel: "graph",
            description: "ARCADE Agent spec conformance and pre-edit guardrails: init_spec (layered|hexagonal|clean|mvc), check (PASS/WARN/FAIL + violations), preview_impact (cycle + spec check before adding an import), propose_placement, and remediate.",
            properties: vec![
                ("handle", str_prop("handle from graph_ingest")),
                (
                    "action",
                    str_prop("init_spec | check | preview_impact | propose_placement | remediate"),
                ),
                (
                    "style",
                    str_prop("layered (default) | hexagonal | clean | mvc"),
                ),
                (
                    "algorithm",
                    str_prop("recovery algorithm: pkg (default) | wca | acdc | arc | limbo"),
                ),
                ("from", str_prop("source component (for preview_impact)")),
                ("to", str_prop("target component (for preview_impact)")),
                (
                    "deps",
                    str_arr_prop("target component or symbol names (for propose_placement)"),
                ),
            ],
            required: &["handle", "action"],
        },
        OpDef {
            name: "arcade_context",
            channel: "graph",
            description: "ARCADE Agent task-shaped context and exporters: dependency_cone (upstream|downstream|both), diff_impact, context_for_task, api_surface, explain_component, and export (dot|mermaid|rsf).",
            properties: vec![
                ("handle", str_prop("handle from graph_ingest")),
                (
                    "action",
                    str_prop("dependency_cone | diff_impact | context_for_task | api_surface | explain_component | export"),
                ),
                (
                    "algorithm",
                    str_prop("recovery algorithm: pkg (default) | wca | acdc | arc | limbo"),
                ),
                ("seeds", num_arr_prop("seed node ids (for dependency_cone)")),
                (
                    "direction",
                    str_prop("upstream | downstream | both (default both)"),
                ),
                ("hops", num_prop("max depth (default 2, cap 16)")),
                (
                    "paths",
                    str_arr_prop("changed file paths (for diff_impact)"),
                ),
                (
                    "query_text",
                    str_prop("natural-language task query (for context_for_task)"),
                ),
                ("max_files", num_prop("max ranked files (default 10, cap 100)")),
                (
                    "component",
                    str_prop("component name (for api_surface or explain_component)"),
                ),
                ("format", str_prop("dot | mermaid (default) | rsf (for export)")),
            ],
            required: &["handle", "action"],
        },
        OpDef {
            name: "arcade_changelog",
            channel: "graph",
            description: "ARCADE Agent architectural changelog between base and head handles: added/removed/renamed components (Jaccard matching) plus RCI, TurboMQ, BasicMQ, BalancedArchitectureScore, and smell count deltas.",
            properties: vec![
                ("base", str_prop("base handle from graph_ingest")),
                ("head", str_prop("head handle from graph_ingest")),
                (
                    "algorithm",
                    str_prop("recovery algorithm: pkg (default) | wca | acdc | arc | limbo"),
                ),
            ],
            required: &["base", "head"],
        },
        // ---- doc channel ----
        OpDef {
            name: "doc_ingest",
            channel: "doc",
            description: "Doc channel: ingest documents (id, kind, title, body, meta, optional 128-dim embedding) into F9 compressed FTS + Rul BM25 + F2 exact vector index. Returns an immutable doc handle.",
            properties: vec![(
                "docs",
                obj_arr_prop("array of document objects ({id, title, kind?, body?, meta?, embedding?})"),
            )],
            required: &["docs"],
        },
        OpDef {
            name: "doc_search",
            channel: "doc",
            description: "Doc channel: retrieve top-k matching documents by 3-way hybrid RRF (BM25 + F9 FTS All + F2 vector), bm25, fts_all, fts_any, fts_phrase, or exact vector search, with optional kind filter.",
            properties: vec![
                ("handle", str_prop("doc handle from doc_ingest")),
                ("query", str_prop("free-text query")),
                ("k", num_prop("max hits (default 5, cap 100)")),
                (
                    "mode",
                    str_prop("hybrid (default) | bm25 | fts_all | fts_any | fts_phrase | vector"),
                ),
                ("kind", str_arr_prop("optional doc kind filter")),
            ],
            required: &["handle", "query"],
        },
        OpDef {
            name: "bp_search",
            channel: "doc",
            description: "Doc channel: retrieve merged built-in 20-vital best practices and external user overlay rules by hybrid RRF, bm25, fts_all, fts_any, or vector search with level, axis, vital_id, tags, and source filters.",
            properties: vec![
                ("query", str_prop("optional free-text query (empty returns matching entries in id order)")),
                ("k", num_prop("max hits (default 8, cap 100)")),
                ("mode", str_prop("hybrid (default) | bm25 | fts_all | fts_any | vector")),
                ("level", str_prop("optional level filter: L1 | L2 | L3 | L4")),
                ("axis", str_prop("optional axis filter: Arch | Goals | SKY | Gates | Rules | Sec | WHY")),
                ("vital_id", str_prop("optional vital ID filter, e.g. V05 or V14")),
                ("tags", str_arr_prop("optional tag filter (all listed tags must match)")),
                ("source", str_prop("optional source filter: builtin | user | override")),
                ("include_disabled", bool_prop("include disabled entries (default false)")),
                ("overlay_path", str_prop("optional explicit path to external JSON overlay")),
            ],
            required: &[],
        },
        OpDef {
            name: "bp_upsert",
            channel: "doc",
            description: "Doc channel: add a custom rule, override or extend a built-in vital best practice, toggle disabled status, or record outcome counters in the external JSON overlay template.",
            properties: vec![
                ("id", str_prop("entry ID matching [A-Za-z0-9._-]{2,128}")),
                ("title", str_prop("short title (required for new user entries)")),
                ("rule", str_prop("actionable rule text (required for new user entries; safety-filtered)")),
                ("rationale", str_prop("optional explanation of why the rule matters")),
                ("level", str_prop("optional level: L1 | L2 | L3 | L4")),
                ("axis", str_prop("optional axis: Arch | Goals | SKY | Gates | Rules | Sec | WHY")),
                ("vital_ids", str_arr_prop("optional vital IDs to attach/merge")),
                ("tags", str_arr_prop("optional tags to attach/merge")),
                ("evidence", str_prop("optional PR/benchmark/log evidence string")),
                ("applied_delta", num_prop("optional increment for applied_count (0..=1000)")),
                ("success_delta", num_prop("optional increment for success_count (0..=1000)")),
                ("disabled", bool_prop("optional disable/re-enable toggle")),
                ("overlay_path", str_prop("optional explicit path to external JSON overlay")),
            ],
            required: &["id"],
        },
        OpDef {
            name: "bp_template",
            channel: "doc",
            description: "Doc channel: inspect or initialize the external best-practices JSON overlay template without overwriting existing user changes.",
            properties: vec![
                ("init", bool_prop("create starter overlay file if missing (default false)")),
                ("include_builtins", bool_prop("include full built-in entries list (default false)")),
                ("overlay_path", str_prop("optional explicit path to external JSON overlay")),
            ],
            required: &[],
        },
    ]
}

// Only built-in schemas are shared. Pack operations belong to each server.
fn builtins() -> &'static [OpDef] {
    static OPS: std::sync::OnceLock<Vec<OpDef>> = std::sync::OnceLock::new();
    OPS.get_or_init(catalog)
}

fn builtin(name: &str) -> Option<&'static OpDef> {
    builtins().iter().find(|op| op.name == name)
}

pub fn find_op(name: &str) -> Option<OpDef> {
    builtin(name).cloned()
}

/// One searchable catalog entry: the unit the ranking below
/// works on. Built-in operations produce these from their
/// `OpDef`; dynamic operations (external snapshot packs,
/// issue #141 — see `crate::packs`) produce them directly.
pub struct SearchItem {
    pub name: String,
    pub channel: String,
    pub description: String,
    pub entry: Value,
}

fn static_items() -> Vec<SearchItem> {
    builtins()
        .iter()
        .map(|op| SearchItem {
            name: op.name.to_string(),
            channel: op.channel.to_string(),
            description: op.description.to_string(),
            entry: op.entry_json(),
        })
        .collect()
}

// ---------------------------------------------------------------------
// Search: deterministic ranking — exact name match first, then
// name-prefix, then name-token prefix, then description token
// overlap (descending); stable tiebreak by op name. Same spirit
// as rul-mcp-wasm's functions.search ranking.
// ---------------------------------------------------------------------

fn tokenize(s: &str) -> Vec<String> {
    s.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .collect()
}

/// 0 = exact name, 1 = name starts with the query, 2 = every query
/// token prefixes some name token, 3 = no name match.
fn name_rank(name: &str, q: &str, qtoks: &[String]) -> usize {
    if name == q {
        0
    } else if !q.is_empty() && name.starts_with(q) {
        1
    } else if !qtoks.is_empty() {
        let ntoks = tokenize(name);
        if qtoks
            .iter()
            .all(|t| ntoks.iter().any(|n| n.starts_with(t.as_str())))
        {
            2
        } else {
            3
        }
    } else {
        3
    }
}

/// Distinct query tokens that appear as whole tokens in the
/// item's description.
fn desc_overlap(item: &SearchItem, qtoks: &[String]) -> usize {
    let dtoks = tokenize(&item.description);
    qtoks.iter().filter(|t| dtoks.contains(t)).count()
}

/// Ranked catalog entries for `query` over `items`. An empty
/// (or whitespace-only) query returns the full set in name
/// order. A non-empty query drops operations with no name
/// match and no description overlap. `valid_channels` is the
/// channel vocabulary the channel filter is checked against
/// (the built-ins, plus any pack channels when packs are
/// loaded).
fn rank_items(
    items: Vec<SearchItem>,
    query: &str,
    channel: Option<&str>,
    limit: usize,
    valid_channels: &[String],
) -> Result<Vec<Value>, String> {
    if let Some(c) = channel {
        if !valid_channels.iter().any(|v| v == c) {
            return Err(format!(
                "unknown channel {c:?} ({})",
                valid_channels.join("|")
            ));
        }
    }
    let limit = limit.min(MAX_SEARCH_RESULTS);
    let q = query.trim().to_lowercase();
    let qtoks = tokenize(&q);
    let mut scored: Vec<(usize, usize, SearchItem)> = Vec::new();
    for item in items {
        if let Some(c) = channel {
            if item.channel != c {
                continue;
            }
        }
        if q.is_empty() {
            scored.push((0, 0, item));
            continue;
        }
        let rank = name_rank(&item.name, &q, &qtoks);
        let overlap = desc_overlap(&item, &qtoks);
        if rank == 3 && overlap == 0 {
            continue;
        }
        scored.push((rank, overlap, item));
    }
    scored.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then(b.1.cmp(&a.1))
            .then(a.2.name.cmp(&b.2.name))
    });
    scored.truncate(limit);
    Ok(scored.into_iter().map(|(_, _, item)| item.entry).collect())
}

/// Ranked entries over the built-in catalog only.
pub fn search(query: &str, channel: Option<&str>, limit: usize) -> Result<Vec<Value>, String> {
    rank_items(
        static_items(),
        query,
        channel,
        limit,
        &CHANNELS.iter().map(|c| c.to_string()).collect::<Vec<_>>(),
    )
}

/// Ranked entries over the built-in catalog PLUS the dynamic
/// operations of the server's loaded external snapshots
/// (issue #141): pack describes/lookups and the pack
/// catalogs' declared operations become searchable next to
/// the built-ins, ranked by the same rules.
pub fn search_server(
    server: &McpServer,
    query: &str,
    channel: Option<&str>,
    limit: usize,
) -> Result<Vec<Value>, String> {
    let mut items = static_items();
    items.extend(server.pack_search_items());
    let mut channels: Vec<String> = CHANNELS.iter().map(|c| c.to_string()).collect();
    for c in server.pack_channels() {
        if !channels.contains(&c) {
            channels.push(c);
        }
    }
    rank_items(items, query, channel, limit, &channels)
}

// ---------------------------------------------------------------------
// Argument validation against the catalog schema (F5 discipline).
// ---------------------------------------------------------------------

pub fn validate_args(op: &OpDef, args: &Value) -> Result<(), String> {
    let props: Vec<(&str, &Value)> = op.properties.iter().map(|(n, v)| (*n, v)).collect();
    validate_parts(op.name, &props, op.required, args)
}

/// The shared F5 validator, over borrowed property/required
/// slices — used by the built-in catalog (via
/// [`validate_args`]) and by the dynamic pack operations
/// (issue #141, `crate::packs`), so both surfaces enforce
/// the exact same discipline and message shapes.
pub fn validate_parts(
    op_name: &str,
    properties: &[(&str, &Value)],
    required: &[&str],
    args: &Value,
) -> Result<(), String> {
    let obj = match args {
        Value::Obj(m) => m,
        _ => return Err("arguments must be an object".to_string()),
    };
    for (k, _) in obj {
        if !properties.iter().any(|(n, _)| n == k) {
            return Err(format!(
                "unknown argument {k:?} for op {op_name:?} (see rulite.search)"
            ));
        }
    }
    for r in required {
        if args.get(r).is_none() {
            return Err(format!("missing required argument {r} for op {op_name:?}"));
        }
    }
    for (k, v) in obj {
        let (_, schema) = properties
            .iter()
            .find(|(n, _)| n == k)
            .expect("checked above");
        check_type(k, schema, v)?;
    }
    Ok(())
}

fn check_type(key: &str, schema: &Value, v: &Value) -> Result<(), String> {
    match schema.get("type").and_then(Value::as_str) {
        Some("string") => {
            if v.as_str().is_none() {
                return Err(format!("argument {key} must be a string"));
            }
        }
        Some("number") => match v {
            Value::Num(n) if n.is_finite() => {}
            _ => return Err(format!("argument {key} must be a number")),
        },
        Some("boolean") => {
            if !matches!(v, Value::Bool(_)) {
                return Err(format!("argument {key} must be a boolean"));
            }
        }
        Some("array") => {
            let items = schema.get("items");
            let item_ty = items
                .and_then(|i| i.get("type"))
                .and_then(Value::as_str)
                .unwrap_or("");
            match v {
                Value::Arr(a) => {
                    for (i, el) in a.iter().enumerate() {
                        let ok = match item_ty {
                            "string" => el.as_str().is_some(),
                            "number" => {
                                matches!(el, Value::Num(n) if n.is_finite())
                            }
                            "object" => matches!(el, Value::Obj(_)),
                            _ => true,
                        };
                        if !ok {
                            return Err(format!("argument {key}[{i}] must be a {item_ty}"));
                        }
                    }
                }
                _ => return Err(format!("argument {key} must be an array")),
            }
        }
        Some("object") if !matches!(v, Value::Obj(_)) => {
            return Err(format!("argument {key} must be an object"));
        }
        _ => {}
    }
    Ok(())
}

// ---------------------------------------------------------------------
// Dispatch: op name + validated arguments -> the existing handler.
// ---------------------------------------------------------------------

/// What a dispatched operation returns: a normal JSON payload
/// (wrapped as stringified text + structuredContent by the
/// caller), or verbatim text content (the ARCADE report, whose
/// text form is the byte-canonical report JSON).
#[derive(Debug)]
pub enum Dispatch {
    Payload(Value),
    Verbatim { text: String, structured: Value },
}

pub fn execute(server: &McpServer, op_name: &str, args: &Value) -> Result<Dispatch, String> {
    let op = match builtin(op_name) {
        Some(op) => op,
        // Not a built-in: maybe a dynamic operation of a
        // loaded external snapshot (issue #141). The server
        // owns that dispatch (validation included).
        None => {
            return match server.execute_dyn(op_name, args) {
                Some(r) => r,
                None => Err(format!(
                    "unknown op {op_name:?} (use rulite.search to list operations)"
                )),
            }
        }
    };
    validate_args(op, args)?;
    let payload = |v: Value| Dispatch::Payload(v);
    Ok(match op.name {
        "context" => payload(server.context(
            channels::arg_usize(args, "budget", 0, 65536)?,
            args.get("source").and_then(Value::as_str),
        )?),
        "describe" => payload(server.describe()),
        "run_frame" => payload(server.run_frame(channels::arg_str(args, "frames_b64")?)?),
        "run_rul" => {
            let source = channels::arg_str(args, "source")?;
            // Validation has already proven `columns` is an array
            // of strings; collect it the same way the typed tool
            // did (its strict per-entry error is now the
            // validator's, with the same message shape).
            let columns: Vec<String> = match args.get("columns") {
                Some(Value::Arr(a)) => a
                    .iter()
                    .map(|v| v.as_str().expect("validated").to_string())
                    .collect(),
                _ => unreachable!("columns validated as a required string array"),
            };
            payload(server.run_rul(source, &columns)?)
        }
        "sql_query" => payload(server.sql_query(channels::arg_str(args, "sql")?)?),
        "graph_ingest" => {
            let path = channels::arg_str(args, "path")?;
            let lang = args.get("lang").and_then(Value::as_str).unwrap_or("rust");
            let cache_dir = args.get("cache_dir").and_then(Value::as_str);
            let use_cache = cache_dir.is_some()
                || args
                    .get("cache")
                    .and_then(|v| match v {
                        Value::Bool(b) => Some(*b),
                        _ => None,
                    })
                    .unwrap_or(false);
            if use_cache {
                payload(server.graph_ingest_cached(path, lang, cache_dir)?)
            } else {
                payload(server.graph_ingest(path, lang)?)
            }
        }
        "graph_federate" => {
            let manifest_path = channels::arg_str(args, "manifest_path")?;
            payload(server.graph_federate(manifest_path)?)
        }
        "graph_save" => {
            let handle = channels::arg_str(args, "handle")?;
            let store_path = channels::arg_str(args, "store_path")?;
            payload(server.graph_save(handle, store_path)?)
        }
        "graph_load" => {
            let store_path = channels::arg_str(args, "store_path")?;
            payload(server.graph_load(store_path)?)
        }
        "graph_hotspots" => {
            let handle = channels::arg_str(args, "handle")?;
            let min_cyclomatic =
                channels::arg_usize(args, "min_cyclomatic", 1, u16::MAX as usize)? as u16;
            let min_loop_depth =
                channels::arg_usize(args, "min_loop_depth", 0, u8::MAX as usize)? as u8;
            let min_fan_in = channels::arg_usize(args, "min_fan_in", 0, usize::MAX)?;
            let path_prefix = args.get("path_prefix").and_then(Value::as_str);
            let in_scc_only = matches!(args.get("in_scc_only"), Some(Value::Bool(true)));
            let limit = channels::arg_usize(args, "limit", 20, channels::MAX_K)?;
            payload(server.graph_hotspots(
                handle,
                min_cyclomatic,
                min_loop_depth,
                min_fan_in,
                path_prefix,
                in_scc_only,
                limit,
            )?)
        }
        "vector_search" => {
            let handle = channels::arg_str(args, "handle")?;
            let k = channels::arg_usize(args, "k", 5, channels::MAX_K)?;
            let kinds = channels::arg_node_kinds(args, "kind")?;
            let metric = match args.get("metric").and_then(Value::as_str) {
                None | Some("cosine") => VectorMetric::Cosine,
                Some("l2") => VectorMetric::L2Squared,
                Some(other) => return Err(format!("unknown metric {other:?} (cosine|l2)")),
            };
            let query = match (
                args.get("query_text").and_then(Value::as_str),
                args.get("query_vec"),
            ) {
                (Some(text), None) => rulite_codegraph::CodeGraph::embed_text(text),
                (None, Some(_)) => channels::arg_query_vec(args, "query_vec")?,
                (Some(_), Some(_)) => {
                    return Err("give exactly one of query_text / query_vec".to_string())
                }
                (None, None) => return Err("missing query_text or query_vec argument".to_string()),
            };
            payload(server.vector_search(handle, &query, k, kinds.as_deref(), metric)?)
        }
        "graph_explore" => {
            let handle = channels::arg_str(args, "handle")?;
            let query = channels::arg_str(args, "query")?;
            let depth = channels::arg_usize(
                args,
                "depth",
                1,
                rulite_codegraph::explore::MAX_EXPLORE_DEPTH,
            )?;
            let max_matches = channels::arg_usize(
                args,
                "max_matches",
                5,
                rulite_codegraph::explore::MAX_EXPLORE_MATCHES,
            )?;
            let max_neighbors = channels::arg_usize(
                args,
                "max_neighbors",
                8,
                rulite_codegraph::explore::MAX_EXPLORE_NEIGHBORS,
            )?;
            let budget_bytes = channels::arg_usize(
                args,
                "budget_bytes",
                rulite_codegraph::explore::DEFAULT_BUDGET_BYTES,
                rulite_codegraph::explore::MAX_BUDGET_BYTES,
            )?;
            if budget_bytes < rulite_codegraph::explore::MIN_BUDGET_BYTES {
                return Err(format!(
                    "argument budget_bytes must be an integer in {}..={}",
                    rulite_codegraph::explore::MIN_BUDGET_BYTES,
                    rulite_codegraph::explore::MAX_BUDGET_BYTES
                ));
            }
            let kinds = channels::arg_node_kinds(args, "kind")?;
            let (text, structured) = server.graph_explore(
                handle,
                query,
                depth,
                max_matches,
                max_neighbors,
                budget_bytes,
                kinds.as_deref(),
            )?;
            Dispatch::Verbatim { structured, text }
        }
        "graph_lookup" => {
            let handle = channels::arg_str(args, "handle")?;
            let name = args.get("name").and_then(Value::as_str);
            let exact = matches!(args.get("exact"), Some(Value::Bool(true)));
            let id = match args.get("id") {
                None => None,
                Some(Value::Num(v)) if *v >= 0.0 && v.fract() == 0.0 && *v <= u32::MAX as f64 => {
                    Some(*v as u32)
                }
                Some(_) => return Err("argument id must be a non-negative integer".to_string()),
            };
            payload(server.graph_lookup(handle, name, exact, id)?)
        }
        "graph_expand" => {
            let handle = channels::arg_str(args, "handle")?;
            let seeds = channels::arg_seed_ids(args, "seeds")?;
            let hops = channels::arg_usize(args, "hops", 1, channels::MAX_HOPS)?;
            let kinds = channels::arg_edge_kinds(args, "edge_kinds")?;
            payload(server.graph_expand(handle, &seeds, hops, kinds.as_deref())?)
        }
        "graph_blast_radius" => {
            let handle = channels::arg_str(args, "handle")?;
            let text = channels::arg_str(args, "query_text")?;
            let k = channels::arg_usize(args, "k", 5, channels::MAX_K)?;
            let hops = channels::arg_usize(args, "hops", 2, channels::MAX_HOPS)?;
            payload(server.graph_blast_radius(handle, text, k, hops)?)
        }
        "graph_dep_impact" => {
            let handle = channels::arg_str(args, "handle")?;
            let name = channels::arg_str(args, "name")?;
            let hops = channels::arg_usize(args, "hops", 2, channels::MAX_HOPS)?;
            payload(server.graph_dep_impact(handle, name, hops)?)
        }
        "arcade_report" => {
            let handle = channels::arg_str(args, "handle")?;
            let summary_mode = args.get("mode").and_then(Value::as_str) == Some("summary");
            let report = if summary_mode {
                server.arcade_report_summary(handle)?
            } else {
                server.arcade_report(handle)?
            };
            Dispatch::Verbatim {
                structured: json::obj(vec![
                    ("handle", Value::Str(handle.to_string())),
                    ("report_json", Value::Str(report.clone())),
                ]),
                text: report,
            }
        }
        "arcade_delta" => {
            let base = channels::arg_str(args, "base")?;
            let head = channels::arg_str(args, "head")?;
            let delta = server.arcade_delta(base, head)?;
            Dispatch::Verbatim {
                structured: json::obj(vec![
                    ("base", Value::Str(base.to_string())),
                    ("head", Value::Str(head.to_string())),
                    ("delta_json", Value::Str(delta.clone())),
                ]),
                text: delta,
            }
        }
        "arcade_analyze" => {
            let handle = channels::arg_str(args, "handle")?;
            let alg = args
                .get("algorithm")
                .and_then(Value::as_str)
                .unwrap_or("pkg");
            let k = match args.get("k") {
                None => None,
                Some(Value::Num(v)) if *v >= 1.0 && v.fract() == 0.0 && *v <= 256.0 => {
                    Some(*v as usize)
                }
                Some(_) => return Err("argument k must be an integer in 1..=256".to_string()),
            };
            let out = server.arcade_analyze(handle, alg, k)?;
            Dispatch::Verbatim {
                structured: json::obj(vec![
                    ("handle", Value::Str(handle.to_string())),
                    ("algorithm", Value::Str(alg.to_string())),
                    ("analysis_json", Value::Str(out.clone())),
                ]),
                text: out,
            }
        }
        "arcade_guard" => {
            let handle = channels::arg_str(args, "handle")?;
            let action = channels::arg_str(args, "action")?;
            let style = args
                .get("style")
                .and_then(Value::as_str)
                .unwrap_or("layered");
            let alg = args
                .get("algorithm")
                .and_then(Value::as_str)
                .unwrap_or("pkg");
            let from = args.get("from").and_then(Value::as_str);
            let to = args.get("to").and_then(Value::as_str);
            let deps: Vec<String> = match args.get("deps") {
                None => Vec::new(),
                Some(Value::Arr(a)) => a
                    .iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect(),
                Some(_) => return Err("argument deps must be an array of strings".to_string()),
            };
            let out = server.arcade_guard(handle, action, style, alg, from, to, &deps)?;
            Dispatch::Verbatim {
                structured: json::obj(vec![
                    ("handle", Value::Str(handle.to_string())),
                    ("action", Value::Str(action.to_string())),
                    ("result_json", Value::Str(out.clone())),
                ]),
                text: out,
            }
        }
        "arcade_context" => {
            let handle = channels::arg_str(args, "handle")?;
            let action = channels::arg_str(args, "action")?;
            let alg = args
                .get("algorithm")
                .and_then(Value::as_str)
                .unwrap_or("pkg");
            let seeds = match args.get("seeds") {
                None => Vec::new(),
                Some(_) => channels::arg_seed_ids(args, "seeds")?,
            };
            let direction = args
                .get("direction")
                .and_then(Value::as_str)
                .unwrap_or("both");
            let hops = channels::arg_usize(args, "hops", 2, channels::MAX_HOPS)?;
            let paths: Vec<String> = match args.get("paths") {
                None => Vec::new(),
                Some(Value::Arr(a)) => a
                    .iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect(),
                Some(_) => return Err("argument paths must be an array of strings".to_string()),
            };
            let query_text = args.get("query_text").and_then(Value::as_str);
            let max_files = channels::arg_usize(args, "max_files", 10, channels::MAX_K)?;
            let component = args.get("component").and_then(Value::as_str);
            let format = args
                .get("format")
                .and_then(Value::as_str)
                .unwrap_or("mermaid");
            let out = server.arcade_context(
                handle, action, alg, &seeds, direction, hops, &paths, query_text, max_files,
                component, format,
            )?;
            Dispatch::Verbatim {
                structured: json::obj(vec![
                    ("handle", Value::Str(handle.to_string())),
                    ("action", Value::Str(action.to_string())),
                    ("result", Value::Str(out.clone())),
                ]),
                text: out,
            }
        }
        "arcade_changelog" => {
            let base = channels::arg_str(args, "base")?;
            let head = channels::arg_str(args, "head")?;
            let alg = args
                .get("algorithm")
                .and_then(Value::as_str)
                .unwrap_or("pkg");
            let out = server.arcade_changelog(base, head, alg)?;
            Dispatch::Verbatim {
                structured: json::obj(vec![
                    ("base", Value::Str(base.to_string())),
                    ("head", Value::Str(head.to_string())),
                    ("changelog_json", Value::Str(out.clone())),
                ]),
                text: out,
            }
        }
        "doc_ingest" => {
            let docs = args.get("docs").expect("docs validated required");
            payload(server.doc_ingest(docs)?)
        }
        "doc_search" => {
            let handle = channels::arg_str(args, "handle")?;
            let query = channels::arg_str(args, "query")?;
            let k = channels::arg_usize(args, "k", 5, channels::MAX_K)?;
            let mode = args.get("mode").and_then(Value::as_str).unwrap_or("hybrid");
            let kinds: Option<Vec<String>> = match args.get("kind") {
                None => None,
                Some(Value::Arr(a)) => {
                    let mut out = Vec::with_capacity(a.len());
                    for (i, v) in a.iter().enumerate() {
                        let s = v.as_str().expect("validated").trim();
                        if s.is_empty() {
                            return Err(format!("argument kind[{i}] must be a non-empty string"));
                        }
                        out.push(s.to_string());
                    }
                    Some(out)
                }
                Some(_) => unreachable!("validated kind array"),
            };
            payload(server.doc_search(handle, query, k, mode, kinds.as_deref())?)
        }
        "bp_search" => payload(server.bp_search(args)?),
        "bp_upsert" => payload(server.bp_upsert(args)?),
        "bp_template" => payload(server.bp_template(args)?),
        other => unreachable!("catalog op {other} has no dispatch arm"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(results: &[Value]) -> Vec<&str> {
        results
            .iter()
            .map(|r| r.get("name").and_then(Value::as_str).unwrap())
            .collect()
    }

    #[test]
    fn search_empty_query_returns_full_catalog() {
        let all = search("", None, MAX_SEARCH_RESULTS).unwrap();
        assert_eq!(all.len(), catalog().len());
        // full catalog in name order
        let mut expect: Vec<&str> = catalog().iter().map(|op| op.name).collect();
        expect.sort_unstable();
        assert_eq!(names(&all), expect);
        // every entry carries the four documented fields
        for e in &all {
            for key in ["name", "channel", "description", "input_schema"] {
                assert!(e.get(key).is_some(), "entry missing {key}: {e:?}");
            }
        }
    }

    #[test]
    fn search_ranking_is_deterministic() {
        // exact name match first
        let r = search("run_frame", None, MAX_SEARCH_RESULTS).unwrap();
        assert_eq!(names(&r)[0], "run_frame");
        // name-prefix beats description-only matches: the four
        // graph_* ops lead (name order), then ops whose
        // description merely mentions "graph".
        let r = search("graph", None, MAX_SEARCH_RESULTS).unwrap();
        let ns = names(&r);
        assert_eq!(
            ns,
            [
                "graph_blast_radius",
                "graph_dep_impact",
                "graph_expand",
                "graph_explore",
                "graph_federate",
                "graph_hotspots",
                "graph_ingest",
                "graph_load",
                "graph_lookup",
                "graph_save",
                "arcade_delta",
                "arcade_report",
                "vector_search"
            ]
        );
        // multi-token query: all tokens prefix name tokens
        let r = search("graph expand", None, MAX_SEARCH_RESULTS).unwrap();
        assert_eq!(names(&r)[0], "graph_expand");
        // description-only match still surfaces the op, ranked by
        // overlap (arcade_report mentions both tokens, context and run_frame
        // only "byte").
        let r = search("byte-canonical", None, MAX_SEARCH_RESULTS).unwrap();
        assert_eq!(names(&r), ["arcade_report", "context", "run_frame"]);
        // no match anywhere: empty, not an error
        let r = search("zzz_no_such_thing", None, MAX_SEARCH_RESULTS).unwrap();
        assert!(r.is_empty());
        // same query twice: identical order
        let a = search("graph", None, MAX_SEARCH_RESULTS).unwrap();
        let b = search("graph", None, MAX_SEARCH_RESULTS).unwrap();
        assert_eq!(names(&a), names(&b));
    }

    #[test]
    fn search_channel_filter_and_bound() {
        let r = search("", Some("graph"), MAX_SEARCH_RESULTS).unwrap();
        assert!(r
            .iter()
            .all(|e| { e.get("channel").and_then(Value::as_str) == Some("graph") }));
        assert_eq!(r.len(), 16);
        let r = search("", Some("core"), MAX_SEARCH_RESULTS).unwrap();
        assert_eq!(r.len(), 4);
        // unknown channel is a clean error
        assert!(search("", Some("nope"), MAX_SEARCH_RESULTS).is_err());
        // limit bounds the result count
        let r = search("", None, 2).unwrap();
        assert_eq!(r.len(), 2);
    }

    #[test]
    fn owned_lookup_cannot_modify_shared_schema() {
        let mut op = find_op("run_rul").unwrap();
        let expected = op.schema();
        op.properties.clear();
        assert_ne!(op.schema(), expected);
        assert_eq!(builtin("run_rul").unwrap().schema(), expected);
        assert_eq!(find_op("run_rul").unwrap().schema(), expected);
    }

    #[test]
    fn validate_args_strictness() {
        let op = find_op("run_rul").unwrap();
        let good = json::obj(vec![
            ("source", Value::Str("x".into())),
            ("columns", Value::Arr(vec![Value::Str("amount".into())])),
        ]);
        assert!(validate_args(&op, &good).is_ok());
        // unknown argument
        let bad = json::obj(vec![
            ("source", Value::Str("x".into())),
            ("columns", Value::Arr(vec![Value::Str("amount".into())])),
            ("bogus", json::num(1.0)),
        ]);
        let e = validate_args(&op, &bad).unwrap_err();
        assert!(e.contains("unknown argument"), "{e}");
        // missing required
        let bad = json::obj(vec![("source", Value::Str("x".into()))]);
        let e = validate_args(&op, &bad).unwrap_err();
        assert!(e.contains("missing required argument columns"), "{e}");
        // wrong scalar type
        let bad = json::obj(vec![
            ("source", json::num(1.0)),
            ("columns", Value::Arr(vec![])),
        ]);
        let e = validate_args(&op, &bad).unwrap_err();
        assert!(e.contains("argument source must be a string"), "{e}");
        // wrong array item type: the F5 message shape (key[i])
        let bad = json::obj(vec![
            ("source", Value::Str("x".into())),
            ("columns", Value::Arr(vec![json::num(1.0), json::num(2.0)])),
        ]);
        let e = validate_args(&op, &bad).unwrap_err();
        assert!(e.contains("columns[0]"), "{e}");
        // arguments not an object at all
        assert!(validate_args(&op, &Value::Str("x".into())).is_err());
    }

    #[test]
    fn execute_unknown_op_is_clean_error() {
        let srv = McpServer::new(1_000);
        let e = execute(&srv, "nope", &json::obj(vec![])).unwrap_err();
        assert!(e.contains("unknown op"), "{e}");
    }
}
