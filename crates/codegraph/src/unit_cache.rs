//! Compact LZ4-compressed per-file parsed-unit cache for dirty incremental
//! `graph_ingest` (#234 P1-1 Wave 3).
//!
//! Persists pre-embedded per-file extracted AST/lexical units (`TsFileUnit` or
//! `RustFileUnit`) beside the `CodeGraph` Compact Store v3 snapshot so small
//! edits re-parse ONLY the touched files while assembling a 100% bit-exact
//! (`PartialEq`) [`crate::CodeGraph`] with zero token-string churn or embedding
//! recomputation for untouched files.
//!
//! Format (`units.ts.lz4` / `units.rs.lz4`):
//! - 8-byte magic `"RULCGU2\0"`
//! - 4-byte LE schema version ([`crate::incremental::CACHE_SCHEMA_VERSION`])
//! - 1-byte kind (`1` = TS, `2` = Rust)
//! - 4-byte LE uncompressed payload byte length
//! - 8-byte LE FNV-1a 64-bit checksum over uncompressed payload
//! - LZ4 block-compressed payload

use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::Path;

use rulite_columns::codec::{lz4_compress_bytes, lz4_decompress_bytes};

use crate::incremental::CACHE_SCHEMA_VERSION;
use crate::ingest_rust::RustFileUnit;
#[cfg(feature = "ts-ast")]
use crate::ingest_ts::TsFileUnit;
use crate::{CallTarget, FnComplexity, NodeKey, NodeKind, ResolvedCall, UnitNode, EMBED_DIM};

const MAGIC: &[u8; 8] = b"RULCGU2\0";
const HEADER_LEN: usize = 8 + 4 + 1 + 4 + 8;
#[cfg(feature = "ts-ast")]
const KIND_TS: u8 = 1;
const KIND_RUST: u8 = 2;
/// Sentinel length in `encode_node_key` meaning `key.0 == unit_rel`.
const SAME_REL_SENTINEL: u32 = u32::MAX;
/// Hard safety cap on decompressed unit cache payload (256 MiB).
const MAX_RAW_BYTES: usize = 256 * 1024 * 1024;
const EMBED_BYTES: usize = EMBED_DIM * 4;

fn fnv1a_bytes(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

struct Enc {
    buf: Vec<u8>,
}

impl Enc {
    fn new(cap: usize) -> Self {
        Self {
            buf: Vec::with_capacity(cap),
        }
    }
    fn u8(&mut self, v: u8) {
        self.buf.push(v);
    }
    fn u16(&mut self, v: u16) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    fn u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    fn str(&mut self, s: &str) {
        let len = u32::try_from(s.len()).expect("string length fits u32");
        self.u32(len);
        self.buf.extend_from_slice(s.as_bytes());
    }
    fn opt_str(&mut self, s: Option<&str>) {
        match s {
            Some(v) => {
                self.u8(1);
                self.str(v);
            }
            None => self.u8(0),
        }
    }
    fn node_key(&mut self, key: &NodeKey, unit_rel: &str) {
        if key.0 == unit_rel {
            self.u32(SAME_REL_SENTINEL);
        } else {
            self.str(&key.0);
        }
        self.u8(key.1 as u8);
        self.str(&key.2);
        self.str(&key.3);
    }
    fn unit_node(&mut self, n: &UnitNode, unit_rel: &str) {
        self.node_key(&n.key, unit_rel);
        self.u32(n.line);
        self.u16(n.complexity.cyclomatic);
        self.u16(n.complexity.cognitive);
        self.u8(n.complexity.max_loop_depth);
        self.u32(n.complexity.loc);
        for &v in &n.embedding {
            self.buf.extend_from_slice(&v.to_le_bytes());
        }
    }
    fn resolved_call(&mut self, c: &ResolvedCall) {
        self.str(&c.name);
        self.opt_str(c.qualifier.as_deref());
        let flags = u8::from(c.same_file_only)
            | (u8::from(c.same_scope_only) << 1)
            | (u8::from(c.is_other_receiver) << 2)
            | ((c.target as u8) << 3);
        self.u8(flags);
    }
}

struct Dec<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Dec<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }
    fn remaining(&self) -> usize {
        self.bytes.len().saturating_sub(self.pos)
    }
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(n)?;
        if end > self.bytes.len() {
            return None;
        }
        let s = &self.bytes[self.pos..end];
        self.pos = end;
        Some(s)
    }
    fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }
    fn u16(&mut self) -> Option<u16> {
        let b: [u8; 2] = self.take(2)?.try_into().ok()?;
        Some(u16::from_le_bytes(b))
    }
    fn u32(&mut self) -> Option<u32> {
        let b: [u8; 4] = self.take(4)?.try_into().ok()?;
        Some(u32::from_le_bytes(b))
    }
    fn str(&mut self) -> Option<String> {
        let len = self.u32()? as usize;
        let b = self.take(len)?;
        std::str::from_utf8(b).ok().map(str::to_string)
    }
    fn opt_str(&mut self) -> Option<Option<String>> {
        match self.u8()? {
            0 => Some(None),
            1 => Some(Some(self.str()?)),
            _ => None,
        }
    }
    fn node_kind(&mut self) -> Option<NodeKind> {
        match self.u8()? {
            0 => Some(NodeKind::File),
            1 => Some(NodeKind::Module),
            2 => Some(NodeKind::Function),
            3 => Some(NodeKind::Type),
            4 => Some(NodeKind::Trait),
            _ => None,
        }
    }
    fn node_key(&mut self, unit_rel: &str) -> Option<NodeKey> {
        let path_len = self.u32()?;
        let path = if path_len == SAME_REL_SENTINEL {
            unit_rel.to_string()
        } else {
            let b = self.take(path_len as usize)?;
            std::str::from_utf8(b).ok()?.to_string()
        };
        let kind = self.node_kind()?;
        let name = self.str()?;
        let scope = self.str()?;
        Some((path, kind, name, scope))
    }
    fn unit_node(&mut self, unit_rel: &str) -> Option<UnitNode> {
        let key = self.node_key(unit_rel)?;
        let line = self.u32()?;
        let cyclomatic = self.u16()?;
        let cognitive = self.u16()?;
        let max_loop_depth = self.u8()?;
        let loc = self.u32()?;
        let raw_emb = self.take(EMBED_BYTES)?;
        let mut embedding = [0.0f32; EMBED_DIM];
        for (dst, &chunk) in embedding.iter_mut().zip(raw_emb.as_chunks::<4>().0) {
            *dst = f32::from_le_bytes(chunk);
        }
        Some(UnitNode {
            key,
            line,
            complexity: FnComplexity {
                cyclomatic,
                cognitive,
                max_loop_depth,
                loc,
            },
            embedding,
        })
    }
    fn resolved_call(&mut self) -> Option<ResolvedCall> {
        let name = self.str()?;
        let qualifier = self.opt_str()?;
        let flags = self.u8()?;
        let target = match flags >> 3 {
            0 => CallTarget::Any,
            1 => CallTarget::FreeFunction,
            2 => CallTarget::Ancestor,
            3 => CallTarget::Local,
            4 => CallTarget::Method,
            5 => CallTarget::Exported,
            _ => return None,
        };
        Some(ResolvedCall {
            name,
            qualifier,
            same_file_only: (flags & 1) != 0,
            same_scope_only: (flags & 2) != 0,
            is_other_receiver: (flags & 4) != 0,
            target,
        })
    }
}

fn wrap_envelope(kind: u8, raw: &[u8]) -> Option<Vec<u8>> {
    let raw_len = u32::try_from(raw.len()).ok()?;
    let checksum = fnv1a_bytes(raw);
    let comp = lz4_compress_bytes(raw);
    let mut out = Vec::with_capacity(HEADER_LEN + comp.len());
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&CACHE_SCHEMA_VERSION.to_le_bytes());
    out.push(kind);
    out.extend_from_slice(&raw_len.to_le_bytes());
    out.extend_from_slice(&checksum.to_le_bytes());
    out.extend_from_slice(&comp);
    Some(out)
}

fn unwrap_envelope(bytes: &[u8], expected_kind: u8) -> Option<Vec<u8>> {
    if bytes.len() < HEADER_LEN || &bytes[..8] != MAGIC {
        return None;
    }
    let schema = u32::from_le_bytes(bytes[8..12].try_into().ok()?);
    let kind = bytes[12];
    let raw_len = u32::from_le_bytes(bytes[13..17].try_into().ok()?) as usize;
    let checksum = u64::from_le_bytes(bytes[17..25].try_into().ok()?);
    if schema != CACHE_SCHEMA_VERSION || kind != expected_kind || raw_len > MAX_RAW_BYTES {
        return None;
    }
    let raw = lz4_decompress_bytes(&bytes[HEADER_LEN..], raw_len)?;
    if raw.len() != raw_len || fnv1a_bytes(&raw) != checksum {
        return None;
    }
    Some(raw)
}

fn write_atomic_bytes(path: &Path, bytes: &[u8], stamp_ns: u128) -> io::Result<()> {
    let tmp = path.with_extension(format!("lz4.tmp-{}-{stamp_ns}", std::process::id()));
    {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(bytes)?;
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(feature = "ts-ast")]
pub(crate) fn save_ts_units_atomic(
    path: &Path,
    units: &BTreeMap<String, TsFileUnit>,
    stamp_ns: u128,
) -> io::Result<()> {
    let mut enc = Enc::new(units.len() * 2048 + 64);
    enc.u32(u32::try_from(units.len()).map_err(|_| io::Error::other("too many ts units"))?);
    for (rel, u) in units {
        enc.str(rel);
        enc.u32(u.nodes.len() as u32);
        for n in &u.nodes {
            enc.unit_node(n, rel);
        }
        enc.u32(u.pending_calls.len() as u32);
        for (k, c) in &u.pending_calls {
            enc.node_key(k, rel);
            enc.resolved_call(c);
        }
        enc.u32(u.pending_imports.len() as u32);
        for (k, s) in &u.pending_imports {
            enc.node_key(k, rel);
            enc.str(s);
        }
        enc.u32(u.pending_export_all.len() as u32);
        for (k, s) in &u.pending_export_all {
            enc.node_key(k, rel);
            enc.str(s);
        }
        enc.u32(u.pending_extends.len() as u32);
        for (k, s) in &u.pending_extends {
            enc.node_key(k, rel);
            enc.str(s);
        }
        enc.u32(u.pending_news.len() as u32);
        for (k, s) in &u.pending_news {
            enc.node_key(k, rel);
            enc.str(s);
        }
    }
    let Some(env) = wrap_envelope(KIND_TS, &enc.buf) else {
        return Err(io::Error::other("ts unit cache too large"));
    };
    write_atomic_bytes(path, &env, stamp_ns)
}

#[cfg(feature = "ts-ast")]
pub(crate) fn load_ts_units(path: &Path) -> Option<BTreeMap<String, TsFileUnit>> {
    let bytes = std::fs::read(path).ok()?;
    let raw = unwrap_envelope(&bytes, KIND_TS)?;
    let mut dec = Dec::new(&raw);
    let n_files = dec.u32()? as usize;
    let mut units = BTreeMap::new();
    for _ in 0..n_files {
        let rel = dec.str()?;
        let n_nodes = dec.u32()? as usize;
        let mut nodes = Vec::with_capacity(n_nodes);
        for _ in 0..n_nodes {
            nodes.push(dec.unit_node(&rel)?);
        }
        let n_calls = dec.u32()? as usize;
        let mut pending_calls = Vec::with_capacity(n_calls);
        for _ in 0..n_calls {
            pending_calls.push((dec.node_key(&rel)?, dec.resolved_call()?));
        }
        let n_imp = dec.u32()? as usize;
        let mut pending_imports = Vec::with_capacity(n_imp);
        for _ in 0..n_imp {
            pending_imports.push((dec.node_key(&rel)?, dec.str()?));
        }
        let n_exp = dec.u32()? as usize;
        let mut pending_export_all = Vec::with_capacity(n_exp);
        for _ in 0..n_exp {
            pending_export_all.push((dec.node_key(&rel)?, dec.str()?));
        }
        let n_ext = dec.u32()? as usize;
        let mut pending_extends = Vec::with_capacity(n_ext);
        for _ in 0..n_ext {
            pending_extends.push((dec.node_key(&rel)?, dec.str()?));
        }
        let n_new = dec.u32()? as usize;
        let mut pending_news = Vec::with_capacity(n_new);
        for _ in 0..n_new {
            pending_news.push((dec.node_key(&rel)?, dec.str()?));
        }
        units.insert(
            rel,
            TsFileUnit {
                nodes,
                pending_calls,
                pending_imports,
                pending_export_all,
                pending_extends,
                pending_news,
            },
        );
    }
    if dec.remaining() != 0 {
        return None;
    }
    Some(units)
}

pub(crate) fn save_rust_units_atomic(
    path: &Path,
    units: &BTreeMap<String, RustFileUnit>,
    stamp_ns: u128,
) -> io::Result<()> {
    let mut enc = Enc::new(units.len() * 4096 + 64);
    enc.u32(u32::try_from(units.len()).map_err(|_| io::Error::other("too many rust units"))?);
    for (rel, u) in units {
        enc.str(rel);
        enc.u32(u.nodes.len() as u32);
        for n in &u.nodes {
            enc.unit_node(n, rel);
        }
        enc.u32(u.pending_calls.len() as u32);
        for (k, recv, c) in &u.pending_calls {
            enc.node_key(k, rel);
            enc.opt_str(recv.as_deref());
            enc.resolved_call(c);
        }
        enc.u32(u.fn_param_types.len() as u32);
        for (k, params) in &u.fn_param_types {
            enc.node_key(k, rel);
            enc.u32(params.len() as u32);
            for (pn, pt) in params {
                enc.str(pn);
                enc.str(pt);
            }
        }
        enc.u32(u.pending_imports.len() as u32);
        for (k, s) in &u.pending_imports {
            enc.node_key(k, rel);
            enc.str(s);
        }
        enc.u32(u.pending_inherits_named.len() as u32);
        for (f, ty, tr) in &u.pending_inherits_named {
            if f == rel {
                enc.u32(SAME_REL_SENTINEL);
            } else {
                enc.str(f);
            }
            enc.str(ty);
            enc.str(tr);
        }
        enc.u32(u.pending_path_attrs.len() as u32);
        for (k, target) in &u.pending_path_attrs {
            enc.node_key(k, rel);
            enc.str(target);
        }
    }
    let Some(env) = wrap_envelope(KIND_RUST, &enc.buf) else {
        return Err(io::Error::other("rust unit cache too large"));
    };
    write_atomic_bytes(path, &env, stamp_ns)
}

pub(crate) fn load_rust_units(path: &Path) -> Option<BTreeMap<String, RustFileUnit>> {
    let bytes = std::fs::read(path).ok()?;
    let raw = unwrap_envelope(&bytes, KIND_RUST)?;
    let mut dec = Dec::new(&raw);
    let n_files = dec.u32()? as usize;
    let mut units = BTreeMap::new();
    for _ in 0..n_files {
        let rel = dec.str()?;
        let n_nodes = dec.u32()? as usize;
        let mut nodes = Vec::with_capacity(n_nodes);
        for _ in 0..n_nodes {
            nodes.push(dec.unit_node(&rel)?);
        }
        let n_calls = dec.u32()? as usize;
        let mut pending_calls = Vec::with_capacity(n_calls);
        for _ in 0..n_calls {
            let k = dec.node_key(&rel)?;
            let recv = dec.opt_str()?;
            let c = dec.resolved_call()?;
            pending_calls.push((k, recv, c));
        }
        let n_fnp = dec.u32()? as usize;
        let mut fn_param_types = Vec::with_capacity(n_fnp);
        for _ in 0..n_fnp {
            let k = dec.node_key(&rel)?;
            let n_p = dec.u32()? as usize;
            let mut params = Vec::with_capacity(n_p);
            for _ in 0..n_p {
                params.push((dec.str()?, dec.str()?));
            }
            fn_param_types.push((k, params));
        }
        let n_imp = dec.u32()? as usize;
        let mut pending_imports = Vec::with_capacity(n_imp);
        for _ in 0..n_imp {
            pending_imports.push((dec.node_key(&rel)?, dec.str()?));
        }
        let n_inh = dec.u32()? as usize;
        let mut pending_inherits_named = Vec::with_capacity(n_inh);
        for _ in 0..n_inh {
            let flen = dec.u32()?;
            let f = if flen == SAME_REL_SENTINEL {
                rel.clone()
            } else {
                let b = dec.take(flen as usize)?;
                std::str::from_utf8(b).ok()?.to_string()
            };
            let ty = dec.str()?;
            let tr = dec.str()?;
            pending_inherits_named.push((f, ty, tr));
        }
        let n_pa = dec.u32()? as usize;
        let mut pending_path_attrs = Vec::with_capacity(n_pa);
        for _ in 0..n_pa {
            pending_path_attrs.push((dec.node_key(&rel)?, dec.str()?));
        }
        units.insert(
            rel,
            RustFileUnit {
                nodes,
                pending_calls,
                fn_param_types,
                pending_imports,
                pending_inherits_named,
                pending_path_attrs,
            },
        );
    }
    if dec.remaining() != 0 {
        return None;
    }
    Some(units)
}
