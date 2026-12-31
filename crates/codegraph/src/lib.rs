//! rulite-codegraph — a code graph stored IN rulite (issue #92).
//!
//! ## Why this exists (see `docs/codegraph_arcade_adr.md`)
//!
//! ARCADE needs graph facts (calls / imports / cycles / coupling)
//! and semantic facts (which code is *about* X) from ONE snapshot.
//! The conventional stack — an external vector DB plus an external
//! graph DB — is two stores with two epochs and no way to gate the
//! combined answer for exactness. Here both facts live in one
//! rulite snapshot: nodes are rows, embeddings are an ordinary F2
//! [`VectorColumn`] beside them, edges are rows in a second table,
//! and a hybrid query is filter-then-search (exact
//! [`rulite_index::nearest_k`]) followed by a BFS expansion over
//! the edge table — all against the same ingest epoch.
//!
//! ## Schema (frame/SoA, mirroring the issue-#92 design)
//!
//! Nodes table — one row per symbol, row id == node id:
//!   `kind`  : dictionary id into [`CodeGraph::kind_dict`]
//!             (file | module | function | type | trait)
//!   `name`  : dictionary id into [`CodeGraph::name_dict`]
//!   `path`  : dictionary id into [`CodeGraph::path_dict`]
//!   `embedding` : the F2 vector column (row-major f32, dim
//!             [`EMBED_DIM`])
//!
//! Edges table — sorted by (src, kind, dst), deduplicated:
//!   `src`, `dst` : node ids
//!   `kind` : dictionary id into [`CodeGraph::edge_kind_dict`]
//!            (calls | imports | uses | inherits)
//!
//! Dictionary encoding reuses the L1 idea (strings stored once,
//! rows carry small integer ids). The dictionaries ARE the shared
//! [`rulite_columns::Dictionary`] type — since #108 P2 the graph
//! no longer keeps private string tables (the #92-era gap note in
//! the ADR is closed by that migration).
//!
//! ## Determinism
//!
//! Ingest walks files in sorted path order, collects nodes/edges
//! into sorted sets, and assigns ids in sorted order: the same
//! input tree produces bit-identical nodes, edges and embeddings
//! on every run and platform. The embedding is a deterministic
//! lexical hashing embedding (fixed dimension, fixed seed) — an
//! honest v1 placeholder behind the same column type a model
//! embedding will use later.
//!
//! ## Exactness gate
//!
//! `nearest` IS [`rulite_index::nearest_k`] (exact brute force,
//! itself gated bit-for-bit against an independent reference in
//! rulite-index). The tests in this crate additionally gate the
//! full hybrid path against a naive in-test reference (brute-force
//! kNN + BFS written from the definitions, sharing no code with
//! the production path).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};

use rulite_columns::{Dictionary, VectorColumn, VectorError};
use rulite_index::{nearest_k, NearestK, Neighbor, VectorMetric};

pub mod arcade;
pub mod atlas_export;
pub mod bm25;
mod chunks;
pub mod complexity;
pub mod conformance;
pub mod context;
pub mod delta;
pub mod dep_impact;
pub mod error_hygiene;
pub mod explore;
pub mod federate;
pub mod incremental;
pub mod ingest_alien;
pub mod ingest_auto;
pub mod ingest_c_cpp;
pub mod ingest_go;
pub mod ingest_jvm;
pub mod ingest_php;
pub mod ingest_py;
mod ingest_rust;
pub mod ingest_scip;
#[cfg(feature = "ts-ast")]
pub mod ingest_ts;
pub mod ingest_wasm;
mod lexical;
pub mod metrics;
pub mod perf_rules;
pub mod recover;
pub mod rul_host;
pub mod smells;
pub mod store_bridge;
mod tokens;
mod unit_cache;
use tokens::Tokens;

pub use arcade::{build_report, canonical_fqn, canonical_fqn_scoped, module_of_path, Report};
pub use complexity::FnComplexity;

/// Embedding dimension for v1 lexical embeddings.
pub const EMBED_DIM: usize = 128;

/// Fixed seed folded into every token hash (determinism contract).
const EMBED_SEED: u64 = 0xC0DE_6A17_0000_0092;

// ---------------------------------------------------------------------------
// Kinds (dictionary-encoded in the tables)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum NodeKind {
    File = 0,
    Module = 1,
    Function = 2,
    Type = 3,
    Trait = 4,
}

impl NodeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            NodeKind::File => "file",
            NodeKind::Module => "module",
            NodeKind::Function => "function",
            NodeKind::Type => "type",
            NodeKind::Trait => "trait",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum EdgeKind {
    Calls = 0,
    Imports = 1,
    Uses = 2,
    Inherits = 3,
}

impl EdgeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            EdgeKind::Calls => "calls",
            EdgeKind::Imports => "imports",
            EdgeKind::Uses => "uses",
            EdgeKind::Inherits => "inherits",
        }
    }
}

// ---------------------------------------------------------------------------
// Tables
// ---------------------------------------------------------------------------

/// One node row (ids are dictionary ids; resolve via the graph).
/// `line` is the 1-based declaration line in `path` (`0` for file nodes or
/// nodes without a source declaration line).
/// Complexity fields (`cyclomatic`, `cognitive`, `max_loop_depth`, `loc`) are
/// populated for `function` nodes with a body and `0` for all other nodes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Node {
    pub kind: u32,
    pub name: u32,
    pub path: u32,
    pub scope: u32,
    pub line: u32,
    pub cyclomatic: u16,
    pub cognitive: u16,
    pub max_loop_depth: u8,
    pub loc: u32,
}

/// One edge row.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Edge {
    pub src: u32,
    pub kind: u32,
    pub dst: u32,
}

/// The code graph: nodes table + edges table + vector column, one
/// ingest epoch.
#[derive(Clone, Debug, PartialEq)]
pub struct CodeGraph {
    pub kind_dict: Dictionary,
    pub name_dict: Dictionary,
    pub path_dict: Dictionary,
    pub scope_dict: Dictionary,
    pub edge_kind_dict: Dictionary,
    pub nodes: Vec<Node>,
    pub edges: Vec<Edge>,
    pub embeddings: VectorColumn,
    /// Outgoing adjacency: node -> sorted edge row range is
    /// derivable from `edges`, but BFS is the hot path, so the
    /// adjacency lists are materialised at build time (sorted,
    /// deduplicated — same order as the edge table).
    out_adj: Vec<Vec<(u32, u32)>>, // (edge_kind_id, dst)
    in_adj: Vec<Vec<(u32, u32)>>, // (edge_kind_id, src)
}

impl CodeGraph {
    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }

    pub fn edge_count(&self) -> usize {
        self.edges.len()
    }

    pub fn kind_of(&self, node: u32) -> NodeKind {
        match self
            .kind_dict
            .value(self.nodes[node as usize].kind)
            .expect("node kind id in dictionary")
        {
            "file" => NodeKind::File,
            "module" => NodeKind::Module,
            "function" => NodeKind::Function,
            "type" => NodeKind::Type,
            _ => NodeKind::Trait,
        }
    }

    pub fn name_of(&self, node: u32) -> &str {
        self.name_dict
            .value(self.nodes[node as usize].name)
            .expect("node name id in dictionary")
    }

    pub fn path_of(&self, node: u32) -> &str {
        self.path_dict
            .value(self.nodes[node as usize].path)
            .expect("node path id in dictionary")
    }

    /// Enclosing symbol scope (e.g. `impl`/class/receiver type name), or `""` for top-level nodes.
    pub fn scope_of(&self, node: u32) -> &str {
        self.scope_dict
            .value(self.nodes[node as usize].scope)
            .unwrap_or("")
    }

    /// Canonical module name derived from `node`'s path.
    pub fn module_of(&self, node: u32) -> String {
        module_of_path(self.path_of(node))
    }

    /// Canonical `(module, fqn)` identifier for `node` (#314).
    pub fn fqn_of(&self, node: u32) -> String {
        let path = self.path_of(node);
        let module = module_of_path(path);
        canonical_fqn_scoped(
            &module,
            path,
            self.kind_of(node),
            self.scope_of(node),
            self.name_of(node),
        )
    }

    /// 1-based declaration line of `node` in its file, or `0` for file/synthetic nodes.
    pub fn line_of(&self, node: u32) -> u32 {
        self.nodes[node as usize].line
    }

    /// Function-level complexity metrics of `node` (all zero for non-function nodes).
    pub fn complexity_of(&self, node: u32) -> FnComplexity {
        let n = &self.nodes[node as usize];
        FnComplexity {
            cyclomatic: n.cyclomatic,
            cognitive: n.cognitive,
            max_loop_depth: n.max_loop_depth,
            loc: n.loc,
        }
    }

    pub fn cyclomatic_of(&self, node: u32) -> u16 {
        self.nodes[node as usize].cyclomatic
    }

    pub fn cognitive_of(&self, node: u32) -> u16 {
        self.nodes[node as usize].cognitive
    }

    pub fn max_loop_depth_of(&self, node: u32) -> u8 {
        self.nodes[node as usize].max_loop_depth
    }

    pub fn loc_of(&self, node: u32) -> u32 {
        self.nodes[node as usize].loc
    }

    pub fn embedding_of(&self, node: u32) -> &[f32] {
        self.embeddings.row(node as usize)
    }

    /// Fan-in of a node: number of incoming edges (all kinds).
    pub fn fan_in(&self, node: u32) -> usize {
        self.in_adj[node as usize].len()
    }

    /// Fan-out of a node: number of outgoing edges (all kinds).
    pub fn fan_out(&self, node: u32) -> usize {
        self.out_adj[node as usize].len()
    }

    /// Outgoing adjacency slice `(edge_kind_id, dst_node_id)` in canonical order.
    pub fn outgoing(&self, node: u32) -> &[(u32, u32)] {
        &self.out_adj[node as usize]
    }

    /// Incoming adjacency slice `(edge_kind_id, src_node_id)` in canonical order.
    pub fn incoming(&self, node: u32) -> &[(u32, u32)] {
        &self.in_adj[node as usize]
    }

    /// Resolve an interned edge kind id to its canonical label.
    pub fn edge_kind_name(&self, kind_id: u32) -> &str {
        self.edge_kind_dict.value(kind_id).unwrap_or("uses")
    }

    pub fn count_kind(&self, kind: NodeKind) -> usize {
        let Some(target) = self.kind_dict.code(kind.as_str()) else {
            return 0;
        };
        self.nodes.iter().filter(|n| n.kind == target).count()
    }

    // -----------------------------------------------------------------------
    // Hybrid query — the differentiator: one epoch, filter-then-search,
    // then graph expansion.
    // -----------------------------------------------------------------------

    /// Exact nearest neighbours over the embedding column.
    ///
    /// This is a thin wrap of [`rulite_index::nearest_k`]: the
    /// kind filter becomes the F2 `filter` row selection, so
    /// distances are computed ONLY over rows of the requested
    /// kinds (filter-then-search, the F2/F5 composition). Metric
    /// defaults to cosine (embeddings are L2-normalised at ingest).
    pub fn nearest(
        &self,
        query: &[f32],
        k: usize,
        kind_filter: Option<&[NodeKind]>,
    ) -> Result<Vec<Neighbor>, VectorError> {
        self.nearest_with_metric(query, k, kind_filter, VectorMetric::Cosine)
    }

    pub fn nearest_with_metric(
        &self,
        query: &[f32],
        k: usize,
        kind_filter: Option<&[NodeKind]>,
        metric: VectorMetric,
    ) -> Result<Vec<Neighbor>, VectorError> {
        let filter = kind_filter.map(|kinds| {
            let mut mask = 0u32;
            for k in kinds {
                if let Some(code) = self.kind_dict.code(k.as_str()) {
                    if code < 32 {
                        mask |= 1u32 << code;
                    }
                }
            }
            self.nodes
                .iter()
                .enumerate()
                .filter_map(|(i, n)| {
                    if n.kind < 32 && (mask & (1u32 << n.kind)) != 0 {
                        Some(i as u32)
                    } else {
                        None
                    }
                })
                .collect::<Vec<u32>>()
        });
        nearest_k(
            &self.embeddings,
            &NearestK {
                vector_col: 0,
                query: query.to_vec(),
                k,
                metric,
                filter,
            },
        )
    }

    /// Turn free text into a query vector with the SAME embedding
    /// function ingest used — the only honest way to query a
    /// lexical embedding space.
    pub fn embed_text(text: &str) -> Vec<f32> {
        embed_tokens(&tokenize(text))
    }

    /// BFS expansion from `seeds` over the edge table, following
    /// edges in BOTH directions (a blast radius includes callers
    /// — incoming — as well as callees — outgoing), up to `hops`
    /// hops, optionally restricted to `edge_kinds`. Returns the
    /// reached node ids INCLUDING the seeds, sorted ascending —
    /// a canonical order so results compare exactly.
    pub fn expand(&self, seeds: &[u32], hops: usize, edge_kinds: Option<&[EdgeKind]>) -> Vec<u32> {
        let kind_mask: u32 = match edge_kinds {
            None => u32::MAX,
            Some(ks) => {
                let mut m = 0u32;
                for k in ks {
                    if let Some(code) = self.edge_kind_dict.code(k.as_str()) {
                        if code < 32 {
                            m |= 1u32 << code;
                        }
                    }
                }
                m
            }
        };
        let n_nodes = self.nodes.len();
        let mut seen = vec![0u64; n_nodes.div_ceil(64)];
        let mut out: Vec<u32> = Vec::with_capacity(seeds.len().min(n_nodes));
        let mut frontier: VecDeque<(u32, usize)> = VecDeque::with_capacity(seeds.len());
        for &s in seeds {
            let idx = (s as usize) >> 6;
            let bit = 1u64 << (s & 63);
            if idx < seen.len() && (seen[idx] & bit) == 0 {
                seen[idx] |= bit;
                out.push(s);
                frontier.push_back((s, 0));
            }
        }
        while let Some((n, d)) = frontier.pop_front() {
            if d == hops {
                continue;
            }
            for &(kid, dst) in &self.out_adj[n as usize] {
                if kid < 32 && (kind_mask & (1u32 << kid)) != 0 {
                    let idx = (dst as usize) >> 6;
                    let bit = 1u64 << (dst & 63);
                    if (seen[idx] & bit) == 0 {
                        seen[idx] |= bit;
                        out.push(dst);
                        frontier.push_back((dst, d + 1));
                    }
                }
            }
            for &(kid, src) in &self.in_adj[n as usize] {
                if kid < 32 && (kind_mask & (1u32 << kid)) != 0 {
                    let idx = (src as usize) >> 6;
                    let bit = 1u64 << (src & 63);
                    if (seen[idx] & bit) == 0 {
                        seen[idx] |= bit;
                        out.push(src);
                        frontier.push_back((src, d + 1));
                    }
                }
            }
        }
        out.sort_unstable();
        out
    }

    /// `nearest` → `expand`, in one call against one epoch: the
    /// nodes semantically nearest to `query`, plus everything
    /// within `hops` graph steps of them.
    pub fn semantic_blast_radius(
        &self,
        query: &[f32],
        k: usize,
        hops: usize,
    ) -> Result<BlastRadius, VectorError> {
        let seeds = self.nearest(query, k, None)?;
        let seed_ids: Vec<u32> = seeds.iter().map(|n| n.row).collect();
        let nodes = self.expand(&seed_ids, hops, None);
        Ok(BlastRadius { seeds, nodes })
    }

    /// Text convenience form of [`CodeGraph::semantic_blast_radius`].
    pub fn semantic_blast_radius_text(
        &self,
        text: &str,
        k: usize,
        hops: usize,
    ) -> Result<BlastRadius, VectorError> {
        self.semantic_blast_radius(&Self::embed_text(text), k, hops)
    }
}

/// Result of [`CodeGraph::semantic_blast_radius`].
#[derive(Clone, Debug, PartialEq)]
pub struct BlastRadius {
    /// The k nearest nodes (the semantic seeds), with distances.
    pub seeds: Vec<Neighbor>,
    /// Seeds plus every node within `hops` of a seed, sorted.
    pub nodes: Vec<u32>,
}

// ---------------------------------------------------------------------------
// Deterministic lexical hashing embedding
// ---------------------------------------------------------------------------

/// Split text into lowercase word tokens: snake_case and
/// camelCase boundaries are split, non-alphanumerics are
/// separators, tokens shorter than 2 chars are dropped.
pub fn tokenize(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut prev_lower_or_digit = false;
    let flush = |cur: &mut String, out: &mut Vec<String>| {
        if cur.len() >= 2 {
            out.push(std::mem::take(cur));
        } else {
            cur.clear();
        }
    };
    for ch in text.chars() {
        if ch == '_' || !ch.is_alphanumeric() {
            flush(&mut cur, &mut out);
            prev_lower_or_digit = false;
        } else if ch.is_uppercase() && prev_lower_or_digit {
            flush(&mut cur, &mut out);
            cur.push(ch.to_ascii_lowercase());
            prev_lower_or_digit = false;
        } else {
            prev_lower_or_digit = ch.is_lowercase() || ch.is_ascii_digit();
            cur.push(ch.to_ascii_lowercase());
        }
    }
    flush(&mut cur, &mut out);
    out
}

const FNV_START: u64 = 0xcbf2_9ce4_8422_2325 ^ EMBED_SEED;

fn fnv1a(token: &str) -> u64 {
    fnv1a_finish(token.bytes().fold(FNV_START, fnv1a_step))
}

fn fnv1a_step(h: u64, b: u8) -> u64 {
    (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01B3)
}

fn fnv1a_finish(mut h: u64) -> u64 {
    // splitmix64 finaliser — spreads sequential hashes over dims
    h = (h ^ (h >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    h = (h ^ (h >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    h ^ (h >> 31)
}

/// Fill `out` (length `EMBED_DIM`) with the deterministic L2-normalised
/// hashing embedding of `tokens`. Zero heap allocations.
pub fn embed_tokens_into(tokens: &[String], out: &mut [f32]) {
    debug_assert_eq!(out.len(), EMBED_DIM);
    out.fill(0.0);
    for t in tokens {
        let h = fnv1a(t);
        add_vote(out, (h % EMBED_DIM as u64) as usize, (h >> 63) == 1);
    }
    normalise(out);
}

fn add_vote(out: &mut [f32], idx: usize, negative: bool) {
    out[idx] += if negative { -1.0f32 } else { 1.0f32 };
}

/// Scale `out` to length 1, unless it is zero.
fn normalise(out: &mut [f32]) {
    let norm = out
        .iter()
        .map(|&x| (x as f64) * (x as f64))
        .sum::<f64>()
        .sqrt();
    if norm > 0.0 {
        for x in out.iter_mut() {
            *x = (*x as f64 / norm) as f32;
        }
    }
}

/// Hashing embedding: each token votes ±1 (sign from the hash) in
/// one dimension (index from the hash), weighted; the result is
/// L2-normalised (a zero-token text yields the zero vector, whose
/// cosine distance is the F2-defined 1.0). Deterministic by
/// construction — no RNG state, no iteration-order dependence
/// (accumulation is over the token SEQUENCE, in order).
pub fn embed_tokens(tokens: &[String]) -> Vec<f32> {
    let mut v = vec![0.0f32; EMBED_DIM];
    embed_tokens_into(tokens, &mut v);
    v
}

// ---------------------------------------------------------------------------
// Ingest v1 — deterministic, line/token based, Rust sources only
// ---------------------------------------------------------------------------

/// A node key before ids are assigned: `(path, kind, name, scope)`. BTree
/// ordering over keys IS the id assignment order. `scope` is `""` for
/// top-level/file/module/type/trait declarations and the enclosing type/receiver
/// scope for methods so same-file methods sharing a name never collide (#314 Phase 2).
pub(crate) type NodeKey = (String, NodeKind, String, String);

#[derive(Clone)]
pub(crate) struct RawNode {
    pub(crate) tokens: Tokens,
    pub(crate) line: u32,
    pub(crate) complexity: FnComplexity,
}

/// Pre-embedded node stored in per-file incremental parse units (#234 P1-1 Wave 3),
/// avoiding persisting or re-hashing hundreds of thousands of token strings.
#[derive(Clone)]
pub(crate) struct UnitNode {
    pub(crate) key: NodeKey,
    pub(crate) line: u32,
    pub(crate) complexity: FnComplexity,
    pub(crate) embedding: [f32; EMBED_DIM],
}

/// Collect the files under `root` that `want` accepts, recursively, in sorted
/// order. Hidden directories and those `skip_dir` names are not entered.
///
/// Symlinks are never followed: two links to a parent directory are enough to
/// make the walk exponential, and a link can also lead outside `root`.
pub(crate) fn walk_files(
    root: &Path,
    skip_dir: impl Fn(&str) -> bool,
    want: impl Fn(&Path) -> bool,
) -> std::io::Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            let path = entry.path();
            if kind.is_dir() {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if !name.starts_with('.') && !skip_dir(&name) {
                    stack.push(path);
                }
            } else if kind.is_file() && want(&path) {
                files.push(path);
            }
        }
    }
    files.sort();
    Ok(files)
}

/// Collect `.rs` files under `root`. `target/` and `vendor/` are skipped
/// (matching `ingest_auto::SKIP_DIRS` so vendored third-party trees never
/// drown out project hotspots or inflate graph size).
pub(crate) fn collect_rs_files(root: &Path) -> std::io::Result<Vec<PathBuf>> {
    walk_files(
        root,
        |d| d == "target" || d == "vendor",
        |p| p.extension().is_some_and(|e| e == "rs"),
    )
}

/// Which declarations a call site can reach by the rules of its language.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CallTarget {
    /// No restriction beyond the receiver flags of [`ResolvedCall`].
    Any,
    /// Bare `name()` in a language without an implicit receiver (Rust, Python, Go,
    /// TS/JS, PHP): only an unscoped function, never a method (#452).
    FreeFunction,
    /// `super.name()` / `super().name()` / `parent::name()`: only a method of an
    /// ancestor, never of the caller's own type (#453).
    Ancestor,
    /// Exactly the function of that name in the caller's file whose scope is `qualifier`.
    Local,
    /// A member of some object, taken out of it: a method, or a free function the object
    /// carries; never a method of the caller's own type. `qualifier` names the object,
    /// or the file it is.
    Member,
    /// The same for a file of this repo, whose exports are free functions first.
    Exported,
    /// Bare `name()` as a frontend records it. [`lexical::Lexical::resolve`] turns it into
    /// one of the above, so the resolver and the unit cache never see it.
    Bare,
}

/// One call site extracted by an ingest frontend.
#[derive(Clone, Debug)]
pub(crate) struct ResolvedCall {
    pub(crate) name: String,
    pub(crate) qualifier: Option<String>,
    pub(crate) same_file_only: bool,
    /// True for `self.method()` calls: restrict same-file resolution to the caller's base type scope.
    pub(crate) same_scope_only: bool,
    /// True for non-`self` receiver calls (`other.method()`, `self.field.method()`): forbid
    /// bare-name cross-type same-file fallback and spurious self-recursion edges (#314 Phase 3).
    pub(crate) is_other_receiver: bool,
    pub(crate) target: CallTarget,
}

#[inline]
fn base_scope(scope: &str) -> &str {
    scope.split("::").next().unwrap_or(scope)
}

/// Optional scoping and workspace-dependency metadata passed into
/// [`assemble_graph_with_resolution`].
pub(crate) struct ResolutionContext<'a> {
    pub(crate) allowed_module_deps: Option<&'a BTreeMap<String, BTreeSet<String>>>,
    pub(crate) crate_ident_to_module: Option<&'a BTreeMap<String, String>>,
}

/// Ubiquitous cross-language stdlib method/helper names that must never resolve
/// across module boundaries via bare/unqualified call heuristics.
const GENERIC_CROSS_MODULE_CALLS: &[&str] = &[
    // Rust / shared stdlib
    "len",
    "is_empty",
    "push",
    "pop",
    "new",
    "get",
    "set",
    "open",
    "close",
    "read",
    "write",
    "append",
    "extend",
    "join",
    "split",
    "trim",
    "format",
    "expect",
    "unwrap",
    "clone",
    "default",
    "iter",
    "next",
    "find",
    "map",
    "filter",
    "collect",
    "insert",
    "remove",
    "contains",
    "clear",
    "as_str",
    "to_string",
    // JS / TS / Web / DOM / Playwright built-in methods
    "toString",
    "valueOf",
    "equals",
    "hashCode",
    "print",
    "println",
    "log",
    "value",
    "key",
    "keys",
    "values",
    "entries",
    "fromEntries",
    "peek",
    "from",
    "into",
    "test",
    "has",
    "match",
    "exec",
    "click",
    "json",
    "text",
    "slice",
    "splice",
    "replace",
    "replaceAll",
    "includes",
    "indexOf",
    "lastIndexOf",
    "startsWith",
    "endsWith",
    "toLowerCase",
    "toUpperCase",
    "padStart",
    "padEnd",
    "forEach",
    "reduce",
    "reduceRight",
    "some",
    "every",
    "findIndex",
    "flat",
    "flatMap",
    "sort",
    "reverse",
    "concat",
    "fill",
    "shift",
    "unshift",
    "assign",
    "freeze",
    "stringify",
    "add",
    "delete",
    "size",
    "then",
    "catch",
    "finally",
    "resolve",
    "reject",
    "all",
    "race",
    "focus",
    "blur",
    "submit",
    "reset",
    "select",
    "listen",
    "emit",
    "on",
    "off",
    "once",
    "send",
    "end",
    "flush",
    "abort",
    // Python built-in container/str methods
    "items",
    "copy",
    "strip",
    "lower",
    "upper",
    "startswith",
    "endswith",
    "count",
    "index",
];

/// Ingest a directory tree of Rust sources into a [`CodeGraph`].
pub fn ingest_dir(root: &Path) -> std::io::Result<CodeGraph> {
    Ok(ingest_dir_with_policy(root, DecodePolicy::Strict)?.graph)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodePolicy {
    Strict,
    SkipInvalidUtf8,
}

/// One decode failure. Offset is the length of the valid UTF-8 prefix in bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidUtf8 {
    pub path: PathBuf,
    pub valid_up_to: usize,
}

/// Completeness concerns decoding of discovered Rust files only. Keep this
/// report with the graph. A graph persisted alone loses the skip diagnostics.
#[must_use]
pub struct IngestReport {
    pub graph: CodeGraph,
    pub files_seen: usize,
    pub skipped: Vec<InvalidUtf8>,
}
impl IngestReport {
    pub fn is_complete(&self) -> bool {
        self.skipped.is_empty()
    }
}

/// Only decoding failures are recoverable. Filesystem errors always propagate.
pub fn ingest_dir_with_policy(root: &Path, policy: DecodePolicy) -> std::io::Result<IngestReport> {
    let files = collect_rs_files(root)?;
    let workspace_deps = ingest_rust::discover_cargo_workspace_deps(root);
    let mut skipped = Vec::new();
    let mut loaded: Vec<(String, String)> = Vec::with_capacity(files.len());

    let read_one = |file: &Path| -> std::io::Result<Result<(String, String), InvalidUtf8>> {
        let rel = file
            .strip_prefix(root)
            .unwrap_or(file)
            .to_string_lossy()
            .replace('\\', "/");
        let bytes = std::fs::read(file)?;
        match String::from_utf8(bytes) {
            Ok(text) => Ok(Ok((rel, text))),
            Err(e) if policy == DecodePolicy::SkipInvalidUtf8 => Ok(Err(InvalidUtf8 {
                path: file.strip_prefix(root).unwrap_or(file).to_owned(),
                valid_up_to: e.utf8_error().valid_up_to(),
            })),
            Err(e) => Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("{rel}: {}", e.utf8_error()),
            )),
        }
    };

    #[cfg(not(target_arch = "wasm32"))]
    let results: Vec<std::io::Result<Result<(String, String), InvalidUtf8>>> = {
        let workers = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
            .clamp(1, 8);
        if files.len() >= 16 && workers > 1 {
            let chunk_size = files.len().div_ceil(workers);
            std::thread::scope(|s| {
                let handles: Vec<_> = files
                    .chunks(chunk_size)
                    .map(|chunk| {
                        let read_ref = &read_one;
                        s.spawn(move || {
                            chunk
                                .iter()
                                .map(|f| read_ref(f))
                                .collect::<Vec<std::io::Result<_>>>()
                        })
                    })
                    .collect();
                let mut all = Vec::with_capacity(files.len());
                for h in handles {
                    all.extend(h.join().expect("rust file reader thread panicked"));
                }
                all
            })
        } else {
            files.iter().map(|f| read_one(f)).collect()
        }
    };
    #[cfg(target_arch = "wasm32")]
    let results: Vec<std::io::Result<Result<(String, String), InvalidUtf8>>> =
        files.iter().map(|f| read_one(f)).collect();

    for res in results {
        match res? {
            Ok(pair) => loaded.push(pair),
            Err(inv) => skipped.push(inv),
        }
    }

    let deps_opt = if workspace_deps.allowed_deps.is_empty() {
        None
    } else {
        Some(&workspace_deps)
    };
    Ok(IngestReport {
        files_seen: files.len(),
        skipped,
        graph: ingest_rust::ingest_rust_files_with_deps(&loaded, deps_opt),
    })
}

/// Pure in-memory, WASM-safe Rust ingest over `(relative_path, source_text)` pairs.
pub fn ingest_rust_files(files: &[(String, String)]) -> CodeGraph {
    ingest_rust::ingest_rust_files_with_deps(files, None)
}

/// True when `path` is a standalone Rust leaf compilation target (`tests/`,
/// `examples/`, `benches/`, `src/bin/`) that library code or sibling leaf
/// targets cannot call into.
fn is_rust_leaf_target(path: &str) -> bool {
    if !path.ends_with(".rs") {
        return false;
    }
    let mut prev = "";
    for seg in path.split('/') {
        if matches!(seg, "tests" | "examples" | "benches") || (prev == "src" && seg == "bin") {
            return true;
        }
        prev = seg;
    }
    false
}

/// True when `path` is a non-Rust test or check harness script (`test_*`,
/// `check_*`, `*_test.*`, `*.test.*`, `*.spec.*`, or under `__tests__/`).
/// Production code must never resolve unimported calls into these files.
fn is_non_rust_test_script(path: &str) -> bool {
    if path.ends_with(".rs") {
        return false;
    }
    let norm = path.replace('\\', "/");
    let mut parts = norm.rsplit('/');
    let file = parts.next().unwrap_or("");
    if parts.any(|seg| seg == "__tests__") {
        return true;
    }
    let is_script_ext = [
        ".js", ".mjs", ".cjs", ".ts", ".tsx", ".jsx", ".py", ".go", ".php", ".aln",
    ]
    .iter()
    .any(|ext| file.ends_with(ext));
    if !is_script_ext {
        return false;
    }
    let stem = file.rsplit_once('.').map_or(file, |(b, _)| b);
    stem.starts_with("test_")
        || stem.starts_with("check_")
        || stem.ends_with("_test")
        || stem.ends_with(".test")
        || stem.ends_with(".spec")
}

/// Shared graph assembly for all ingest frontends (Rust, TypeScript, Python,
/// Go, JVM, C/C++, PHP, SCIP): assign ids in sorted key order, build the
/// dictionaries, resolve the name-based pending edges, and materialise
/// adjacency. Deterministic by construction — identical inputs give an
/// identical graph, whichever frontend produced them.
pub(crate) fn assemble_graph(
    raw: BTreeMap<NodeKey, RawNode>,
    pending_calls: Vec<(NodeKey, String)>,
    pending_imports: Vec<(NodeKey, String)>,
    extra_edges: Vec<(NodeKey, EdgeKind, NodeKey)>,
) -> CodeGraph {
    let calls: Vec<(NodeKey, ResolvedCall)> = pending_calls
        .into_iter()
        .map(|(caller, name)| {
            (
                caller,
                ResolvedCall {
                    name,
                    qualifier: None,
                    same_file_only: false,
                    same_scope_only: false,
                    is_other_receiver: false,
                    target: CallTarget::Any,
                },
            )
        })
        .collect();
    assemble_graph_with_resolution(raw, calls, pending_imports, extra_edges, None)
}

pub(crate) fn assemble_graph_with_resolution(
    raw: BTreeMap<NodeKey, RawNode>,
    pending_calls: Vec<(NodeKey, ResolvedCall)>,
    pending_imports: Vec<(NodeKey, String)>,
    extra_edges: Vec<(NodeKey, EdgeKind, NodeKey)>,
    ctx: Option<&ResolutionContext<'_>>,
) -> CodeGraph {
    // --- assign ids in sorted key order; build dictionaries ---
    let mut keys: Vec<NodeKey> = Vec::with_capacity(raw.len());
    let mut raw_nodes: Vec<RawNode> = Vec::with_capacity(raw.len());
    for (k, v) in raw {
        keys.push(k);
        raw_nodes.push(v);
    }

    // Compute L2-normalised hashing embeddings directly into one flat buffer
    // (zero per-node Vec allocations, parallelised across chunks on native).
    let mut flat_emb = vec![0.0f32; keys.len() * EMBED_DIM];
    #[cfg(not(target_arch = "wasm32"))]
    {
        let workers = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
            .clamp(1, 8);
        if raw_nodes.len() >= 256 && workers > 1 {
            let chunk_nodes = raw_nodes.len().div_ceil(workers);
            std::thread::scope(|s| {
                for (rn_chunk, emb_chunk) in raw_nodes
                    .chunks(chunk_nodes)
                    .zip(flat_emb.chunks_mut(chunk_nodes * EMBED_DIM))
                {
                    s.spawn(move || {
                        for (rn, slot) in rn_chunk
                            .iter()
                            .zip(emb_chunk.as_chunks_mut::<EMBED_DIM>().0)
                        {
                            rn.tokens.embed_into(slot);
                        }
                    });
                }
            });
        } else {
            for (rn, slot) in raw_nodes
                .iter()
                .zip(flat_emb.as_chunks_mut::<EMBED_DIM>().0)
            {
                rn.tokens.embed_into(slot);
            }
        }
    }
    #[cfg(target_arch = "wasm32")]
    {
        for (rn, slot) in raw_nodes
            .iter()
            .zip(flat_emb.as_chunks_mut::<EMBED_DIM>().0)
        {
            rn.tokens.embed_into(slot);
        }
    }
    let meta: Vec<(u32, FnComplexity)> = raw_nodes
        .into_iter()
        .map(|rn| (rn.line, rn.complexity))
        .collect();
    let embeddings = VectorColumn::from_flat(EMBED_DIM, flat_emb)
        .expect("embedding rows are finite and dim-aligned");

    assemble_graph_from_parts(
        keys,
        meta,
        embeddings,
        pending_calls,
        pending_imports,
        extra_edges,
        ctx,
    )
}

pub(crate) fn assemble_graph_from_parts(
    keys: Vec<NodeKey>,
    meta: Vec<(u32, FnComplexity)>,
    embeddings: VectorColumn,
    pending_calls: Vec<(NodeKey, ResolvedCall)>,
    pending_imports: Vec<(NodeKey, String)>,
    extra_edges: Vec<(NodeKey, EdgeKind, NodeKey)>,
    ctx: Option<&ResolutionContext<'_>>,
) -> CodeGraph {
    let id_of: HashMap<NodeKey, u32> = keys
        .iter()
        .enumerate()
        .map(|(i, k)| (k.clone(), i as u32))
        .collect();
    // Shared dictionary type (#108 P2): interning in key order
    // reproduces the exact code assignment the private tables had.
    let mut name_dict = Dictionary::with_capacity(keys.len());
    let mut path_dict = Dictionary::with_capacity(keys.len() / 4 + 16);
    let mut scope_dict = Dictionary::with_capacity(keys.len() / 4 + 16);
    scope_dict.intern("");
    let mut kind_dict = Dictionary::with_capacity(5);
    for k in ["file", "module", "function", "type", "trait"] {
        kind_dict.intern(k);
    }
    let mut edge_kind_dict = Dictionary::with_capacity(4);
    for k in ["calls", "imports", "uses", "inherits"] {
        edge_kind_dict.intern(k);
    }
    let kind_id = |k: NodeKind| k as u32;
    let edge_kind_id = |k: EdgeKind| k as u32;

    let mut nodes: Vec<Node> = Vec::with_capacity(keys.len());
    for (key, (line, complexity)) in keys.iter().zip(meta) {
        let name = name_dict.intern(&key.2);
        let path = path_dict.intern(&key.0);
        let scope = scope_dict.intern(&key.3);
        let c = if key.1 == NodeKind::Function {
            complexity
        } else {
            FnComplexity::default()
        };
        nodes.push(Node {
            kind: kind_id(key.1),
            name,
            path,
            scope,
            line,
            cyclomatic: c.cyclomatic,
            cognitive: c.cognitive,
            max_loop_depth: c.max_loop_depth,
            loc: c.loc,
        });
    }

    // Pre-index candidates ONCE (zero per-call heap allocations):
    // - `by_name`: all node ids with that symbol name
    // - `fns_by_name`: function node ids with that symbol name
    // - `free_fns_by_name`: the subset without a scope, i.e. not methods
    // - `type_or_mod_files`: paths that declare a Type or Module with a given name
    // - `node_modules`: cached `module_of_path` per node id
    // - `node_is_leaf`: cached `is_rust_leaf_target` per node id
    let mut by_name: HashMap<&str, Vec<u32>> = HashMap::with_capacity(keys.len());
    let mut fns_by_name: HashMap<&str, Vec<u32>> = HashMap::with_capacity(keys.len() / 2);
    let mut free_fns_by_name: HashMap<&str, Vec<u32>> = HashMap::with_capacity(keys.len() / 2);
    let mut type_or_trait_files: HashMap<&str, HashSet<&str>> = HashMap::new();
    let mut mod_files: HashMap<&str, HashSet<&str>> = HashMap::new();
    let mut node_modules: Vec<String> = Vec::with_capacity(keys.len());
    let mut node_is_leaf: Vec<bool> = Vec::with_capacity(keys.len());
    let mut node_is_test_script: Vec<bool> = Vec::with_capacity(keys.len());
    for (i, key) in keys.iter().enumerate() {
        let id = i as u32;
        by_name.entry(key.2.as_str()).or_default().push(id);
        match key.1 {
            NodeKind::Function => {
                fns_by_name.entry(key.2.as_str()).or_default().push(id);
                if key.3.is_empty() {
                    free_fns_by_name.entry(key.2.as_str()).or_default().push(id);
                }
            }
            NodeKind::Type | NodeKind::Trait => {
                type_or_trait_files
                    .entry(key.2.as_str())
                    .or_default()
                    .insert(key.0.as_str());
            }
            NodeKind::Module => {
                mod_files
                    .entry(key.2.as_str())
                    .or_default()
                    .insert(key.0.as_str());
            }
            NodeKind::File => {}
        }
        node_modules.push(module_of_path(&key.0));
        node_is_leaf.push(is_rust_leaf_target(&key.0));
        node_is_test_script.push(is_non_rust_test_script(&key.0));
    }

    // Inheritance adjacency keyed by (path, type_name) -> Vec<(parent_path, parent_name)>
    // so `self.base_method()` / `this.baseMethod()` resolves strictly along explicit
    // `EdgeKind::Inherits` edges without crossing into unrelated sibling types (#314 Phase 4).
    let mut inherits_parents: HashMap<(&str, &str), Vec<(&str, &str)>> = HashMap::new();
    // The parents above that are a trait or an interface.
    let mut trait_parents: HashSet<(&str, &str)> = HashSet::new();
    for (src_key, kind, dst_key) in &extra_edges {
        if *kind == EdgeKind::Inherits
            && matches!(src_key.1, NodeKind::Type | NodeKind::Trait)
            && matches!(dst_key.1, NodeKind::Type | NodeKind::Trait)
        {
            let parent = (dst_key.0.as_str(), dst_key.2.as_str());
            inherits_parents
                .entry((src_key.0.as_str(), src_key.2.as_str()))
                .or_default()
                .push(parent);
            if dst_key.1 == NodeKind::Trait {
                trait_parents.insert(parent);
            }
        }
    }
    let find_inherited_same_scope = |fns: &[u32], src: u32, caller: &NodeKey, to: CallTarget| {
        // Java `super` skips the type's own interfaces and PHP `parent` its own traits;
        // Kotlin `super` does reach a default method of a direct interface.
        let class_only = to == CallTarget::Ancestor && !caller.0.ends_with(".kt");
        let start_base = base_scope(&caller.3);
        if start_base.is_empty() || inherits_parents.is_empty() {
            return None;
        }
        let mut visited: HashSet<(&str, &str)> = HashSet::new();
        let mut queue: VecDeque<(&str, &str)> = VecDeque::new();
        visited.insert((caller.0.as_str(), start_base));
        if let Some(parents) = inherits_parents.get(&(caller.0.as_str(), start_base)) {
            for &p in parents {
                if class_only && trait_parents.contains(&p) {
                    continue;
                }
                if visited.insert(p) {
                    queue.push_back(p);
                }
            }
        }
        while let Some((pp, pn)) = queue.pop_front() {
            if let Some(hit) = fns.iter().copied().find(|&c| {
                c != src && keys[c as usize].0 == pp && base_scope(&keys[c as usize].3) == pn
            }) {
                return Some(hit);
            }
            if let Some(parents) = inherits_parents.get(&(pp, pn)) {
                for &p in parents {
                    if visited.insert(p) {
                        queue.push_back(p);
                    }
                }
            }
        }
        None
    };

    let is_target_callable = |src_path: &str, dst: u32| -> bool {
        if src_path == keys[dst as usize].0.as_str() {
            return true;
        }
        // Rust leaf targets (`tests/`, `examples/`, `benches/`, `src/bin/`)
        // are standalone compilation roots: library code and other leaf targets
        // cannot call into them.
        if node_is_leaf[dst as usize] {
            return false;
        }
        // Non-Rust test/check scripts must never be call targets of production code.
        if node_is_test_script[dst as usize] && !is_non_rust_test_script(src_path) {
            return false;
        }
        true
    };

    let is_module_allowed = |src_mod: &str, dst_mod: &str| -> bool {
        if src_mod == dst_mod {
            return true;
        }
        if let Some(allowed_map) = ctx.and_then(|c| c.allowed_module_deps) {
            if let Some(allowed) = allowed_map.get(src_mod) {
                if allowed_map.contains_key(dst_mod) {
                    return allowed.contains(dst_mod);
                }
            }
        }
        true
    };

    let mut edge_set: BTreeSet<Edge> = BTreeSet::new();
    // uses: file -> each node it declares
    for (i, key) in keys.iter().enumerate() {
        if key.1 != NodeKind::File {
            if let Some(&fid) =
                id_of.get(&(key.0.clone(), NodeKind::File, key.0.clone(), String::new()))
            {
                edge_set.insert(Edge {
                    src: fid,
                    kind: edge_kind_id(EdgeKind::Uses),
                    dst: i as u32,
                });
            }
        }
    }

    // imports: resolve first so call resolution can use imported-file and imported-type-scope affinity.
    let mut imported_files_by_src: HashMap<&str, HashSet<&str>> = HashMap::new();
    let mut imported_scopes_by_src: HashMap<&str, HashSet<&str>> = HashMap::new();
    for (file_key, name) in &pending_imports {
        let Some(&src) = id_of.get(file_key) else {
            continue;
        };
        let Some(cands) = by_name.get(name.as_str()) else {
            continue;
        };
        let src_mod = node_modules[src as usize].as_str();
        let src_path = file_key.0.as_str();

        let dst_opt = cands
            .iter()
            .copied()
            .find(|&c| {
                c != src
                    && keys[c as usize].0 != src_path
                    && is_target_callable(src_path, c)
                    && node_modules[c as usize] == src_mod
            })
            .or_else(|| {
                let mut legal = cands.iter().copied().filter(|&c| {
                    c != src
                        && keys[c as usize].0 != src_path
                        && is_target_callable(src_path, c)
                        && is_module_allowed(src_mod, &node_modules[c as usize])
                });
                let first = legal.next()?;
                if legal.next().is_none() {
                    Some(first)
                } else {
                    None
                }
            });

        if let Some(dst) = dst_opt {
            if dst != src {
                imported_files_by_src
                    .entry(src_path)
                    .or_default()
                    .insert(keys[dst as usize].0.as_str());
                if matches!(keys[dst as usize].1, NodeKind::Type | NodeKind::Trait) {
                    imported_scopes_by_src
                        .entry(src_path)
                        .or_default()
                        .insert(keys[dst as usize].2.as_str());
                }
                edge_set.insert(Edge {
                    src,
                    kind: edge_kind_id(EdgeKind::Imports),
                    dst,
                });
            }
        }
    }

    // calls: scope-aware, ambiguity-safe resolution honoring Cargo DAG & target boundaries.
    for (caller, call) in &pending_calls {
        let Some(&src) = id_of.get(caller) else {
            continue;
        };
        // An alias of an own method names the type around the alias, which the function
        // that calls it need not have (an arrow const in a method).
        let around;
        let (caller, qualifier) = match &call.qualifier {
            Some(scope) if call.same_scope_only => {
                around = (caller.0.clone(), caller.1, caller.2.clone(), scope.clone());
                (&around, None)
            }
            qualifier => (caller, qualifier.as_deref()),
        };
        let candidates = match call.target {
            CallTarget::FreeFunction | CallTarget::Bare => &free_fns_by_name,
            _ => &fns_by_name,
        };
        let Some(fns) = candidates.get(call.name.as_str()) else {
            continue;
        };
        let src_mod = node_modules[src as usize].as_str();
        let src_path = caller.0.as_str();
        let imp_files = imported_files_by_src.get(src_path);
        let imp_scopes = imported_scopes_by_src.get(src_path);

        let is_legal = |c: u32| -> bool {
            c != src
                && is_target_callable(src_path, c)
                && is_module_allowed(src_mod, &node_modules[c as usize])
        };

        let dst_opt: Option<u32> = if call.target == CallTarget::Local {
            let scope = call.qualifier.clone().unwrap_or_default();
            let key = (caller.0.clone(), caller.1, call.name.clone(), scope);
            id_of.get(&key).copied()
        } else if matches!(call.target, CallTarget::Member | CallTarget::Exported) {
            // The nearest candidate; two equally near ones are ambiguous.
            let caller_base = base_scope(&caller.3);
            let is_file = |path: &str, stem: &str| {
                let file = path.rsplit('/').next().unwrap_or(path);
                file.strip_prefix(stem)
                    .is_some_and(|ext| ext.starts_with('.'))
            };
            let distance = |c: u32| {
                let k = &keys[c as usize];
                let is_here = k.0 == caller.0;
                let is_near = is_here || imp_files.is_some_and(|f| f.contains(k.0.as_str()));
                let is_free = k.3.is_empty();
                match (is_free, is_here, is_near) {
                    _ if qualifier.is_some_and(|q| q == k.3 || is_free && is_file(&k.0, q)) => 0,
                    (true, true, _) => 1,
                    (true, _, true) => 2,
                    (_, _, true) => 3,
                    _ => {
                        let is_export = is_free && call.target == CallTarget::Exported;
                        let is_foreign = node_modules[c as usize] != src_mod;
                        4 + 2 * u8::from(!is_export) + u8::from(is_foreign)
                    }
                }
            };
            // An export of another file is not declared in this one.
            let is_own = |c: u32| {
                let k = &keys[c as usize];
                let is_own_type = !caller_base.is_empty() && base_scope(&k.3) == caller_base;
                k.0 == caller.0 && (is_own_type || call.target == CallTarget::Exported)
            };
            let mut others: Vec<(u8, u32)> = fns
                .iter()
                .filter(|&&c| is_legal(c) && !is_own(c))
                .map(|&c| (distance(c), c))
                .collect();
            others.sort_unstable();
            let is_generic = GENERIC_CROSS_MODULE_CALLS.contains(&call.name.as_str());
            match others.as_slice() {
                [(near, _), (next, _), ..] if near == next => None,
                [(5 | 7, _), ..] if is_generic => None,
                [(_, c), ..] => Some(*c),
                [] => None,
            }
        } else if call.target == CallTarget::Ancestor {
            find_inherited_same_scope(fns, src, caller, call.target)
        } else if call.same_file_only {
            fns.iter()
                .copied()
                .find(|&c| {
                    c != src
                        && keys[c as usize].0 == src_path
                        && base_scope(&keys[c as usize].3) == base_scope(&caller.3)
                })
                .or_else(|| find_inherited_same_scope(fns, src, caller, call.target))
                .or_else(|| (call.name == caller.2).then_some(src))
        } else if let Some(qual) = qualifier {
            // Qualified call (`Prefix::func()` / `Type.method()`): prefer exact type scope
            // match before module/file-stem fallback so `TypeB::m()` never resolves to
            // `TypeA::m()` declared in the same file (#314 Phase 4).
            let mapped_mod = ctx
                .and_then(|c| c.crate_ident_to_module)
                .and_then(|m| m.get(qual))
                .map(String::as_str);
            let qual_lower = qual.to_ascii_lowercase();
            let qual_type_files = type_or_trait_files.get(qual);
            let qual_mod_files = mod_files.get(qual);

            let matches_exact_scope =
                |c: u32| -> bool { is_legal(c) && base_scope(&keys[c as usize].3) == qual };

            let matches_qual = |c: u32| -> bool {
                if !is_legal(c) {
                    return false;
                }
                let p = keys[c as usize].0.as_str();
                let c_base = base_scope(&keys[c as usize].3);
                if c_base == qual {
                    return true;
                }
                if let Some(tm) = mapped_mod {
                    if node_modules[c as usize] == tm {
                        return true;
                    }
                }
                if node_modules[c as usize].eq_ignore_ascii_case(qual)
                    || node_modules[c as usize]
                        .replace('-', "_")
                        .eq_ignore_ascii_case(qual)
                {
                    return true;
                }
                if let Some(files_set) = qual_mod_files {
                    if files_set.contains(p) {
                        return true;
                    }
                }
                if let Some(files_set) = qual_type_files {
                    // A type/trait qualifier in the same file only matches that type's scope
                    // (handled above), never a sibling type's method or unrelated free function.
                    if files_set.contains(p) {
                        return false;
                    }
                }
                let stem = p
                    .rsplit('/')
                    .next()
                    .unwrap_or(p)
                    .rsplit_once('.')
                    .map_or(p, |(b, _)| b);
                stem.eq_ignore_ascii_case(&qual_lower) && c_base.is_empty()
            };

            fns.iter()
                .copied()
                .find(|&c| keys[c as usize].0 == src_path && matches_exact_scope(c))
                .or_else(|| {
                    let mut it = fns
                        .iter()
                        .copied()
                        .filter(|&c| node_modules[c as usize] == src_mod && matches_exact_scope(c));
                    let first = it.next()?;
                    it.next().is_none().then_some(first)
                })
                .or_else(|| {
                    let mut it = fns.iter().copied().filter(|&c| matches_exact_scope(c));
                    let first = it.next()?;
                    it.next().is_none().then_some(first)
                })
                .or_else(|| {
                    fns.iter()
                        .copied()
                        .find(|&c| keys[c as usize].0 == src_path && matches_qual(c))
                })
                .or_else(|| {
                    let mut same_mod_iter = fns
                        .iter()
                        .copied()
                        .filter(|&c| node_modules[c as usize] == src_mod && matches_qual(c));
                    let first = same_mod_iter.next()?;
                    if same_mod_iter.next().is_none() {
                        Some(first)
                    } else {
                        None
                    }
                })
                .or_else(|| {
                    let mut cross_iter = fns.iter().copied().filter(|&c| matches_qual(c));
                    let first = cross_iter.next()?;
                    if cross_iter.next().is_none() {
                        Some(first)
                    } else {
                        None
                    }
                })
        } else {
            // Unqualified bare call or non-stdlib method call.
            // 1. Same-file candidate wins (scope-safe, #314 Phase 3/4):
            //    - `self.method()` / `this.method()` stays strictly within the caller's
            //      base type scope or its explicit `Inherits` ancestor chain.
            //    - Non-`self` receiver calls (`self.field.m()`, `other.m()`) MUST NOT
            //      jump across distinct same-file types or self-loop onto the caller.
            //    - Bare calls prefer exact scope, then same base scope, then inherited
            //      ancestor scope, then unscoped free fns. Without an implicit receiver
            //      (`CallTarget::FreeFunction`) `fns` holds only the last group.
            let same_file_hit = if call.same_scope_only {
                fns.iter()
                    .copied()
                    .find(|&c| {
                        c != src
                            && keys[c as usize].0 == src_path
                            && base_scope(&keys[c as usize].3) == base_scope(&caller.3)
                    })
                    .or_else(|| find_inherited_same_scope(fns, src, caller, call.target))
            } else if call.is_other_receiver {
                None
            } else {
                fns.iter()
                    .copied()
                    .find(|&c| {
                        c != src && keys[c as usize].0 == src_path && keys[c as usize].3 == caller.3
                    })
                    .or_else(|| {
                        let cb = base_scope(&caller.3);
                        (!cb.is_empty()).then(|| {
                            fns.iter().copied().find(|&c| {
                                c != src
                                    && keys[c as usize].0 == src_path
                                    && base_scope(&keys[c as usize].3) == cb
                            })
                        })?
                    })
                    .or_else(|| find_inherited_same_scope(fns, src, caller, call.target))
                    .or_else(|| {
                        fns.iter().copied().find(|&c| {
                            c != src
                                && keys[c as usize].0 == src_path
                                && keys[c as usize].3.is_empty()
                        })
                    })
            };
            if let Some(c) = same_file_hit {
                Some(c)
            } else if !call.is_other_receiver && call.name == caller.2 && fns.contains(&src) {
                Some(src)
            } else if call.is_other_receiver && !caller.3.is_empty() && imp_files.is_none() {
                None
            } else if let Some(c) = imp_files.and_then(|files_set| {
                // 2. Imported-file + imported-scope affinity (#314 Phase 2): when an imported
                //    file declares identically named methods on distinct types (e.g. an interface
                //    and its implementing class), disambiguate using explicitly imported types.
                let scoped = imp_scopes.and_then(|scopes| {
                    let mut it = fns.iter().copied().filter(|&c| {
                        is_legal(c)
                            && files_set.contains(keys[c as usize].0.as_str())
                            && scopes.contains(keys[c as usize].3.as_str())
                    });
                    let first = it.next()?;
                    it.next().is_none().then_some(first)
                });
                scoped.or_else(|| {
                    let mut imp_iter = fns.iter().copied().filter(|&c| {
                        is_legal(c) && files_set.contains(keys[c as usize].0.as_str())
                    });
                    let first = imp_iter.next()?;
                    imp_iter.next().is_none().then_some(first)
                })
            }) {
                Some(c)
            } else {
                // 3. Unique same-module candidate.
                //    Non-`self` receiver calls (`self.field.m()`, `other.m()`) must not:
                //    - fall back when multiple candidates exist in the module (checked BEFORE
                //      excluding caller's own type or self, so `A::run` calling `other.sample()`
                //      never picks `B::sample` simply because `A::sample` was filtered out);
                //    - fall back to caller's own base type scope or another same-file type's
                //      same-named method (#314 Phase 3b/4);
                //    - fall back across module boundaries to an unimported scoped method.
                //    Distinct-name intra-file delegation (`self.helper.normalize()`) is preserved.
                let caller_base = base_scope(&caller.3);
                let raw_same_mod_count = if call.is_other_receiver {
                    fns.iter()
                        .copied()
                        .filter(|&c| {
                            is_target_callable(src_path, c)
                                && is_module_allowed(src_mod, &node_modules[c as usize])
                                && node_modules[c as usize] == src_mod
                        })
                        .count()
                } else {
                    0
                };
                let is_legal_fallback = |c: u32| -> bool {
                    if !is_legal(c) {
                        return false;
                    }
                    if call.is_other_receiver {
                        if keys[c as usize].0 == src_path && call.name == caller.2 {
                            return false;
                        }
                        if keys[c as usize].0 == src_path
                            && !caller_base.is_empty()
                            && base_scope(&keys[c as usize].3) == caller_base
                        {
                            return false;
                        }
                        if node_modules[c as usize] != src_mod && !keys[c as usize].3.is_empty() {
                            return false;
                        }
                    }
                    true
                };
                if call.is_other_receiver && raw_same_mod_count > 1 {
                    None
                } else {
                    let is_generic_receiver = call.is_other_receiver
                        && GENERIC_CROSS_MODULE_CALLS.contains(&call.name.as_str());
                    let mut same_mod_iter = fns
                        .iter()
                        .copied()
                        .filter(|&c| is_legal_fallback(c) && node_modules[c as usize] == src_mod);
                    let first_same = same_mod_iter.next();
                    let second_same = same_mod_iter.next();
                    if is_generic_receiver {
                        None
                    } else if let (Some(c), None) = (first_same, second_same) {
                        Some(c)
                    } else if first_same.is_some()
                        || call.is_other_receiver
                        || GENERIC_CROSS_MODULE_CALLS.contains(&call.name.as_str())
                    {
                        None
                    } else {
                        // 4. Globally unique legal cross-module candidate (bare/unqualified calls only).
                        let mut legal_iter = fns.iter().copied().filter(|&c| is_legal_fallback(c));
                        let first_legal = legal_iter.next();
                        let second_legal = legal_iter.next();
                        match (first_legal, second_legal) {
                            (Some(c), None) => Some(c),
                            _ => None,
                        }
                    }
                }
            }
        };

        if let Some(dst) = dst_opt {
            edge_set.insert(Edge {
                src,
                kind: edge_kind_id(EdgeKind::Calls),
                dst,
            });
        }
    }

    let mut edges: Vec<Edge> = edge_set.into_iter().collect();
    for (src_key, kind, dst_key) in &extra_edges {
        if let (Some(&src), Some(&dst)) = (id_of.get(src_key), id_of.get(dst_key)) {
            if src != dst {
                edges.push(Edge {
                    src,
                    kind: edge_kind_id(*kind),
                    dst,
                });
            }
        }
    }
    edges.sort();
    edges.dedup();
    let mut out_adj: Vec<Vec<(u32, u32)>> = vec![Vec::new(); nodes.len()];
    let mut in_adj: Vec<Vec<(u32, u32)>> = vec![Vec::new(); nodes.len()];
    for e in &edges {
        out_adj[e.src as usize].push((e.kind, e.dst));
        in_adj[e.dst as usize].push((e.kind, e.src));
    }
    CodeGraph {
        kind_dict,
        name_dict,
        path_dict,
        scope_dict,
        edge_kind_dict,
        nodes,
        edges,
        embeddings,
        out_adj,
        in_adj,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::fs;

    fn write_fixture(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rulite-codegraph-fixture-{}-{tag}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("alpha.rs"),
            r#"
/// Greets the world warmly.
pub fn greet_world() -> String {
    format_greeting()
}

/// Formats a greeting message.
pub fn format_greeting() -> String {
    String::new()
}

pub struct Greeter {
    pub name: String,
}
"#,
        )
        .unwrap();
        fs::write(
            dir.join("beta.rs"),
            r#"
use crate::alpha::greet_world;

/// Runs the greeting flow.
pub fn run_greeting() {
    greet_world();
}

pub trait Speak {}

pub struct Robot;

impl Speak for Robot {}
"#,
        )
        .unwrap();
        dir
    }

    /// INDEPENDENT reference kNN: full scan, f64 accumulation,
    /// cosine per the F2 definition restated here, sort all,
    /// truncate. Shares no code with the production path.
    fn ref_knn(
        g: &CodeGraph,
        query: &[f32],
        k: usize,
        kinds: Option<&[NodeKind]>,
    ) -> Vec<(u32, f64)> {
        let mut scored: Vec<(u32, f64)> = (0..g.node_count() as u32)
            .filter(|&n| kinds.is_none_or(|ks| ks.contains(&g.kind_of(n))))
            .map(|n| {
                let row = g.embedding_of(n);
                let mut dot = 0.0f64;
                let mut na = 0.0f64;
                let mut nb = 0.0f64;
                for i in 0..row.len() {
                    dot += row[i] as f64 * query[i] as f64;
                    na += (row[i] as f64) * (row[i] as f64);
                    nb += (query[i] as f64) * (query[i] as f64);
                }
                let d = if na == 0.0 || nb == 0.0 {
                    1.0
                } else {
                    1.0 - dot / (na.sqrt() * nb.sqrt())
                };
                (n, d)
            })
            .collect();
        scored.sort_by(|a, b| a.1.total_cmp(&b.1).then(a.0.cmp(&b.0)));
        scored.truncate(k);
        scored
    }

    /// INDEPENDENT reference BFS over the raw edge table (both
    /// directions), written from the definition.
    fn ref_expand(g: &CodeGraph, seeds: &[u32], hops: usize) -> Vec<u32> {
        let mut seen: HashSet<u32> = seeds.iter().copied().collect();
        let mut frontier: Vec<u32> = seeds.to_vec();
        for _ in 0..hops {
            let mut next = Vec::new();
            for &n in &frontier {
                for e in &g.edges {
                    let other = if e.src == n {
                        Some(e.dst)
                    } else if e.dst == n {
                        Some(e.src)
                    } else {
                        None
                    };
                    if let Some(o) = other {
                        if seen.insert(o) {
                            next.push(o);
                        }
                    }
                }
            }
            frontier = next;
        }
        let mut out: Vec<u32> = seen.into_iter().collect();
        out.sort_unstable();
        out
    }

    fn find(g: &CodeGraph, kind: NodeKind, name: &str) -> u32 {
        (0..g.node_count() as u32)
            .find(|&n| g.kind_of(n) == kind && g.name_of(n) == name)
            .unwrap_or_else(|| panic!("node {kind:?} {name} not found"))
    }

    #[test]
    fn fixture_ingest_shape_and_edges() {
        let dir = write_fixture("shape");
        let g = ingest_dir(&dir).unwrap();
        assert!(
            g.count_kind(NodeKind::File) == 2,
            "files: {:?}",
            g.name_dict.values()
        );
        assert!(g.count_kind(NodeKind::Function) >= 3);
        assert!(g.count_kind(NodeKind::Type) >= 2);
        assert!(g.count_kind(NodeKind::Trait) == 1);
        let greet = find(&g, NodeKind::Function, "greet_world");
        let fmt = find(&g, NodeKind::Function, "format_greeting");
        let run = find(&g, NodeKind::Function, "run_greeting");
        assert!(
            g.edges.iter().any(|e| e.src == greet && e.dst == fmt),
            "call greet->format"
        );
        assert!(
            g.edges.iter().any(|e| e.src == run && e.dst == greet),
            "call run->greet"
        );
        let robot = find(&g, NodeKind::Type, "Robot");
        let speak = find(&g, NodeKind::Trait, "Speak");
        assert!(
            g.edges.iter().any(|e| e.src == robot && e.dst == speak),
            "inherits Robot->Speak"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    fn callers_of(g: &CodeGraph, callee_name: &str) -> Vec<String> {
        let callee = find(g, NodeKind::Function, callee_name);
        let calls = EdgeKind::Calls as u32;
        let mut out: Vec<String> = g
            .edges
            .iter()
            .filter(|e| e.dst == callee && e.kind == calls)
            .map(|e| g.name_of(e.src).to_string())
            .collect();
        out.sort();
        out
    }

    /// Regression #246: a brace inside a string in an earlier function plus
    /// a multi-line signature on the real caller must not steal or drop the
    /// call edge.
    #[test]
    fn rust_multiline_signature_and_string_brace_call_attribution() {
        let src = r#"pub fn before() {
    let _ = "{";
}
pub fn callee() {}
pub fn after(
    _n: usize,
) {
    callee();
}
"#;
        let g = ingest_rust_files(&[("lib.rs".to_string(), src.to_string())]);
        assert_eq!(callers_of(&g, "callee"), vec!["after".to_string()]);
    }

    /// Regression #246 variants: raw-string and char-literal braces, and a
    /// body-less trait prototype between the brace holder and the caller.
    #[test]
    fn rust_brace_literals_and_trait_prototype_do_not_leak_scope() {
        let src = r##"pub fn holder() {
    let _ = r#"{"#;
    let _ = '}';
}
pub trait T {
    fn proto(
        &self,
    );
}
pub fn callee() {}
pub fn real_caller(
    _x: u8,
) {
    callee();
}
"##;
        let g = ingest_rust_files(&[("lib.rs".to_string(), src.to_string())]);
        assert_eq!(callers_of(&g, "callee"), vec!["real_caller".to_string()]);
    }

    #[test]
    fn nearest_matches_naive_reference_with_and_without_filter() {
        let dir = write_fixture("nearest");
        let g = ingest_dir(&dir).unwrap();
        let q = CodeGraph::embed_text("greeting world format message");
        for kinds in [None, Some(&[NodeKind::Function][..])] {
            let got = g.nearest(&q, 3, kinds).unwrap();
            let want = ref_knn(&g, &q, 3, kinds);
            assert_eq!(got.len(), want.len());
            for (a, b) in got.iter().zip(want.iter()) {
                assert_eq!(a.row, b.0);
                assert_eq!(a.distance, b.1);
            }
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn expand_and_blast_radius_match_naive_reference() {
        let dir = write_fixture("expand");
        let g = ingest_dir(&dir).unwrap();
        let greet = find(&g, NodeKind::Function, "greet_world");
        for hops in [0usize, 1, 2, 3] {
            assert_eq!(
                g.expand(&[greet], hops, None),
                ref_expand(&g, &[greet], hops),
                "hops {hops}"
            );
        }
        let q = CodeGraph::embed_text("greeting world");
        let blast = g.semantic_blast_radius(&q, 2, 2).unwrap();
        let seed_ids: Vec<u32> = ref_knn(&g, &q, 2, None).iter().map(|s| s.0).collect();
        assert_eq!(
            blast.seeds.iter().map(|s| s.row).collect::<Vec<_>>(),
            seed_ids
        );
        assert_eq!(blast.nodes, ref_expand(&g, &seed_ids, 2));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ingest_is_deterministic() {
        let dir = write_fixture("determ");
        let a = ingest_dir(&dir).unwrap();
        let b = ingest_dir(&dir).unwrap();
        assert_eq!(a.nodes, b.nodes);
        assert_eq!(a.edges, b.edges);
        assert_eq!(a.embeddings.as_slice(), b.embeddings.as_slice());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn declaration_lines_recorded_across_rust_ts_and_jvm() {
        let dir = std::env::temp_dir().join(format!(
            "rulite-cg-lines-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        fs::write(
            dir.join("sample.rs"),
            "// header\npub trait Greeter {}\n\npub struct Person;\n\npub fn say_hi() {}\n",
        )
        .unwrap();
        let rs_g = ingest_dir(&dir).unwrap();
        assert_eq!(rs_g.line_of(find(&rs_g, NodeKind::File, "sample.rs")), 0);
        assert_eq!(rs_g.line_of(find(&rs_g, NodeKind::Trait, "Greeter")), 2);
        assert_eq!(rs_g.line_of(find(&rs_g, NodeKind::Type, "Person")), 4);
        assert_eq!(rs_g.line_of(find(&rs_g, NodeKind::Function, "say_hi")), 6);

        #[cfg(feature = "ts-ast")]
        {
            fs::write(
                dir.join("sample.ts"),
                "// ts\nexport interface User {}\n\nexport const createUser = () => {};\nfunction helper() {}\n",
            )
            .unwrap();
            let ts_g = crate::ingest_ts::ingest_ts_dir(&dir).unwrap();
            assert_eq!(ts_g.line_of(find(&ts_g, NodeKind::File, "sample.ts")), 0);
            assert_eq!(ts_g.line_of(find(&ts_g, NodeKind::Type, "User")), 2);
            assert_eq!(
                ts_g.line_of(find(&ts_g, NodeKind::Function, "createUser")),
                4
            );
            assert_eq!(ts_g.line_of(find(&ts_g, NodeKind::Function, "helper")), 5);
        }

        fs::write(
            dir.join("Sample.kt"),
            "// kt\ninterface Runner\n\nclass Engine : Runner {\n    fun start() {}\n}\n",
        )
        .unwrap();
        let jvm_g = crate::ingest_jvm::ingest_jvm_dir(&dir).unwrap();
        assert_eq!(jvm_g.line_of(find(&jvm_g, NodeKind::File, "Sample.kt")), 0);
        assert_eq!(jvm_g.line_of(find(&jvm_g, NodeKind::Trait, "Runner")), 2);
        assert_eq!(jvm_g.line_of(find(&jvm_g, NodeKind::Type, "Engine")), 4);
        assert_eq!(jvm_g.line_of(find(&jvm_g, NodeKind::Function, "start")), 5);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn dogfood_ingest_of_this_repo() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let g = ingest_dir(&root).unwrap();
        assert!(g.node_count() > 100, "nodes {}", g.node_count());
        assert!(g.edge_count() > 100, "edges {}", g.edge_count());
        assert!(g.count_kind(NodeKind::Function) > 50);
        // the F2 search entry point itself must be in the graph
        let _ = find(&g, NodeKind::Function, "nearest_k");
        // a semantic query about vector search must surface a
        // vector-related seed in its top hits
        let blast = g
            .semantic_blast_radius_text("vector nearest neighbour search distance", 5, 1)
            .unwrap();
        assert_eq!(blast.seeds.len(), 5);
        assert!(blast.nodes.len() >= blast.seeds.len());
    }

    #[test]
    fn is_rust_leaf_target_boundary_cases() {
        assert!(is_rust_leaf_target("crates/foo/tests/integration.rs"));
        assert!(is_rust_leaf_target("crates/foo/examples/demo.rs"));
        assert!(is_rust_leaf_target("crates/foo/benches/perf.rs"));
        assert!(is_rust_leaf_target("crates/foo/src/bin/cli.rs"));
        assert!(is_rust_leaf_target("src/bin/main.rs"));
        assert!(!is_rust_leaf_target("crates/foo/src/lib.rs"));
        assert!(!is_rust_leaf_target("crates/foo/src/binary.rs"));
        assert!(!is_rust_leaf_target("crates/foo/src/bin_utils/mod.rs"));
        assert!(!is_rust_leaf_target("crates/foo/tests/fixture.ts"));
        assert!(!is_rust_leaf_target("src/tests_helper.rs"));
    }

    #[test]
    fn assemble_graph_determinism_across_repeated_runs_and_input_order() {
        let f_a = (
            "src/auth/guard.rs".to_string(),
            "pub fn require_auth() -> bool { true }\n".to_string(),
        );
        let f_b = (
            "src/billing/pay.rs".to_string(),
            "use crate::auth::guard::require_auth;\npub fn charge() -> bool { require_auth() }\n"
                .to_string(),
        );
        let f_c = (
            "src/api/checkout.rs".to_string(),
            "use crate::billing::pay::charge;\npub fn checkout() -> bool { charge() }\n"
                .to_string(),
        );
        let g1 = ingest_rust_files(&[f_a.clone(), f_b.clone(), f_c.clone()]);
        let g2 = ingest_rust_files(&[f_c, f_a, f_b]);
        assert_eq!(
            g1, g2,
            "HashMap resolution must remain order-independent and deterministic"
        );
        assert_eq!(
            build_report(&g1).to_json(),
            build_report(&g2).to_json(),
            "ARCADE report JSON must be byte-identical regardless of input order"
        );
    }

    #[test]
    fn generic_receiver_and_non_rust_test_script_guards() {
        assert!(is_non_rust_test_script("cloud/check_launch.cjs"));
        assert!(is_non_rust_test_script("cloud/test_worker.mjs"));
        assert!(is_non_rust_test_script("web/app.test.ts"));
        assert!(is_non_rust_test_script("web/app.spec.js"));
        assert!(is_non_rust_test_script("web/__tests__/helper.js"));
        assert!(is_non_rust_test_script("scripts/test_pipeline.py"));
        assert!(is_non_rust_test_script("pkg/handler_test.go"));
        assert!(!is_non_rust_test_script("cloud/worker.mjs"));
        assert!(!is_non_rust_test_script("cloud/site/arcade-view.mjs"));
        assert!(!is_non_rust_test_script("crates/foo/tests/integration.rs"));

        #[cfg(feature = "ts-ast")]
        {
            let files = vec![
                (
                    "site/view.mjs".to_string(),
                    "export function map(x) { return x; }\nexport function has(x) { return Boolean(x); }\nexport function join(a) { return a; }\nexport function refreshView() { return 1; }\n".to_string(),
                ),
                (
                    "database/pack.mjs".to_string(),
                    "export function build(hash) { return hash.refreshView(); }\n".to_string(),
                ),
                (
                    "site/consumer.mjs".to_string(),
                    "export function render(items, set, parts) { return items.map(x => x).join('') + set.has('a'); }\n".to_string(),
                ),
                (
                    "check_launch.cjs".to_string(),
                    "function test(name, fn) { return fn(name); }\n".to_string(),
                ),
                (
                    "agents.mjs".to_string(),
                    "export function run(re, s) { return re.test(s); }\n".to_string(),
                ),
                (
                    "site/explicit.mjs".to_string(),
                    "import { map } from './view.mjs';\nexport function runExplicit(x) { return map(x); }\n".to_string(),
                ),
            ];
            let g = ingest_auto::ingest_auto_files(&files);
            let calls: Vec<(&str, &str, &str, &str)> = g
                .edges
                .iter()
                .filter(|e| g.edge_kind_name(e.kind) == "calls")
                .map(|e| {
                    let s = &g.nodes[e.src as usize];
                    let d = &g.nodes[e.dst as usize];
                    (
                        g.path_dict.value(s.path).unwrap_or(""),
                        g.name_dict.value(s.name).unwrap_or(""),
                        g.path_dict.value(d.path).unwrap_or(""),
                        g.name_dict.value(d.name).unwrap_or(""),
                    )
                })
                .collect();
            // False built-in receiver calls MUST NOT resolve into unrelated helpers or test scripts
            assert!(
                !calls
                    .iter()
                    .any(|&(sp, _, dp, dn)| sp == "site/consumer.mjs"
                        && dp == "site/view.mjs"
                        && matches!(dn, "map" | "has" | "join")),
                "unexpected built-in receiver edge: {calls:?}"
            );
            assert!(
                !calls
                    .iter()
                    .any(|&(sp, _, dp, _)| sp == "agents.mjs" && dp == "check_launch.cjs"),
                "production code must not call into check_*.cjs test script: {calls:?}"
            );
            // Unimported receiver call with domain-like name MUST NOT jump across modules (Step 4 invariant)
            assert!(
                !calls
                    .iter()
                    .any(|&(sp, _, dp, dn)| sp == "database/pack.mjs"
                        && dp == "site/view.mjs"
                        && dn == "refreshView"),
                "unimported obj.refreshView() must not resolve across modules via Step 4: {calls:?}"
            );
            // Explicit imported call MUST still resolve
            assert!(
                calls
                    .iter()
                    .any(|&(sp, sn, dp, dn)| sp == "site/explicit.mjs"
                        && sn == "runExplicit"
                        && dp == "site/view.mjs"
                        && dn == "map"),
                "explicitly imported call must still resolve: {calls:?}"
            );
        }
    }

    #[cfg(feature = "ts-ast")]
    #[test]
    fn generic_receiver_and_test_script_adversarial_matrix() {
        // 1. Path classification edge cases (Windows separators, near-misses, Rust files, extensions).
        for should_be_test in [
            "cloud\\__tests__\\helper.ts",
            "a/b/__tests__/nested/util.mjs",
            "web/app.test.tsx",
            "web/app.spec.mjs",
            "scripts/test_alpha.py",
            "pkg/service_test.go",
            "src/auth_test.php",
            "web/.test.ts",
            "cloud/check_launch.cjs",
        ] {
            assert!(
                is_non_rust_test_script(should_be_test),
                "expected test script: {should_be_test}"
            );
        }
        for should_be_prod in [
            "src/my_test_runner.ts",
            "src/contest_app.js",
            "src/checking.py",
            "src/unchecked.ts",
            "src/tests/integration.rs",
            "crates/foo/test_helper.rs",
            "docs/test_plan.md",
            "scripts/test_runner",
            "web/app.test.json",
        ] {
            assert!(
                !is_non_rust_test_script(should_be_prod),
                "expected production path: {should_be_prod}"
            );
        }

        // 2. Adversarial resolution matrix: chained receivers, ambiguous same-module receivers,
        //    cross-module non-generic receivers, test-to-test vs prod-to-test, self-scope & explicit imports.
        //    Keep the default-stack inline chain at 120x (360 chained calls) so 2 MiB test threads
        //    never hit oxc recursive-descent / visitor stack limits; 1100x (~50 KB) is checked on a
        //    16 MiB stack below.
        let minified_chain = format!(
            "export function runHuge(p) {{ return p{}; }}\n",
            ".then(x => x).catch(e => e).finally(() => 0)".repeat(120)
        );
        let files_fwd = vec![
            (
                "core/helpers.mjs".to_string(),
                "export function map(x) { return x; }\n\
                 export function has(x) { return x; }\n\
                 export function listen(x) { return x; }\n\
                 export function then(x) { return x; }\n\
                 export function catch(x) { return x; }\n\
                 export function finally(x) { return x; }\n\
                 export function uniqueDomainOp(x) { return x; }\n\
                 export function customAmbig(x) { return x; }\n"
                    .to_string(),
            ),
            (
                "core/helpers2.mjs".to_string(),
                "export function customAmbig(x) { return x; }\n".to_string(),
            ),
            (
                "core/chained.mjs".to_string(),
                "export function runChained(a, getObj) {\n\
                     return a.b.c.map(x => x) + getObj().has('k') + a.listen(80) + a.customAmbig(1);\n\
                 }\n"
                    .to_string(),
            ),
            (
                "other/caller.mjs".to_string(),
                "export function callRemote(obj) { return obj.uniqueDomainOp(1); }\n\
                 export function callProdTest() { return testHelperOnly(1); }\n"
                    .to_string(),
            ),
            (
                "core/self_scope.mjs".to_string(),
                "export class Box {\n\
                     map(x) { return x; }\n\
                     useSelf(x) { return this.map(x); }\n\
                 }\n"
                    .to_string(),
            ),
            (
                "core/explicit.mjs".to_string(),
                "import { map, uniqueDomainOp } from './helpers.mjs';\n\
                 export function runExplicit(x) { return map(x) + uniqueDomainOp(x); }\n"
                    .to_string(),
            ),
            (
                "core/test_helper.mjs".to_string(),
                "export function testHelperOnly(x) { return x; }\n".to_string(),
            ),
            (
                "core/app.test.mjs".to_string(),
                "export function runSpec() { return testHelperOnly(2); }\n".to_string(),
            ),
            (
                "core/huge_utf8.mjs".to_string(),
                format!("// café 🚀 日本語\n{minified_chain}"),
            ),
        ];
        let mut files_rev = files_fwd.clone();
        files_rev.reverse();

        let g_fwd = ingest_auto::ingest_auto_files(&files_fwd);
        let g_rev = ingest_auto::ingest_auto_files(&files_rev);
        assert_eq!(
            g_fwd, g_rev,
            "CodeGraph must stay order-independent under adversarial matrix"
        );
        assert_eq!(
            build_report(&g_fwd).to_json(),
            build_report(&g_rev).to_json(),
            "ARCADE report JSON must stay order-independent under adversarial matrix"
        );

        let calls: Vec<(&str, &str, &str, &str)> = g_fwd
            .edges
            .iter()
            .filter(|e| g_fwd.edge_kind_name(e.kind) == "calls")
            .map(|e| {
                let s = &g_fwd.nodes[e.src as usize];
                let d = &g_fwd.nodes[e.dst as usize];
                (
                    g_fwd.path_dict.value(s.path).unwrap_or(""),
                    g_fwd.name_dict.value(s.name).unwrap_or(""),
                    g_fwd.path_dict.value(d.path).unwrap_or(""),
                    g_fwd.name_dict.value(d.name).unwrap_or(""),
                )
            })
            .collect();

        // Chained/generic/ambiguous receiver calls must NOT link to core/helpers*.mjs
        for forbidden_dst in ["map", "has", "listen", "customAmbig"] {
            assert!(
                !calls.iter().any(|&(sp, _, dp, dn)| sp == "core/chained.mjs"
                    && dp.starts_with("core/helpers")
                    && dn == forbidden_dst),
                "unexpected receiver fallback {forbidden_dst}: {calls:?}"
            );
        }
        // 50KB chained .then/.catch/.finally must NOT link to core/helpers.mjs
        assert!(
            !calls
                .iter()
                .any(|&(sp, _, dp, _)| sp == "core/huge_utf8.mjs" && dp == "core/helpers.mjs"),
            "minified promise chain must not resolve to unrelated helper fns: {calls:?}"
        );
        // Unimported cross-module receiver call and prod->test call must be blocked
        assert!(
            !calls.iter().any(|&(sp, _, dp, _)| sp == "other/caller.mjs"
                && (dp == "core/helpers.mjs" || dp == "core/test_helper.mjs")),
            "cross-module receiver or prod->test call leaked: {calls:?}"
        );
        // Same-scope this.map(), explicit imports, and test->test calls must remain intact
        assert!(
            calls
                .iter()
                .any(|&(sp, sn, dp, dn)| sp == "core/self_scope.mjs"
                    && sn == "useSelf"
                    && dp == "core/self_scope.mjs"
                    && dn == "map"),
            "same-scope this.map() must resolve: {calls:?}"
        );
        assert!(
            calls
                .iter()
                .any(|&(sp, sn, dp, dn)| sp == "core/explicit.mjs"
                    && sn == "runExplicit"
                    && dp == "core/helpers.mjs"
                    && dn == "map"),
            "explicit imported map() must resolve: {calls:?}"
        );
        assert!(
            calls
                .iter()
                .any(|&(sp, sn, dp, dn)| sp == "core/explicit.mjs"
                    && sn == "runExplicit"
                    && dp == "core/helpers.mjs"
                    && dn == "uniqueDomainOp"),
            "explicit imported uniqueDomainOp() must resolve: {calls:?}"
        );
        assert!(
            calls
                .iter()
                .any(|&(sp, sn, dp, dn)| sp == "core/app.test.mjs"
                    && sn == "runSpec"
                    && dp == "core/test_helper.mjs"
                    && dn == "testHelperOnly"),
            "test->test helper call must remain allowed: {calls:?}"
        );

        // 3. 50 KB single-line minified chain (3,300 nested calls) on an explicit 16 MiB stack:
        //    confirms zero false edges and fast completion (note: default 2-4 MiB debug stacks
        //    can SIGABRT in oxc recursive descent / AST walk on 3,300-deep chains).
        let deep_ok = std::thread::Builder::new()
            .stack_size(16 * 1024 * 1024)
            .spawn(|| {
                let deep_files = vec![
                    (
                        "core/helpers.mjs".to_string(),
                        "export function then(x) { return x; }\n\
                         export function catch(x) { return x; }\n\
                         export function finally(x) { return x; }\n"
                            .to_string(),
                    ),
                    (
                        "core/deep.mjs".to_string(),
                        format!(
                            "export function runDeep(p) {{ return p{}; }}\n",
                            ".then(x => x).catch(e => e).finally(() => 0)".repeat(1100)
                        ),
                    ),
                ];
                let g = ingest_auto::ingest_auto_files(&deep_files);
                !g.edges.iter().any(|e| {
                    g.edge_kind_name(e.kind) == "calls"
                        && g.path_dict.value(g.nodes[e.src as usize].path) == Some("core/deep.mjs")
                        && g.path_dict.value(g.nodes[e.dst as usize].path)
                            == Some("core/helpers.mjs")
                })
            })
            .expect("spawn 16 MiB test thread")
            .join()
            .expect("deep chain thread panicked");
        assert!(deep_ok, "50 KB minified chain leaked false helper edge");
    }
}
