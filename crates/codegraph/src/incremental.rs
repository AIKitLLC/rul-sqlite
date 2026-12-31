//! Incremental / disk-cached `graph_ingest` (#234 P1-1).
//!
//! Eliminates repeated cold parsing across CLI / MCP invocations by persisting
//! the ingested [`CodeGraph`] into a Compact Store v3 (`.cvec` LZ4 + `.ccol`)
//! directory beside a deterministic file-tree fingerprint (`fingerprint.v1`):
//!
//! - **Warm cache hit** (0 files added, modified, or removed): skips all lexing,
//!   AST parsing, embedding, and call resolution — validates `(rel_path, size,
//!   mtime_secs, mtime_nanos, inode)` in a single stat pass and reloads the
//!   bit-identical [`CodeGraph`] via [`crate::store_bridge::load_graph`].
//! - **Racy-git protection**: any file whose `mtime` falls within `<= 2 s` of
//!   the previous cache write timestamp is content-hashed (FNV-1a 64-bit) so
//!   rapid same-size, same-second edits in tests or edit loops never serve a
//!   stale cache.
//! - **Fail-closed refresh**: any missing, corrupt, schema-mismatched, or dirty
//!   cache triggers a clean full ingest and publishes the refreshed generation
//!   atomically via [`crate::store_bridge::save_graph_replace`] followed by an
//!   atomic temp → fsync → rename of `fingerprint.v1`.
//! - **Zero repo pollution**: [`default_cache_dir`] resolves outside the target
//!   repository (`RULITE_CACHE_DIR` → `XDG_CACHE_HOME` → `HOME/.cache` → OS temp
//!   dir) keyed by `(canonical_root, canonical_lang)`.

use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use rulite_store::Store;

use crate::atlas_export::ingest_dir_for_lang;
use crate::ingest_auto::discover_scip_files;
use crate::ingest_rust::{
    assemble_rust_units, discover_cargo_workspace_deps, parse_rust_dir_units,
    parse_rust_subset_units,
};
#[cfg(feature = "ts-ast")]
use crate::ingest_ts::{assemble_ts_units, parse_ts_dir_units, parse_ts_subset_units};
use crate::store_bridge::{load_graph_owned, save_graph_replace_dir};
use crate::unit_cache::{load_rust_units, save_rust_units_atomic};
#[cfg(feature = "ts-ast")]
use crate::unit_cache::{load_ts_units, save_ts_units_atomic};
use crate::{CodeGraph, EMBED_DIM};

/// Bump whenever `CodeGraph` schema, parser output, or embedding format changes.
pub const CACHE_SCHEMA_VERSION: u32 = 2; // v2: ResolvedCall flags gain is_super_call (bit 3) + no_implicit_receiver (bit 4) (#452/#453)

const RACY_WINDOW_NS: u128 = 2_000_000_000;

const SKIP_DIRS: &[&str] = &[
    "target",
    "node_modules",
    "__pycache__",
    ".venv",
    "venv",
    "vendor",
    "build",
    "dist",
    "coverage",
    ".gradle",
];

/// Summary of one [`ingest_dir_cached`] call.
#[derive(Debug)]
pub struct CachedIngestResult {
    pub graph: CodeGraph,
    pub cache_hit: bool,
    pub incremental_reparse: bool,
    pub reparsed_files: usize,
    pub cache_dir: PathBuf,
    pub tracked_files: usize,
    pub added_files: usize,
    pub changed_files: usize,
    pub removed_files: usize,
    pub git_head: Option<String>,
    pub elapsed_ms: f64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FileStamp {
    size: u64,
    mtime_secs: u64,
    mtime_nanos: u32,
    ino: u64,
    /// Non-zero when content was hashed under racy-git protection.
    content_hash: u64,
}

#[derive(Debug)]
struct CachedManifest {
    schema: u32,
    embed_dim: usize,
    lang: String,
    cached_at_ns: u128,
    files: BTreeMap<String, FileStamp>,
}

struct Fnv64(u64);
impl Fnv64 {
    fn new() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 ^= u64::from(b);
            self.0 = self.0.wrapping_mul(0x0100_0000_01b3);
        }
    }
    fn write_u64(&mut self, v: u64) {
        self.write(&v.to_le_bytes());
    }
}

fn canonical_lang(lang: &str) -> &'static str {
    match lang.trim().to_ascii_lowercase().as_str() {
        "rust" | "rs" => "rust",
        "ts" | "typescript" | "js" | "javascript" => "ts",
        "jvm" | "kotlin" | "java" => "jvm",
        "python" | "py" => "python",
        "go" | "golang" => "go",
        "c" => "c",
        "cpp" | "c++" | "cxx" => "cpp",
        "php" => "php",
        "alien" | "aln" => "alien",
        "scip" => "scip",
        "auto" => "auto",
        _ => "unknown",
    }
}

fn now_unix_ns() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

/// Deterministic, repo-external cache directory for `(root, lang)`.
/// Respects `RULITE_CACHE_DIR`, then `XDG_CACHE_HOME`, then `HOME/.cache`,
/// falling back to `std::env::temp_dir()`.
pub fn default_cache_dir(root: &Path, lang: &str) -> PathBuf {
    let base = std::env::var_os("RULITE_CACHE_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("XDG_CACHE_HOME")
                .filter(|v| !v.is_empty())
                .map(|v| PathBuf::from(v).join("rulite-codegraph"))
        })
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(|v| PathBuf::from(v).join(".cache").join("rulite-codegraph"))
        })
        .unwrap_or_else(|| std::env::temp_dir().join("rulite-codegraph-cache"));

    let canon_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let lang_key = canonical_lang(lang);
    let mut h = Fnv64::new();
    h.write(canon_root.to_string_lossy().as_bytes());
    h.write(&[0]);
    h.write(lang_key.as_bytes());
    base.join(format!("cg_{:016x}_{}", h.0, lang_key))
}

/// Best-effort read of the current git commit SHA (walks up to find `.git`),
/// purely informational for cache metadata — never used alone to skip stat checks.
pub fn read_git_head(root: &Path) -> Option<String> {
    let start = if root.is_file() { root.parent()? } else { root };
    let mut cur = std::fs::canonicalize(start).ok()?;
    loop {
        let dot_git = cur.join(".git");
        let git_dir = if dot_git.is_dir() {
            Some(dot_git)
        } else if dot_git.is_file() {
            let line = std::fs::read_to_string(&dot_git).ok()?;
            let rel = line.trim().strip_prefix("gitdir:")?.trim();
            let p = Path::new(rel);
            Some(if p.is_absolute() {
                p.to_path_buf()
            } else {
                cur.join(p)
            })
        } else {
            None
        };
        if let Some(gd) = git_dir {
            let head = std::fs::read_to_string(gd.join("HEAD")).ok()?;
            let trimmed = head.trim();
            if let Some(ref_path) = trimmed.strip_prefix("ref:") {
                let ref_path = ref_path.trim();
                if let Ok(sha) = std::fs::read_to_string(gd.join(ref_path)) {
                    let s = sha.trim();
                    if !s.is_empty() {
                        return Some(s.to_string());
                    }
                }
                if let Ok(packed) = std::fs::read_to_string(gd.join("packed-refs")) {
                    for pline in packed.lines() {
                        if pline.starts_with('#') || pline.starts_with('^') {
                            continue;
                        }
                        let mut parts = pline.split_whitespace();
                        if let (Some(sha), Some(rname)) = (parts.next(), parts.next()) {
                            if rname == ref_path {
                                return Some(sha.to_string());
                            }
                        }
                    }
                }
                return Some(ref_path.to_string());
            } else if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
            return None;
        }
        if !cur.pop() {
            return None;
        }
    }
}

fn is_ts_declaration_path(path: &Path) -> bool {
    let lower = path.to_string_lossy().to_ascii_lowercase();
    lower.ends_with(".d.ts") || lower.ends_with(".d.mts") || lower.ends_with(".d.cts")
}

fn matches_lang_ext(lang: &str, p: &Path) -> bool {
    let Some(ext) = p.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    let lower = ext.to_ascii_lowercase();
    match lang {
        "rust" => lower == "rs",
        "ts" => {
            !is_ts_declaration_path(p)
                && matches!(
                    lower.as_str(),
                    "ts" | "tsx" | "mts" | "cts" | "js" | "jsx" | "mjs" | "cjs"
                )
        }
        "jvm" => matches!(lower.as_str(), "kt" | "java"),
        "python" => lower == "py",
        "go" => lower == "go",
        "c" => matches!(lower.as_str(), "c" | "h"),
        "cpp" => matches!(
            lower.as_str(),
            "c" | "h" | "cc" | "cpp" | "cxx" | "c++" | "hpp" | "hh" | "hxx" | "h++" | "cu" | "cuh"
        ),
        "php" => lower == "php",
        "alien" => lower == "aln",
        "scip" => lower == "scip",
        "auto" => {
            !is_ts_declaration_path(p)
                && matches!(
                    lower.as_str(),
                    "rs" | "ts"
                        | "tsx"
                        | "mts"
                        | "cts"
                        | "js"
                        | "jsx"
                        | "mjs"
                        | "cjs"
                        | "kt"
                        | "java"
                        | "py"
                        | "go"
                        | "c"
                        | "h"
                        | "cc"
                        | "cpp"
                        | "cxx"
                        | "c++"
                        | "hpp"
                        | "hh"
                        | "hxx"
                        | "h++"
                        | "cu"
                        | "cuh"
                        | "php"
                        | "aln"
                )
        }
        _ => false,
    }
}

fn file_inode(meta: &std::fs::Metadata) -> u64 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        meta.ino()
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        0
    }
}

fn hash_file_bytes(path: &Path) -> io::Result<u64> {
    let bytes = std::fs::read(path)?;
    let mut h = Fnv64::new();
    h.write(&bytes);
    // Guarantee non-zero sentinel when content was hashed.
    Ok(if h.0 == 0 { 1 } else { h.0 })
}

fn stat_one_file(
    root: &Path,
    abs: &Path,
    meta: &std::fs::Metadata,
    now_ns: u128,
    prev_cached_at_ns: Option<u128>,
    force_hash_racy_against_now: bool,
) -> io::Result<(String, FileStamp)> {
    let rel = abs
        .strip_prefix(root)
        .unwrap_or(abs)
        .to_string_lossy()
        .replace('\\', "/");
    let dur = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .unwrap_or_default();
    let mtime_secs = dur.as_secs();
    let mtime_nanos = dur.subsec_nanos();
    let mtime_total_ns = u128::from(mtime_secs) * 1_000_000_000 + u128::from(mtime_nanos);

    let racy_vs_prev =
        prev_cached_at_ns.is_some_and(|c| mtime_total_ns.abs_diff(c) <= RACY_WINDOW_NS);
    let racy_vs_now =
        force_hash_racy_against_now && now_ns.abs_diff(mtime_total_ns) <= RACY_WINDOW_NS;

    let content_hash = if racy_vs_prev || racy_vs_now {
        hash_file_bytes(abs)?
    } else {
        0
    };
    Ok((
        rel,
        FileStamp {
            size: meta.len(),
            mtime_secs,
            mtime_nanos,
            ino: file_inode(meta),
            content_hash,
        },
    ))
}

fn walk_subtree_stat(
    root: &Path,
    start: &Path,
    lang: &str,
    now_ns: u128,
    prev_cached_at_ns: Option<u128>,
    force_hash_racy_against_now: bool,
    out: &mut Vec<(String, FileStamp)>,
) -> io::Result<()> {
    let mut stack = vec![start.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let rd = match std::fs::read_dir(&dir) {
            Ok(rd) => rd,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        for entry in rd {
            let entry = entry?;
            let ft = entry.file_type()?;
            if ft.is_symlink() {
                continue;
            }
            let p = entry.path();
            if ft.is_dir() {
                let name = entry.file_name();
                let name_str = name.to_string_lossy();
                if !name_str.starts_with('.')
                    && !SKIP_DIRS.contains(&name_str.as_ref())
                    && !name_str.starts_with("cmake-build-")
                {
                    stack.push(p);
                }
            } else if ft.is_file() && matches_lang_ext(lang, &p) {
                let meta = match entry.metadata() {
                    Ok(m) => m,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                    Err(e) => return Err(e),
                };
                out.push(stat_one_file(
                    root,
                    &p,
                    &meta,
                    now_ns,
                    prev_cached_at_ns,
                    force_hash_racy_against_now,
                )?);
            }
        }
    }
    Ok(())
}

fn stat_tree(
    root: &Path,
    lang: &str,
    prev_cached_at_ns: Option<u128>,
    force_hash_racy_against_now: bool,
    compute_hash: bool,
) -> io::Result<(BTreeMap<String, FileStamp>, u64)> {
    let now_ns = now_unix_ns();
    let mut map = BTreeMap::new();

    if lang == "scip" {
        let files = if root.is_file() {
            vec![root.to_path_buf()]
        } else {
            discover_scip_files(root)
        };
        for abs in files {
            if let Ok(meta) = std::fs::metadata(&abs) {
                let (rel, st) = stat_one_file(
                    root,
                    &abs,
                    &meta,
                    now_ns,
                    prev_cached_at_ns,
                    force_hash_racy_against_now,
                )?;
                map.insert(rel, st);
            }
        }
        let h = if compute_hash {
            compute_tree_hash(lang, &map)
        } else {
            0
        };
        return Ok((map, h));
    }

    // Single-pass top-level directory split + scoped parallel stat workers
    // (one metadata() call per matching file; no double-stat via walk_files).
    let mut subdirs = Vec::new();
    let mut top_entries = Vec::new();
    for entry in std::fs::read_dir(root)? {
        let entry = entry?;
        let ft = entry.file_type()?;
        if ft.is_symlink() {
            continue;
        }
        let p = entry.path();
        if ft.is_dir() {
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if !name_str.starts_with('.')
                && !SKIP_DIRS.contains(&name_str.as_ref())
                && !name_str.starts_with("cmake-build-")
            {
                subdirs.push(p);
            }
        } else if ft.is_file() && matches_lang_ext(lang, &p) {
            if let Ok(meta) = entry.metadata() {
                top_entries.push(stat_one_file(
                    root,
                    &p,
                    &meta,
                    now_ns,
                    prev_cached_at_ns,
                    force_hash_racy_against_now,
                )?);
            }
        }
    }

    if lang == "auto" {
        for scip in discover_scip_files(root) {
            if let Ok(meta) = std::fs::metadata(&scip) {
                top_entries.push(stat_one_file(
                    root,
                    &scip,
                    &meta,
                    now_ns,
                    prev_cached_at_ns,
                    force_hash_racy_against_now,
                )?);
            }
        }
    }

    for (rel, st) in top_entries {
        map.insert(rel, st);
    }

    let workers = std::thread::available_parallelism()
        .map(|v| v.get())
        .unwrap_or(1)
        .min(8)
        .min(subdirs.len());

    if workers <= 1 {
        let mut local = Vec::new();
        for sd in &subdirs {
            walk_subtree_stat(
                root,
                sd,
                lang,
                now_ns,
                prev_cached_at_ns,
                force_hash_racy_against_now,
                &mut local,
            )?;
        }
        for (rel, st) in local {
            map.insert(rel, st);
        }
    } else {
        let next = std::sync::atomic::AtomicUsize::new(0);
        let subdirs_ref = &subdirs;
        let parts: Vec<io::Result<Vec<(String, FileStamp)>>> = std::thread::scope(|s| {
            let mut handles = Vec::with_capacity(workers);
            for _ in 0..workers {
                let nx = &next;
                handles.push(s.spawn(move || {
                    let mut local = Vec::new();
                    loop {
                        let i = nx.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        if i >= subdirs_ref.len() {
                            break;
                        }
                        walk_subtree_stat(
                            root,
                            &subdirs_ref[i],
                            lang,
                            now_ns,
                            prev_cached_at_ns,
                            force_hash_racy_against_now,
                            &mut local,
                        )?;
                    }
                    Ok(local)
                }));
            }
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        for part in parts {
            for (rel, st) in part? {
                map.insert(rel, st);
            }
        }
    }

    let tree_hash = if compute_hash {
        compute_tree_hash(lang, &map)
    } else {
        0
    };
    Ok((map, tree_hash))
}

fn compute_tree_hash(lang: &str, files: &BTreeMap<String, FileStamp>) -> u64 {
    let mut h = Fnv64::new();
    h.write_u64(u64::from(CACHE_SCHEMA_VERSION));
    h.write_u64(EMBED_DIM as u64);
    h.write(lang.as_bytes());
    h.write(&[0xff]);
    for (rel, st) in files {
        h.write(rel.as_bytes());
        h.write(&[0]);
        h.write_u64(st.size);
        h.write_u64(st.mtime_secs);
        h.write_u64(u64::from(st.mtime_nanos));
        h.write_u64(st.ino);
        h.write_u64(st.content_hash);
    }
    h.0
}

fn stamps_match(prev: &FileStamp, cur: &FileStamp) -> bool {
    if prev.size != cur.size
        || prev.mtime_secs != cur.mtime_secs
        || prev.mtime_nanos != cur.mtime_nanos
        || prev.ino != cur.ino
    {
        return false;
    }
    if prev.content_hash != 0 && cur.content_hash != 0 {
        prev.content_hash == cur.content_hash
    } else {
        true
    }
}

fn diff_trees(
    prev: &BTreeMap<String, FileStamp>,
    cur: &BTreeMap<String, FileStamp>,
) -> (usize, usize, usize) {
    let mut added = 0usize;
    let mut changed = 0usize;
    let mut removed = 0usize;
    for (k, cur_st) in cur {
        match prev.get(k) {
            None => added += 1,
            Some(prev_st) if !stamps_match(prev_st, cur_st) => changed += 1,
            Some(_) => {}
        }
    }
    for k in prev.keys() {
        if !cur.contains_key(k) {
            removed += 1;
        }
    }
    (added, changed, removed)
}

fn parse_cached_manifest(text: &str) -> Option<CachedManifest> {
    let mut lines = text.lines();
    if lines.next()?.trim() != "RULITE-CG-CACHE 1" {
        return None;
    }
    let mut schema = None;
    let mut embed_dim = None;
    let mut lang = None;
    let mut cached_at_ns = None;
    let mut tree_hash = None;
    let mut expected_files = None;
    let mut files = BTreeMap::new();

    for line in lines {
        if line == "end" {
            break;
        }
        if let Some(rest) = line.strip_prefix("f ") {
            let mut it = rest.splitn(6, ' ');
            let size = it.next()?.parse::<u64>().ok()?;
            let mtime_secs = it.next()?.parse::<u64>().ok()?;
            let mtime_nanos = it.next()?.parse::<u32>().ok()?;
            let ino = it.next()?.parse::<u64>().ok()?;
            let content_hash = u64::from_str_radix(it.next()?, 16).ok()?;
            let rel = it.next()?.to_string();
            files.insert(
                rel,
                FileStamp {
                    size,
                    mtime_secs,
                    mtime_nanos,
                    ino,
                    content_hash,
                },
            );
            continue;
        }
        let (key, val) = line.split_once(' ')?;
        match key {
            "schema" => schema = val.parse().ok(),
            "embed_dim" => embed_dim = val.parse().ok(),
            "lang" => lang = Some(val.to_string()),
            "cached_at_ns" => cached_at_ns = val.parse().ok(),
            "tree_hash" => tree_hash = u64::from_str_radix(val, 16).ok(),
            "files" => expected_files = val.parse::<usize>().ok(),
            "root" | "git_head" => {}
            _ => return None,
        }
    }

    if expected_files != Some(files.len()) {
        return None;
    }
    let schema = schema?;
    let embed_dim = embed_dim?;
    let lang = lang?;
    let cached_at_ns = cached_at_ns?;
    let tree_hash = tree_hash?;
    if schema == CACHE_SCHEMA_VERSION
        && embed_dim == EMBED_DIM
        && tree_hash != compute_tree_hash(&lang, &files)
    {
        return None;
    }
    Some(CachedManifest {
        schema,
        embed_dim,
        lang,
        cached_at_ns,
        files,
    })
}

fn write_manifest_atomic(
    path: &Path,
    root: &Path,
    lang: &str,
    git_head: Option<&str>,
    cached_at_ns: u128,
    tree_hash: u64,
    files: &BTreeMap<String, FileStamp>,
) -> io::Result<()> {
    let mut out = String::with_capacity(256 + files.len() * 64);
    out.push_str("RULITE-CG-CACHE 1\n");
    out.push_str(&format!("schema {CACHE_SCHEMA_VERSION}\n"));
    out.push_str(&format!("embed_dim {EMBED_DIM}\n"));
    out.push_str(&format!("lang {lang}\n"));
    out.push_str(&format!("root {}\n", root.to_string_lossy()));
    out.push_str(&format!("git_head {}\n", git_head.unwrap_or("-")));
    out.push_str(&format!("cached_at_ns {cached_at_ns}\n"));
    out.push_str(&format!("tree_hash {tree_hash:016x}\n"));
    out.push_str(&format!("files {}\n", files.len()));
    for (rel, st) in files {
        out.push_str(&format!(
            "f {} {} {} {} {:016x} {}\n",
            st.size, st.mtime_secs, st.mtime_nanos, st.ino, st.content_hash, rel
        ));
    }
    out.push_str("end\n");

    let tmp = path.with_extension(format!("v1.tmp-{}-{}", std::process::id(), cached_at_ns));
    {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(out.as_bytes())?;
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// Ingest `root` for `lang`, reusing the persisted Compact Store v3 snapshot in
/// `cache_dir` whenever the tracked file tree fingerprint matches bit-for-bit.
///
/// Guarantees structural equality (`PartialEq`) with a cold
/// [`ingest_dir_for_lang`] run — including under same-second / same-size edits
/// via racy-git content hashing.
pub fn ingest_dir_cached(
    root: &Path,
    lang: &str,
    cache_dir: &Path,
) -> io::Result<CachedIngestResult> {
    let t0 = Instant::now();
    let canon_lang = canonical_lang(lang);
    if canon_lang == "unknown" {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "unknown lang {lang:?} (expected rust|ts|jvm|kotlin|java|python|py|go|c|cpp|c++|cxx|php|alien|aln|scip|auto)"
            ),
        ));
    }

    let fp_path = cache_dir.join("fingerprint.v1");
    let store_dir = cache_dir.join("store");

    // When a cache fingerprint file exists, start Store v3 open + load_graph
    // immediately in parallel with git_head + manifest parse + directory stat
    // so warm hits pay max(T_load, T_manifest + T_stat). The loaded graph is
    // ONLY returned after full schema + tree-diff + racy-hash verification passes.
    let (git_head, prev_manifest, cur_files, spec_loaded) = if fp_path.is_file() {
        let store_dir_ref = &store_dir;
        let fp_path_ref = &fp_path;
        std::thread::scope(|s| -> io::Result<_> {
            let load_handle = s.spawn(move || {
                Store::open_compressed(store_dir_ref)
                    .ok()
                    .and_then(|st| load_graph_owned(st).ok().flatten())
            });
            let git_head = read_git_head(root);
            let prev_manifest = std::fs::read_to_string(fp_path_ref)
                .ok()
                .and_then(|s| parse_cached_manifest(&s))
                .filter(|m| {
                    m.schema == CACHE_SCHEMA_VERSION
                        && m.embed_dim == EMBED_DIM
                        && m.lang == canon_lang
                });
            let prev_ts = prev_manifest.as_ref().map(|m| m.cached_at_ns);
            let (files, _) = stat_tree(root, canon_lang, prev_ts, false, false)?;
            let loaded = load_handle.join().ok().flatten();
            Ok((git_head, prev_manifest, files, loaded))
        })?
    } else {
        let git_head = read_git_head(root);
        let (files, _) = stat_tree(root, canon_lang, None, false, false)?;
        (git_head, None, files, None)
    };

    if let Some(ref prev) = prev_manifest {
        let (added, changed, removed) = diff_trees(&prev.files, &cur_files);
        if added == 0 && changed == 0 && removed == 0 {
            // Re-verify any file that had a racy content hash saved previously.
            let mut exact = true;
            for (rel, prev_st) in &prev.files {
                if prev_st.content_hash != 0 {
                    let cur_st = &cur_files[rel];
                    if cur_st.content_hash == 0 {
                        let abs = root.join(rel);
                        if hash_file_bytes(&abs).ok() != Some(prev_st.content_hash) {
                            exact = false;
                            break;
                        }
                    } else if cur_st.content_hash != prev_st.content_hash {
                        exact = false;
                        break;
                    }
                }
            }
            if exact {
                if let Some(graph) = spec_loaded {
                    return Ok(CachedIngestResult {
                        graph,
                        cache_hit: true,
                        incremental_reparse: false,
                        reparsed_files: 0,
                        cache_dir: cache_dir.to_path_buf(),
                        tracked_files: cur_files.len(),
                        added_files: 0,
                        changed_files: 0,
                        removed_files: 0,
                        git_head,
                        elapsed_ms: t0.elapsed().as_secs_f64() * 1e3,
                    });
                }
            }
        }
    }

    // Drop any speculatively loaded stale graph immediately so its memory is
    // reclaimed before dirty re-parse or full ingest.
    drop(spec_loaded);

    // Compute exact added / changed / removed sets (including racy-git hashes
    // for previously racy files whose mtime/size did not visibly change).
    let (added_files, changed_files, removed_files, dirty_rels, removed_rels) = match &prev_manifest
    {
        Some(prev) => {
            let mut added = 0usize;
            let mut changed = 0usize;
            let mut dirty = Vec::new();
            for (k, cur_st) in &cur_files {
                match prev.files.get(k) {
                    None => {
                        added += 1;
                        dirty.push(k.clone());
                    }
                    Some(prev_st) => {
                        let mut is_dirty = !stamps_match(prev_st, cur_st);
                        if !is_dirty && prev_st.content_hash != 0 {
                            if cur_st.content_hash == 0 {
                                is_dirty = hash_file_bytes(&root.join(k)).ok()
                                    != Some(prev_st.content_hash);
                            } else {
                                is_dirty = cur_st.content_hash != prev_st.content_hash;
                            }
                        }
                        if is_dirty {
                            changed += 1;
                            dirty.push(k.clone());
                        }
                    }
                }
            }
            let removed: Vec<String> = prev
                .files
                .keys()
                .filter(|k| !cur_files.contains_key(*k))
                .cloned()
                .collect();
            (added, changed, removed.len(), dirty, removed)
        }
        None => (cur_files.len(), 0, 0, Vec::new(), Vec::new()),
    };

    let can_try_incremental = prev_manifest.is_some()
        && dirty_rels.len() <= 256
        && dirty_rels.len() * 4 <= cur_files.len().max(4);

    let cached_at_ns = now_unix_ns();
    std::fs::create_dir_all(&store_dir)?;

    let (graph, incremental_reparse, reparsed_files) = match canon_lang {
        #[cfg(feature = "ts-ast")]
        "ts" => {
            let units_path = cache_dir.join("units.ts.lz4");
            let inc_units = if can_try_incremental {
                load_ts_units(&units_path).and_then(|mut units| {
                    for r in &removed_rels {
                        units.remove(r);
                    }
                    for d in &dirty_rels {
                        units.remove(d);
                    }
                    match parse_ts_subset_units(root, &dirty_rels) {
                        Ok(fresh) => {
                            for (rel, u_opt) in fresh {
                                if let Some(u) = u_opt {
                                    units.insert(rel, u);
                                }
                            }
                            Some(units)
                        }
                        Err(_) => None,
                    }
                })
            } else {
                None
            };
            let (units, is_inc, n_reparsed) = if let Some(units) = inc_units {
                (units, true, dirty_rels.len())
            } else {
                let units = parse_ts_dir_units(root)?;
                let n = units.len();
                (units, false, n)
            };
            // Overlap saving units.ts.lz4 with assembling the CodeGraph.
            let g = std::thread::scope(|s| -> io::Result<CodeGraph> {
                let uref = &units;
                let upath = &units_path;
                let save_h = s.spawn(move || save_ts_units_atomic(upath, uref, cached_at_ns));
                let g = assemble_ts_units(uref);
                save_h.join().expect("ts unit save thread panicked")?;
                Ok(g)
            })?;
            (g, is_inc, n_reparsed)
        }
        "rust" => {
            let units_path = cache_dir.join("units.rs.lz4");
            let workspace_deps = discover_cargo_workspace_deps(root);
            let deps_opt = if workspace_deps.allowed_deps.is_empty() {
                None
            } else {
                Some(&workspace_deps)
            };
            let inc_units = if can_try_incremental {
                load_rust_units(&units_path).and_then(|mut units| {
                    for r in &removed_rels {
                        units.remove(r);
                    }
                    for d in &dirty_rels {
                        units.remove(d);
                    }
                    match parse_rust_subset_units(root, &dirty_rels) {
                        Ok(fresh) => {
                            for (rel, u) in fresh {
                                units.insert(rel, u);
                            }
                            Some(units)
                        }
                        Err(_) => None,
                    }
                })
            } else {
                None
            };
            let (units, is_inc, n_reparsed) = if let Some(units) = inc_units {
                (units, true, dirty_rels.len())
            } else {
                let units = parse_rust_dir_units(root)?;
                let n = units.len();
                (units, false, n)
            };
            let g = std::thread::scope(|s| -> io::Result<CodeGraph> {
                let uref = &units;
                let upath = &units_path;
                let save_h = s.spawn(move || save_rust_units_atomic(upath, uref, cached_at_ns));
                let g = assemble_rust_units(uref, deps_opt);
                save_h.join().expect("rust unit save thread panicked")?;
                Ok(g)
            })?;
            (g, is_inc, n_reparsed)
        }
        _ => (
            ingest_dir_for_lang(root, canon_lang)?,
            false,
            cur_files.len(),
        ),
    };

    // Persist Compact Store v3 snapshot (parallel column writes + zero stale
    // reload + O(1) old-epoch GC) and post-ingest racy-git stat pass concurrently,
    // then publish fingerprint.v1 atomically.
    let (fresh_files, fresh_hash) = std::thread::scope(|s| -> io::Result<_> {
        let store_dir_ref = &store_dir;
        let graph_ref = &graph;
        let save_store_handle = s.spawn(move || {
            save_graph_replace_dir(store_dir_ref, graph_ref)
                .map_err(|e| io::Error::other(format!("save codegraph cache store: {e}")))
        });
        let stat_res = stat_tree(root, canon_lang, None, true, true);
        let store_res = save_store_handle
            .join()
            .expect("store save thread panicked");
        store_res?;
        stat_res
    })?;
    write_manifest_atomic(
        &fp_path,
        root,
        canon_lang,
        git_head.as_deref(),
        cached_at_ns,
        fresh_hash,
        &fresh_files,
    )?;

    Ok(CachedIngestResult {
        graph,
        cache_hit: false,
        incremental_reparse,
        reparsed_files,
        cache_dir: cache_dir.to_path_buf(),
        tracked_files: fresh_files.len(),
        added_files,
        changed_files,
        removed_files,
        git_head,
        elapsed_ms: t0.elapsed().as_secs_f64() * 1e3,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn tmp_dir(tag: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("rulite_cg_incr_{tag}_{}_{}", std::process::id(), n));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn cached_ingest_hit_invalidation_racy_edit_and_corruption_recovery() {
        let repo = tmp_dir("repo");
        let cache = tmp_dir("cache");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::write(
            repo.join("src/lib.rs"),
            "pub fn alpha() -> i32 { beta() }\npub fn beta() -> i32 { 1 }\n",
        )
        .unwrap();

        // 1. Cold miss populates Compact Store v3 cache and matches cold ingest exactly.
        let cold_oracle = ingest_dir_for_lang(&repo, "rust").unwrap();
        let r1 = ingest_dir_cached(&repo, "rust", &cache).unwrap();
        assert!(!r1.cache_hit);
        assert_eq!(r1.tracked_files, 1);
        assert_eq!(r1.added_files, 1);
        assert_eq!(r1.graph, cold_oracle);

        // 2. Warm hit skips re-parse and returns structurally identical graph.
        let r2 = ingest_dir_cached(&repo, "rust", &cache).unwrap();
        assert!(r2.cache_hit);
        assert_eq!(r2.changed_files, 0);
        assert_eq!(r2.graph, cold_oracle);

        // 3. Same-second, SAME-BYTE-LENGTH edit (racy-git torture test!):
        //    "beta" -> "gama" keeps identical byte length inside 2s window.
        std::fs::write(
            repo.join("src/lib.rs"),
            "pub fn alpha() -> i32 { gama() }\npub fn gama() -> i32 { 1 }\n",
        )
        .unwrap();
        let edited_oracle = ingest_dir_for_lang(&repo, "rust").unwrap();
        assert_ne!(edited_oracle, cold_oracle);
        let r3 = ingest_dir_cached(&repo, "rust", &cache).unwrap();
        assert!(
            !r3.cache_hit,
            "same-size same-second edit must invalidate cache"
        );
        assert_eq!(r3.changed_files, 1);
        assert_eq!(r3.graph, edited_oracle);

        // 4. Added file invalidates cache and matches fresh ingest.
        std::fs::write(repo.join("src/extra.rs"), "pub fn delta() {}\n").unwrap();
        let added_oracle = ingest_dir_for_lang(&repo, "rust").unwrap();
        let r4 = ingest_dir_cached(&repo, "rust", &cache).unwrap();
        assert!(!r4.cache_hit);
        assert_eq!(r4.added_files, 1);
        assert_eq!(r4.graph, added_oracle);

        // 5. Removed file invalidates cache and matches fresh ingest.
        std::fs::remove_file(repo.join("src/extra.rs")).unwrap();
        let r5 = ingest_dir_cached(&repo, "rust", &cache).unwrap();
        assert!(!r5.cache_hit);
        assert_eq!(r5.removed_files, 1);
        assert_eq!(r5.graph, edited_oracle);

        // 6. Corrupt fingerprint fails closed and transparently rebuilds.
        std::fs::write(cache.join("fingerprint.v1"), "CORRUPT\n").unwrap();
        let r6 = ingest_dir_cached(&repo, "rust", &cache).unwrap();
        assert!(!r6.cache_hit);
        assert_eq!(r6.graph, edited_oracle);
        let r7 = ingest_dir_cached(&repo, "rust", &cache).unwrap();
        assert!(r7.cache_hit);
        assert_eq!(r7.graph, edited_oracle);

        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(&cache);
    }

    #[test]
    fn cached_ingest_warm_hit_on_this_repo_matches_cold() {
        let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let crates_dir = manifest_dir.parent().unwrap();
        let cache = tmp_dir("self_crates");

        let r1 = ingest_dir_cached(crates_dir, "rust", &cache).unwrap();
        assert!(!r1.cache_hit);
        let r2 = ingest_dir_cached(crates_dir, "rust", &cache).unwrap();
        assert!(r2.cache_hit);
        assert_eq!(r2.graph, r1.graph);

        let _ = std::fs::remove_dir_all(&cache);
    }

    #[test]
    fn dirty_unit_incremental_reparse_ts_and_rust_bit_exact_and_o1_disk() {
        // --- TypeScript: 8 files, edit 1 file -> incremental_reparse == true, reparsed_files == 1 ---
        let ts_repo = tmp_dir("ts_unit_repo");
        let ts_cache = tmp_dir("ts_unit_cache");
        for i in 0..8 {
            let next = (i + 1) % 8;
            std::fs::write(
                ts_repo.join(format!("m{i}.ts")),
                format!(
                    "import {{ fn{next} }} from './m{next}';\nexport function fn{i}(): number {{ return fn{next}(); }}\n"
                ),
            )
            .unwrap();
        }
        #[cfg(feature = "ts-ast")]
        {
            let r0 = ingest_dir_cached(&ts_repo, "ts", &ts_cache).unwrap();
            assert!(!r0.cache_hit);
            assert!(!r0.incremental_reparse);
            assert_eq!(r0.reparsed_files, 8);
            let store_files_e1 = std::fs::read_dir(ts_cache.join("store")).unwrap().count();

            // Edit ONLY m3.ts (add a new helper function & call).
            std::fs::write(
                ts_repo.join("m3.ts"),
                "import { fn4 } from './m4';\nexport function helper3(): number { return 42; }\nexport function fn3(): number { return helper3() + fn4(); }\n",
            )
            .unwrap();
            let ts_oracle = ingest_dir_for_lang(&ts_repo, "ts").unwrap();
            let r1 = ingest_dir_cached(&ts_repo, "ts", &ts_cache).unwrap();
            assert!(!r1.cache_hit);
            assert!(r1.incremental_reparse, "expected TS dirty unit reparse");
            assert_eq!(r1.reparsed_files, 1);
            assert_eq!(r1.changed_files, 1);
            assert_eq!(r1.graph, ts_oracle);
            assert_eq!(
                crate::build_report(&r1.graph).to_json(),
                crate::build_report(&ts_oracle).to_json()
            );

            // Corrupt units.ts.lz4 and edit m5.ts -> fail closed cleanly to full ingest and repair.
            std::fs::write(ts_cache.join("units.ts.lz4"), b"CORRUPT_UNITS").unwrap();
            std::fs::write(
                ts_repo.join("m5.ts"),
                "export function fn5(): number { return 99; }\n",
            )
            .unwrap();
            let ts_oracle2 = ingest_dir_for_lang(&ts_repo, "ts").unwrap();
            let r2 = ingest_dir_cached(&ts_repo, "ts", &ts_cache).unwrap();
            assert!(!r2.cache_hit);
            assert!(!r2.incremental_reparse);
            assert_eq!(r2.graph, ts_oracle2);

            // Next edit uses repaired unit cache again AND old-epoch store files were GC'd (O(1) count).
            std::fs::write(
                ts_repo.join("m6.ts"),
                "export function fn6(): number { return 100; }\n",
            )
            .unwrap();
            let ts_oracle3 = ingest_dir_for_lang(&ts_repo, "ts").unwrap();
            let r3 = ingest_dir_cached(&ts_repo, "ts", &ts_cache).unwrap();
            assert!(r3.incremental_reparse);
            assert_eq!(r3.reparsed_files, 1);
            assert_eq!(r3.graph, ts_oracle3);
            let store_files_e4 = std::fs::read_dir(ts_cache.join("store")).unwrap().count();
            assert_eq!(
                store_files_e4, store_files_e1,
                "superseded epoch files must be GC'd to keep cache disk O(1)"
            );
        }
        #[cfg(not(feature = "ts-ast"))]
        {
            let err = ingest_dir_cached(&ts_repo, "ts", &ts_cache).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::Unsupported);
        }

        // --- Rust: 6 files, edit 1 file -> incremental_reparse == true, reparsed_files == 1 ---
        let rs_repo = tmp_dir("rs_unit_repo");
        let rs_cache = tmp_dir("rs_unit_cache");
        std::fs::create_dir_all(rs_repo.join("src")).unwrap();
        for i in 0..6 {
            std::fs::write(
                rs_repo.join(format!("src/f{i}.rs")),
                format!("pub fn rf{i}() -> i32 {{ {i} }}\n"),
            )
            .unwrap();
        }
        let rr0 = ingest_dir_cached(&rs_repo, "rust", &rs_cache).unwrap();
        assert!(!rr0.cache_hit);
        assert!(!rr0.incremental_reparse);
        std::fs::write(
            rs_repo.join("src/f2.rs"),
            "pub fn rf2_extra() -> i32 { 7 }\npub fn rf2() -> i32 { rf2_extra() }\n",
        )
        .unwrap();
        let rs_oracle = ingest_dir_for_lang(&rs_repo, "rust").unwrap();
        let rr1 = ingest_dir_cached(&rs_repo, "rust", &rs_cache).unwrap();
        assert!(!rr1.cache_hit);
        assert!(rr1.incremental_reparse, "expected Rust dirty unit reparse");
        assert_eq!(rr1.reparsed_files, 1);
        assert_eq!(rr1.graph, rs_oracle);

        let _ = std::fs::remove_dir_all(&ts_repo);
        let _ = std::fs::remove_dir_all(&ts_cache);
        let _ = std::fs::remove_dir_all(&rs_repo);
        let _ = std::fs::remove_dir_all(&rs_cache);
    }
}
