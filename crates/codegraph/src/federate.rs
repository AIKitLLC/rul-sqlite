//! Lightweight cross-repo federation manifest (`rulite-codegraph.json`, issue #305).
//!
//! Local/offline counterpart to Google SpannerCG's `spannercg.json` without
//! Cloud Spanner or a 16 GB Docker Omni container: a tiny JSON manifest points
//! to per-repository `rulite-store` snapshots, `.scip` indexes, or source
//! directories (with optional SHA-256 `MANIFEST` integrity pins).
//!
//! Each member repository is namespaced as `<repo>/<relative_path>` and merged
//! deterministically into one canonical [`CodeGraph`] with cross-repo symbol
//! edges connecting consumers to unambiguously exported symbols in sibling
//! repositories.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use rulite_columns::{Dictionary, VectorColumn};
use rulite_store::Store;

use crate::atlas_export::ingest_dir_for_lang;
use crate::ingest_scip::ingest_scip_path;
use crate::store_bridge::load_graph;
use crate::{CodeGraph, Edge, EdgeKind, FnComplexity, Node, NodeKey, NodeKind, EMBED_DIM};

/// One member repository entry declared in `rulite-codegraph.json`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepoEntry {
    pub name: String,
    pub store_path: Option<String>,
    pub scip_path: Option<String>,
    pub root: Option<String>,
    pub lang: String,
    pub commit: Option<String>,
    pub manifest_sha256: Option<String>,
}

/// Parsed `rulite-codegraph.json` workspace federation manifest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FederationManifest {
    pub version: u64,
    pub workspace: String,
    pub repos: Vec<RepoEntry>,
}

/// Per-repository summary returned after loading a federated workspace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FederatedRepoSummary {
    pub name: String,
    pub source_kind: &'static str,
    pub nodes: usize,
    pub edges: usize,
    pub commit: Option<String>,
    pub sha256_verified: bool,
}

/// Merged cross-repo code graph produced by [`load_federated_manifest`].
#[derive(Clone, Debug)]
pub struct FederatedGraph {
    pub workspace: String,
    pub graph: CodeGraph,
    pub repos: Vec<FederatedRepoSummary>,
    pub cross_repo_edges: usize,
}

// ---------------------------------------------------------------------------
// Minimal zero-dependency JSON parser for `rulite-codegraph.json`
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
enum JsonVal {
    Null,
    Bool,
    Num(f64),
    Str(String),
    Arr(Vec<JsonVal>),
    Obj(BTreeMap<String, JsonVal>),
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonParser<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            bytes: input.as_bytes(),
            pos: 0,
        }
    }

    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() {
            match self.bytes[self.pos] {
                b' ' | b'\t' | b'\r' | b'\n' => self.pos += 1,
                _ => break,
            }
        }
    }

    fn peek(&mut self) -> Option<u8> {
        self.skip_ws();
        self.bytes.get(self.pos).copied()
    }

    fn parse_value(&mut self) -> Result<JsonVal, String> {
        enum Frame {
            Arr(Vec<JsonVal>),
            Obj(BTreeMap<String, JsonVal>, String),
        }

        const MAX_DEPTH: usize = 32;
        let mut stack: Vec<Frame> = Vec::new();

        loop {
            let mut val = match self.peek() {
                Some(b'{') => {
                    self.pos += 1;
                    if self.peek() == Some(b'}') {
                        self.pos += 1;
                        JsonVal::Obj(BTreeMap::new())
                    } else {
                        if stack.len() >= MAX_DEPTH {
                            return Err("json: nesting depth limit exceeded".to_string());
                        }
                        let key = self.parse_str()?;
                        if self.peek() != Some(b':') {
                            return Err(format!("json: expected ':' at offset {}", self.pos));
                        }
                        self.pos += 1;
                        stack.push(Frame::Obj(BTreeMap::new(), key));
                        continue;
                    }
                }
                Some(b'[') => {
                    self.pos += 1;
                    if self.peek() == Some(b']') {
                        self.pos += 1;
                        JsonVal::Arr(Vec::new())
                    } else {
                        if stack.len() >= MAX_DEPTH {
                            return Err("json: nesting depth limit exceeded".to_string());
                        }
                        stack.push(Frame::Arr(Vec::new()));
                        continue;
                    }
                }
                Some(b'"') => JsonVal::Str(self.parse_str()?),
                Some(b't') => {
                    self.expect_lit(b"true")?;
                    JsonVal::Bool
                }
                Some(b'f') => {
                    self.expect_lit(b"false")?;
                    JsonVal::Bool
                }
                Some(b'n') => {
                    self.expect_lit(b"null")?;
                    JsonVal::Null
                }
                Some(b'-' | b'0'..=b'9') => JsonVal::Num(self.parse_num()?),
                Some(c) => {
                    return Err(format!(
                        "json: unexpected byte '{}' at offset {}",
                        c as char, self.pos
                    ))
                }
                None => return Err("json: unexpected EOF".to_string()),
            };

            loop {
                match stack.pop() {
                    None => return Ok(val),
                    Some(Frame::Arr(mut items)) => {
                        items.push(val);
                        match self.peek() {
                            Some(b',') => {
                                self.pos += 1;
                                stack.push(Frame::Arr(items));
                                break;
                            }
                            Some(b']') => {
                                self.pos += 1;
                                val = JsonVal::Arr(items);
                            }
                            _ => {
                                return Err(format!(
                                    "json: expected ',' or ']' at offset {}",
                                    self.pos
                                ))
                            }
                        }
                    }
                    Some(Frame::Obj(mut map, key)) => {
                        map.insert(key, val);
                        match self.peek() {
                            Some(b',') => {
                                self.pos += 1;
                                let next_key = self.parse_str()?;
                                if self.peek() != Some(b':') {
                                    return Err(format!(
                                        "json: expected ':' at offset {}",
                                        self.pos
                                    ));
                                }
                                self.pos += 1;
                                stack.push(Frame::Obj(map, next_key));
                                break;
                            }
                            Some(b'}') => {
                                self.pos += 1;
                                val = JsonVal::Obj(map);
                            }
                            _ => {
                                return Err(format!(
                                    "json: expected ',' or '}}' at offset {}",
                                    self.pos
                                ))
                            }
                        }
                    }
                }
            }
        }
    }

    fn expect_lit(&mut self, lit: &[u8]) -> Result<(), String> {
        self.skip_ws();
        if self.bytes[self.pos..].starts_with(lit) {
            self.pos += lit.len();
            Ok(())
        } else {
            Err(format!("json: invalid literal at offset {}", self.pos))
        }
    }

    /// Read exactly four ASCII hex digits of a `\u` escape.
    fn parse_hex4(&mut self) -> Result<u32, String> {
        if self.pos + 4 > self.bytes.len() {
            return Err("json: truncated \\u escape".to_string());
        }
        let hex = std::str::from_utf8(&self.bytes[self.pos..self.pos + 4])
            .map_err(|_| "json: invalid utf8 in \\u escape".to_string())?;
        // `from_str_radix` alone would also accept a leading '+'.
        if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!("json: invalid \\u{hex}"));
        }
        let code = u32::from_str_radix(hex, 16).map_err(|_| format!("json: invalid \\u{hex}"))?;
        self.pos += 4;
        Ok(code)
    }

    fn parse_str(&mut self) -> Result<String, String> {
        self.skip_ws();
        if self.bytes.get(self.pos) != Some(&b'"') {
            return Err(format!("json: expected '\"' at offset {}", self.pos));
        }
        self.pos += 1;
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            self.pos += 1;
            match b {
                b'"' => return Ok(out),
                b'\\' => {
                    if self.pos >= self.bytes.len() {
                        return Err("json: truncated string escape".to_string());
                    }
                    let esc = self.bytes[self.pos];
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{0008}'),
                        b'f' => out.push('\u{000C}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let mut code = self.parse_hex4()?;
                            // A high surrogate is only valid with a low one right after it.
                            if (0xD800..0xDC00).contains(&code)
                                && self.bytes[self.pos..].starts_with(b"\\u")
                            {
                                self.pos += 2;
                                let lo = self.parse_hex4()?;
                                if !(0xDC00..0xE000).contains(&lo) {
                                    return Err(format!("json: invalid codepoint {code}"));
                                }
                                code = 0x1_0000 + ((code - 0xD800) << 10) + (lo - 0xDC00);
                            }
                            let ch = char::from_u32(code)
                                .ok_or_else(|| format!("json: invalid codepoint {code}"))?;
                            out.push(ch);
                        }
                        other => {
                            return Err(format!("json: unsupported escape \\{}", other as char))
                        }
                    }
                }
                _ => {
                    // Preserve UTF-8 multi-byte characters cleanly.
                    let start = self.pos - 1;
                    let s = std::str::from_utf8(&self.bytes[start..])
                        .map_err(|_| "json: invalid utf8 in string".to_string())?;
                    let ch = s.chars().next().unwrap();
                    out.push(ch);
                    self.pos = start + ch.len_utf8();
                }
            }
        }
        Err("json: unterminated string".to_string())
    }

    fn parse_num(&mut self) -> Result<f64, String> {
        self.skip_ws();
        let start = self.pos;
        while self.pos < self.bytes.len() {
            match self.bytes[self.pos] {
                b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9' => self.pos += 1,
                _ => break,
            }
        }
        let s = std::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|_| "json: invalid utf8 in number".to_string())?;
        s.parse::<f64>()
            .map_err(|_| format!("json: invalid number {s:?}"))
    }
}

fn opt_str_field(obj: &BTreeMap<String, JsonVal>, key: &str) -> Result<Option<String>, String> {
    match obj.get(key) {
        None | Some(JsonVal::Null) => Ok(None),
        Some(JsonVal::Str(s)) if !s.is_empty() => Ok(Some(s.clone())),
        Some(JsonVal::Str(_)) => Ok(None),
        Some(_) => Err(format!("manifest field `{key}` must be a string or null")),
    }
}

/// Parse and strictly validate a `rulite-codegraph.json` manifest string.
pub fn parse_manifest(text: &str) -> Result<FederationManifest, String> {
    let mut p = JsonParser::new(text);
    let root = p.parse_value()?;
    if p.peek().is_some() {
        return Err("manifest: trailing characters after root JSON object".to_string());
    }
    let JsonVal::Obj(map) = root else {
        return Err("manifest: top-level value must be a JSON object".to_string());
    };
    let version = match map.get("version") {
        Some(JsonVal::Num(n)) if *n == 1.0 => 1u64,
        Some(JsonVal::Num(n)) => {
            return Err(format!(
                "manifest: unsupported version {n} (expected version 1)"
            ))
        }
        _ => return Err("manifest: missing integer field `version` (expected 1)".to_string()),
    };
    let workspace = match map.get("workspace") {
        Some(JsonVal::Str(s)) if !s.trim().is_empty() => s.trim().to_string(),
        None => "workspace".to_string(),
        _ => return Err("manifest: field `workspace` must be a non-empty string".to_string()),
    };
    let Some(JsonVal::Arr(repo_vals)) = map.get("repos") else {
        return Err("manifest: missing required array field `repos`".to_string());
    };
    if repo_vals.is_empty() {
        return Err("manifest: `repos` array must contain at least one repository".to_string());
    }

    let mut repos = Vec::with_capacity(repo_vals.len());
    let mut seen_names = BTreeSet::new();
    for (idx, rv) in repo_vals.iter().enumerate() {
        let JsonVal::Obj(rmap) = rv else {
            return Err(format!("manifest: repos[{idx}] must be an object"));
        };
        let Some(name) = opt_str_field(rmap, "name")? else {
            return Err(format!("manifest: repos[{idx}] missing non-empty `name`"));
        };
        if name.contains('/') || name.contains('\\') || name.contains("..") {
            return Err(format!(
                "manifest: repos[{idx}] invalid repo name {name:?} (must not contain path separators or '..')"
            ));
        }
        if !seen_names.insert(name.clone()) {
            return Err(format!("manifest: duplicate repo name {name:?}"));
        }
        let store_path = opt_str_field(rmap, "store_path")?;
        let scip_path = opt_str_field(rmap, "scip_path")?;
        let root_path = opt_str_field(rmap, "root")?;
        if store_path.is_none() && scip_path.is_none() && root_path.is_none() {
            return Err(format!(
                "manifest: repo {name:?} must specify at least one of `store_path`, `scip_path`, or `root`"
            ));
        }
        let lang = opt_str_field(rmap, "lang")?.unwrap_or_else(|| "auto".to_string());
        let commit = opt_str_field(rmap, "commit")?;
        let manifest_sha256 = opt_str_field(rmap, "manifest_sha256")?;
        if let Some(ref sha) = manifest_sha256 {
            if sha.len() != 64 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(format!(
                    "manifest: repo {name:?} has invalid `manifest_sha256` (expected 64 hex chars)"
                ));
            }
        }
        repos.push(RepoEntry {
            name,
            store_path,
            scip_path,
            root: root_path,
            lang,
            commit,
            manifest_sha256,
        });
    }
    repos.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(FederationManifest {
        version,
        workspace,
        repos,
    })
}

// ---------------------------------------------------------------------------
// Minimal zero-dependency FIPS 180-4 SHA-256 (for store MANIFEST pin checks)
// ---------------------------------------------------------------------------

fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for block in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (slot, word) in w[..16].iter_mut().zip(block.as_chunks::<4>().0) {
            *slot = u32::from_be_bytes(*word);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }
    let mut out = String::with_capacity(64);
    for word in h {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{word:08x}");
    }
    out
}

fn resolve_path(base_dir: &Path, raw: &str) -> PathBuf {
    let p = Path::new(raw);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        base_dir.join(p)
    }
}

/// Federate pre-loaded `(repo_name, CodeGraph)` pairs into a single canonical
/// multi-repo [`CodeGraph`] with deterministic cross-repo symbol & import edges.
pub fn federate_graphs(
    _workspace: &str,
    member_graphs: Vec<(String, CodeGraph)>,
) -> (CodeGraph, usize) {
    // 1. Collect namespaced nodes: `<repo>/<path>`.
    let mut node_meta: BTreeMap<NodeKey, (u32, FnComplexity, Vec<f32>, usize)> = BTreeMap::new();
    for (repo_idx, (repo_name, g)) in member_graphs.iter().enumerate() {
        for id in 0..g.node_count() as u32 {
            let ns_path = format!("{repo_name}/{}", g.path_of(id));
            let key: NodeKey = (
                ns_path,
                g.kind_of(id),
                g.name_of(id).to_string(),
                g.scope_of(id).to_string(),
            );
            node_meta.entry(key).or_insert_with(|| {
                (
                    g.line_of(id),
                    g.complexity_of(id),
                    g.embedding_of(id).to_vec(),
                    repo_idx,
                )
            });
        }
    }

    let keys: Vec<NodeKey> = node_meta.keys().cloned().collect();
    let mut key_to_id: BTreeMap<NodeKey, u32> = BTreeMap::new();
    let mut node_repo: Vec<usize> = Vec::with_capacity(keys.len());
    let mut name_dict = Dictionary::new();
    let mut path_dict = Dictionary::new();
    let mut scope_dict = Dictionary::new();
    scope_dict.intern("");
    let mut kind_dict = Dictionary::new();
    for k in ["file", "module", "function", "type", "trait"] {
        kind_dict.intern(k);
    }
    let mut edge_kind_dict = Dictionary::new();
    for k in ["calls", "imports", "uses", "inherits"] {
        edge_kind_dict.intern(k);
    }

    let mut nodes = Vec::with_capacity(keys.len());
    let mut embeddings = VectorColumn::new(EMBED_DIM).expect("EMBED_DIM >= 1");
    for (idx, key) in keys.iter().enumerate() {
        key_to_id.insert(key.clone(), idx as u32);
        let (line, comp, emb, repo_idx) = &node_meta[key];
        node_repo.push(*repo_idx);
        let name = name_dict.intern(&key.2);
        let path = path_dict.intern(&key.0);
        let scope = scope_dict.intern(&key.3);
        nodes.push(Node {
            kind: key.1 as u32,
            name,
            path,
            scope,
            line: *line,
            cyclomatic: comp.cyclomatic,
            cognitive: comp.cognitive,
            max_loop_depth: comp.max_loop_depth,
            loc: comp.loc,
        });
        embeddings
            .push_row(emb)
            .expect("federated embedding rows are finite and dim-aligned");
    }

    // 2. Preserve all intra-repo edges verbatim.
    let mut edge_set: BTreeSet<Edge> = BTreeSet::new();
    for (repo_name, g) in &member_graphs {
        let remap: Vec<u32> = (0..g.node_count() as u32)
            .map(|id| {
                let ns_path = format!("{repo_name}/{}", g.path_of(id));
                let key: NodeKey = (
                    ns_path,
                    g.kind_of(id),
                    g.name_of(id).to_string(),
                    g.scope_of(id).to_string(),
                );
                key_to_id[&key]
            })
            .collect();
        for e in &g.edges {
            edge_set.insert(Edge {
                src: remap[e.src as usize],
                kind: e.kind,
                dst: remap[e.dst as usize],
            });
        }
    }

    // 3. Deterministic cross-repo linker:
    //    Build an index of symbols per `(kind, name)` defined across repos.
    //    When a consumer repo declares a `Module`/`File` node referencing a
    //    sibling repo's name (normalized `-` -> `_`) or shares a globally
    //    unique symbol reference (`Function`/`Type`/`Trait`, len >= 5) with a
    //    provider repo, emit a cross-repo `Imports` or `Uses` edge.
    let mut repo_anchor: BTreeMap<usize, u32> = BTreeMap::new();
    let mut unique_exports: BTreeMap<String, Vec<(usize, u32, NodeKind)>> = BTreeMap::new();
    for (idx, key) in keys.iter().enumerate() {
        let nid = idx as u32;
        let r_idx = node_repo[idx];
        if key.1 == NodeKind::File {
            repo_anchor.entry(r_idx).or_insert(nid);
        }
        if matches!(key.1, NodeKind::Function | NodeKind::Type | NodeKind::Trait)
            && key.2.len() >= 5
        {
            unique_exports
                .entry(key.2.clone())
                .or_default()
                .push((r_idx, nid, key.1));
        }
    }

    let norm_repo_names: Vec<String> = member_graphs
        .iter()
        .map(|(n, _)| n.replace('-', "_").to_ascii_lowercase())
        .collect();

    let imports_kind = EdgeKind::Imports as u32;
    let uses_kind = EdgeKind::Uses as u32;
    let before_edges = edge_set.len();

    // Link consumer `Module`/`File` nodes whose name matches another repo's
    // normalized package name -> provider repo anchor file.
    for (idx, key) in keys.iter().enumerate() {
        let src_id = idx as u32;
        let src_repo = node_repo[idx];
        if key.1 == NodeKind::Module {
            let norm_mod = key.2.replace('-', "_").to_ascii_lowercase();
            for (dst_repo, rname) in norm_repo_names.iter().enumerate() {
                if dst_repo != src_repo && norm_mod == *rname {
                    if let Some(&anchor) = repo_anchor.get(&dst_repo) {
                        edge_set.insert(Edge {
                            src: src_id,
                            kind: imports_kind,
                            dst: anchor,
                        });
                    }
                }
            }
        }
    }

    // Link cross-repo shared symbol names when a symbol exists in exactly two
    // distinct repos (e.g. provider defines it with fan_in >= 0 / non-zero loc
    // or earlier repo defines interface/trait and consumer implements/uses it).
    for entries in unique_exports.values() {
        let mut by_repo: BTreeMap<usize, u32> = BTreeMap::new();
        for &(r_idx, nid, _) in entries {
            by_repo.entry(r_idx).or_insert(nid);
        }
        if by_repo.len() >= 2 && by_repo.len() <= 4 {
            let repo_nodes: Vec<(usize, u32)> = by_repo.into_iter().collect();
            // Treat the node with larger `loc` (implementation/definition) or
            // lowest canonical id as provider and link sibling cross-repo references.
            let provider = *repo_nodes
                .iter()
                .max_by(|a, b| {
                    nodes[a.1 as usize]
                        .loc
                        .cmp(&nodes[b.1 as usize].loc)
                        .then_with(|| b.1.cmp(&a.1))
                })
                .unwrap();
            for &(r_idx, nid) in &repo_nodes {
                if r_idx != provider.0 {
                    edge_set.insert(Edge {
                        src: nid,
                        kind: uses_kind,
                        dst: provider.1,
                    });
                }
            }
        }
    }

    let cross_repo_edges = edge_set.len().saturating_sub(before_edges);

    let edges: Vec<Edge> = edge_set.into_iter().collect();
    let mut out_adj = vec![Vec::new(); nodes.len()];
    let mut in_adj = vec![Vec::new(); nodes.len()];
    for e in &edges {
        out_adj[e.src as usize].push((e.kind, e.dst));
        in_adj[e.dst as usize].push((e.kind, e.src));
    }

    (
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
        },
        cross_repo_edges,
    )
}

/// Load a `rulite-codegraph.json` workspace federation manifest from disk,
/// verifying any declared `manifest_sha256` store pins (fail-closed) and
/// returning one unified multi-repo [`FederatedGraph`].
pub fn load_federated_manifest(manifest_path: &Path) -> Result<FederatedGraph, String> {
    let text = std::fs::read_to_string(manifest_path)
        .map_err(|e| format!("read federation manifest {}: {e}", manifest_path.display()))?;
    let manifest = parse_manifest(&text)?;
    let base_dir = manifest_path.parent().unwrap_or_else(|| Path::new("."));

    let mut member_graphs = Vec::with_capacity(manifest.repos.len());
    let mut summaries = Vec::with_capacity(manifest.repos.len());

    for entry in &manifest.repos {
        let (graph, source_kind, sha_verified) = if let Some(ref sp) = entry.store_path {
            let store_dir = resolve_path(base_dir, sp);
            let mfile = store_dir.join("MANIFEST");
            if !mfile.is_file() {
                return Err(format!(
                    "repo {:?}: store directory {} missing MANIFEST",
                    entry.name,
                    store_dir.display()
                ));
            }
            let sha_ok = if let Some(ref want_sha) = entry.manifest_sha256 {
                let raw = std::fs::read(&mfile)
                    .map_err(|e| format!("repo {:?}: read MANIFEST: {e}", entry.name))?;
                let got = sha256_hex(&raw);
                if !got.eq_ignore_ascii_case(want_sha) {
                    return Err(format!(
                        "repo {:?}: MANIFEST sha256 mismatch (want {want_sha}, got {got})",
                        entry.name
                    ));
                }
                true
            } else {
                false
            };
            let store = Store::open(&store_dir)
                .map_err(|e| format!("repo {:?}: open store: {e}", entry.name))?;
            let g = load_graph(&store)
                .map_err(|e| format!("repo {:?}: load_graph: {e}", entry.name))?
                .ok_or_else(|| format!("repo {:?}: store contains no code graph", entry.name))?;
            (g, "store", sha_ok)
        } else if let Some(ref scip) = entry.scip_path {
            let p = resolve_path(base_dir, scip);
            let g = ingest_scip_path(&p)
                .map_err(|e| format!("repo {:?}: ingest_scip {}: {e}", entry.name, p.display()))?;
            (g, "scip", false)
        } else if let Some(ref root) = entry.root {
            let p = resolve_path(base_dir, root);
            let g = ingest_dir_for_lang(&p, &entry.lang).map_err(|e| {
                format!(
                    "repo {:?}: ingest {} ({}): {e}",
                    entry.name,
                    p.display(),
                    entry.lang
                )
            })?;
            (g, "source", false)
        } else {
            unreachable!("validated by parse_manifest")
        };

        summaries.push(FederatedRepoSummary {
            name: entry.name.clone(),
            source_kind,
            nodes: graph.node_count(),
            edges: graph.edge_count(),
            commit: entry.commit.clone(),
            sha256_verified: sha_verified,
        });
        member_graphs.push((entry.name.clone(), graph));
    }

    let (graph, cross_repo_edges) = federate_graphs(&manifest.workspace, member_graphs);
    Ok(FederatedGraph {
        workspace: manifest.workspace,
        graph,
        repos: summaries,
        cross_repo_edges,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store_bridge::save_graph_replace;

    #[test]
    fn federate_manifest_loads_persisted_stores_verifies_sha_and_links_repos() {
        let dir = std::env::temp_dir().join(format!("rulite-federate-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let core_g = crate::ingest_rust_files(&[(
            "src/auth.rs".into(),
            "pub fn verify_session_token(x: u64) -> u64 {\n    if x > 0 { x ^ 0x55 } else { 0 }\n}\n"
                .into(),
        )]);
        let api_g = crate::ingest_rust_files(&[(
            "src/handler.rs".into(),
            "pub fn verify_session_token(x: u64) -> u64 { x }\npub fn handle_login(v: u64) -> u64 { verify_session_token(v) }\n"
                .into(),
        )]);

        let core_store_dir = dir.join("stores/core-auth");
        let core_store = Store::open_compressed(&core_store_dir).unwrap();
        save_graph_replace(&core_store, &core_g).unwrap();
        let core_sha = sha256_hex(&std::fs::read(core_store_dir.join("MANIFEST")).unwrap());

        let api_store_dir = dir.join("stores/api-gateway");
        let api_store = Store::open_compressed(&api_store_dir).unwrap();
        save_graph_replace(&api_store, &api_g).unwrap();

        let manifest_path = dir.join("rulite-codegraph.json");
        let manifest_json = format!(
            r#"{{
  "version": 1,
  "workspace": "aikit-demo",
  "repos": [
    {{
      "name": "core-auth",
      "store_path": "stores/core-auth",
      "commit": "aaa1111",
      "manifest_sha256": "{core_sha}"
    }},
    {{
      "name": "api-gateway",
      "store_path": "stores/api-gateway",
      "commit": "bbb2222"
    }}
  ]
}}"#
        );
        std::fs::write(&manifest_path, &manifest_json).unwrap();

        let fed = load_federated_manifest(&manifest_path).unwrap();
        assert_eq!(fed.workspace, "aikit-demo");
        assert_eq!(fed.repos.len(), 2);
        assert!(fed
            .repos
            .iter()
            .any(|r| r.name == "core-auth" && r.sha256_verified));
        assert!(fed.cross_repo_edges >= 1, "expected cross-repo symbol link");

        // Paths are cleanly namespaced per repo.
        assert!((0..fed.graph.node_count() as u32)
            .any(|id| fed.graph.path_of(id) == "core-auth/src/auth.rs"));
        assert!((0..fed.graph.node_count() as u32)
            .any(|id| fed.graph.path_of(id) == "api-gateway/src/handler.rs"));

        // Fail-closed on corrupted SHA-256 pin.
        let bad_manifest = dir.join("bad.json");
        std::fs::write(
            &bad_manifest,
            manifest_json.replace(&core_sha, &"0".repeat(64)),
        )
        .unwrap();
        let err = load_federated_manifest(&bad_manifest).unwrap_err();
        assert!(err.contains("sha256 mismatch"), "got: {err}");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
