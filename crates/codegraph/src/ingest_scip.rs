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

    fn read_varint(&mut self) -> io::Result<u64> {
        let mut out: u64 = 0;
        let mut shift: u32 = 0;
        for _ in 0..10 {
            if self.pos >= self.buf.len() {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "scip: truncated varint",
                ));
            }
            let b = self.buf[self.pos];
            self.pos += 1;
            out |= ((b & 0x7f) as u64).wrapping_shl(shift);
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

    fn read_tag(&mut self) -> io::Result<(u32, u8)> {
        let raw = self.read_varint()?;
        let wire_type = (raw & 0x7) as u8;
        let field_num = (raw >> 3) as u32;
        if field_num == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "scip: invalid field number 0",
            ));
        }
        Ok((field_num, wire_type))
    }

    fn read_bytes(&mut self) -> io::Result<&'a [u8]> {
        let len = self.read_varint()? as usize;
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

    fn read_str(&mut self) -> io::Result<String> {
        let bytes = self.read_bytes()?;
        std::str::from_utf8(bytes)
            .map(str::to_string)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("scip utf8: {e}")))
    }

    fn read_packed_i32s(&mut self, out: &mut Vec<i32>) -> io::Result<()> {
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

#[derive(Default)]
struct ScipRelationship {
    symbol: String,
    is_reference: bool,
    is_implementation: bool,
    is_type_definition: bool,
}

#[derive(Default)]
struct ScipSymbolInfo {
    symbol: String,
    documentation: Vec<String>,
    relationships: Vec<ScipRelationship>,
    kind: i32,
    display_name: String,
}

#[derive(Default)]
struct ScipOccurrence {
    range: Vec<i32>,
    symbol: String,
    symbol_roles: i32,
    enclosing_range: Vec<i32>,
}

#[derive(Default)]
struct ScipDocument {
    relative_path: String,
    occurrences: Vec<ScipOccurrence>,
    symbols: Vec<ScipSymbolInfo>,
}

#[derive(Default)]
struct ScipIndex {
    documents: Vec<ScipDocument>,
    external_symbols: Vec<ScipSymbolInfo>,
}

fn decode_relationship(bytes: &[u8]) -> io::Result<ScipRelationship> {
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

fn decode_symbol_info(bytes: &[u8]) -> io::Result<ScipSymbolInfo> {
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

fn decode_occurrence(bytes: &[u8]) -> io::Result<ScipOccurrence> {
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

fn decode_document(bytes: &[u8]) -> io::Result<ScipDocument> {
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

fn decode_index(bytes: &[u8]) -> io::Result<ScipIndex> {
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
fn scip_node_name(symbol: &str, display_name: &str) -> String {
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
            return format!("{c}.{m}");
        }
    }

    if !display_name.is_empty() {
        return display_name.to_string();
    }

    let stripped = leaf_segment
        .trim_matches('`')
        .split('(')
        .next()
        .unwrap_or(leaf_segment)
        .trim();
    if stripped.is_empty() {
        symbol.to_string()
    } else {
        stripped.to_string()
    }
}

fn range_start_line_0(range: &[i32]) -> Option<u32> {
    range.first().copied().map(|l| l.max(0) as u32)
}

fn range_end_line_0(range: &[i32]) -> Option<u32> {
    if range.len() >= 4 {
        Some(range[2].max(0) as u32)
    } else {
        range_start_line_0(range)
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

    let mut indices = Vec::with_capacity(scip_files.len());
    for file in scip_files {
        let bytes = std::fs::read(&file)?;
        indices.push(decode_index(&bytes)?);
    }
    build_graph_from_indices(indices, source_root)
}

struct DefSpan {
    start_line: u32,
    end_line: Option<u32>,
    key: NodeKey,
}

fn build_graph_from_indices(
    indices: Vec<ScipIndex>,
    source_root: Option<&Path>,
) -> io::Result<CodeGraph> {
    let mut raw: BTreeMap<NodeKey, RawNode> = BTreeMap::new();
    let mut symbol_info: HashMap<String, ScipSymbolInfo> = HashMap::new();
    let mut symbol_to_key: HashMap<String, NodeKey> = HashMap::new();

    // Collect all documents across indices in deterministic relative_path order.
    let mut docs: Vec<ScipDocument> = Vec::new();
    for idx in indices {
        for ext in idx.external_symbols {
            if !is_local_symbol(&ext.symbol) {
                symbol_info.entry(ext.symbol.clone()).or_insert(ext);
            }
        }
        docs.extend(idx.documents);
    }
    docs.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));

    // Pass 1: register File nodes, SymbolInformation metadata, and all Definition nodes.
    let mut doc_defs: Vec<Vec<DefSpan>> = Vec::with_capacity(docs.len());
    for doc in &docs {
        let rel = doc.relative_path.replace('\\', "/");
        if !rel.is_empty() {
            let file_key = (rel.clone(), NodeKind::File, rel.clone(), String::new());
            let entry = raw.entry(file_key).or_insert_with(|| RawNode {
                tokens: Vec::new(),
                line: 0,
                complexity: FnComplexity::default(),
            });
            entry.tokens.extend(tokenize(&rel));
        }

        // Phase-2 optional side-pass: read source file if present alongside the `.scip` index.
        let source_text: Option<String> = source_root.and_then(|root| {
            if rel.is_empty() {
                return None;
            }
            let candidate = root.join(&rel);
            if candidate.is_file() {
                std::fs::read_to_string(candidate).ok()
            } else {
                None
            }
        });

        for sym in &doc.symbols {
            if !is_local_symbol(&sym.symbol) {
                symbol_info
                    .entry(sym.symbol.clone())
                    .or_insert_with(|| ScipSymbolInfo {
                        symbol: sym.symbol.clone(),
                        documentation: sym.documentation.clone(),
                        relationships: sym
                            .relationships
                            .iter()
                            .map(|r| ScipRelationship {
                                symbol: r.symbol.clone(),
                                is_reference: r.is_reference,
                                is_implementation: r.is_implementation,
                                is_type_definition: r.is_type_definition,
                            })
                            .collect(),
                        kind: sym.kind,
                        display_name: sym.display_name.clone(),
                    });
            }
        }

        let mut defs: Vec<DefSpan> = Vec::new();
        for occ in &doc.occurrences {
            if is_local_symbol(&occ.symbol) || (occ.symbol_roles & ROLE_DEFINITION) == 0 {
                continue;
            }
            let info = symbol_info.get(&occ.symbol);
            let kind = infer_node_kind(info.map_or(0, |i| i.kind), &occ.symbol);
            let name = scip_node_name(&occ.symbol, info.map_or("", |i| i.display_name.as_str()));
            let scope = name
                .rsplit_once('.')
                .map(|(c, _)| c.to_string())
                .unwrap_or_default();
            let key: NodeKey = (rel.clone(), kind, name.clone(), scope);
            let start_0 = range_start_line_0(&occ.range).unwrap_or(0);
            let line_1 = start_0.saturating_add(1);
            let enc_end = range_end_line_0(&occ.enclosing_range);

            let entry = raw.entry(key.clone()).or_insert_with(|| RawNode {
                tokens: Vec::new(),
                line: 0,
                complexity: FnComplexity::default(),
            });
            if entry.line == 0 {
                entry.line = line_1;
            }
            if kind == NodeKind::Function && entry.complexity.loc == 0 {
                if let Some(ref src) = source_text {
                    entry.complexity = complexity_for_source_span(&rel, src, start_0, enc_end);
                }
            }
            entry.tokens.extend(tokenize(&name));
            if let Some(i) = info {
                for d in &i.documentation {
                    entry.tokens.extend(tokenize(d));
                }
            }

            symbol_to_key
                .entry(occ.symbol.clone())
                .or_insert_with(|| key.clone());
            defs.push(DefSpan {
                start_line: start_0,
                end_line: enc_end,
                key,
            });
        }
        defs.sort_by_key(|d| (d.start_line, d.end_line.unwrap_or(u32::MAX)));
        doc_defs.push(defs);
    }

    // Pass 2: emit compiler-exact edges (Inherits, Imports, Calls, Uses).
    let mut extra_edges: Vec<(NodeKey, EdgeKind, NodeKey)> = Vec::new();

    // 2a. Relationships (is_implementation / is_type_definition -> Inherits).
    // Materialize targets that were declared in `external_symbols` (not defined in a
    // local document) when referenced by a relationship.
    let mut external_keys: Vec<(String, NodeKey)> = Vec::new();
    for (sym, info) in &symbol_info {
        let Some(src_key) = symbol_to_key.get(sym) else {
            continue;
        };
        for rel in &info.relationships {
            let dst_key = if let Some(k) = symbol_to_key.get(&rel.symbol) {
                k.clone()
            } else if let Some(ext_info) = symbol_info.get(&rel.symbol) {
                let kind = infer_node_kind(ext_info.kind, &rel.symbol);
                let name = scip_node_name(&rel.symbol, ext_info.display_name.as_str());
                let scope = name
                    .rsplit_once('.')
                    .map(|(c, _)| c.to_string())
                    .unwrap_or_default();
                let path = format!("external/{name}");
                let k: NodeKey = (path, kind, name.clone(), scope);
                let entry = raw.entry(k.clone()).or_insert_with(|| RawNode {
                    tokens: Vec::new(),
                    line: 0,
                    complexity: FnComplexity::default(),
                });
                entry.tokens.extend(tokenize(&name));
                for d in &ext_info.documentation {
                    entry.tokens.extend(tokenize(d));
                }
                external_keys.push((rel.symbol.clone(), k.clone()));
                k
            } else {
                continue;
            };
            if dst_key == *src_key {
                continue;
            }
            if rel.is_implementation || rel.is_type_definition {
                extra_edges.push((src_key.clone(), EdgeKind::Inherits, dst_key));
            } else if rel.is_reference {
                extra_edges.push((src_key.clone(), EdgeKind::Uses, dst_key));
            }
        }
    }
    for (sym, k) in external_keys {
        symbol_to_key.entry(sym).or_insert(k);
    }

    // 2b. Occurrences (Imports + enclosing-definition Calls / Uses).
    for (doc, defs) in docs.iter().zip(doc_defs.iter()) {
        let rel = doc.relative_path.replace('\\', "/");
        let file_key = (rel.clone(), NodeKind::File, rel.clone(), String::new());

        for occ in &doc.occurrences {
            if is_local_symbol(&occ.symbol) || (occ.symbol_roles & ROLE_DEFINITION) != 0 {
                continue;
            }
            let Some(dst_key) = symbol_to_key.get(&occ.symbol) else {
                continue;
            };

            if (occ.symbol_roles & ROLE_IMPORT) != 0 {
                if dst_key != &file_key {
                    extra_edges.push((file_key.clone(), EdgeKind::Imports, dst_key.clone()));
                }
                continue;
            }

            let occ_line = range_start_line_0(&occ.range).unwrap_or(0);
            // Prefer innermost definition whose enclosing_range covers `occ_line`;
            // otherwise fall back to the nearest preceding Function definition,
            // then any preceding definition, else the File node.
            let enclosing = defs
                .iter()
                .rev()
                .find(|d| d.start_line <= occ_line && d.end_line.is_some_and(|end| occ_line <= end))
                .or_else(|| {
                    defs.iter()
                        .rev()
                        .find(|d| d.start_line <= occ_line && d.key.1 == NodeKind::Function)
                })
                .or_else(|| defs.iter().rev().find(|d| d.start_line <= occ_line))
                .map(|d| d.key.clone())
                .unwrap_or_else(|| file_key.clone());

            if enclosing != *dst_key {
                let edge_kind = if dst_key.1 == NodeKind::Function {
                    EdgeKind::Calls
                } else {
                    EdgeKind::Uses
                };
                extra_edges.push((enclosing, edge_kind, dst_key.clone()));
            }
        }
    }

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
}
