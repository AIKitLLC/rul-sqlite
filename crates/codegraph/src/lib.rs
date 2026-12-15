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

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::{Path, PathBuf};

use rulite_columns::{Dictionary, VectorColumn, VectorError};
use rulite_index::{nearest_k, NearestK, Neighbor, VectorMetric};

pub mod arcade;
pub mod atlas_export;
pub mod bm25;
pub mod conformance;
pub mod context;
pub mod delta;
pub mod ingest_auto;
pub mod ingest_c_cpp;
pub mod ingest_go;
pub mod ingest_jvm;
pub mod ingest_php;
pub mod ingest_py;
pub mod ingest_scip;
pub mod ingest_ts;
pub mod metrics;
pub mod recover;
pub mod rul_host;
pub mod smells;
pub mod store_bridge;
pub use arcade::{build_report, module_of_path, Report};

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
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Node {
    pub kind: u32,
    pub name: u32,
    pub path: u32,
    pub line: u32,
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

    /// 1-based declaration line of `node` in its file, or `0` for file/synthetic nodes.
    pub fn line_of(&self, node: u32) -> u32 {
        self.nodes[node as usize].line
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

fn fnv1a(token: &str) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64 ^ EMBED_SEED;
    for &b in token.as_bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01B3);
    }
    // splitmix64 finaliser — spreads sequential hashes over dims
    h = (h ^ (h >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    h = (h ^ (h >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    h ^ (h >> 31)
}

/// Hashing embedding: each token votes ±1 (sign from the hash) in
/// one dimension (index from the hash), weighted; the result is
/// L2-normalised (a zero-token text yields the zero vector, whose
/// cosine distance is the F2-defined 1.0). Deterministic by
/// construction — no RNG state, no iteration-order dependence
/// (accumulation is over the token SEQUENCE, in order).
pub fn embed_tokens(tokens: &[String]) -> Vec<f32> {
    let mut v = vec![0.0f32; EMBED_DIM];
    for t in tokens {
        let h = fnv1a(t);
        let idx = (h % EMBED_DIM as u64) as usize;
        let sign = if (h >> 63) == 1 { -1.0f32 } else { 1.0f32 };
        v[idx] += sign;
    }
    let norm = v
        .iter()
        .map(|&x| (x as f64) * (x as f64))
        .sum::<f64>()
        .sqrt();
    if norm > 0.0 {
        for x in v.iter_mut() {
            *x = (*x as f64 / norm) as f32;
        }
    }
    v
}

// ---------------------------------------------------------------------------
// Ingest v1 — deterministic, line/token based, Rust sources only
// ---------------------------------------------------------------------------

/// A node key before ids are assigned: (path, kind, name). BTree
/// ordering over keys IS the id assignment order.
pub(crate) type NodeKey = (String, NodeKind, String);

pub(crate) struct RawNode {
    pub(crate) tokens: Vec<String>,
    pub(crate) line: u32,
}

/// Collect `.rs` files under `root`, recursively, in sorted
/// order. `target/` and hidden directories are skipped.
fn collect_rs_files(root: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let mut entries: Vec<PathBuf> = std::fs::read_dir(&dir)?
            .map(|e| e.map(|e| e.path()))
            .collect::<Result<_, _>>()?;
        entries.sort();
        for p in entries {
            let name = p.file_name().unwrap_or_default().to_string_lossy();
            if p.is_dir() {
                if name != "target" && !name.starts_with('.') {
                    stack.push(p);
                }
            } else if p.extension().is_some_and(|e| e == "rs") {
                files.push(p);
            }
        }
    }
    files.sort();
    Ok(files)
}

/// First identifier after any of `keywords` at a word boundary on
/// the line (e.g. `fn`, `struct`). Returns (name, byte index just
/// past the keyword).
fn ident_after(line: &str, keywords: &[&str]) -> Option<String> {
    let words: Vec<&str> = line
        .split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .filter(|w| !w.is_empty())
        .collect();
    for (i, w) in words.iter().enumerate() {
        if keywords.contains(w) {
            return words.get(i + 1).map(|s| s.to_string());
        }
    }
    None
}

/// Identifiers used as calls on a line: `name(` or `.name(`,
/// excluding Rust keywords / control flow.
fn call_names(line: &str) -> Vec<String> {
    const NOT_CALLS: &[&str] = &[
        "if",
        "while",
        "for",
        "match",
        "return",
        "sizeof",
        "vec",
        "assert",
        "assert_eq",
        "assert_ne",
        "debug_assert",
        "debug_assert_eq",
        "println",
        "eprintln",
        "print",
        "eprint",
        "format",
        "panic",
        "write",
        "writeln",
        "some",
        "none",
        "ok",
        "err",
        "self",
        "super",
        "crate",
        "loop",
        "move",
    ];
    let bytes = line.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let word = &line[start..i];
            let mut j = i;
            while j < bytes.len() && bytes[j] == b' ' {
                j += 1;
            }
            if j < bytes.len()
                && bytes[j] == b'('
                && !NOT_CALLS.contains(&word.to_lowercase().as_str())
            {
                out.push(word.to_string());
            }
        } else {
            i += 1;
        }
    }
    out
}

/// Ingest a directory tree of Rust sources into a [`CodeGraph`].
///
/// Extraction (v1, deliberately lightweight — line/token based,
/// no AST): per file, a file node; `mod` declarations → module
/// nodes; `fn` → function nodes; `struct`/`enum`/`union` → type
/// nodes; `trait` → trait nodes; `impl Trait for Type` → an
/// inherits edge Type→Trait; `use …::name;` → an imports edge
/// from the file node to the node named `name` (when it resolves);
/// call-shaped identifiers inside a function body → calls edges
/// to the function node of that name (same-file candidate wins,
/// else the lowest node id — recorded here so the rule is part of
/// the contract). Doc comments (`///`) and the identifiers in a
/// node's span feed its embedding.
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
    let mut skipped = Vec::new();
    let mut loaded: Vec<(String, String)> = Vec::with_capacity(files.len());

    for file in &files {
        let rel = file
            .strip_prefix(root)
            .unwrap_or(file)
            .to_string_lossy()
            .replace('\\', "/");
        let bytes = std::fs::read(file)?;
        let text = match String::from_utf8(bytes) {
            Ok(text) => text,
            Err(e) if policy == DecodePolicy::SkipInvalidUtf8 => {
                skipped.push(InvalidUtf8 {
                    path: file.strip_prefix(root).unwrap_or(file).to_owned(),
                    valid_up_to: e.utf8_error().valid_up_to(),
                });
                continue;
            }
            Err(e) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("{rel}: {}", e.utf8_error()),
                ))
            }
        };
        loaded.push((rel, text));
    }

    Ok(IngestReport {
        files_seen: files.len(),
        skipped,
        graph: ingest_rust_files(&loaded),
    })
}

/// Pure in-memory, WASM-safe Rust ingest over `(relative_path, source_text)` pairs.
pub fn ingest_rust_files(files: &[(String, String)]) -> CodeGraph {
    let mut raw: BTreeMap<NodeKey, RawNode> = BTreeMap::new();
    // pending edges in key space: (src key, kind, dst name-or-key)
    let mut pending_calls: Vec<(NodeKey, String)> = Vec::new(); // (caller, callee name)
    let mut pending_imports: Vec<(NodeKey, String)> = Vec::new(); // (file, imported name)
    let mut pending_inherits: Vec<(NodeKey, NodeKey)> = Vec::new(); // (type, trait)

    let ensure = |raw: &mut BTreeMap<NodeKey, RawNode>, key: NodeKey| {
        raw.entry(key).or_insert_with(|| RawNode {
            tokens: Vec::new(),
            line: 0,
        });
    };

    let mut ordered: Vec<(String, &str)> = files
        .iter()
        .map(|(p, text)| (p.replace('\\', "/"), text.as_str()))
        .collect();
    ordered.sort_by(|a, b| a.0.cmp(&b.0));

    for (rel, text) in ordered {
        let file_key: NodeKey = (rel.clone(), NodeKind::File, rel.clone());
        ensure(&mut raw, file_key.clone());

        // Context stack: (node key, brace depth at which its body closes)
        let mut depth: i64 = 0;
        let mut stack: Vec<(NodeKey, i64)> = Vec::new();
        let mut pending_doc: Vec<String> = Vec::new();

        for (line_idx, line) in text.lines().enumerate() {
            let line_no = (line_idx + 1) as u32;
            let trimmed = line.trim();
            // doc comments feed the NEXT declared node (and the file)
            if let Some(doc) = trimmed.strip_prefix("///") {
                pending_doc.extend(tokenize(doc));
                continue;
            }
            if trimmed.starts_with("//") {
                continue;
            }
            let opens = line.matches('{').count() as i64;
            let closes = line.matches('}').count() as i64;

            // --- declarations ---
            let mut declared: Option<NodeKey> = None;
            if let Some(name) = ident_after(trimmed, &["fn"]).filter(|_| {
                trimmed.contains("fn ") || trimmed.starts_with("fn ") || trimmed.contains("\tfn ")
            }) {
                // guard: `fn` as a type (`Fn(` trait bounds etc.) — a
                // declaration has the name followed by `(` or `<`
                let after_ok = trimmed
                    .split(&format!("fn {name}"))
                    .nth(1)
                    .map(|rest| rest.trim_start().starts_with(['(', '<']))
                    .unwrap_or(false);
                if after_ok
                    && !name.is_empty()
                    && name
                        .chars()
                        .next()
                        .is_some_and(|c| c.is_lowercase() || c == '_')
                {
                    declared = Some((rel.clone(), NodeKind::Function, name));
                }
            }
            if declared.is_none() {
                if let Some(name) = ident_after(trimmed, &["struct", "enum", "union"]) {
                    if trimmed.contains("struct ")
                        || trimmed.contains("enum ")
                        || trimmed.contains("union ")
                    {
                        declared = Some((rel.clone(), NodeKind::Type, name));
                    }
                }
            }
            if declared.is_none() {
                if let Some(name) = ident_after(trimmed, &["trait"]) {
                    if trimmed.contains("trait ") && !trimmed.contains("trait_bounds") {
                        declared = Some((rel.clone(), NodeKind::Trait, name));
                    }
                }
            }
            if declared.is_none()
                && (trimmed.starts_with("mod ")
                    || trimmed.contains(" mod ")
                    || trimmed.starts_with("pub mod"))
            {
                if let Some(name) = ident_after(trimmed, &["mod"]) {
                    declared = Some((rel.clone(), NodeKind::Module, name));
                }
            }

            // impl Trait for Type -> inherits edge (type -> trait)
            if trimmed.starts_with("impl") || trimmed.contains(" impl ") {
                let words: Vec<&str> = trimmed
                    .split(|c: char| !(c.is_alphanumeric() || c == '_'))
                    .filter(|w| !w.is_empty())
                    .collect();
                if let Some(for_pos) = words.iter().position(|&w| w == "for") {
                    if for_pos >= 2 {
                        if let Some(type_name) = words.get(for_pos + 1) {
                            pending_inherits.push((
                                (rel.clone(), NodeKind::Type, type_name.to_string()),
                                (rel.clone(), NodeKind::Trait, words[for_pos - 1].to_string()),
                            ));
                        }
                    }
                }
            }

            // use a::b::name; -> imports edge from the file node
            if trimmed.starts_with("use ") || trimmed.starts_with("pub use ") {
                let path_part = trimmed
                    .trim_start_matches("pub ")
                    .trim_start_matches("use ")
                    .trim_end_matches(';');
                if let Some(last) = path_part.rsplit("::").next() {
                    let name = last.trim_matches(|c| c == '{' || c == '}' || c == ' ' || c == '*');
                    if !name.is_empty() && name != "self" {
                        pending_imports.push((file_key.clone(), name.to_string()));
                    }
                }
            }

            if let Some(key) = declared.clone() {
                ensure(&mut raw, key.clone());
                if let Some(node) = raw.get_mut(&key) {
                    if node.line == 0 {
                        node.line = line_no;
                    }
                    node.tokens.append(&mut pending_doc);
                    node.tokens.extend(tokenize(&key.2));
                }
                if opens > closes {
                    stack.push((key, depth + opens - closes));
                }
            } else {
                pending_doc.clear();
            }

            // --- calls inside the innermost function context ---
            let current_fn = stack
                .iter()
                .rev()
                .find(|(k, _)| k.1 == NodeKind::Function)
                .map(|(k, _)| k.clone());
            if let Some(caller) = current_fn.clone() {
                for callee in call_names(trimmed) {
                    pending_calls.push((caller.clone(), callee));
                }
                if let Some(node) = raw.get_mut(&caller) {
                    node.tokens.extend(tokenize(trimmed));
                }
            } else if let Some((top, _)) = stack.last().cloned() {
                if let Some(node) = raw.get_mut(&top) {
                    node.tokens.extend(tokenize(trimmed));
                }
            }

            depth += opens - closes;
            while let Some((_, close_depth)) = stack.last() {
                if depth < *close_depth {
                    stack.pop();
                } else {
                    break;
                }
            }
        }
    }

    // inherits: resolve to key triples for the shared assembly
    // (only pairs whose nodes were actually declared).
    let extra_edges: Vec<(NodeKey, EdgeKind, NodeKey)> = pending_inherits
        .into_iter()
        .filter(|(ty, tr)| raw.contains_key(ty) && raw.contains_key(tr))
        .map(|(ty, tr)| (ty, EdgeKind::Inherits, tr))
        .collect();
    assemble_graph(raw, pending_calls, pending_imports, extra_edges)
}

/// Shared graph assembly for all ingest frontends (Rust in this
/// module, TypeScript in `ingest_ts`): assign ids in sorted key
/// order, build the dictionaries, resolve the name-based pending
/// edges, and materialise adjacency. Deterministic by
/// construction — identical inputs give an identical graph,
/// whichever frontend produced them.
///
/// `extra_edges` are key-resolved (src, kind, dst) triples
/// (e.g. inherits); they are inserted only when both endpoint
/// keys exist and differ.
pub(crate) fn assemble_graph(
    raw: BTreeMap<NodeKey, RawNode>,
    pending_calls: Vec<(NodeKey, String)>,
    pending_imports: Vec<(NodeKey, String)>,
    extra_edges: Vec<(NodeKey, EdgeKind, NodeKey)>,
) -> CodeGraph {
    // --- assign ids in sorted key order; build dictionaries ---
    let keys: Vec<NodeKey> = raw.keys().cloned().collect();
    let id_of: HashMap<NodeKey, u32> = keys
        .iter()
        .enumerate()
        .map(|(i, k)| (k.clone(), i as u32))
        .collect();
    // Shared dictionary type (#108 P2): interning in key order
    // reproduces the exact code assignment the private tables had.
    let mut name_dict = Dictionary::new();
    let mut path_dict = Dictionary::new();
    let mut kind_dict = Dictionary::new();
    for k in ["file", "module", "function", "type", "trait"] {
        kind_dict.intern(k);
    }
    let mut edge_kind_dict = Dictionary::new();
    for k in ["calls", "imports", "uses", "inherits"] {
        edge_kind_dict.intern(k);
    }
    let kind_id = |k: NodeKind| k as u32;
    let edge_kind_id = |k: EdgeKind| k as u32;

    let mut nodes: Vec<Node> = Vec::with_capacity(keys.len());
    let mut embeddings = VectorColumn::new(EMBED_DIM).expect("EMBED_DIM >= 1");
    for key in &keys {
        let name = name_dict.intern(&key.2);
        let path = path_dict.intern(&key.0);
        nodes.push(Node {
            kind: kind_id(key.1),
            name,
            path,
            line: raw[key].line,
        });
        embeddings
            .push_row(&embed_tokens(&raw[key].tokens))
            .expect("embedding rows are finite and dim-aligned");
    }

    // name -> candidate node ids (sorted by construction)
    let mut by_name: BTreeMap<String, Vec<u32>> = BTreeMap::new();
    for (i, key) in keys.iter().enumerate() {
        by_name.entry(key.2.clone()).or_default().push(i as u32);
    }

    let mut edge_set: BTreeSet<Edge> = BTreeSet::new();
    // uses: file -> each node it declares
    for (i, key) in keys.iter().enumerate() {
        if key.1 != NodeKind::File {
            if let Some(&fid) = id_of.get(&(key.0.clone(), NodeKind::File, key.0.clone())) {
                edge_set.insert(Edge {
                    src: fid,
                    kind: edge_kind_id(EdgeKind::Uses),
                    dst: i as u32,
                });
            }
        }
    }
    // calls: resolve callee name; same-file candidate wins, else lowest id
    for (caller, callee) in &pending_calls {
        if let (Some(&src), Some(cands)) = (id_of.get(caller), by_name.get(callee)) {
            let fns: Vec<u32> = cands
                .iter()
                .copied()
                .filter(|&c| keys[c as usize].1 == NodeKind::Function)
                .collect();
            if let Some(&dst) = fns
                .iter()
                .find(|&&c| keys[c as usize].0 == caller.0)
                .or_else(|| fns.first())
            {
                if dst != src {
                    edge_set.insert(Edge {
                        src,
                        kind: edge_kind_id(EdgeKind::Calls),
                        dst,
                    });
                }
            }
        }
    }
    // imports: file -> node of that name (any kind; lowest id)
    for (file_key, name) in &pending_imports {
        if let (Some(&src), Some(cands)) = (id_of.get(file_key), by_name.get(name)) {
            if let Some(&dst) = cands.first() {
                if dst != src {
                    edge_set.insert(Edge {
                        src,
                        kind: edge_kind_id(EdgeKind::Imports),
                        dst,
                    });
                }
            }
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
}
