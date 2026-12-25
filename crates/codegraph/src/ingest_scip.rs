//! Tier 2 Official Compiler Semantic Ingest — zero-dependency, pure-Rust,
//! WASM-safe binary SCIP (`.scip` protobuf wire format) frontend for
//! [`CodeGraph`].
//!
//! Accepts native `.scip` index files produced by each language's official
//! compiler/type-checker (`scip-typescript` via Bun/Node, `rust-analyzer scip`,
//! `scip-java` for `javac`/`kotlinc`, `scip-go`, `scip-python`, `scip-clang`).
//!
//! Because SCIP symbols are globally canonicalized by the language's own
//! type-checker, every call/import/uses/inherits edge is resolved by exact
//! symbol identity — eliminating name collisions (e.g. `UserRepo.save()` vs
//! `OrderRepo.save()` in the same file) while keeping the `rulite` WASM
//! footprint at zero extra dependencies.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::io;
use std::path::{Path, PathBuf};

use crate::complexity::complexity_for_source_span;
use crate::{
    assemble_graph, tokenize, CodeGraph, EdgeKind, FnComplexity, NodeKey, NodeKind, RawNode,
};

// SCIP SymbolRole bitmask (official scip.proto).
const ROLE_DEFINITION: i32 = 0x1;
const ROLE_IMPORT: i32 = 0x2;

// ---------------------------------------------------------------------------
// Minimal zero-dependency protobuf wire decoder (RFC / protobuf3 wire spec)
// ---------------------------------------------------------------------------

struct WireReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> WireReader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn is_eof(&self) -> bool {
        self.pos >= self.buf.len()
    }

    #[inline]
    fn read_varint(&mut self) -> io::Result<u64> {
        if self.pos >= self.buf.len() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "scip: truncated varint",
            ));
        }
        let first = self.buf[self.pos];
        if first < 0x80 {
            self.pos += 1;
            return Ok(first as u64);
        }
        self.read_varint_slow()
    }

    #[cold]
    fn read_varint_slow(&mut self) -> io::Result<u64> {
        let mut out: u64 = 0;
        let mut shift: u32 = 0;
        for step in 0..10 {
            if self.pos >= self.buf.len() {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "scip: truncated varint",
                ));
            }
            let b = self.buf[self.pos];
            self.pos += 1;
            if step == 9 {
                if b & 0x80 != 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "scip: overlong varint (>10 bytes)",
                    ));
                }
                if b > 0x01 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "scip: varint overflows u64",
                    ));
                }
            }
            out |= ((b & 0x7f) as u64) << shift;
            if b & 0x80 == 0 {
                return Ok(out);
            }
            shift += 7;
        }
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "scip: overlong varint (>10 bytes)",
        ))
    }

    #[inline]
    fn read_tag(&mut self) -> io::Result<(u32, u8)> {
        let raw = self.read_varint()?;
        let wire_type = (raw & 0x7) as u8;
        let field_num_u64 = raw >> 3;
        if field_num_u64 == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "scip: invalid field number 0",
            ));
        }
        let field_num = u32::try_from(field_num_u64).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidData, "scip: field number overflow")
        })?;
        Ok((field_num, wire_type))
    }

    #[inline]
    fn read_bytes(&mut self) -> io::Result<&'a [u8]> {
        let len = usize::try_from(self.read_varint()?)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "scip: length overflow"))?;
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "scip: length overflow"))?;
        if end > self.buf.len() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "scip: length-delimited field extends past EOF",
            ));
        }
        let slice = &self.buf[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    #[inline]
    fn read_str(&mut self) -> io::Result<&'a str> {
        let bytes = self.read_bytes()?;
        std::str::from_utf8(bytes)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("scip utf8: {e}")))
    }

    #[inline]
    fn read_packed_i32s(&mut self, out: &mut ScipRange) -> io::Result<()> {
        let bytes = self.read_bytes()?;
        let mut sub = WireReader::new(bytes);
        while !sub.is_eof() {
            out.push(sub.read_varint()? as i32);
        }
        Ok(())
    }

    fn skip_field(&mut self, wire_type: u8) -> io::Result<()> {
        match wire_type {
            0 => {
                let _ = self.read_varint()?;
                Ok(())
            }
            1 => {
                let end = self.pos.checked_add(8).ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidData, "scip: 64-bit skip overflow")
                })?;
                if end > self.buf.len() {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "scip: truncated 64-bit field",
                    ));
                }
                self.pos = end;
                Ok(())
            }
            2 => {
                let _ = self.read_bytes()?;
                Ok(())
            }
            5 => {
                let end = self.pos.checked_add(4).ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidData, "scip: 32-bit skip overflow")
                })?;
                if end > self.buf.len() {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "scip: truncated 32-bit field",
                    ));
                }
                self.pos = end;
                Ok(())
            }
            other => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("scip: unsupported protobuf wire type {other}"),
            )),
        }
    }
}

// ---------------------------------------------------------------------------
// Decoded SCIP subset (documents, symbols, relationships, occurrences)
// ---------------------------------------------------------------------------

/// Stack-inlined SCIP range buffer avoiding per-occurrence heap allocation.
/// Only the first 4 coordinates are needed (`start_line = vals[0]`,
/// `end_line = vals[2]` when `len >= 4`), while `read_packed_i32s` still
/// validates every wire varint beyond index 3.
#[derive(Default, Clone, Copy)]
struct ScipRange {
    vals: [i32; 4],
    len: u8,
}

impl ScipRange {
    #[inline]
    fn push(&mut self, v: i32) {
        if self.len < 4 {
            self.vals[self.len as usize] = v;
        }
        self.len = self.len.saturating_add(1);
    }

    #[inline]
    fn start_line_0(&self) -> Option<u32> {
        if self.len >= 1 {
            Some(self.vals[0].max(0) as u32)
        } else {
            None
        }
    }

    #[inline]
    fn end_line_0(&self) -> Option<u32> {
        if self.len >= 4 {
            Some(self.vals[2].max(0) as u32)
        } else {
            self.start_line_0()
        }
    }
}

#[derive(Default)]
struct ScipRelationship<'a> {
    symbol: &'a str,
    is_reference: bool,
    is_implementation: bool,
    is_type_definition: bool,
}

#[derive(Default)]
struct ScipSymbolInfo<'a> {
    symbol: &'a str,
    documentation: Vec<&'a str>,
    relationships: Vec<ScipRelationship<'a>>,
    kind: i32,
    display_name: &'a str,
}

#[derive(Default)]
struct ScipOccurrence<'a> {
    symbol: &'a str,
    range: ScipRange,
    enclosing_range: ScipRange,
    symbol_roles: i32,
}

#[derive(Default)]
struct ScipDocument<'a> {
    relative_path: &'a str,
    occurrences: Vec<ScipOccurrence<'a>>,
    symbols: Vec<ScipSymbolInfo<'a>>,
}

#[derive(Default)]
struct ScipIndex<'a> {
    documents: Vec<ScipDocument<'a>>,
    external_symbols: Vec<ScipSymbolInfo<'a>>,
}

fn decode_relationship<'a>(bytes: &'a [u8]) -> io::Result<ScipRelationship<'a>> {
    let mut r = WireReader::new(bytes);
    let mut rel = ScipRelationship::default();
    while !r.is_eof() {
        let (field, wt) = r.read_tag()?;
        match (field, wt) {
            (1, 2) => rel.symbol = r.read_str()?,
            (2, 0) => rel.is_reference = r.read_varint()? != 0,
            (3, 0) => rel.is_implementation = r.read_varint()? != 0,
            (4, 0) => rel.is_type_definition = r.read_varint()? != 0,
            _ => r.skip_field(wt)?,
        }
    }
    Ok(rel)
}

fn decode_symbol_info<'a>(bytes: &'a [u8]) -> io::Result<ScipSymbolInfo<'a>> {
    let mut r = WireReader::new(bytes);
    let mut sym = ScipSymbolInfo::default();
    while !r.is_eof() {
        let (field, wt) = r.read_tag()?;
        match (field, wt) {
            (1, 2) => sym.symbol = r.read_str()?,
            (3, 2) => sym.documentation.push(r.read_str()?),
            (4, 2) => sym
                .relationships
                .push(decode_relationship(r.read_bytes()?)?),
            (5, 0) => sym.kind = r.read_varint()? as i32,
            (6, 2) => sym.display_name = r.read_str()?,
            _ => r.skip_field(wt)?,
        }
    }
    Ok(sym)
}

fn decode_occurrence<'a>(bytes: &'a [u8]) -> io::Result<ScipOccurrence<'a>> {
    let mut r = WireReader::new(bytes);
    let mut occ = ScipOccurrence::default();
    while !r.is_eof() {
        let (field, wt) = r.read_tag()?;
        match (field, wt) {
            (1, 2) => r.read_packed_i32s(&mut occ.range)?,
            (1, 0) => occ.range.push(r.read_varint()? as i32),
            (2, 2) => occ.symbol = r.read_str()?,
            (3, 0) => occ.symbol_roles = r.read_varint()? as i32,
            (7, 2) => r.read_packed_i32s(&mut occ.enclosing_range)?,
            (7, 0) => occ.enclosing_range.push(r.read_varint()? as i32),
            _ => r.skip_field(wt)?,
        }
    }
    Ok(occ)
}

fn decode_document<'a>(bytes: &'a [u8]) -> io::Result<ScipDocument<'a>> {
    let mut r = WireReader::new(bytes);
    let mut doc = ScipDocument::default();
    while !r.is_eof() {
        let (field, wt) = r.read_tag()?;
        match (field, wt) {
            (1, 2) => doc.relative_path = r.read_str()?,
            (2, 2) => doc.occurrences.push(decode_occurrence(r.read_bytes()?)?),
            (3, 2) => doc.symbols.push(decode_symbol_info(r.read_bytes()?)?),
            _ => r.skip_field(wt)?,
        }
    }
    Ok(doc)
}

fn decode_index<'a>(bytes: &'a [u8]) -> io::Result<ScipIndex<'a>> {
    let mut r = WireReader::new(bytes);
    let mut idx = ScipIndex::default();
    while !r.is_eof() {
        let (field, wt) = r.read_tag()?;
        match (field, wt) {
            (2, 2) => idx.documents.push(decode_document(r.read_bytes()?)?),
            (3, 2) => idx
                .external_symbols
                .push(decode_symbol_info(r.read_bytes()?)?),
            _ => r.skip_field(wt)?,
        }
    }
    Ok(idx)
}

// ---------------------------------------------------------------------------
// SCIP symbol -> NodeKind & clean qualified display name
// ---------------------------------------------------------------------------

fn is_local_symbol(symbol: &str) -> bool {
    symbol.is_empty() || symbol.starts_with("local ")
}

/// Map official SCIP `SymbolInformation.Kind` enum values to [`NodeKind`],
/// falling back to SCIP descriptor suffixes (`().`, `#`, `/`).
fn infer_node_kind(scip_kind: i32, symbol: &str) -> NodeKind {
    match scip_kind {
        // Function(17), Method(26), Constructor(9), StaticMethod(80), AbstractMethod(66),
        // Getter(18), Setter(45), Macro(25), Operator(34)
        9 | 17 | 18 | 25 | 26 | 34 | 45 | 66 | 80 => NodeKind::Function,
        // Interface(21), Trait(53), Protocol(42), Mixin(85)
        21 | 42 | 53 | 85 => NodeKind::Trait,
        // Class(7), Enum(11), Struct(49), Type(54), TypeAlias(55), Union(60), Object(33)
        7 | 11 | 33 | 49 | 54 | 55 | 60 => NodeKind::Type,
        // Module(29), Namespace(30), Package(35), PackageObject(36)
        29 | 30 | 35 | 36 => NodeKind::Module,
        _ => {
            if symbol.ends_with(").") {
                NodeKind::Function
            } else if symbol.ends_with('#') {
                NodeKind::Type
            } else if symbol.ends_with('/') {
                NodeKind::Module
            } else {
                NodeKind::Function
            }
        }
    }
}

/// Extract a readable, collision-free name from a canonical SCIP symbol string.
///
/// A global SCIP symbol has the form:
/// `<scheme> <manager> <pkg> <version> <descriptors>`
/// e.g. `scip-typescript npm app 1.0 src/`repo.ts`/UserRepo#save().`
///
/// For class/type members (`UserRepo#save().`), we preserve `UserRepo.save` so
/// identically named methods on distinct classes in the same file never collide.
fn scip_node_name<'a>(symbol: &'a str, display_name: &'a str) -> Cow<'a, str> {
    let descriptor = symbol.splitn(5, ' ').nth(4).unwrap_or(symbol);
    let cleaned = descriptor.trim_end_matches(['.', '#', '/']);
    let leaf_segment = cleaned.rsplit('/').next().unwrap_or(cleaned);

    // Preserve `Container.member` for `#`-delimited type members (methods/fields).
    if let Some((container, member)) = leaf_segment.rsplit_once('#') {
        let c = container
            .trim_matches('`')
            .trim_end_matches("()")
            .rsplit('#')
            .next()
            .unwrap_or(container);
        let m = member.trim_matches('`').split('(').next().unwrap_or(member);
        if !c.is_empty() && !m.is_empty() {
            return Cow::Owned(format!("{c}.{m}"));
        }
    }

    if !display_name.is_empty() {
        return Cow::Borrowed(display_name);
    }

    let stripped = leaf_segment
        .trim_matches('`')
        .split('(')
        .next()
        .unwrap_or(leaf_segment)
        .trim();
    if stripped.is_empty() {
        Cow::Borrowed(symbol)
    } else {
        Cow::Borrowed(stripped)
    }
}

/// Ingest raw bytes of a binary `.scip` index into a [`CodeGraph`].
pub fn ingest_scip_bytes(bytes: &[u8]) -> io::Result<CodeGraph> {
    let index = decode_index(bytes)?;
    build_graph_from_indices(vec![index], None)
}

/// Ingest a `.scip` file OR a directory containing `index.scip` / `*.scip`
/// files into a [`CodeGraph`].
pub fn ingest_scip_path(path: &Path) -> io::Result<CodeGraph> {
    let (scip_files, source_root): (Vec<PathBuf>, Option<&Path>) = if path.is_file() {
        (vec![path.to_path_buf()], path.parent())
    } else if path.is_dir() {
        let default_idx = path.join("index.scip");
        if default_idx.is_file() {
            (vec![default_idx], Some(path))
        } else {
            let mut found = Vec::new();
            for entry in std::fs::read_dir(path)? {
                let entry = entry?;
                let p = entry.path();
                if p.is_file() && p.extension().is_some_and(|e| e == "scip") {
                    found.push(p);
                }
            }
            found.sort();
            if found.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("no .scip index file found in {}", path.display()),
                ));
            }
            (found, Some(path))
        }
    } else {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("scip path not found: {}", path.display()),
        ));
    };

    let mut buffers = Vec::with_capacity(scip_files.len());
    for file in scip_files {
        buffers.push(std::fs::read(&file)?);
    }
    let mut indices = Vec::with_capacity(buffers.len());
    for bytes in &buffers {
        indices.push(decode_index(bytes)?);
    }
    build_graph_from_indices(indices, source_root)
}

#[derive(Clone, Copy)]
struct DefSpan {
    start_line: u32,
    end_line: Option<u32>,
    node_id: u32,
    is_fn: bool,
}

struct DocPlan {
    file_id: Option<u32>,
    defs: Vec<DefSpan>,
}

fn intern_node(
    node_keys: &mut Vec<NodeKey>,
    node_data: &mut Vec<RawNode>,
    key_to_id: &mut HashMap<NodeKey, u32>,
    key: NodeKey,
) -> u32 {
    if let Some(&id) = key_to_id.get(&key) {
        return id;
    }
    let id = u32::try_from(node_keys.len()).expect("codegraph node count fits in u32");
    key_to_id.insert(key.clone(), id);
    node_keys.push(key);
    node_data.push(RawNode {
        tokens: Vec::new(),
        line: 0,
        complexity: FnComplexity::default(),
    });
    id
}

fn build_graph_from_indices<'a>(
    indices: Vec<ScipIndex<'a>>,
    source_root: Option<&Path>,
) -> io::Result<CodeGraph> {
    let mut node_keys: Vec<NodeKey> = Vec::new();
    let mut node_data: Vec<RawNode> = Vec::new();
    let mut key_to_id: HashMap<NodeKey, u32> = HashMap::new();
    let mut symbol_info: HashMap<&'a str, ScipSymbolInfo<'a>> = HashMap::new();
    let mut symbol_to_id: HashMap<&'a str, u32> = HashMap::new();

    // Collect all documents across indices in deterministic relative_path order.
    let mut docs: Vec<ScipDocument<'a>> = Vec::new();
    for idx in indices {
        for ext in idx.external_symbols {
            if !is_local_symbol(ext.symbol) {
                symbol_info.entry(ext.symbol).or_insert(ext);
            }
        }
        docs.extend(idx.documents);
    }
    docs.sort_by(|a, b| a.relative_path.cmp(b.relative_path));

    // Pass 1: register File nodes, move SymbolInformation metadata, and intern all Definition nodes.
    let mut doc_plans: Vec<DocPlan> = Vec::with_capacity(docs.len());
    for doc in &mut docs {
        let rel: Cow<'a, str> = if doc.relative_path.contains('\\') {
            Cow::Owned(doc.relative_path.replace('\\', "/"))
        } else {
            Cow::Borrowed(doc.relative_path)
        };
        let file_id = if !rel.is_empty() {
            let rel_owned = rel.as_ref().to_string();
            let file_key = (rel_owned.clone(), NodeKind::File, rel_owned, String::new());
            let fid = intern_node(&mut node_keys, &mut node_data, &mut key_to_id, file_key);
            node_data[fid as usize].tokens.extend(tokenize(&rel));
            Some(fid)
        } else {
            None
        };

        // Phase-2 optional side-pass: read source file if present alongside the `.scip` index.
        let source_text: Option<String> = source_root.and_then(|root| {
            if rel.is_empty() {
                return None;
            }
            let candidate = root.join(rel.as_ref());
            if candidate.is_file() {
                std::fs::read_to_string(candidate).ok()
            } else {
                None
            }
        });

        for sym in std::mem::take(&mut doc.symbols) {
            if !is_local_symbol(sym.symbol) {
                symbol_info.entry(sym.symbol).or_insert(sym);
            }
        }

        let mut defs: Vec<DefSpan> = Vec::new();
        for occ in &doc.occurrences {
            if is_local_symbol(occ.symbol) || (occ.symbol_roles & ROLE_DEFINITION) == 0 {
                continue;
            }
            let info = symbol_info.get(occ.symbol);
            let kind = infer_node_kind(info.map_or(0, |i| i.kind), occ.symbol);
            let name = scip_node_name(occ.symbol, info.map_or("", |i| i.display_name));
            let scope = name
                .rsplit_once('.')
                .map(|(c, _)| c.to_string())
                .unwrap_or_default();
            let key: NodeKey = (rel.as_ref().to_string(), kind, name.into_owned(), scope);
            let start_0 = occ.range.start_line_0().unwrap_or(0);
            let line_1 = start_0.saturating_add(1);
            let enc_end = occ.enclosing_range.end_line_0();

            let id = intern_node(&mut node_keys, &mut node_data, &mut key_to_id, key);
            let entry = &mut node_data[id as usize];
            if entry.line == 0 {
                entry.line = line_1;
            }
            if kind == NodeKind::Function && entry.complexity.loc == 0 {
                if let Some(ref src) = source_text {
                    entry.complexity = complexity_for_source_span(&rel, src, start_0, enc_end);
                }
            }
            entry.tokens.extend(tokenize(&node_keys[id as usize].2));
            if let Some(i) = info {
                for d in &i.documentation {
                    entry.tokens.extend(tokenize(d));
                }
            }

            symbol_to_id.entry(occ.symbol).or_insert(id);
            defs.push(DefSpan {
                start_line: start_0,
                end_line: enc_end,
                node_id: id,
                is_fn: kind == NodeKind::Function,
            });
        }
        defs.sort_by_key(|d| (d.start_line, d.end_line.unwrap_or(u32::MAX)));
        doc_plans.push(DocPlan { file_id, defs });
    }

    // Pass 2: emit compiler-exact edges using interned u32 node IDs.
    let mut raw_edges: Vec<(u32, EdgeKind, u32)> = Vec::new();

    // 2a. Relationships (is_implementation / is_type_definition -> Inherits).
    // Sort relationship-bearing symbols for hash-seed-independent determinism.
    // Materialize targets declared in `external_symbols` when referenced by a relationship.
    let mut rel_syms: Vec<(&'a str, &ScipSymbolInfo<'a>)> = symbol_info
        .iter()
        .filter(|(_, info)| !info.relationships.is_empty())
        .map(|(&sym, info)| (sym, info))
        .collect();
    rel_syms.sort_unstable_by_key(|&(sym, _)| sym);

    let mut external_ids: Vec<(&'a str, u32)> = Vec::new();
    for (sym, info) in rel_syms {
        let Some(&src_id) = symbol_to_id.get(sym) else {
            continue;
        };
        for rel in &info.relationships {
            let dst_id = if let Some(&id) = symbol_to_id.get(rel.symbol) {
                id
            } else if let Some(ext_info) = symbol_info.get(rel.symbol) {
                let kind = infer_node_kind(ext_info.kind, rel.symbol);
                let name = scip_node_name(rel.symbol, ext_info.display_name);
                let scope = name
                    .rsplit_once('.')
                    .map(|(c, _)| c.to_string())
                    .unwrap_or_default();
                let name_owned = name.into_owned();
                let path = format!("external/{name_owned}");
                let k: NodeKey = (path, kind, name_owned, scope);
                let id = intern_node(&mut node_keys, &mut node_data, &mut key_to_id, k);
                let entry = &mut node_data[id as usize];
                entry.tokens.extend(tokenize(&node_keys[id as usize].2));
                for d in &ext_info.documentation {
                    entry.tokens.extend(tokenize(d));
                }
                external_ids.push((rel.symbol, id));
                id
            } else {
                continue;
            };
            if dst_id == src_id {
                continue;
            }
            if rel.is_implementation || rel.is_type_definition {
                raw_edges.push((src_id, EdgeKind::Inherits, dst_id));
            } else if rel.is_reference {
                raw_edges.push((src_id, EdgeKind::Uses, dst_id));
            }
        }
    }
    for (sym, id) in external_ids {
        symbol_to_id.entry(sym).or_insert(id);
    }

    // 2b. Occurrences (Imports + enclosing-definition Calls / Uses via monotone sweep-line).
    let mut active_ends: Vec<(u32, u32)> = Vec::new();
    let mut refs_buf: Vec<(u32, u32)> = Vec::new();
    for (doc, plan) in docs.iter().zip(doc_plans.iter()) {
        refs_buf.clear();
        let mut prev_line = 0u32;
        let mut sorted = true;
        for occ in &doc.occurrences {
            if is_local_symbol(occ.symbol) || (occ.symbol_roles & ROLE_DEFINITION) != 0 {
                continue;
            }
            let Some(&dst_id) = symbol_to_id.get(occ.symbol) else {
                continue;
            };
            if (occ.symbol_roles & ROLE_IMPORT) != 0 {
                if let Some(fid) = plan.file_id {
                    if dst_id != fid {
                        raw_edges.push((fid, EdgeKind::Imports, dst_id));
                    }
                }
                continue;
            }
            let occ_line = occ.range.start_line_0().unwrap_or(0);
            if occ_line < prev_line {
                sorted = false;
            }
            prev_line = occ_line;
            refs_buf.push((occ_line, dst_id));
        }
        if refs_buf.is_empty() {
            continue;
        }
        if !sorted {
            refs_buf.sort_unstable_by_key(|&(line, _)| line);
        }

        // Sweep `defs` (sorted by `(start_line, end_line.unwrap_or(u32::MAX))`) against
        // non-decreasing `occ_line`. `active_ends` keeps `(end_line, node_id)` with strictly
        // decreasing `end_line` and strictly increasing definition index, so `active_ends.last()`
        // always equals `defs.iter().rev().find(start <= line && line <= end)`.
        let defs = &plan.defs;
        active_ends.clear();
        let mut next_def = 0usize;
        let mut last_fn: Option<u32> = None;
        let mut last_def: Option<u32> = None;

        for &(occ_line, dst_id) in &refs_buf {
            while next_def < defs.len() && defs[next_def].start_line <= occ_line {
                let d = defs[next_def];
                last_def = Some(d.node_id);
                if d.is_fn {
                    last_fn = Some(d.node_id);
                }
                if let Some(end) = d.end_line {
                    if end >= occ_line {
                        while active_ends
                            .last()
                            .is_some_and(|&(top_end, _)| top_end <= end)
                        {
                            active_ends.pop();
                        }
                        active_ends.push((end, d.node_id));
                    }
                }
                next_def += 1;
            }
            while active_ends
                .last()
                .is_some_and(|&(top_end, _)| top_end < occ_line)
            {
                active_ends.pop();
            }

            let enclosing = active_ends
                .last()
                .map(|&(_, id)| id)
                .or(last_fn)
                .or(last_def)
                .or(plan.file_id);
            if let Some(src_id) = enclosing {
                if src_id != dst_id {
                    let edge_kind = if node_keys[dst_id as usize].1 == NodeKind::Function {
                        EdgeKind::Calls
                    } else {
                        EdgeKind::Uses
                    };
                    raw_edges.push((src_id, edge_kind, dst_id));
                }
            }
        }
    }

    raw_edges.sort_unstable_by_key(|&(s, k, d)| (s, k as u32, d));
    raw_edges.dedup_by_key(|&mut (s, k, d)| (s, k as u32, d));
    let extra_edges: Vec<(NodeKey, EdgeKind, NodeKey)> = raw_edges
        .into_iter()
        .map(|(src_id, kind, dst_id)| {
            (
                node_keys[src_id as usize].clone(),
                kind,
                node_keys[dst_id as usize].clone(),
            )
        })
        .collect();
    let raw: BTreeMap<NodeKey, RawNode> = node_keys.into_iter().zip(node_data).collect();
    Ok(assemble_graph(raw, Vec::new(), Vec::new(), extra_edges))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{build_report, EdgeKind, NodeKind};
    use std::fs;

    // Minimal protobuf wire encoder used ONLY by tests to construct byte-valid
    // official SCIP v0.3/v0.4 fixtures without any external protobuf crate.
    fn push_varint(out: &mut Vec<u8>, mut v: u64) {
        loop {
            let mut b = (v & 0x7f) as u8;
            v >>= 7;
            if v != 0 {
                b |= 0x80;
            }
            out.push(b);
            if v == 0 {
                break;
            }
        }
    }

    fn push_tag(out: &mut Vec<u8>, field: u32, wt: u8) {
        push_varint(out, ((field as u64) << 3) | (wt as u64));
    }

    fn push_bytes(out: &mut Vec<u8>, field: u32, data: &[u8]) {
        push_tag(out, field, 2);
        push_varint(out, data.len() as u64);
        out.extend_from_slice(data);
    }

    fn push_str(out: &mut Vec<u8>, field: u32, s: &str) {
        push_bytes(out, field, s.as_bytes());
    }

    fn push_packed_i32(out: &mut Vec<u8>, field: u32, vals: &[i32]) {
        let mut sub = Vec::new();
        for &v in vals {
            push_varint(&mut sub, v as u64);
        }
        push_bytes(out, field, &sub);
    }

    fn enc_rel(symbol: &str, is_impl: bool, is_type_def: bool) -> Vec<u8> {
        let mut b = Vec::new();
        push_str(&mut b, 1, symbol);
        if is_impl {
            push_tag(&mut b, 3, 0);
            push_varint(&mut b, 1);
        }
        if is_type_def {
            push_tag(&mut b, 4, 0);
            push_varint(&mut b, 1);
        }
        b
    }

    fn enc_sym(
        symbol: &str,
        kind: i32,
        display_name: &str,
        docs: &[&str],
        rels: &[Vec<u8>],
    ) -> Vec<u8> {
        let mut b = Vec::new();
        push_str(&mut b, 1, symbol);
        for d in docs {
            push_str(&mut b, 3, d);
        }
        for r in rels {
            push_bytes(&mut b, 4, r);
        }
        if kind != 0 {
            push_tag(&mut b, 5, 0);
            push_varint(&mut b, kind as u64);
        }
        if !display_name.is_empty() {
            push_str(&mut b, 6, display_name);
        }
        b
    }

    fn enc_occ(
        range: &[i32],
        symbol: &str,
        roles: i32,
        enclosing_range: &[i32],
        packed: bool,
    ) -> Vec<u8> {
        let mut b = Vec::new();
        if packed {
            push_packed_i32(&mut b, 1, range);
        } else {
            for &v in range {
                push_tag(&mut b, 1, 0);
                push_varint(&mut b, v as u64);
            }
        }
        push_str(&mut b, 2, symbol);
        if roles != 0 {
            push_tag(&mut b, 3, 0);
            push_varint(&mut b, roles as u64);
        }
        if !enclosing_range.is_empty() {
            if packed {
                push_packed_i32(&mut b, 7, enclosing_range);
            } else {
                for &v in enclosing_range {
                    push_tag(&mut b, 7, 0);
                    push_varint(&mut b, v as u64);
                }
            }
        }
        b
    }

    fn enc_doc(rel_path: &str, occs: &[Vec<u8>], syms: &[Vec<u8>]) -> Vec<u8> {
        let mut b = Vec::new();
        push_str(&mut b, 1, rel_path);
        for o in occs {
            push_bytes(&mut b, 2, o);
        }
        for s in syms {
            push_bytes(&mut b, 3, s);
        }
        b
    }

    fn enc_index(docs: &[Vec<u8>]) -> Vec<u8> {
        let mut b = Vec::new();
        for d in docs {
            push_bytes(&mut b, 2, d);
        }
        b
    }

    fn has_edge(g: &CodeGraph, src: &str, kind: EdgeKind, dst: &str) -> bool {
        g.edges
            .iter()
            .any(|e| g.name_of(e.src) == src && e.kind == kind as u32 && g.name_of(e.dst) == dst)
    }

    fn find_node(g: &CodeGraph, kind: NodeKind, name: &str) -> u32 {
        (0..g.node_count() as u32)
            .find(|&i| g.kind_of(i) == kind && g.name_of(i) == name)
            .unwrap_or_else(|| panic!("node ({kind:?}, {name:?}) not found"))
    }

    #[test]
    fn scip_compiler_disambiguates_overloaded_methods_across_classes() {
        let s_iface = "scip-typescript npm app 1.0 src/`repos.ts`/Persistable#";
        let s_user_repo = "scip-typescript npm app 1.0 src/`repos.ts`/UserRepo#";
        let s_user_save = "scip-typescript npm app 1.0 src/`repos.ts`/UserRepo#save().";
        let s_order_repo = "scip-typescript npm app 1.0 src/`repos.ts`/OrderRepo#";
        let s_order_save = "scip-typescript npm app 1.0 src/`repos.ts`/OrderRepo#save().";
        let s_create_user = "scip-typescript npm app 1.0 src/`service.ts`/createUser().";
        let s_create_order = "scip-typescript npm app 1.0 src/`service.ts`/createOrder().";

        let doc_repos = enc_doc(
            "src/repos.ts",
            &[
                enc_occ(&[0, 0, 11], s_iface, ROLE_DEFINITION, &[0, 0, 2, 1], true),
                enc_occ(
                    &[4, 0, 8],
                    s_user_repo,
                    ROLE_DEFINITION,
                    &[4, 0, 8, 1],
                    true,
                ),
                enc_occ(
                    &[5, 2, 6],
                    s_user_save,
                    ROLE_DEFINITION,
                    &[5, 2, 7, 3],
                    true,
                ),
                enc_occ(
                    &[10, 0, 9],
                    s_order_repo,
                    ROLE_DEFINITION,
                    &[10, 0, 14, 1],
                    true,
                ),
                enc_occ(
                    &[11, 2, 6],
                    s_order_save,
                    ROLE_DEFINITION,
                    &[11, 2, 13, 3],
                    true,
                ),
            ],
            &[
                enc_sym(s_iface, 21, "Persistable", &["Persistence contract"], &[]),
                enc_sym(
                    s_user_repo,
                    7,
                    "UserRepo",
                    &["Persists users"],
                    &[enc_rel(s_iface, true, false)],
                ),
                enc_sym(s_user_save, 26, "save", &["Save user row"], &[]),
                enc_sym(
                    s_order_repo,
                    7,
                    "OrderRepo",
                    &["Persists orders"],
                    &[enc_rel(s_iface, true, false)],
                ),
                enc_sym(s_order_save, 26, "save", &["Save order row"], &[]),
            ],
        );

        let doc_service = enc_doc(
            "src/service.ts",
            &[
                enc_occ(&[0, 9, 17], s_user_repo, ROLE_IMPORT, &[], true),
                enc_occ(&[0, 19, 28], s_order_repo, ROLE_IMPORT, &[], true),
                enc_occ(
                    &[2, 0, 10],
                    s_create_user,
                    ROLE_DEFINITION,
                    &[2, 0, 5, 1],
                    true,
                ),
                enc_occ(&[3, 12, 16], s_user_save, 0, &[], true),
                enc_occ(
                    &[7, 0, 11],
                    s_create_order,
                    ROLE_DEFINITION,
                    &[7, 0, 10, 1],
                    true,
                ),
                enc_occ(&[8, 13, 17], s_order_save, 0, &[], true),
                // Local symbol must be ignored cleanly.
                enc_occ(&[8, 2, 5], "local 0", ROLE_DEFINITION, &[], true),
            ],
            &[
                enc_sym(s_create_user, 17, "createUser", &["Creates a user"], &[]),
                enc_sym(
                    s_create_order,
                    17,
                    "createOrder",
                    &["Creates an order"],
                    &[],
                ),
            ],
        );

        let bytes = enc_index(&[doc_repos, doc_service]);
        let g = ingest_scip_bytes(&bytes).unwrap();

        // Exact 1-based declaration lines (SCIP 0-based + 1).
        assert_eq!(g.line_of(find_node(&g, NodeKind::Trait, "Persistable")), 1);
        assert_eq!(g.line_of(find_node(&g, NodeKind::Type, "UserRepo")), 5);
        assert_eq!(
            g.line_of(find_node(&g, NodeKind::Function, "UserRepo.save")),
            6
        );
        assert_eq!(
            g.line_of(find_node(&g, NodeKind::Function, "OrderRepo.save")),
            12
        );
        assert_eq!(
            g.line_of(find_node(&g, NodeKind::Function, "createUser")),
            3
        );
        assert_eq!(
            g.line_of(find_node(&g, NodeKind::Function, "createOrder")),
            8
        );

        // Exact compiler-resolved disambiguation: NO cross-talk between UserRepo.save and OrderRepo.save!
        assert!(has_edge(&g, "createUser", EdgeKind::Calls, "UserRepo.save"));
        assert!(!has_edge(
            &g,
            "createUser",
            EdgeKind::Calls,
            "OrderRepo.save"
        ));
        assert!(has_edge(
            &g,
            "createOrder",
            EdgeKind::Calls,
            "OrderRepo.save"
        ));
        assert!(!has_edge(
            &g,
            "createOrder",
            EdgeKind::Calls,
            "UserRepo.save"
        ));

        // Compiler-resolved implementation & import edges.
        assert!(has_edge(&g, "UserRepo", EdgeKind::Inherits, "Persistable"));
        assert!(has_edge(&g, "OrderRepo", EdgeKind::Inherits, "Persistable"));
        assert!(has_edge(
            &g,
            "src/service.ts",
            EdgeKind::Imports,
            "UserRepo"
        ));
        assert!(has_edge(
            &g,
            "src/service.ts",
            EdgeKind::Imports,
            "OrderRepo"
        ));
    }

    #[test]
    fn scip_unpacked_ranges_unknown_future_fields_and_roundtrip() {
        let s_fn = "scip-rust cargo demo 0.1 lib/`alpha`().";
        let s_callee = "scip-rust cargo demo 0.1 lib/`beta`().";

        // Build a document with UNPACKED ranges (wire_type 0) + unknown future fields
        // of every legal protobuf wire type (0 varint, 1 fixed64, 2 bytes, 5 fixed32).
        let mut doc = enc_doc(
            "src/lib.rs",
            &[
                enc_occ(&[9, 0, 5], s_fn, ROLE_DEFINITION, &[9, 0, 12, 1], false),
                enc_occ(&[10, 4, 8], s_callee, 0, &[], false),
                enc_occ(
                    &[19, 0, 4],
                    s_callee,
                    ROLE_DEFINITION,
                    &[19, 0, 21, 1],
                    false,
                ),
            ],
            &[
                enc_sym(s_fn, 17, "alpha", &["alpha doc"], &[]),
                enc_sym(s_callee, 17, "beta", &["beta doc"], &[]),
            ],
        );
        // Inject unknown future fields into Document.
        push_tag(&mut doc, 99, 0);
        push_varint(&mut doc, 42);
        push_tag(&mut doc, 100, 1);
        doc.extend_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
        push_bytes(&mut doc, 101, b"future-ext");
        push_tag(&mut doc, 102, 5);
        doc.extend_from_slice(&[9, 10, 11, 12]);

        let bytes = enc_index(&[doc]);
        let g = ingest_scip_bytes(&bytes).unwrap();
        assert_eq!(g.line_of(find_node(&g, NodeKind::Function, "alpha")), 10);
        assert_eq!(g.line_of(find_node(&g, NodeKind::Function, "beta")), 20);
        assert!(has_edge(&g, "alpha", EdgeKind::Calls, "beta"));

        // Write to a directory as index.scip and verify directory ingest + store roundtrip + Rul oracle.
        let dir = std::env::temp_dir().join(format!(
            "rulite-scip-test-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("index.scip"), &bytes).unwrap();

        let from_dir = ingest_scip_path(&dir).unwrap();
        assert_eq!(from_dir, g, "file vs dir SCIP ingest must be identical");

        let store_dir = dir.join("store");
        let store = rulite_store::Store::open(&store_dir).unwrap();
        crate::store_bridge::save_graph(&store, &g).unwrap();
        let reloaded = crate::store_bridge::load_graph(&store)
            .unwrap()
            .expect("scip graph in store");
        assert_eq!(reloaded, g);

        let mut host = crate::rul_host::RulHost::new();
        assert_eq!(
            crate::rul_host::build_report_rul_fast(&mut host, &g).unwrap(),
            build_report(&g)
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn scip_adversarial_malformed_inputs_never_panic() {
        // Empty input = valid empty SCIP index.
        let empty = ingest_scip_bytes(&[]).unwrap();
        assert_eq!(empty.node_count(), 0);

        let hostile_cases: &[&[u8]] = &[
            // Truncated varint
            &[0x80],
            // Overlong varint (>10 continuation bytes)
            &[0x80; 12],
            // Field number 0 (illegal in protobuf)
            &[0x00],
            // Unsupported wire types 3, 4, 6, 7
            &[(1 << 3) | 3],
            &[(1 << 3) | 4],
            &[(1 << 3) | 6],
            &[(1 << 3) | 7],
            // Length-delimited field claiming 1,000,000 bytes past EOF
            &[(2 << 3) | 2, 0xc0, 0x84, 0x3d],
            // Truncated fixed64 / fixed32
            &[(9 << 3) | 1, 0x01, 0x02],
            &[(9 << 3) | 5, 0x01, 0x02],
            // Document with invalid UTF-8 relative_path
            &[(2 << 3) | 2, 4, (1 << 3) | 2, 2, 0xff, 0xfe],
        ];
        for (idx, payload) in hostile_cases.iter().enumerate() {
            let res = ingest_scip_bytes(payload);
            assert!(
                res.is_err(),
                "hostile case {idx} must return clean Err, got Ok"
            );
        }
    }

    fn enc_index_with_ext(docs: &[Vec<u8>], externals: &[Vec<u8>]) -> Vec<u8> {
        let mut b = Vec::new();
        for d in docs {
            push_bytes(&mut b, 2, d);
        }
        for e in externals {
            push_bytes(&mut b, 3, e);
        }
        b
    }

    fn enc_rel_full(symbol: &str, is_ref: bool, is_impl: bool, is_type_def: bool) -> Vec<u8> {
        let mut b = Vec::new();
        push_str(&mut b, 1, symbol);
        if is_ref {
            push_tag(&mut b, 2, 0);
            push_varint(&mut b, 1);
        }
        if is_impl {
            push_tag(&mut b, 3, 0);
            push_varint(&mut b, 1);
        }
        if is_type_def {
            push_tag(&mut b, 4, 0);
            push_varint(&mut b, 1);
        }
        b
    }

    fn graph_digest(g: &CodeGraph) -> u64 {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        let mix = |h: &mut u64, bytes: &[u8]| {
            for &b in bytes {
                *h ^= b as u64;
                *h = h.wrapping_mul(0x0100_0000_01b3);
            }
        };
        mix(&mut h, &(g.node_count() as u64).to_le_bytes());
        for i in 0..g.node_count() as u32 {
            mix(&mut h, &(g.kind_of(i) as u32).to_le_bytes());
            mix(&mut h, g.name_of(i).as_bytes());
            mix(&mut h, &[0]);
            mix(&mut h, g.path_of(i).as_bytes());
            mix(&mut h, &[0]);
            mix(&mut h, g.scope_of(i).as_bytes());
            mix(&mut h, &[0]);
            mix(&mut h, &g.line_of(i).to_le_bytes());
        }
        mix(&mut h, &(g.edges.len() as u64).to_le_bytes());
        for e in &g.edges {
            mix(&mut h, &e.src.to_le_bytes());
            mix(&mut h, &e.kind.to_le_bytes());
            mix(&mut h, &e.dst.to_le_bytes());
        }
        for v in g.embeddings.as_slice() {
            mix(&mut h, &v.to_bits().to_le_bytes());
        }
        h
    }

    fn build_stress_50k_fixture(reverse_docs: bool) -> (Vec<u8>, usize) {
        const NUM_DOCS: usize = 100;
        const DEFS_PER_DOC: usize = 50;
        const IMPORTS_PER_DOC: usize = 10;
        const REFS_PER_DOC: usize = 440;
        const NUM_EXTERNALS: usize = 20;

        let ext_syms: Vec<String> = (0..NUM_EXTERNALS)
            .map(|e| format!("scip-rust cargo ext 1.0 `ext_{e}.rs`/ExtTrait{e}#"))
            .collect();
        let ext_encoded: Vec<Vec<u8>> = ext_syms
            .iter()
            .enumerate()
            .map(|(e, sym)| {
                enc_sym(
                    sym,
                    21,
                    &format!("ExtTrait{e}"),
                    &["external trait documentation"],
                    &[],
                )
            })
            .collect();

        // Precompute symbol strings for deterministic cross-doc links.
        let iface_syms: Vec<String> = (0..NUM_DOCS)
            .map(|d| format!("scip-ts npm app 1.0 src/`mod_{d:03}.ts`/Iface{d}#"))
            .collect();
        let fn_syms: Vec<Vec<String>> = (0..NUM_DOCS)
            .map(|d| {
                (0..DEFS_PER_DOC)
                    .map(|i| {
                        if i == 0 {
                            iface_syms[d].clone()
                        } else if i < 5 {
                            format!("scip-ts npm app 1.0 src/`mod_{d:03}.ts`/Type{d}_{i}#")
                        } else {
                            let ty = 1 + (i % 4);
                            format!(
                                "scip-ts npm app 1.0 src/`mod_{d:03}.ts`/Type{d}_{ty}#fn_{i}()."
                            )
                        }
                    })
                    .collect()
            })
            .collect();

        let mut total_occs = 0usize;
        let mut docs = Vec::with_capacity(NUM_DOCS);
        let doc_order: Vec<usize> = if reverse_docs {
            (0..NUM_DOCS).rev().collect()
        } else {
            (0..NUM_DOCS).collect()
        };

        for d in doc_order {
            let mut occs = Vec::with_capacity(DEFS_PER_DOC + IMPORTS_PER_DOC + REFS_PER_DOC);
            let mut syms = Vec::with_capacity(DEFS_PER_DOC);
            let packed = d % 10 != 0;

            for i in 0..DEFS_PER_DOC {
                let start_line = (i * 10) as i32;
                let end_line = start_line + 8;
                let range_3 = [start_line, 0, 5];
                let range_4 = [start_line, 0, start_line, 5];
                let range_5 = [start_line, 0, start_line, 5, 99];
                let range: &[i32] = match i % 10 {
                    0 => &range_5,
                    1 => &range_4,
                    _ => &range_3,
                };
                let enc = if i == 0 {
                    vec![0, 0, 2, 1]
                } else {
                    vec![start_line, 0, end_line, 1]
                };
                occs.push(enc_occ(
                    range,
                    &fn_syms[d][i],
                    ROLE_DEFINITION,
                    &enc,
                    packed,
                ));
                total_occs += 1;

                if i == 0 {
                    syms.push(enc_sym(
                        &fn_syms[d][i],
                        21,
                        &format!("Iface{d}"),
                        &["interface contract"],
                        &[],
                    ));
                } else if i < 5 {
                    let mut rels = vec![enc_rel_full(&iface_syms[d], false, true, false)];
                    if i == 1 {
                        rels.push(enc_rel_full(
                            &ext_syms[d % NUM_EXTERNALS],
                            false,
                            false,
                            true,
                        ));
                    }
                    syms.push(enc_sym(
                        &fn_syms[d][i],
                        7,
                        &format!("Type{d}_{i}"),
                        &["domain type"],
                        &rels,
                    ));
                } else {
                    syms.push(enc_sym(
                        &fn_syms[d][i],
                        26,
                        &format!("fn_{i}"),
                        &["method implementation"],
                        &[],
                    ));
                }
            }

            let next_d = (d + 1) % NUM_DOCS;
            for j in 0..IMPORTS_PER_DOC {
                let target_i = 5 + (j * 4) % (DEFS_PER_DOC - 5);
                occs.push(enc_occ(
                    &[1, (j * 4) as i32, (j * 4 + 3) as i32],
                    &fn_syms[next_d][target_i],
                    ROLE_IMPORT,
                    &[],
                    packed,
                ));
                total_occs += 1;
            }

            for j in 0..REFS_PER_DOC {
                let caller_def = 5 + (j % (DEFS_PER_DOC - 5));
                let line = (caller_def * 10 + 1 + (j % 6)) as i32;
                let dst_d = if j % 3 == 0 {
                    next_d
                } else if j % 3 == 1 {
                    (d + 7) % NUM_DOCS
                } else {
                    d
                };
                let dst_i = if j % 11 == 0 {
                    1 + (j % 4)
                } else {
                    5 + ((j * 7 + d) % (DEFS_PER_DOC - 5))
                };
                occs.push(enc_occ(
                    &[line, 2, 10],
                    &fn_syms[dst_d][dst_i],
                    0,
                    &[],
                    packed,
                ));
                total_occs += 1;
            }

            docs.push(enc_doc(&format!("src/mod_{d:03}.ts"), &occs, &syms));
        }

        (enc_index_with_ext(&docs, &ext_encoded), total_occs)
    }

    #[test]
    fn scip_malformed_protobuf_fuzz_matrix() {
        let wrap_doc = |inner: &[u8]| {
            let mut b = Vec::new();
            push_bytes(&mut b, 2, inner);
            b
        };
        let wrap_occ = |inner: &[u8]| {
            let mut d = Vec::new();
            push_str(&mut d, 1, "a.rs");
            push_bytes(&mut d, 2, inner);
            wrap_doc(&d)
        };
        let wrap_sym = |inner: &[u8]| {
            let mut d = Vec::new();
            push_str(&mut d, 1, "a.rs");
            push_bytes(&mut d, 3, inner);
            wrap_doc(&d)
        };
        let wrap_rel = |inner: &[u8]| {
            let mut s = Vec::new();
            push_str(&mut s, 1, "scip-rust cargo a 0.1 `a.rs`/A#");
            push_bytes(&mut s, 4, inner);
            wrap_sym(&s)
        };

        // 10-byte varint overflowing u64 (9 continuation bytes + 0x02 in 10th byte).
        let mut varint_u64_overflow = vec![0x80; 9];
        varint_u64_overflow.push(0x02);
        let mut varint_u64_overflow_max = vec![0xff; 9];
        varint_u64_overflow_max.push(0x7f);

        // Forged tag whose upper 32 bits are non-zero while low 32 bits look like valid field 2, wt 2.
        let mut forged_tag_overflow = Vec::new();
        push_varint(&mut forged_tag_overflow, (1u64 << 35) | (2u64 << 3) | 2);
        forged_tag_overflow.push(0);

        // u64::MAX length prefix (triggers length overflow).
        let mut len_u64_max = Vec::new();
        push_tag(&mut len_u64_max, 2, 2);
        push_varint(&mut len_u64_max, u64::MAX);

        // Truncated 5th element inside packed range (elements 0..4 valid, element 5 truncated varint).
        let mut truncated_5th_packed_range = Vec::new();
        push_bytes(&mut truncated_5th_packed_range, 1, &[1, 2, 3, 4, 0x80]);

        // Overlong varint inside packed enclosing_range.
        let mut overlong_packed_enc = Vec::new();
        push_bytes(&mut overlong_packed_enc, 7, &[0x80; 11]);

        let invalid_utf8: &[u8] = &[0xc3, 0x28];
        let mut bad_occ_sym = Vec::new();
        push_bytes(&mut bad_occ_sym, 2, invalid_utf8);
        let mut bad_sym_sym = Vec::new();
        push_bytes(&mut bad_sym_sym, 1, invalid_utf8);
        let mut bad_sym_doc = Vec::new();
        push_bytes(&mut bad_sym_doc, 3, invalid_utf8);
        let mut bad_sym_display = Vec::new();
        push_bytes(&mut bad_sym_display, 6, invalid_utf8);
        let mut bad_rel_sym = Vec::new();
        push_bytes(&mut bad_rel_sym, 1, invalid_utf8);

        let mut cases: Vec<(&str, Vec<u8>)> = vec![
            ("top field 0", vec![0x00]),
            ("top field 0 wt2", vec![0x02, 0x00]),
            ("doc field 0", wrap_doc(&[0x00])),
            ("occ field 0", wrap_occ(&[0x00])),
            ("sym field 0", wrap_sym(&[0x00])),
            ("rel field 0", wrap_rel(&[0x00])),
            ("overlong varint 11B", vec![0x80; 11]),
            ("overlong varint 15B", vec![0xff; 15]),
            ("varint overflows u64 (0x02)", varint_u64_overflow),
            ("varint overflows u64 (0x7f)", varint_u64_overflow_max),
            ("field number > u32::MAX", forged_tag_overflow),
            ("truncated varint at EOF", vec![0x81]),
            (
                "truncated length-delimited short by 1",
                vec![(2 << 3) | 2, 5, 1, 2, 3, 4],
            ),
            ("length overflow u64::MAX", len_u64_max),
            ("truncated fixed64 (0B)", vec![(9 << 3) | 1]),
            (
                "truncated fixed64 (7B)",
                vec![(9 << 3) | 1, 1, 2, 3, 4, 5, 6, 7],
            ),
            ("truncated fixed32 (0B)", vec![(9 << 3) | 5]),
            ("truncated fixed32 (3B)", vec![(9 << 3) | 5, 1, 2, 3]),
            ("nested invalid wt 3", wrap_doc(&[(1 << 3) | 3])),
            ("nested invalid wt 4", wrap_occ(&[(1 << 3) | 4])),
            ("nested invalid wt 6", wrap_sym(&[(1 << 3) | 6])),
            ("nested invalid wt 7", wrap_rel(&[(1 << 3) | 7])),
            (
                "packed range truncated 5th",
                wrap_occ(&truncated_5th_packed_range),
            ),
            ("packed enclosing overlong", wrap_occ(&overlong_packed_enc)),
            ("occ symbol invalid utf8", wrap_occ(&bad_occ_sym)),
            ("sym symbol invalid utf8", wrap_sym(&bad_sym_sym)),
            ("sym doc invalid utf8", wrap_sym(&bad_sym_doc)),
            ("sym display_name invalid utf8", wrap_sym(&bad_sym_display)),
            ("rel symbol invalid utf8", wrap_rel(&bad_rel_sym)),
            (
                "doc truncated nested occ",
                wrap_doc(&[(2 << 3) | 2, 4, 0x0a]),
            ),
            (
                "doc truncated nested sym",
                wrap_doc(&[(3 << 3) | 2, 4, 0x0a]),
            ),
            (
                "sym truncated nested rel",
                wrap_sym(&[(4 << 3) | 2, 3, 0x0a]),
            ),
            ("occ unpacked truncated varint", wrap_occ(&[(1 << 3), 0x80])),
            ("occ roles truncated varint", wrap_occ(&[(3 << 3), 0x80])),
            ("sym kind truncated varint", wrap_sym(&[(5 << 3), 0x80])),
        ];

        for wt in [3u8, 4, 6, 7] {
            cases.push(("top unsupported wire type", vec![(5 << 3) | wt]));
        }

        for (label, payload) in cases {
            let res = ingest_scip_bytes(&payload);
            assert!(
                res.is_err(),
                "malformed case `{label}` must return Err, got Ok"
            );
        }

        // Valid 10-byte negative varint (-1i32 == u64::MAX) in range MUST succeed and clamp to line 0 (1-based line 1).
        let s_neg = "scip-rust cargo a 0.1 `a.rs`/neg().";
        let doc = enc_doc(
            "a.rs",
            &[enc_occ(
                &[-1, 0, -5, 1],
                s_neg,
                ROLE_DEFINITION,
                &[-1, 0, 3, 1],
                true,
            )],
            &[enc_sym(s_neg, 17, "neg", &[], &[])],
        );
        let g = ingest_scip_bytes(&enc_index(&[doc])).unwrap();
        assert_eq!(g.line_of(find_node(&g, NodeKind::Function, "neg")), 1);
    }

    #[test]
    fn scip_duplicate_symbols_externals_cycles_and_weird_ranges() {
        let s_ext_impl = "scip-ts npm ext 1.0 `ext.ts`/ExtImpl#";
        let s_ext_type = "scip-ts npm ext 1.0 `ext.ts`/ExtType#";
        let s_ext_ref = "scip-ts npm ext 1.0 `ext.ts`/ExtRef#";
        let s_ext_unused = "scip-ts npm ext 1.0 `ext.ts`/ExtUnused#";
        let s_a = "scip-ts npm app 1.0 `src/pkg/mod.ts`/A#";
        let s_b = "scip-ts npm app 1.0 `src/pkg/mod.ts`/B#";
        let s_fn0 = "scip-ts npm app 1.0 `src/pkg/mod.ts`/r0().";
        let s_fn1 = "scip-ts npm app 1.0 `src/pkg/mod.ts`/r1().";
        let s_fn2 = "scip-ts npm app 1.0 `src/pkg/mod.ts`/r2().";
        let s_fn3 = "scip-ts npm app 1.0 `src/pkg/mod.ts`/r3().";
        let s_fn4 = "scip-ts npm app 1.0 `src/pkg/mod.ts`/r4().";
        let s_fn5 = "scip-ts npm app 1.0 `src/pkg/mod.ts`/r5().";
        let s_fn300 = "scip-ts npm app 1.0 `src/pkg/mod.ts`/r300().";

        let long_range: Vec<i32> = (0..300)
            .map(|i| {
                if i == 0 {
                    60
                } else if i == 2 {
                    65
                } else {
                    i
                }
            })
            .collect();

        // Split-range occurrence: field 1 emitted twice (first [10], then [2, 12, 4, 99]).
        let mut split_occ = Vec::new();
        push_packed_i32(&mut split_occ, 1, &[10]);
        push_packed_i32(&mut split_occ, 1, &[2, 12, 4, 99]);
        push_str(&mut split_occ, 2, s_fn5);
        push_tag(&mut split_occ, 3, 0);
        push_varint(&mut split_occ, ROLE_DEFINITION as u64);
        push_packed_i32(&mut split_occ, 7, &[10, 0]);
        push_packed_i32(&mut split_occ, 7, &[12, 1]);

        let doc = enc_doc(
            "src\\pkg\\mod.ts",
            &[
                // Local empty & "local " symbols must be ignored even with ROLE_DEFINITION / ROLE_IMPORT.
                enc_occ(&[0, 0, 1], "", ROLE_DEFINITION, &[], true),
                enc_occ(&[0, 0, 1], "local 42", ROLE_IMPORT, &[], true),
                // Range lengths 0, 1, 2, 3, 4, 5 (split), and 300 elements.
                enc_occ(&[], s_fn0, ROLE_DEFINITION, &[], true),
                enc_occ(&[1], s_fn1, ROLE_DEFINITION, &[1], true),
                enc_occ(&[3, 0], s_fn2, ROLE_DEFINITION, &[3, 0], true),
                enc_occ(&[5, 0, 4], s_fn3, ROLE_DEFINITION, &[5, 0, 7], true),
                enc_occ(&[7, 0, 9, 2], s_fn4, ROLE_DEFINITION, &[7, 0, 9, 2], true),
                split_occ,
                enc_occ(&long_range, s_fn300, ROLE_DEFINITION, &long_range, true),
                // Duplicate definition of s_fn4 at line 500 must NOT overwrite first line (8).
                enc_occ(&[499, 0, 2], s_fn4, ROLE_DEFINITION, &[], true),
                // Mutual call cycle: r1 -> r2 -> r3 -> r1.
                enc_occ(&[1, 1, 2], s_fn2, 0, &[], true),
                enc_occ(&[3, 1, 2], s_fn3, 0, &[], true),
                enc_occ(&[5, 1, 2], s_fn1, 0, &[], true),
                // Types with self-loop (must be skipped), cycle (A <-> B), and external rels.
                enc_occ(&[20, 0, 1], s_a, ROLE_DEFINITION, &[20, 0, 22, 1], true),
                enc_occ(&[25, 0, 1], s_b, ROLE_DEFINITION, &[25, 0, 27, 1], true),
            ],
            &[
                enc_sym(s_fn0, 17, "r0", &[], &[]),
                enc_sym(s_fn1, 17, "r1", &[], &[]),
                enc_sym(s_fn2, 17, "r2", &[], &[]),
                enc_sym(s_fn3, 17, "r3", &[], &[]),
                enc_sym(s_fn4, 17, "r4", &[], &[]),
                // Duplicate symbol info in doc must keep first definition ("r4", not "r4_dup").
                enc_sym(s_fn4, 7, "r4_dup", &["ignored"], &[]),
                enc_sym(s_fn5, 17, "r5", &[], &[]),
                enc_sym(s_fn300, 17, "r300", &[], &[]),
                // External symbol overridden in doc must keep external info ("ExtImpl").
                enc_sym(s_ext_impl, 7, "OverriddenInDoc", &[], &[]),
                enc_sym(
                    s_a,
                    7,
                    "A",
                    &[],
                    &[
                        enc_rel_full(s_a, false, true, false), // self-loop skipped
                        enc_rel_full(s_b, false, true, false),
                        enc_rel_full(s_ext_impl, false, true, false),
                        enc_rel_full(s_ext_type, false, false, true),
                        enc_rel_full(s_ext_ref, true, false, false),
                    ],
                ),
                enc_sym(s_b, 7, "B", &[], &[enc_rel_full(s_a, false, true, false)]),
            ],
        );

        // Empty relative_path doc with import & call must not panic or create dangling edges.
        let empty_path_doc = enc_doc(
            "",
            &[
                enc_occ(&[0, 0, 2], s_a, ROLE_IMPORT, &[], true),
                enc_occ(&[1, 0, 2], s_fn1, 0, &[], true),
            ],
            &[],
        );

        let externals = [
            enc_sym(s_ext_impl, 21, "ExtImpl", &["impl trait"], &[]),
            enc_sym(s_ext_type, 7, "ExtType", &["type def"], &[]),
            enc_sym(s_ext_ref, 7, "ExtRef", &["ref target"], &[]),
            enc_sym(s_ext_unused, 7, "ExtUnused", &["never referenced"], &[]),
        ];

        let g1 = ingest_scip_bytes(&enc_index_with_ext(
            &[doc.clone(), empty_path_doc.clone()],
            &externals,
        ))
        .unwrap();
        let g2 =
            ingest_scip_bytes(&enc_index_with_ext(&[empty_path_doc, doc], &externals)).unwrap();
        assert_eq!(graph_digest(&g1), graph_digest(&g2));

        // Normalized backslash path.
        assert_eq!(
            g1.path_of(find_node(&g1, NodeKind::Function, "r0")),
            "src/pkg/mod.ts"
        );
        // Exact 1-based lines for range lengths 0..=5 and 300.
        assert_eq!(g1.line_of(find_node(&g1, NodeKind::Function, "r0")), 1);
        assert_eq!(g1.line_of(find_node(&g1, NodeKind::Function, "r1")), 2);
        assert_eq!(g1.line_of(find_node(&g1, NodeKind::Function, "r2")), 4);
        assert_eq!(g1.line_of(find_node(&g1, NodeKind::Function, "r3")), 6);
        assert_eq!(g1.line_of(find_node(&g1, NodeKind::Function, "r4")), 8);
        assert_eq!(g1.line_of(find_node(&g1, NodeKind::Function, "r5")), 11);
        assert_eq!(g1.line_of(find_node(&g1, NodeKind::Function, "r300")), 61);

        // External precedence & unreferenced external omitted.
        assert!(find_node(&g1, NodeKind::Trait, "ExtImpl") < g1.node_count() as u32);
        assert!((0..g1.node_count() as u32).all(|i| g1.name_of(i) != "ExtUnused"));
        assert!((0..g1.node_count() as u32).all(|i| g1.name_of(i) != "OverriddenInDoc"));

        // Cycles & external edges; no self-loop on A.
        assert!(has_edge(&g1, "r1", EdgeKind::Calls, "r2"));
        assert!(has_edge(&g1, "r2", EdgeKind::Calls, "r3"));
        assert!(has_edge(&g1, "r3", EdgeKind::Calls, "r1"));
        assert!(has_edge(&g1, "A", EdgeKind::Inherits, "B"));
        assert!(has_edge(&g1, "B", EdgeKind::Inherits, "A"));
        assert!(!has_edge(&g1, "A", EdgeKind::Inherits, "A"));
        assert!(has_edge(&g1, "A", EdgeKind::Inherits, "ExtImpl"));
        assert!(has_edge(&g1, "A", EdgeKind::Inherits, "ExtType"));
        assert!(has_edge(&g1, "A", EdgeKind::Uses, "ExtRef"));
    }

    #[test]
    fn scip_enclosing_lookup_matches_naive_oracle_including_unsorted_occs() {
        let s_target = "scip-rust cargo a 0.1 `f.rs`/target().";
        let def_specs: Vec<(String, i32, u32, &[i32])> = vec![
            ("d_outer_type".into(), 7, 2, &[2, 0, 40, 1]),
            ("d_fn_no_end".into(), 17, 5, &[]),
            ("d_inner_fn".into(), 17, 5, &[5, 0, 15, 1]),
            ("d_nested_fn".into(), 17, 8, &[8, 0, 10, 1]),
            ("d_same_end_a".into(), 17, 12, &[12, 0, 20, 1]),
            ("d_same_end_b".into(), 17, 12, &[12, 0, 20, 1]),
            ("d_type_after".into(), 7, 25, &[]),
            ("d_fn_zero_end".into(), 17, 0, &[0, 0, 0, 1]),
            ("d_type_tail".into(), 7, 45, &[]),
        ];

        struct OracleDef {
            start: u32,
            end: Option<u32>,
            name: String,
            is_fn: bool,
        }
        let mut oracle_defs: Vec<OracleDef> = def_specs
            .iter()
            .map(|(name, kind, start, enc)| OracleDef {
                start: *start,
                end: if enc.len() >= 4 {
                    Some(enc[2].max(0) as u32)
                } else {
                    enc.first().map(|&v| v.max(0) as u32)
                },
                name: name.clone(),
                is_fn: *kind == 17,
            })
            .collect();
        oracle_defs.sort_by_key(|d| (d.start, d.end.unwrap_or(u32::MAX)));

        let query_lines: Vec<u32> = vec![
            0, 1, 2, 4, 5, 8, 9, 10, 11, 12, 15, 18, 20, 21, 25, 39, 40, 41, 45, 50,
        ];
        let mut expected_edges: Vec<(String, String)> = Vec::new();
        let mut occs = Vec::new();
        let mut syms = Vec::new();

        for (name, kind, start, enc) in &def_specs {
            let sym = format!("scip-rust cargo a 0.1 `f.rs`/{name}().");
            occs.push(enc_occ(
                &[*start as i32, 0, 2],
                &sym,
                ROLE_DEFINITION,
                enc,
                true,
            ));
            syms.push(enc_sym(&sym, *kind, name, &[], &[]));
        }
        // Target def at line 100 so occurrences never self-loop.
        occs.push(enc_occ(
            &[100, 0, 6],
            s_target,
            ROLE_DEFINITION,
            &[100, 0, 102, 1],
            true,
        ));
        syms.push(enc_sym(s_target, 17, "target", &[], &[]));

        // Emit reference occurrences in DESCENDING line order (exercises unsorted path too).
        for &line in query_lines.iter().rev() {
            // Put each line in its own file? No — use a distinct target symbol per line so we can
            // verify the exact enclosing caller chosen for every single line!
            let t_sym = format!("scip-rust cargo a 0.1 `t.rs`/t_{line}().");
            occs.push(enc_occ(&[line as i32, 2, 5], &t_sym, 0, &[], true));
            let caller = oracle_defs
                .iter()
                .rev()
                .find(|d| d.start <= line && d.end.is_some_and(|e| line <= e))
                .or_else(|| {
                    oracle_defs
                        .iter()
                        .rev()
                        .find(|d| d.start <= line && d.is_fn)
                })
                .or_else(|| oracle_defs.iter().rev().find(|d| d.start <= line))
                .map(|d| d.name.clone())
                .unwrap_or_else(|| "f.rs".to_string());
            expected_edges.push((caller, format!("t_{line}")));
        }

        let target_doc_occs: Vec<Vec<u8>> = query_lines
            .iter()
            .map(|&line| {
                let t_sym = format!("scip-rust cargo a 0.1 `t.rs`/t_{line}().");
                enc_occ(&[line as i32, 0, 3], &t_sym, ROLE_DEFINITION, &[], true)
            })
            .collect();
        let target_doc_syms: Vec<Vec<u8>> = query_lines
            .iter()
            .map(|&line| {
                let t_sym = format!("scip-rust cargo a 0.1 `t.rs`/t_{line}().");
                enc_sym(&t_sym, 17, &format!("t_{line}"), &[], &[])
            })
            .collect();

        let bytes = enc_index(&[
            enc_doc("f.rs", &occs, &syms),
            enc_doc("t.rs", &target_doc_occs, &target_doc_syms),
        ]);
        let g = ingest_scip_bytes(&bytes).unwrap();
        for (caller, callee) in &expected_edges {
            assert!(
                has_edge(&g, caller, EdgeKind::Calls, callee),
                "expected Calls edge {caller} -> {callee}"
            );
        }
        let call_edge_count = g
            .edges
            .iter()
            .filter(|e| e.kind == EdgeKind::Calls as u32)
            .count();
        assert_eq!(call_edge_count, expected_edges.len());
    }

    #[test]
    fn scip_stress_50k_occurrences_determinism_and_timing() {
        let (fwd_bytes, total_occs) = build_stress_50k_fixture(false);
        let (rev_bytes, rev_occs) = build_stress_50k_fixture(true);
        assert_eq!(total_occs, 50_000);
        assert_eq!(rev_occs, 50_000);

        let profile = if cfg!(debug_assertions) {
            "debug"
        } else {
            "release"
        };

        let t_dec = std::time::Instant::now();
        let decoded = decode_index(&fwd_bytes).unwrap();
        let decode_ms = t_dec.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(decoded.documents.len(), 100);
        drop(decoded);

        let t_ing = std::time::Instant::now();
        let g_fwd = ingest_scip_bytes(&fwd_bytes).unwrap();
        let ingest_ms = t_ing.elapsed().as_secs_f64() * 1000.0;
        let g_rev = ingest_scip_bytes(&rev_bytes).unwrap();

        let digest_fwd = graph_digest(&g_fwd);
        let digest_rev = graph_digest(&g_rev);
        println!(
            "scip_50k [{profile}] bytes={} occs={total_occs} nodes={} edges={} decode_ms={decode_ms:.2} ingest_ms={ingest_ms:.2} digest={digest_fwd:#018x}",
            fwd_bytes.len(),
            g_fwd.node_count(),
            g_fwd.edges.len(),
        );
        assert_eq!(g_fwd.node_count(), 5_120);
        assert_eq!(
            digest_fwd, digest_rev,
            "doc order must not affect SCIP graph"
        );
        assert_eq!(g_fwd, g_rev);
    }
}
