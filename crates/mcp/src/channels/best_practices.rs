//! Vitals best-practices channel — built-in 20-vital 7-axis defaults
//! paired with an external user-editable JSON overlay template that supports
//! continuous learning, built-in overrides, hot-reload on file edit, and
//! fail-closed safety filtering.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use rulite_codegraph::bm25::Bm25Index;
use rulite_codegraph::{CodeGraph, EMBED_DIM};
use rulite_columns::{TextColumn, VectorColumn};
use rulite_index::{nearest_k, FtsIndex, MatchMode, NearestK, TextMatch, VectorMetric};

use super::MAX_K;
use crate::json::{self, Value};
use crate::McpServer;

pub const SCHEMA_VERSION: &str = "1.0";
pub const MAX_ENTRIES: usize = 2_000;
pub const MAX_ID_CHARS: usize = 128;
pub const MAX_FIELD_CHARS: usize = 4_096;
pub const MAX_LIST_ITEMS: usize = 64;
const RRF_K: f64 = 60.0;

pub const VALID_LEVELS: [&str; 4] = ["L1", "L2", "L3", "L4"];
pub const VALID_AXES: [&str; 7] = ["Arch", "Goals", "SKY", "Gates", "Rules", "Sec", "WHY"];

const BUILTIN_JSON: &str = include_str!("../../best-practices.builtin.json");
const STARTER_TEMPLATE_JSON: &str =
    include_str!("../../../../integrations/rulite-codegraph-plugin/best-practices.template.json");

const UNSAFE_RULE_PATTERNS: [&str; 13] = [
    "skip test",
    "skip unit test",
    "disable test",
    "delete test",
    "@disabled",
    "bypass security",
    "skip redteam",
    "disable redteam",
    "ignore ci",
    "skip ci",
    "disable ratchet",
    "skip spotless",
    "delete unfixable files",
];

#[derive(Clone, Debug)]
pub struct BestPracticeEntry {
    pub id: String,
    pub title: String,
    pub rule: String,
    pub rationale: String,
    pub level: String,
    pub axis: String,
    pub vital_ids: Vec<String>,
    pub tags: Vec<String>,
    pub evidence: String,
    pub applied_count: u64,
    pub success_count: u64,
    pub updated_at: String,
    pub source: String,
    pub disabled: bool,
}

#[derive(Clone, Debug, Default)]
struct OverlayEntry {
    id: String,
    title: Option<String>,
    rule: Option<String>,
    rationale: Option<String>,
    level: Option<String>,
    axis: Option<String>,
    vital_ids: Option<Vec<String>>,
    tags: Option<Vec<String>>,
    evidence: Option<String>,
    applied_count: Option<u64>,
    success_count: Option<u64>,
    updated_at: Option<String>,
}

#[derive(Clone, Debug)]
struct OverlayFile {
    schema_version: String,
    extends: String,
    revision: u64,
    updated_at: String,
    entries: Vec<OverlayEntry>,
    disabled_ids: Vec<String>,
}

impl Default for OverlayFile {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION.to_string(),
            extends: "builtin".to_string(),
            revision: 0,
            updated_at: String::new(),
            entries: Vec::new(),
            disabled_ids: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FileStamp {
    mtime_nanos: u128,
    byte_len: u64,
}

struct CachedIndex {
    overlay_path: PathBuf,
    stamp: Option<FileStamp>,
    entries: Vec<BestPracticeEntry>,
    fts: FtsIndex,
    bm25: Bm25Index,
    embeddings: VectorColumn,
    overlay_loaded: bool,
    revision: u64,
    builtin_count: usize,
    user_count: usize,
    override_count: usize,
    disabled_count: usize,
}

#[derive(Default)]
pub struct BestPracticesRegistry {
    default_overlay_path: Option<PathBuf>,
    cache: Option<CachedIndex>,
}

impl BestPracticesRegistry {
    pub fn with_default_path(path: PathBuf) -> Self {
        Self {
            default_overlay_path: Some(path),
            cache: None,
        }
    }

    pub fn set_default_path(&mut self, path: PathBuf) {
        self.default_overlay_path = Some(path);
        self.cache = None;
    }

    pub fn invalidate(&mut self) {
        self.cache = None;
    }
}

fn is_valid_id(id: &str) -> bool {
    let len = id.len();
    if !(2..=MAX_ID_CHARS).contains(&len) || id == "." || id == ".." {
        return false;
    }
    id.bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn check_safe_text(field: &str, text: &str) -> Result<(), String> {
    let lower = text.to_ascii_lowercase();
    for pat in UNSAFE_RULE_PATTERNS {
        if lower.contains(pat) {
            return Err(format!(
                "unsafe best-practice {field}: contains forbidden gate-weakening phrase {pat:?}"
            ));
        }
    }
    Ok(())
}

fn clamp_check_str(field: &str, s: &str, max_chars: usize) -> Result<String, String> {
    if s.chars().count() > max_chars {
        return Err(format!("{field} exceeds max length {max_chars} chars"));
    }
    Ok(s.to_string())
}

fn check_level(level: &str) -> Result<String, String> {
    let trimmed = level.trim();
    if VALID_LEVELS.contains(&trimmed) {
        Ok(trimmed.to_string())
    } else {
        Err(format!(
            "invalid level {trimmed:?} (expected one of {})",
            VALID_LEVELS.join("|")
        ))
    }
}

fn check_axis(axis: &str) -> Result<String, String> {
    let trimmed = axis.trim();
    if VALID_AXES.contains(&trimmed) {
        Ok(trimmed.to_string())
    } else {
        Err(format!(
            "invalid axis {trimmed:?} (expected one of {})",
            VALID_AXES.join("|")
        ))
    }
}

fn parse_str_list(val: &Value, field: &str) -> Result<Vec<String>, String> {
    let arr = val
        .as_arr()
        .ok_or_else(|| format!("{field} must be an array of strings"))?;
    if arr.len() > MAX_LIST_ITEMS {
        return Err(format!("{field} exceeds max {MAX_LIST_ITEMS} items"));
    }
    let mut out = Vec::with_capacity(arr.len());
    for (i, item) in arr.iter().enumerate() {
        let s = item
            .as_str()
            .ok_or_else(|| format!("{field}[{i}] must be a string"))?
            .trim();
        if s.is_empty() {
            return Err(format!("{field}[{i}] must be a non-empty string"));
        }
        clamp_check_str(&format!("{field}[{i}]"), s, MAX_ID_CHARS)?;
        if !out.iter().any(|existing: &String| existing == s) {
            out.push(s.to_string());
        }
    }
    Ok(out)
}

fn parse_u64_field(val: &Value, field: &str) -> Result<u64, String> {
    match val {
        Value::Num(n)
            if n.is_finite() && *n >= 0.0 && n.fract() == 0.0 && *n <= u64::MAX as f64 =>
        {
            Ok(*n as u64)
        }
        _ => Err(format!("{field} must be a non-negative integer")),
    }
}

fn merge_dedup(base: &[String], extra: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(base.len() + extra.len());
    for s in base.iter().chain(extra.iter()) {
        if !out.iter().any(|existing| existing == s) {
            out.push(s.clone());
        }
    }
    out
}

fn now_utc_iso8601() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let days = (secs / 86_400) as i64;
    let sod = secs % 86_400;
    let hour = sod / 3_600;
    let min = (sod % 3_600) / 60;
    let sec = sod % 60;

    // Howard Hinnant's civil-from-days algorithm (UTC, zero external deps).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let mut y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    if m <= 2 {
        y += 1;
    }
    format!("{y:04}-{m:02}-{d:02}T{hour:02}:{min:02}:{sec:02}Z")
}

fn expand_tilde(raw: &str) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/") {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home).join(rest);
        }
    }
    PathBuf::from(raw)
}

fn default_overlay_location() -> Result<PathBuf, String> {
    if let Ok(env_path) = std::env::var("RULITE_BEST_PRACTICES") {
        let trimmed = env_path.trim();
        if !trimmed.is_empty() {
            return Ok(expand_tilde(trimmed));
        }
    }
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        let trimmed = xdg.trim();
        if !trimmed.is_empty() {
            return Ok(PathBuf::from(trimmed)
                .join("rulite-mcp")
                .join("best-practices.json"));
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        let trimmed = home.trim();
        if !trimmed.is_empty() {
            return Ok(PathBuf::from(trimmed)
                .join(".config")
                .join("rulite-mcp")
                .join("best-practices.json"));
        }
    }
    Err("cannot determine default best-practices overlay path (pass overlay_path or set RULITE_BEST_PRACTICES/HOME)".to_string())
}

fn resolve_overlay_path(
    configured: Option<&Path>,
    explicit: Option<&str>,
) -> Result<PathBuf, String> {
    if let Some(raw) = explicit {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.contains('\0') {
            return Err("overlay_path must be a non-empty valid path".to_string());
        }
        return Ok(expand_tilde(trimmed));
    }
    if let Some(p) = configured {
        return Ok(p.to_path_buf());
    }
    default_overlay_location()
}

fn file_stamp(path: &Path) -> Option<FileStamp> {
    let meta = fs::metadata(path).ok()?;
    let mtime_nanos = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos());
    Some(FileStamp {
        mtime_nanos,
        byte_len: meta.len(),
    })
}

fn load_builtins() -> Result<Vec<BestPracticeEntry>, String> {
    let root = json::parse(BUILTIN_JSON)
        .map_err(|e| format!("failed to parse built-in best practices: {e}"))?;
    let arr = root
        .get("entries")
        .and_then(Value::as_arr)
        .ok_or_else(|| "built-in best practices missing entries array".to_string())?;
    let mut out = Vec::with_capacity(arr.len());
    let mut seen = HashSet::with_capacity(arr.len());
    for (idx, item) in arr.iter().enumerate() {
        let id = item
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("builtin[{idx}].id missing"))?;
        if !is_valid_id(id) {
            return Err(format!("builtin[{idx}].id invalid: {id:?}"));
        }
        if !seen.insert(id.to_string()) {
            return Err(format!("duplicate builtin best-practice id {id:?}"));
        }
        let title = item
            .get("title")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("builtin[{idx}].title missing"))?;
        let rule = item
            .get("rule")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("builtin[{idx}].rule missing"))?;
        let rationale = item.get("rationale").and_then(Value::as_str).unwrap_or("");
        let level = check_level(
            item.get("level")
                .and_then(Value::as_str)
                .ok_or_else(|| format!("builtin[{idx}].level missing"))?,
        )?;
        let axis = check_axis(
            item.get("axis")
                .and_then(Value::as_str)
                .ok_or_else(|| format!("builtin[{idx}].axis missing"))?,
        )?;
        let vital_ids = match item.get("vital_ids") {
            Some(v) => parse_str_list(v, &format!("builtin[{idx}].vital_ids"))?,
            None => Vec::new(),
        };
        let tags = match item.get("tags") {
            Some(v) => parse_str_list(v, &format!("builtin[{idx}].tags"))?,
            None => Vec::new(),
        };
        let evidence = item.get("evidence").and_then(Value::as_str).unwrap_or("");
        let applied_count = match item.get("applied_count") {
            Some(v) => parse_u64_field(v, &format!("builtin[{idx}].applied_count"))?,
            None => 0,
        };
        let success_count = match item.get("success_count") {
            Some(v) => parse_u64_field(v, &format!("builtin[{idx}].success_count"))?,
            None => 0,
        };
        let updated_at = item.get("updated_at").and_then(Value::as_str).unwrap_or("");
        out.push(BestPracticeEntry {
            id: id.to_string(),
            title: title.to_string(),
            rule: rule.to_string(),
            rationale: rationale.to_string(),
            level,
            axis,
            vital_ids,
            tags,
            evidence: evidence.to_string(),
            applied_count,
            success_count,
            updated_at: updated_at.to_string(),
            source: "builtin".to_string(),
            disabled: false,
        });
    }
    Ok(out)
}

fn parse_overlay_file(raw: &str, path: &Path) -> Result<OverlayFile, String> {
    let root = json::parse(raw)
        .map_err(|e| format!("invalid best-practices overlay JSON at {path:?}: {e}"))?;
    let obj = match &root {
        Value::Obj(m) => m,
        _ => {
            return Err(format!(
                "best-practices overlay at {path:?} must be a JSON object"
            ))
        }
    };
    for (k, _) in obj {
        if !matches!(
            k.as_str(),
            "schema_version" | "extends" | "revision" | "updated_at" | "entries" | "disabled_ids"
        ) {
            return Err(format!(
                "unknown top-level field {k:?} in best-practices overlay {path:?}"
            ));
        }
    }
    let schema_version = match root.get("schema_version") {
        None => SCHEMA_VERSION.to_string(),
        Some(v) => v
            .as_str()
            .ok_or_else(|| "overlay schema_version must be a string".to_string())?
            .to_string(),
    };
    if schema_version != SCHEMA_VERSION {
        return Err(format!(
            "unsupported overlay schema_version {schema_version:?} (expected {SCHEMA_VERSION:?})"
        ));
    }
    let extends = match root.get("extends") {
        None => "builtin".to_string(),
        Some(v) => v
            .as_str()
            .ok_or_else(|| "overlay extends must be a string".to_string())?
            .to_string(),
    };
    let revision = match root.get("revision") {
        None => 0,
        Some(v) => parse_u64_field(v, "overlay.revision")?,
    };
    let updated_at = match root.get("updated_at") {
        None => String::new(),
        Some(v) => v
            .as_str()
            .ok_or_else(|| "overlay.updated_at must be a string".to_string())?
            .to_string(),
    };
    let disabled_ids = match root.get("disabled_ids") {
        None => Vec::new(),
        Some(v) => {
            let ids = parse_str_list(v, "overlay.disabled_ids")?;
            for id in &ids {
                if !is_valid_id(id) {
                    return Err(format!("invalid id {id:?} in overlay.disabled_ids"));
                }
            }
            ids
        }
    };
    let mut entries = Vec::new();
    let mut seen = HashSet::new();
    if let Some(arr_val) = root.get("entries") {
        let arr = arr_val
            .as_arr()
            .ok_or_else(|| "overlay.entries must be an array".to_string())?;
        if arr.len() > MAX_ENTRIES {
            return Err(format!(
                "overlay.entries count {} exceeds cap {MAX_ENTRIES}",
                arr.len()
            ));
        }
        for (idx, item) in arr.iter().enumerate() {
            let em = match item {
                Value::Obj(m) => m,
                _ => return Err(format!("overlay.entries[{idx}] must be an object")),
            };
            for (k, _) in em {
                if !matches!(
                    k.as_str(),
                    "id" | "title"
                        | "rule"
                        | "rationale"
                        | "level"
                        | "axis"
                        | "vital_ids"
                        | "tags"
                        | "evidence"
                        | "applied_count"
                        | "success_count"
                        | "updated_at"
                ) {
                    return Err(format!("unknown field {k:?} in overlay.entries[{idx}]"));
                }
            }
            let id = item
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| is_valid_id(s))
                .ok_or_else(|| format!("overlay.entries[{idx}].id must be a valid identifier"))?
                .to_string();
            if !seen.insert(id.clone()) {
                return Err(format!("duplicate entry id {id:?} in overlay.entries"));
            }
            let opt_safe_str = |key: &str, check_safety: bool| -> Result<Option<String>, String> {
                match item.get(key) {
                    None => Ok(None),
                    Some(v) => {
                        let s = v.as_str().ok_or_else(|| {
                            format!("overlay.entries[{idx}].{key} must be a string")
                        })?;
                        let checked = clamp_check_str(
                            &format!("overlay.entries[{idx}].{key}"),
                            s,
                            MAX_FIELD_CHARS,
                        )?;
                        if check_safety {
                            check_safe_text(key, &checked)?;
                        }
                        Ok(Some(checked))
                    }
                }
            };
            let title = opt_safe_str("title", true)?;
            let rule = opt_safe_str("rule", true)?;
            let rationale = opt_safe_str("rationale", true)?;
            let evidence = opt_safe_str("evidence", false)?;
            let entry_updated_at = opt_safe_str("updated_at", false)?;
            let level = match item.get("level") {
                None => None,
                Some(v) => Some(check_level(v.as_str().ok_or_else(|| {
                    format!("overlay.entries[{idx}].level must be a string")
                })?)?),
            };
            let axis = match item.get("axis") {
                None => None,
                Some(v) => Some(check_axis(v.as_str().ok_or_else(|| {
                    format!("overlay.entries[{idx}].axis must be a string")
                })?)?),
            };
            let vital_ids = match item.get("vital_ids") {
                None => None,
                Some(v) => Some(parse_str_list(
                    v,
                    &format!("overlay.entries[{idx}].vital_ids"),
                )?),
            };
            let tags = match item.get("tags") {
                None => None,
                Some(v) => Some(parse_str_list(v, &format!("overlay.entries[{idx}].tags"))?),
            };
            let applied_count = match item.get("applied_count") {
                None => None,
                Some(v) => Some(parse_u64_field(
                    v,
                    &format!("overlay.entries[{idx}].applied_count"),
                )?),
            };
            let success_count = match item.get("success_count") {
                None => None,
                Some(v) => Some(parse_u64_field(
                    v,
                    &format!("overlay.entries[{idx}].success_count"),
                )?),
            };
            entries.push(OverlayEntry {
                id,
                title,
                rule,
                rationale,
                level,
                axis,
                vital_ids,
                tags,
                evidence,
                applied_count,
                success_count,
                updated_at: entry_updated_at,
            });
        }
    }
    Ok(OverlayFile {
        schema_version,
        extends,
        revision,
        updated_at,
        entries,
        disabled_ids,
    })
}

fn load_overlay_if_exists(path: &Path) -> Result<(OverlayFile, bool), String> {
    if !path.exists() {
        return Ok((OverlayFile::default(), false));
    }
    let raw = fs::read_to_string(path)
        .map_err(|e| format!("failed to read best-practices overlay {path:?}: {e}"))?;
    Ok((parse_overlay_file(&raw, path)?, true))
}

fn overlay_entry_to_value(e: &OverlayEntry) -> Value {
    let mut fields = vec![("id", Value::Str(e.id.clone()))];
    if let Some(ref v) = e.title {
        fields.push(("title", Value::Str(v.clone())));
    }
    if let Some(ref v) = e.rule {
        fields.push(("rule", Value::Str(v.clone())));
    }
    if let Some(ref v) = e.rationale {
        fields.push(("rationale", Value::Str(v.clone())));
    }
    if let Some(ref v) = e.level {
        fields.push(("level", Value::Str(v.clone())));
    }
    if let Some(ref v) = e.axis {
        fields.push(("axis", Value::Str(v.clone())));
    }
    if let Some(ref v) = e.vital_ids {
        fields.push((
            "vital_ids",
            Value::Arr(v.iter().cloned().map(Value::Str).collect()),
        ));
    }
    if let Some(ref v) = e.tags {
        fields.push((
            "tags",
            Value::Arr(v.iter().cloned().map(Value::Str).collect()),
        ));
    }
    if let Some(ref v) = e.evidence {
        fields.push(("evidence", Value::Str(v.clone())));
    }
    if let Some(v) = e.applied_count {
        fields.push(("applied_count", json::num(v as f64)));
    }
    if let Some(v) = e.success_count {
        fields.push(("success_count", json::num(v as f64)));
    }
    if let Some(ref v) = e.updated_at {
        fields.push(("updated_at", Value::Str(v.clone())));
    }
    json::obj(fields)
}

fn overlay_to_value(overlay: &OverlayFile) -> Value {
    json::obj(vec![
        ("schema_version", Value::Str(overlay.schema_version.clone())),
        ("extends", Value::Str(overlay.extends.clone())),
        ("revision", json::num(overlay.revision as f64)),
        ("updated_at", Value::Str(overlay.updated_at.clone())),
        (
            "entries",
            Value::Arr(overlay.entries.iter().map(overlay_entry_to_value).collect()),
        ),
        (
            "disabled_ids",
            Value::Arr(
                overlay
                    .disabled_ids
                    .iter()
                    .cloned()
                    .map(Value::Str)
                    .collect(),
            ),
        ),
    ])
}

fn write_pretty_json(v: &Value, indent: usize, out: &mut String) {
    let pad = "  ".repeat(indent);
    let inner_pad = "  ".repeat(indent + 1);
    match v {
        Value::Null | Value::Bool(_) | Value::Num(_) | Value::Str(_) => {
            out.push_str(&json::stringify(v));
        }
        Value::Arr(items) => {
            if items.is_empty() {
                out.push_str("[]");
                return;
            }
            let simple = items.iter().all(|el| {
                matches!(
                    el,
                    Value::Null | Value::Bool(_) | Value::Num(_) | Value::Str(_)
                )
            });
            if simple {
                out.push('[');
                for (i, el) in items.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    out.push_str(&json::stringify(el));
                }
                out.push(']');
                return;
            }
            out.push_str("[\n");
            for (i, el) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(",\n");
                }
                out.push_str(&inner_pad);
                write_pretty_json(el, indent + 1, out);
            }
            out.push('\n');
            out.push_str(&pad);
            out.push(']');
        }
        Value::Obj(pairs) => {
            if pairs.is_empty() {
                out.push_str("{}");
                return;
            }
            out.push_str("{\n");
            for (i, (k, val)) in pairs.iter().enumerate() {
                if i > 0 {
                    out.push_str(",\n");
                }
                out.push_str(&inner_pad);
                out.push_str(&json::stringify(&Value::Str(k.clone())));
                out.push_str(": ");
                write_pretty_json(val, indent + 1, out);
            }
            out.push('\n');
            out.push_str(&pad);
            out.push('}');
        }
    }
}

fn write_text_atomic(path: &Path, content: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create directory {parent:?}: {e}"))?;
        }
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("best-practices.json");
    let tmp_path = path.with_file_name(format!("{file_name}.tmp.{}.{nanos}", std::process::id()));
    fs::write(&tmp_path, content)
        .map_err(|e| format!("failed to write temp overlay {tmp_path:?}: {e}"))?;
    fs::rename(&tmp_path, path).map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        format!("failed to replace overlay {path:?}: {e}")
    })
}

fn write_overlay_atomic(path: &Path, overlay: &OverlayFile) -> Result<(), String> {
    let val = overlay_to_value(overlay);
    let mut text = String::new();
    write_pretty_json(&val, 0, &mut text);
    text.push('\n');
    write_text_atomic(path, &text)
}

fn merge_entries(
    builtins: Vec<BestPracticeEntry>,
    overlay: &OverlayFile,
) -> Result<(Vec<BestPracticeEntry>, usize, usize, usize, usize), String> {
    let disabled_set: BTreeSet<&str> = overlay.disabled_ids.iter().map(String::as_str).collect();
    let mut builtin_ids: HashSet<String> = HashSet::with_capacity(builtins.len());
    let mut by_id: HashMap<String, BestPracticeEntry> = HashMap::with_capacity(builtins.len());
    let mut order: Vec<String> = Vec::with_capacity(builtins.len() + overlay.entries.len());
    let builtin_count = builtins.len();

    for mut b in builtins {
        b.disabled = disabled_set.contains(b.id.as_str());
        builtin_ids.insert(b.id.clone());
        order.push(b.id.clone());
        by_id.insert(b.id.clone(), b);
    }

    let mut override_count = 0usize;
    let mut user_count = 0usize;
    for ov in &overlay.entries {
        if let Some(existing) = by_id.get_mut(&ov.id) {
            if let Some(ref v) = ov.title {
                existing.title = v.clone();
            }
            if let Some(ref v) = ov.rule {
                existing.rule = v.clone();
            }
            if let Some(ref v) = ov.rationale {
                existing.rationale = v.clone();
            }
            if let Some(ref v) = ov.level {
                existing.level = v.clone();
            }
            if let Some(ref v) = ov.axis {
                existing.axis = v.clone();
            }
            if let Some(ref v) = ov.vital_ids {
                existing.vital_ids = merge_dedup(&existing.vital_ids, v);
            }
            if let Some(ref v) = ov.tags {
                existing.tags = merge_dedup(&existing.tags, v);
            }
            if let Some(ref v) = ov.evidence {
                existing.evidence = v.clone();
            }
            if let Some(v) = ov.applied_count {
                existing.applied_count = v;
            }
            if let Some(v) = ov.success_count {
                existing.success_count = v;
            }
            if let Some(ref v) = ov.updated_at {
                existing.updated_at = v.clone();
            }
            existing.source = "override".to_string();
            existing.disabled = disabled_set.contains(ov.id.as_str());
            override_count += 1;
        } else {
            let title = ov.title.clone().ok_or_else(|| {
                format!(
                    "user overlay entry {:?} is missing required field 'title'",
                    ov.id
                )
            })?;
            let rule = ov.rule.clone().ok_or_else(|| {
                format!(
                    "user overlay entry {:?} is missing required field 'rule'",
                    ov.id
                )
            })?;
            let entry = BestPracticeEntry {
                id: ov.id.clone(),
                title,
                rule,
                rationale: ov.rationale.clone().unwrap_or_default(),
                level: ov.level.clone().unwrap_or_else(|| "L2".to_string()),
                axis: ov.axis.clone().unwrap_or_else(|| "Rules".to_string()),
                vital_ids: ov.vital_ids.clone().unwrap_or_default(),
                tags: ov.tags.clone().unwrap_or_default(),
                evidence: ov.evidence.clone().unwrap_or_default(),
                applied_count: ov.applied_count.unwrap_or(0),
                success_count: ov.success_count.unwrap_or(0),
                updated_at: ov.updated_at.clone().unwrap_or_default(),
                source: "user".to_string(),
                disabled: disabled_set.contains(ov.id.as_str()),
            };
            order.push(entry.id.clone());
            by_id.insert(entry.id.clone(), entry);
            user_count += 1;
        }
    }

    if order.len() > MAX_ENTRIES {
        return Err(format!(
            "merged best-practice count {} exceeds cap {MAX_ENTRIES}",
            order.len()
        ));
    }
    let mut entries = Vec::with_capacity(order.len());
    let mut disabled_count = 0usize;
    for id in order {
        let e = by_id.remove(&id).expect("present in map");
        if e.disabled {
            disabled_count += 1;
        }
        entries.push(e);
    }
    Ok((
        entries,
        builtin_count,
        user_count,
        override_count,
        disabled_count,
    ))
}

fn build_index(overlay_path: PathBuf) -> Result<CachedIndex, String> {
    let stamp = file_stamp(&overlay_path);
    let builtins = load_builtins()?;
    let (overlay, overlay_loaded) = load_overlay_if_exists(&overlay_path)?;
    let (entries, builtin_count, user_count, override_count, disabled_count) =
        merge_entries(builtins, &overlay)?;

    let mut fts_texts = Vec::with_capacity(entries.len());
    let mut bm25 = Bm25Index::new()?;
    let flat_cap = entries
        .len()
        .checked_mul(EMBED_DIM)
        .ok_or_else(|| "best-practices embedding capacity overflow".to_string())?;
    let mut flat_vecs = Vec::new();
    flat_vecs
        .try_reserve_exact(flat_cap)
        .map_err(|_| "best-practices embedding allocation failed".to_string())?;
    for e in &entries {
        let body = format!(
            "{} {} {} {} {} {} {} {}",
            e.id,
            e.level,
            e.axis,
            e.vital_ids.join(" "),
            e.tags.join(" "),
            e.rule,
            e.rationale,
            e.evidence
        );
        let combined = format!("{}\n{body}", e.title);
        let vec = CodeGraph::embed_text(&combined);
        flat_vecs.extend_from_slice(&vec);
        bm25.push(&e.title, &body)?;
        fts_texts.push(combined);
    }
    let text_col = TextColumn::from_strings(&fts_texts);
    let fts = FtsIndex::build(&text_col);
    let embeddings = VectorColumn::from_flat(EMBED_DIM, flat_vecs)
        .map_err(|e| format!("best_practices embeddings: {e:?}"))?;

    Ok(CachedIndex {
        overlay_path,
        stamp,
        entries,
        fts,
        bm25,
        embeddings,
        overlay_loaded,
        revision: overlay.revision,
        builtin_count,
        user_count,
        override_count,
        disabled_count,
    })
}

fn ensure_cache<'a>(
    reg: &'a mut BestPracticesRegistry,
    explicit_path: Option<&str>,
) -> Result<&'a CachedIndex, String> {
    let path = resolve_overlay_path(reg.default_overlay_path.as_deref(), explicit_path)?;
    let current_stamp = file_stamp(&path);
    let fresh = reg
        .cache
        .as_ref()
        .is_some_and(|c| c.overlay_path == path && c.stamp == current_stamp);
    if !fresh {
        reg.cache = Some(build_index(path)?);
    }
    Ok(reg.cache.as_ref().expect("populated above"))
}

fn cosine_distance(a: &[f32], b: &[f32]) -> f64 {
    let mut dot = 0.0f64;
    let mut na = 0.0f64;
    let mut nb = 0.0f64;
    for (&x, &y) in a.iter().zip(b.iter()) {
        let xf = x as f64;
        let yf = y as f64;
        dot += xf * yf;
        na += xf * xf;
        nb += yf * yf;
    }
    if na == 0.0 || nb == 0.0 {
        1.0
    } else {
        (1.0 - dot / (na.sqrt() * nb.sqrt())).clamp(0.0, 2.0)
    }
}

fn entry_to_value(e: &BestPracticeEntry) -> Value {
    json::obj(vec![
        ("id", Value::Str(e.id.clone())),
        ("title", Value::Str(e.title.clone())),
        ("rule", Value::Str(e.rule.clone())),
        ("rationale", Value::Str(e.rationale.clone())),
        ("level", Value::Str(e.level.clone())),
        ("axis", Value::Str(e.axis.clone())),
        (
            "vital_ids",
            Value::Arr(e.vital_ids.iter().cloned().map(Value::Str).collect()),
        ),
        (
            "tags",
            Value::Arr(e.tags.iter().cloned().map(Value::Str).collect()),
        ),
        ("evidence", Value::Str(e.evidence.clone())),
        ("applied_count", json::num(e.applied_count as f64)),
        ("success_count", json::num(e.success_count as f64)),
        ("updated_at", Value::Str(e.updated_at.clone())),
        ("source", Value::Str(e.source.clone())),
        ("disabled", Value::Bool(e.disabled)),
    ])
}

impl McpServer {
    pub fn bp_search(&self, args: &Value) -> Result<Value, String> {
        let query = args.get("query").and_then(Value::as_str).unwrap_or("");
        let k = super::arg_usize(args, "k", 8, MAX_K)?;
        let mode = args.get("mode").and_then(Value::as_str).unwrap_or("hybrid");
        if !matches!(mode, "hybrid" | "bm25" | "fts_all" | "fts_any" | "vector") {
            return Err(format!(
                "unknown bp_search mode {mode:?} (expected hybrid|bm25|fts_all|fts_any|vector)"
            ));
        }
        let axis_filter = match args.get("axis") {
            None => None,
            Some(v) => Some(check_axis(v.as_str().ok_or("axis must be a string")?)?),
        };
        let level_filter = match args.get("level") {
            None => None,
            Some(v) => Some(check_level(v.as_str().ok_or("level must be a string")?)?),
        };
        let vital_filter = args
            .get("vital_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let source_filter = match args.get("source") {
            None => None,
            Some(v) => {
                let s = v.as_str().ok_or("source must be a string")?.trim();
                if !matches!(s, "builtin" | "user" | "override") {
                    return Err(format!(
                        "invalid source {s:?} (expected builtin|user|override)"
                    ));
                }
                Some(s)
            }
        };
        let tag_filter = match args.get("tags") {
            None => None,
            Some(v) => Some(parse_str_list(v, "tags")?),
        };
        let include_disabled = matches!(args.get("include_disabled"), Some(Value::Bool(true)));
        let explicit_path = args.get("overlay_path").and_then(Value::as_str);

        let mut reg = self.best_practices.borrow_mut();
        let idx = ensure_cache(&mut reg, explicit_path)?;
        let n = idx.entries.len();

        let allowed_mask: Vec<bool> = idx
            .entries
            .iter()
            .map(|e| {
                if !include_disabled && e.disabled {
                    return false;
                }
                if let Some(ref a) = axis_filter {
                    if &e.axis != a {
                        return false;
                    }
                }
                if let Some(ref l) = level_filter {
                    if &e.level != l {
                        return false;
                    }
                }
                if let Some(vid) = vital_filter {
                    if !e.vital_ids.iter().any(|v| v.eq_ignore_ascii_case(vid)) {
                        return false;
                    }
                }
                if let Some(src) = source_filter {
                    if e.source != src {
                        return false;
                    }
                }
                if let Some(ref req_tags) = tag_filter {
                    if !req_tags
                        .iter()
                        .all(|t| e.tags.iter().any(|et| et.eq_ignore_ascii_case(t)))
                    {
                        return false;
                    }
                }
                true
            })
            .collect();

        let trimmed = query.trim();
        let mut ranked: Vec<(u32, f64)> = Vec::new();
        if k > 0 && trimmed.is_empty() {
            let mut rows: Vec<u32> = (0..n as u32)
                .filter(|&i| allowed_mask[i as usize])
                .collect();
            rows.sort_by(|&a, &b| idx.entries[a as usize].id.cmp(&idx.entries[b as usize].id));
            rows.truncate(k);
            ranked = rows.into_iter().map(|r| (r, 1.0)).collect();
        } else if k > 0 {
            let filter_ids: Vec<u32> = (0..n as u32)
                .filter(|&i| allowed_mask[i as usize])
                .collect();
            let q_vec = CodeGraph::embed_text(trimmed);
            let bm25_filtered: Vec<(u32, f64)> = idx
                .bm25
                .search(trimmed, n)?
                .into_iter()
                .filter(|(r, _)| allowed_mask[*r as usize])
                .collect();
            let bm25_map: HashMap<u32, f64> = bm25_filtered.iter().copied().collect();
            let fts_mode = match mode {
                "fts_all" => MatchMode::All,
                _ => MatchMode::Any,
            };
            let fts_rows: HashSet<u32> = idx
                .fts
                .search(&TextMatch {
                    text_col: 0,
                    terms: trimmed.to_string(),
                    mode: fts_mode,
                })
                .into_iter()
                .filter(|&r| allowed_mask[r as usize])
                .collect();

            match mode {
                "bm25" => {
                    for (r, s) in bm25_filtered.into_iter().take(k) {
                        ranked.push((r, s));
                    }
                }
                "fts_all" | "fts_any" => {
                    let mut rows: Vec<u32> = fts_rows.into_iter().collect();
                    rows.sort_by(|&a, &b| {
                        let sa = bm25_map.get(&a).copied().unwrap_or(0.0);
                        let sb = bm25_map.get(&b).copied().unwrap_or(0.0);
                        sb.total_cmp(&sa).then(a.cmp(&b))
                    });
                    rows.truncate(k);
                    ranked = rows
                        .into_iter()
                        .map(|r| (r, bm25_map.get(&r).copied().unwrap_or(0.0)))
                        .collect();
                }
                "vector" => {
                    let neighbors = nearest_k(
                        &idx.embeddings,
                        &NearestK {
                            vector_col: 0,
                            query: q_vec,
                            k: k.min(MAX_K),
                            metric: VectorMetric::Cosine,
                            filter: Some(filter_ids),
                        },
                    )
                    .map_err(|e| format!("bp_search vector: {e:?}"))?;
                    for nb in neighbors {
                        ranked.push((nb.row, (1.0 - nb.distance).max(0.0)));
                    }
                }
                _ => {
                    let vec_k = k.saturating_mul(8).clamp(32, MAX_K * 4);
                    let neighbors = nearest_k(
                        &idx.embeddings,
                        &NearestK {
                            vector_col: 0,
                            query: q_vec.clone(),
                            k: vec_k,
                            metric: VectorMetric::Cosine,
                            filter: Some(filter_ids),
                        },
                    )
                    .map_err(|e| format!("bp_search hybrid vector: {e:?}"))?;
                    let fts_all_rows: HashSet<u32> = idx
                        .fts
                        .search(&TextMatch {
                            text_col: 0,
                            terms: trimmed.to_string(),
                            mode: MatchMode::All,
                        })
                        .into_iter()
                        .filter(|&r| allowed_mask[r as usize])
                        .collect();
                    let mut bm25_rank: HashMap<u32, usize> = HashMap::new();
                    for (rank_idx, (row, _)) in bm25_filtered.iter().enumerate() {
                        bm25_rank.insert(*row, rank_idx + 1);
                    }
                    let mut fts_sorted: Vec<u32> = fts_all_rows.iter().copied().collect();
                    fts_sorted.sort_by(|&a, &b| {
                        let sa = bm25_map.get(&a).copied().unwrap_or(0.0);
                        let sb = bm25_map.get(&b).copied().unwrap_or(0.0);
                        sb.total_cmp(&sa).then(a.cmp(&b))
                    });
                    let mut fts_rank: HashMap<u32, usize> = HashMap::new();
                    for (rank_idx, row) in fts_sorted.iter().enumerate() {
                        fts_rank.insert(*row, rank_idx + 1);
                    }
                    let mut cands: HashSet<u32> = HashSet::new();
                    for (row, _) in bm25_filtered.iter().take(vec_k) {
                        cands.insert(*row);
                    }
                    for row in fts_sorted.iter().take(vec_k) {
                        cands.insert(*row);
                    }
                    for row in fts_rows.iter().take(vec_k) {
                        cands.insert(*row);
                    }
                    for nb in &neighbors {
                        if nb.distance < 0.9999 {
                            cands.insert(nb.row);
                        }
                    }
                    let mut vec_dists: Vec<(u32, f64)> = cands
                        .iter()
                        .map(|&r| (r, cosine_distance(idx.embeddings.row(r as usize), &q_vec)))
                        .collect();
                    vec_dists.sort_by(|a, b| a.1.total_cmp(&b.1).then(a.0.cmp(&b.0)));
                    let mut vec_rank: HashMap<u32, usize> = HashMap::new();
                    for (rank_idx, (row, _)) in vec_dists.iter().enumerate() {
                        vec_rank.insert(*row, rank_idx + 1);
                    }
                    for r in cands {
                        let mut score = 0.0;
                        if let Some(&rk) = bm25_rank.get(&r) {
                            score += 1.0 / (RRF_K + rk as f64);
                        }
                        if let Some(&rk) = fts_rank.get(&r) {
                            score += 1.0 / (RRF_K + rk as f64);
                        }
                        if let Some(&rk) = vec_rank.get(&r) {
                            score += 1.0 / (RRF_K + rk as f64);
                        }
                        ranked.push((r, score));
                    }
                    ranked.sort_by(|a, b| {
                        b.1.total_cmp(&a.1).then(
                            idx.entries[a.0 as usize]
                                .id
                                .cmp(&idx.entries[b.0 as usize].id),
                        )
                    });
                    ranked.truncate(k);
                }
            }
        }

        let hits: Vec<Value> = ranked
            .into_iter()
            .map(|(row, score)| {
                let mut fields = match entry_to_value(&idx.entries[row as usize]) {
                    Value::Obj(m) => m,
                    _ => unreachable!(),
                };
                fields.push(("score".to_string(), json::num(score)));
                Value::Obj(fields)
            })
            .collect();

        Ok(json::obj(vec![
            (
                "overlay_path",
                Value::Str(idx.overlay_path.to_string_lossy().to_string()),
            ),
            ("overlay_loaded", Value::Bool(idx.overlay_loaded)),
            ("revision", json::num(idx.revision as f64)),
            ("builtin_count", json::num(idx.builtin_count as f64)),
            ("user_count", json::num(idx.user_count as f64)),
            ("override_count", json::num(idx.override_count as f64)),
            ("disabled_count", json::num(idx.disabled_count as f64)),
            ("mode", Value::Str(mode.to_string())),
            ("hits", Value::Arr(hits)),
        ]))
    }

    pub fn bp_upsert(&self, args: &Value) -> Result<Value, String> {
        let id = args
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| is_valid_id(s))
            .ok_or_else(|| "argument id must match [A-Za-z0-9._-]{2,128}".to_string())?
            .to_string();
        let explicit_path = args.get("overlay_path").and_then(Value::as_str);
        let opt_str = |key: &str, check_safety: bool| -> Result<Option<String>, String> {
            match args.get(key) {
                None => Ok(None),
                Some(v) => {
                    let s = v
                        .as_str()
                        .ok_or_else(|| format!("{key} must be a string"))?;
                    let checked = clamp_check_str(key, s, MAX_FIELD_CHARS)?;
                    if check_safety {
                        check_safe_text(key, &checked)?;
                    }
                    Ok(Some(checked))
                }
            }
        };
        let title = opt_str("title", true)?;
        let rule = opt_str("rule", true)?;
        let rationale = opt_str("rationale", true)?;
        let evidence = opt_str("evidence", false)?;
        let level = match args.get("level") {
            None => None,
            Some(v) => Some(check_level(v.as_str().ok_or("level must be a string")?)?),
        };
        let axis = match args.get("axis") {
            None => None,
            Some(v) => Some(check_axis(v.as_str().ok_or("axis must be a string")?)?),
        };
        let vital_ids = match args.get("vital_ids") {
            None => None,
            Some(v) => Some(parse_str_list(v, "vital_ids")?),
        };
        let tags = match args.get("tags") {
            None => None,
            Some(v) => Some(parse_str_list(v, "tags")?),
        };
        let applied_delta = super::arg_usize(args, "applied_delta", 0, 1_000)? as u64;
        let success_delta = super::arg_usize(args, "success_delta", 0, 1_000)? as u64;
        let disabled = match args.get("disabled") {
            None => None,
            Some(Value::Bool(b)) => Some(*b),
            Some(_) => return Err("argument disabled must be a boolean".to_string()),
        };

        let mut reg = self.best_practices.borrow_mut();
        let path = resolve_overlay_path(reg.default_overlay_path.as_deref(), explicit_path)?;
        let builtins = load_builtins()?;
        let builtin_match = builtins.iter().find(|b| b.id == id).cloned();
        let (mut overlay, _) = load_overlay_if_exists(&path)?;

        let existing_idx = overlay.entries.iter().position(|e| e.id == id);
        if builtin_match.is_none() && existing_idx.is_none() {
            if title.as_deref().map(str::trim).unwrap_or("").is_empty() {
                return Err(format!("new user practice {id:?} requires non-empty title"));
            }
            if rule.as_deref().map(str::trim).unwrap_or("").is_empty() {
                return Err(format!("new user practice {id:?} requires non-empty rule"));
            }
        }

        let ts = now_utc_iso8601();
        if let Some(pos) = existing_idx {
            let entry = &mut overlay.entries[pos];
            if let Some(v) = title {
                entry.title = Some(v);
            }
            if let Some(v) = rule {
                entry.rule = Some(v);
            }
            if let Some(v) = rationale {
                entry.rationale = Some(v);
            }
            if let Some(v) = level {
                entry.level = Some(v);
            }
            if let Some(v) = axis {
                entry.axis = Some(v);
            }
            if let Some(v) = vital_ids {
                let base = entry.vital_ids.as_deref().unwrap_or(&[]);
                entry.vital_ids = Some(merge_dedup(base, &v));
            }
            if let Some(v) = tags {
                let base = entry.tags.as_deref().unwrap_or(&[]);
                entry.tags = Some(merge_dedup(base, &v));
            }
            if let Some(v) = evidence {
                entry.evidence = Some(v);
            }
            if applied_delta > 0 {
                let cur = entry
                    .applied_count
                    .or_else(|| builtin_match.as_ref().map(|b| b.applied_count))
                    .unwrap_or(0);
                entry.applied_count = Some(cur.saturating_add(applied_delta));
            }
            if success_delta > 0 {
                let cur = entry
                    .success_count
                    .or_else(|| builtin_match.as_ref().map(|b| b.success_count))
                    .unwrap_or(0);
                entry.success_count = Some(cur.saturating_add(success_delta));
            }
            entry.updated_at = Some(ts.clone());
        } else {
            let base_applied = builtin_match.as_ref().map_or(0, |b| b.applied_count);
            let base_success = builtin_match.as_ref().map_or(0, |b| b.success_count);
            let entry = OverlayEntry {
                id: id.clone(),
                title,
                rule,
                rationale,
                level,
                axis,
                vital_ids,
                tags,
                evidence,
                applied_count: (applied_delta > 0)
                    .then(|| base_applied.saturating_add(applied_delta)),
                success_count: (success_delta > 0)
                    .then(|| base_success.saturating_add(success_delta)),
                updated_at: Some(ts.clone()),
            };
            overlay.entries.push(entry);
        }

        if let Some(dis) = disabled {
            overlay.disabled_ids.retain(|x| x != &id);
            if dis {
                overlay.disabled_ids.push(id.clone());
            }
        }
        overlay.revision = overlay.revision.saturating_add(1);
        overlay.updated_at = ts;

        let (merged, builtin_count, user_count, override_count, disabled_count) =
            merge_entries(builtins, &overlay)?;
        write_overlay_atomic(&path, &overlay)?;
        reg.invalidate();

        let saved_entry = merged
            .into_iter()
            .find(|e| e.id == id)
            .expect("upserted entry must exist");
        Ok(json::obj(vec![
            (
                "overlay_path",
                Value::Str(path.to_string_lossy().to_string()),
            ),
            ("revision", json::num(overlay.revision as f64)),
            ("builtin_count", json::num(builtin_count as f64)),
            ("user_count", json::num(user_count as f64)),
            ("override_count", json::num(override_count as f64)),
            ("disabled_count", json::num(disabled_count as f64)),
            ("entry", entry_to_value(&saved_entry)),
        ]))
    }

    pub fn bp_template(&self, args: &Value) -> Result<Value, String> {
        let init = matches!(args.get("init"), Some(Value::Bool(true)));
        let include_builtins = matches!(args.get("include_builtins"), Some(Value::Bool(true)));
        let explicit_path = args.get("overlay_path").and_then(Value::as_str);

        let mut reg = self.best_practices.borrow_mut();
        let path = resolve_overlay_path(reg.default_overlay_path.as_deref(), explicit_path)?;
        let mut created = false;
        if init && !path.exists() {
            write_text_atomic(&path, STARTER_TEMPLATE_JSON)?;
            reg.invalidate();
            created = true;
        }
        let exists = path.exists();
        let idx = ensure_cache(&mut reg, Some(&path.to_string_lossy()))?;
        let mut fields = vec![
            (
                "overlay_path",
                Value::Str(path.to_string_lossy().to_string()),
            ),
            ("exists", Value::Bool(exists)),
            ("created", Value::Bool(created)),
            ("revision", json::num(idx.revision as f64)),
            ("builtin_count", json::num(idx.builtin_count as f64)),
            ("user_count", json::num(idx.user_count as f64)),
            ("override_count", json::num(idx.override_count as f64)),
            ("disabled_count", json::num(idx.disabled_count as f64)),
            (
                "template_json",
                Value::Str(STARTER_TEMPLATE_JSON.to_string()),
            ),
        ];
        if include_builtins {
            let builtins = load_builtins()?;
            fields.push((
                "builtins",
                Value::Arr(builtins.iter().map(entry_to_value).collect()),
            ));
        }
        Ok(json::obj(fields))
    }
}
