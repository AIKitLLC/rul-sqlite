//! External snapshot loader (issue #141) — the follow-on to
//! #93 Slice 1, which explicitly left "loading external
//! snapshots" out of scope.
//!
//! WHY: the Offline WASM Data APIs program builds every data
//! pack (mime-db / Public Suffix List, the NHTSA vPIC snapshot,
//! and the rest of Wave 1) as a rulite-store snapshot plus a
//! pack catalog, and each pack needs to register an MCP server
//! over ITS OWN snapshot files. Until this module existed,
//! rulite-mcp could only serve the in-process demo dataset it
//! generates itself (one f64 table, no text), so every pack was
//! blocked at MCP registration.
//!
//! WHAT a pack is, on disk:
//! - a rulite-store directory (MANIFEST + immutable column
//!   files; compressed `.ccol` columns and dictionary-encoded
//!   TEXT included — reading is format-driven by the store), and
//! - a `pack.json` manifest NEXT TO it pinning the snapshot's
//!   identity: name, version, source, license, the sha256 of
//!   the store's MANIFEST file, and the expected row count of
//!   every table. Optionally, a `catalog` pointer to the pack's
//!   catalog.json (the WHY/WHAT/HOW document the packs already
//!   ship: dataset description, per-table why/what/how, and
//!   the pack's own operation list).
//!
//! Loading is verify-then-serve, and every mismatch refuses:
//! 1. the store directory must already exist with a MANIFEST
//!    (a typo'd path must never silently become an empty
//!    store — `Store::open` creates missing directories, so
//!    existence is checked here, before the store is touched);
//! 2. sha256(MANIFEST bytes) must equal the pinned digest
//!    (the store MANIFEST in turn pins every column file by
//!    row count + checksum, which `Store::open` verifies —
//!    two integrity layers, pack-level over store-level);
//! 3. the opened store's table set and row counts must match
//!    the manifest exactly.
//!
//! Serving: the loaded tables are pinned from the store's
//! reader and the `Store` itself is dropped — the server
//! holds only immutable `Arc<TableData>`, so there is no
//! write path left to reach (read-only by construction, not
//! by policy). Each pack adds two executable operations to
//! the catalog, namespaced by snapshot name —
//! `<name>.describe` and `<name>.lookup` (exact-equality
//! lookup over any column, TEXT resolved through the
//! dictionary) — plus, when a catalog.json is present, its
//! declared operations as discoverable search entries
//! (`served_by` points at the generic lookup; executing one
//! by name returns that guidance instead of a result, because
//! pack-specific semantics like a full VIN decode belong to
//! the pack, not to this generic server). The snapshot name
//! is part of the operation name and the snapshot version is
//! echoed in every result: the request names its snapshot
//! explicitly, per the MCP 2026-07-28 direction, and calls
//! stay stateless — no session, no "current snapshot".
//!
//! Metadata levels, stated honestly in every describe:
//! `catalog` when the pack ships catalog.json (WHY/WHAT/HOW
//! from the pack itself) and `schema` when it does not
//! (descriptions derived from table/column names and kinds).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rulite_store::{ColKind, Column, Store, TableData};

use crate::catalog::{self, Dispatch, SearchItem};
use crate::channels;
use crate::json;
use crate::json::Value;
use crate::sha256::sha256_hex;

/// Per-call cap on rows returned by one `<name>.lookup`.
pub const MAX_LOOKUP_LIMIT: usize = 1000;
/// Default rows returned by one `<name>.lookup`.
pub const DEFAULT_LOOKUP_LIMIT: usize = 100;

/// Per-table documentation lifted from a pack catalog.json.
#[derive(Clone, Debug)]
pub struct PackTableDoc {
    pub name: String,
    pub description: Option<String>,
    pub why: Option<String>,
    /// The catalog's `what` object, kept as raw JSON (its
    /// shape — source / rows / column meanings — is the
    /// pack's own documentation format).
    pub what: Option<Value>,
    pub how: Option<String>,
    pub caveats: Option<String>,
}

/// One operation declared by a pack catalog.json. These are
/// documentation/discovery entries: the generic server does
/// not implement pack-specific semantics.
#[derive(Clone, Debug)]
pub struct PackOpDoc {
    pub name: String,
    pub channel: String,
    pub description: String,
    pub input_schema: Option<Value>,
}

/// The WHY/WHAT/HOW document of a pack (catalog.json).
#[derive(Clone, Debug)]
pub struct PackCatalog {
    pub channel: Option<String>,
    pub description: Option<String>,
    pub tables: Vec<PackTableDoc>,
    pub operations: Vec<PackOpDoc>,
}

/// One loaded, verified external snapshot. Immutable after
/// load; the server holds these for its whole lifetime.
pub struct LoadedPack {
    pub name: String,
    pub version: String,
    pub source: String,
    pub license: String,
    pub description: Option<String>,
    /// Store epoch the tables were pinned at.
    pub epoch: u64,
    pub tables: Vec<Arc<TableData>>,
    pub catalog: Option<PackCatalog>,
}

impl LoadedPack {
    pub fn table(&self, name: &str) -> Option<&Arc<TableData>> {
        self.tables.iter().find(|t| t.name == name)
    }

    pub fn total_rows(&self) -> usize {
        self.tables.iter().map(|t| t.rows()).sum()
    }

    /// `catalog` when a catalog.json was loaded with the
    /// pack, `schema` when descriptions are schema-derived.
    pub fn metadata_level(&self) -> &'static str {
        if self.catalog.is_some() {
            "catalog"
        } else {
            "schema"
        }
    }

    fn table_doc(&self, table: &str) -> Option<&PackTableDoc> {
        self.catalog
            .as_ref()
            .and_then(|c| c.tables.iter().find(|t| t.name == table))
    }

    /// The channel this pack's generated operations live in:
    /// the catalog's dataset channel when known, else `pack`.
    fn channel(&self) -> String {
        self.catalog
            .as_ref()
            .and_then(|c| c.channel.clone())
            .unwrap_or_else(|| "pack".to_string())
    }
}

// ---------------------------------------------------------------------
// Loading + verification.
// ---------------------------------------------------------------------

fn req_str(obj: &Value, key: &str, ctx: &str) -> Result<String, String> {
    obj.get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| format!("pack manifest {ctx}: missing string field {key:?}"))
}

fn valid_snapshot_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        && !name.starts_with('.')
}

/// Load and verify one pack from its `pack.json` manifest
/// path. Every failure is a refusal with the reason — a pack
/// that does not verify is never partially served.
pub fn load_pack(manifest_path: &Path) -> Result<LoadedPack, String> {
    let ctx = format!("({})", manifest_path.display());
    let raw = std::fs::read_to_string(manifest_path)
        .map_err(|e| format!("pack manifest {ctx}: cannot read: {e}"))?;
    let m = json::parse(&raw).map_err(|e| format!("pack manifest {ctx}: invalid JSON: {e}"))?;
    let name = req_str(&m, "name", &ctx)?;
    if !valid_snapshot_name(&name) {
        return Err(format!(
            "pack manifest {ctx}: invalid snapshot name {name:?} \
             (allowed: ASCII letters/digits and . _ -, not starting with .)"
        ));
    }
    let version = req_str(&m, "version", &ctx)?;
    let source = req_str(&m, "source", &ctx)?;
    let license = req_str(&m, "license", &ctx)?;
    let description = m
        .get("description")
        .and_then(Value::as_str)
        .map(str::to_string);
    let store_rel = req_str(&m, "store", &ctx)?;
    let pinned_sha = req_str(&m, "manifest_sha256", &ctx)?.to_lowercase();
    if pinned_sha.len() != 64 || !pinned_sha.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(format!(
            "pack manifest {ctx}: manifest_sha256 must be 64 hex chars"
        ));
    }
    let expected_tables: BTreeMap<String, usize> = match m.get("tables") {
        Some(Value::Obj(entries)) => {
            let mut out = BTreeMap::new();
            for (tname, v) in entries {
                let rows = v.as_f64().filter(|f| *f >= 0.0 && f.fract() == 0.0).ok_or_else(|| {
                    format!("pack manifest {ctx}: tables.{tname} must be a non-negative integer row count")
                })?;
                out.insert(tname.clone(), rows as usize);
            }
            out
        }
        _ => {
            return Err(format!(
                "pack manifest {ctx}: missing object field \"tables\""
            ))
        }
    };

    let base = manifest_path.parent().unwrap_or_else(|| Path::new("."));
    let store_dir: PathBuf = base.join(&store_rel);

    // (1) Existence first: Store::open would create a missing
    // directory and happily serve an empty store.
    let store_manifest = store_dir.join("MANIFEST");
    if !store_manifest.is_file() {
        return Err(format!(
            "pack {name:?} {ctx}: no rulite-store MANIFEST at {} \
             (the snapshot path is wrong, or the artifact was not unpacked)",
            store_manifest.display()
        ));
    }
    // (2) Pack-level integrity: sha256 over the store MANIFEST.
    let manifest_bytes = std::fs::read(&store_manifest)
        .map_err(|e| format!("pack {name:?} {ctx}: cannot read store MANIFEST: {e}"))?;
    let actual_sha = sha256_hex(&manifest_bytes);
    if actual_sha != pinned_sha {
        return Err(format!(
            "pack {name:?} {ctx}: snapshot integrity REFUSED — sha256 of store MANIFEST \
             is {actual_sha}, manifest pins {pinned_sha}; the snapshot on disk is not \
             the snapshot this pack manifest describes"
        ));
    }
    // Open the store: this verifies every referenced column
    // file (row count + checksum) before returning.
    let store = Store::open(&store_dir)
        .map_err(|e| format!("pack {name:?} {ctx}: store open failed: {e}"))?;
    let epoch = store.epoch();
    let reader = store.reader();
    let mut tables: Vec<Arc<TableData>> = Vec::new();
    let mut seen_names: Vec<String> = Vec::new();
    for id in store.table_ids() {
        let t = reader
            .table(id)
            .ok_or_else(|| format!("pack {name:?} {ctx}: store table id {id} unreadable"))?;
        if seen_names.contains(&t.name) {
            return Err(format!(
                "pack {name:?} {ctx}: duplicate table name {:?} in store",
                t.name
            ));
        }
        seen_names.push(t.name.clone());
        tables.push(t);
    }
    // The Store is dropped here on purpose: only the pinned,
    // immutable table snapshots are kept (read-only by
    // construction).
    drop(store);

    // (3) Table set + row counts must match the manifest.
    if tables.len() != expected_tables.len() {
        return Err(format!(
            "pack {name:?} {ctx}: table count mismatch — manifest declares {} tables, \
             store holds {} ({})",
            expected_tables.len(),
            tables.len(),
            seen_names.join(", ")
        ));
    }
    for t in &tables {
        match expected_tables.get(&t.name) {
            None => {
                return Err(format!(
                    "pack {name:?} {ctx}: store table {:?} is not declared in the pack manifest",
                    t.name
                ))
            }
            Some(&want) if want != t.rows() => {
                return Err(format!(
                    "pack {name:?} {ctx}: row count mismatch for table {:?} — manifest \
                     declares {want}, store holds {}",
                    t.name,
                    t.rows()
                ))
            }
            _ => {}
        }
    }

    // Optional WHY/WHAT/HOW catalog. A catalog that is named
    // but unreadable refuses the load: silently serving the
    // pack without its documentation is how agents end up
    // guessing at semantics.
    let catalog = match m.get("catalog").and_then(Value::as_str) {
        None => None,
        Some(rel) => {
            let cpath = base.join(rel);
            let craw = std::fs::read_to_string(&cpath).map_err(|e| {
                format!(
                    "pack {name:?} {ctx}: cannot read catalog {}: {e}",
                    cpath.display()
                )
            })?;
            let cval = json::parse(&craw).map_err(|e| {
                format!(
                    "pack {name:?} {ctx}: catalog {} is invalid JSON: {e}",
                    cpath.display()
                )
            })?;
            Some(parse_catalog(&cval))
        }
    };

    Ok(LoadedPack {
        name,
        version,
        source,
        license,
        description,
        epoch,
        tables,
        catalog,
    })
}

/// Load several packs, refusing duplicate snapshot names (an
/// ambiguous namespace must never serve).
pub fn load_packs(paths: &[PathBuf]) -> Result<Vec<LoadedPack>, String> {
    let mut packs: Vec<LoadedPack> = Vec::with_capacity(paths.len());
    for p in paths {
        let pack = load_pack(p)?;
        if packs.iter().any(|q| q.name == pack.name) {
            return Err(format!(
                "duplicate snapshot name {:?} ({}): snapshot names must be unique in one server",
                pack.name,
                p.display()
            ));
        }
        packs.push(pack);
    }
    Ok(packs)
}

/// Parse a pack catalog.json (the packs' existing format:
/// `{dataset: {channel, description}, tables: [{name,
/// description, why, what, how, caveats}], operations:
/// [{name, channel, description, input_schema}]}`). Tolerant
/// by design — this is documentation, not the integrity
/// contract; missing pieces stay missing and the describe
/// output says so.
fn parse_catalog(v: &Value) -> PackCatalog {
    let dataset = v.get("dataset");
    let opt_str = |o: Option<&Value>, key: &str| {
        o.and_then(|x| x.get(key))
            .and_then(Value::as_str)
            .map(str::to_string)
    };
    let tables = v
        .get("tables")
        .and_then(Value::as_arr)
        .map(|arr| {
            arr.iter()
                .filter_map(|t| {
                    let name = t.get("name").and_then(Value::as_str)?.to_string();
                    Some(PackTableDoc {
                        name,
                        description: opt_str(Some(t), "description"),
                        why: opt_str(Some(t), "why"),
                        what: t.get("what").cloned(),
                        how: opt_str(Some(t), "how"),
                        caveats: opt_str(Some(t), "caveats"),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let operations = v
        .get("operations")
        .and_then(Value::as_arr)
        .map(|arr| {
            arr.iter()
                .filter_map(|o| {
                    let name = o.get("name").and_then(Value::as_str)?.to_string();
                    Some(PackOpDoc {
                        name,
                        channel: opt_str(Some(o), "channel").unwrap_or_else(|| "pack".to_string()),
                        description: opt_str(Some(o), "description").unwrap_or_default(),
                        input_schema: o.get("input_schema").cloned(),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    PackCatalog {
        channel: opt_str(dataset, "channel"),
        description: opt_str(dataset, "description"),
        tables,
        operations,
    }
}

// ---------------------------------------------------------------------
// Generated operations: two executable ops per pack, plus the
// catalog-declared operations as discovery entries.
// ---------------------------------------------------------------------

/// A dynamically generated catalog operation over a loaded
/// pack. Mirrors `catalog::OpDef`, with owned strings.
pub struct DynOpDef {
    pub name: String,
    pub channel: String,
    pub description: String,
    pub properties: Vec<(String, Value)>,
    pub required: Vec<String>,
    pub action: DynAction,
}

pub enum DynAction {
    /// `<name>.describe` for packs[i].
    Describe(usize),
    /// `<name>.lookup` for packs[i].
    Lookup(usize),
    /// A catalog-declared operation: discoverable, not
    /// executable by this generic server.
    DocOnly { served_by: String },
}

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

/// All dynamic operations for the loaded packs, in pack order.
pub fn dyn_ops(packs: &[LoadedPack]) -> Vec<DynOpDef> {
    let mut out = Vec::new();
    for (i, pack) in packs.iter().enumerate() {
        let channel = pack.channel();
        let table_names: Vec<&str> = pack.tables.iter().map(|t| t.name.as_str()).collect();
        out.push(DynOpDef {
            name: format!("{}.describe", pack.name),
            channel: channel.clone(),
            description: format!(
                "Schema, provenance (source/license/version) and per-table WHY/WHAT/HOW \
                 of the external snapshot {:?} ({} tables: {}).",
                pack.name,
                pack.tables.len(),
                table_names.join(", ")
            ),
            properties: vec![],
            required: vec![],
            action: DynAction::Describe(i),
        });
        out.push(DynOpDef {
            name: format!("{}.lookup", pack.name),
            channel: channel.clone(),
            description: format!(
                "Exact-equality lookup in one table of the external snapshot {:?} \
                 (version {}; tables: {}): rows where column == value. TEXT columns \
                 match through the dictionary (case-sensitive, exact); f64 columns \
                 parse value as a number. Read-only; results are byte-identical to \
                 the verified snapshot.",
                pack.name,
                pack.version,
                table_names.join(", ")
            ),
            properties: vec![
                (
                    "table".to_string(),
                    str_prop("table name in this snapshot (see the describe operation)"),
                ),
                (
                    "column".to_string(),
                    str_prop("column name to match on"),
                ),
                (
                    "value".to_string(),
                    str_prop("exact value to match (a number rendered as text for f64 columns)"),
                ),
                (
                    "limit".to_string(),
                    num_prop("max rows to return (default 100, cap 1000); count always reports the full match count"),
                ),
            ],
            required: vec!["table".to_string(), "column".to_string(), "value".to_string()],
            action: DynAction::Lookup(i),
        });
        if let Some(cat) = &pack.catalog {
            for op in &cat.operations {
                out.push(DynOpDef {
                    name: op.name.clone(),
                    channel: op.channel.clone(),
                    description: op.description.clone(),
                    // The catalog's own input schema is carried
                    // for discovery; validation/dispatch never
                    // runs for DocOnly ops (execute returns the
                    // served_by guidance), so properties stay
                    // empty here.
                    properties: vec![],
                    required: vec![],
                    action: DynAction::DocOnly {
                        served_by: format!("{}.lookup", pack.name),
                    },
                });
            }
        }
    }
    out
}

/// The `rulite.search` entries for the dynamic operations.
pub fn search_items(packs: &[LoadedPack]) -> Vec<SearchItem> {
    dyn_ops(packs)
        .iter()
        .map(|op| {
            let mut fields = vec![
                ("name", Value::Str(op.name.clone())),
                ("channel", Value::Str(op.channel.clone())),
                ("description", Value::Str(op.description.clone())),
                ("input_schema", dyn_schema(op)),
            ];
            match &op.action {
                DynAction::Describe(i) | DynAction::Lookup(i) => {
                    fields.push(("snapshot", Value::Str(packs[*i].name.clone())));
                }
                DynAction::DocOnly { served_by } => {
                    fields.push(("served_by", Value::Str(served_by.clone())));
                    // Carry the pack catalog's own input schema
                    // when it declares one.
                    if let Some(pack) = packs.iter().find(|p| {
                        p.catalog
                            .as_ref()
                            .is_some_and(|c| c.operations.iter().any(|o| o.name == op.name))
                    }) {
                        let schema = pack
                            .catalog
                            .as_ref()
                            .and_then(|c| c.operations.iter().find(|o| o.name == op.name))
                            .and_then(|o| o.input_schema.clone());
                        if let Some(schema) = schema {
                            fields[3].1 = schema;
                        }
                        fields.push(("snapshot", Value::Str(pack.name.clone())));
                    }
                }
            }
            SearchItem {
                name: op.name.clone(),
                channel: op.channel.clone(),
                description: op.description.clone(),
                entry: json::obj(fields),
            }
        })
        .collect()
}

/// The channels the dynamic operations add to the catalog.
pub fn extra_channels(packs: &[LoadedPack]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for op in dyn_ops(packs) {
        if !out.contains(&op.channel) {
            out.push(op.channel.clone());
        }
    }
    out
}

fn dyn_schema(op: &DynOpDef) -> Value {
    json::obj(vec![
        ("type", Value::Str("object".into())),
        (
            "properties",
            Value::Obj(
                op.properties
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect(),
            ),
        ),
        (
            "required",
            Value::Arr(op.required.iter().map(|r| Value::Str(r.clone())).collect()),
        ),
    ])
}

/// Validate arguments for one dynamic operation with the
/// catalog's shared F5 validator (same discipline and
/// message shapes as the built-in operations).
pub fn validate_dyn_args(op: &DynOpDef, args: &Value) -> Result<(), String> {
    let props: Vec<(&str, &Value)> = op.properties.iter().map(|(n, v)| (n.as_str(), v)).collect();
    let required: Vec<&str> = op.required.iter().map(|r| r.as_str()).collect();
    catalog::validate_parts(&op.name, &props, &required, args)
}

/// Dispatch one dynamic operation (arguments already
/// validated by the caller for Describe/Lookup).
pub fn run_dyn_op(packs: &[LoadedPack], op: &DynOpDef, args: &Value) -> Result<Dispatch, String> {
    match &op.action {
        DynAction::Describe(i) => Ok(Dispatch::Payload(describe(&packs[*i]))),
        DynAction::Lookup(i) => Ok(Dispatch::Payload(lookup(&packs[*i], args)?)),
        DynAction::DocOnly { served_by } => Err(format!(
            "operation {:?} is declared by the pack's catalog but is not executed by this \
             generic server — it is served by {served_by:?} (exact-equality lookup over the \
             same verified snapshot); pack-specific semantics belong to the pack's own server",
            op.name
        )),
    }
}

// ---------------------------------------------------------------------
// The two operations.
// ---------------------------------------------------------------------

fn kind_str(kind: ColKind) -> String {
    match kind {
        ColKind::F64 => "f64".to_string(),
        ColKind::Text => "text".to_string(),
        ColKind::Vector(dim) => format!("vector({dim})"),
    }
}

/// The `<name>.describe` operation — schema + provenance +
/// per-table documentation of one loaded snapshot.
pub fn describe(pack: &LoadedPack) -> Value {
    let tables: Vec<Value> = pack
        .tables
        .iter()
        .map(|t| {
            let cols: Vec<Value> = t
                .defs
                .iter()
                .map(|d| {
                    json::obj(vec![
                        ("name", Value::Str(d.name.clone())),
                        ("type", Value::Str(kind_str(d.kind))),
                    ])
                })
                .collect();
            let mut fields = vec![
                ("name", Value::Str(t.name.clone())),
                ("rows", json::num(t.rows() as f64)),
                ("columns", Value::Arr(cols)),
            ];
            if let Some(doc) = pack.table_doc(&t.name) {
                if let Some(d) = &doc.description {
                    fields.push(("description", Value::Str(d.clone())));
                }
                if let Some(w) = &doc.why {
                    fields.push(("why", Value::Str(w.clone())));
                }
                if let Some(w) = &doc.what {
                    fields.push(("what", w.clone()));
                }
                if let Some(h) = &doc.how {
                    fields.push(("how", Value::Str(h.clone())));
                }
                if let Some(c) = &doc.caveats {
                    fields.push(("caveats", Value::Str(c.clone())));
                }
            }
            json::obj(fields)
        })
        .collect();
    let description = pack
        .description
        .clone()
        .or_else(|| pack.catalog.as_ref().and_then(|c| c.description.clone()));
    let mut fields = vec![
        ("snapshot", Value::Str(pack.name.clone())),
        ("version", Value::Str(pack.version.clone())),
        ("source", Value::Str(pack.source.clone())),
        ("license", Value::Str(pack.license.clone())),
        ("epoch", json::num(pack.epoch as f64)),
        (
            "metadata_level",
            Value::Str(pack.metadata_level().to_string()),
        ),
        ("tables", Value::Arr(tables)),
    ];
    if let Some(d) = description {
        fields.push(("description", Value::Str(d)));
    }
    json::obj(fields)
}

/// The `<name>.lookup` operation — exact-equality rows of one
/// table of one snapshot. This is a plain scan over the
/// pinned columns: the pinned `TableData` IS the direct
/// store read, so results are identical to reading the
/// store directly by construction (the parity gate in the
/// integration tests asserts exactly that).
pub fn lookup(pack: &LoadedPack, args: &Value) -> Result<Value, String> {
    let table_name = channels::arg_str(args, "table")?;
    let column_name = channels::arg_str(args, "column")?;
    let value = channels::arg_str(args, "value")?;
    let limit = channels::arg_usize(args, "limit", DEFAULT_LOOKUP_LIMIT, MAX_LOOKUP_LIMIT)?;
    let table = pack.table(table_name).ok_or_else(|| {
        format!(
            "snapshot {:?} has no table {table_name:?} (tables: {})",
            pack.name,
            pack.tables
                .iter()
                .map(|t| t.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )
    })?;
    let ci = table
        .defs
        .iter()
        .position(|d| d.name == column_name)
        .ok_or_else(|| {
            format!(
                "table {table_name:?} has no column {column_name:?} (columns: {})",
                table
                    .defs
                    .iter()
                    .map(|d| d.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        })?;
    let column = &table.columns[ci];
    // Row indices whose column value equals `value`, exactly.
    let matches: Vec<usize> = match column {
        Column::F64(vals) => {
            let want: f64 = value.parse().map_err(|_| {
                format!("value {value:?} is not a number; column {column_name:?} is f64")
            })?;
            vals.iter()
                .enumerate()
                .filter(|(_, v)| **v == want)
                .map(|(i, _)| i)
                .collect()
        }
        Column::Text(tc) => match tc.dict.code(value) {
            None => Vec::new(),
            Some(code) => tc
                .codes
                .iter()
                .enumerate()
                .filter(|(_, c)| **c == code as f64)
                .map(|(i, _)| i)
                .collect(),
        },
        Column::Vector(_) => {
            return Err(format!(
                "column {column_name:?} is a vector column; exact-equality lookup is not supported"
            ))
        }
    };
    let count = matches.len();
    let rows: Vec<Value> = matches
        .iter()
        .take(limit)
        .map(|&ri| {
            let fields: Vec<(String, Value)> = table
                .defs
                .iter()
                .zip(table.columns.iter())
                .map(|(def, col)| {
                    let v = match col {
                        Column::F64(vals) => json::num(vals[ri]),
                        Column::Text(tc) => Value::Str(tc.value_at(ri).to_string()),
                        // Vector payloads are not rendered into
                        // row objects in this slice.
                        Column::Vector(_) => Value::Null,
                    };
                    (def.name.clone(), v)
                })
                .collect();
            Value::Obj(fields)
        })
        .collect();
    Ok(json::obj(vec![
        ("snapshot", Value::Str(pack.name.clone())),
        ("version", Value::Str(pack.version.clone())),
        ("epoch", json::num(pack.epoch as f64)),
        ("table", Value::Str(table_name.to_string())),
        ("column", Value::Str(column_name.to_string())),
        ("value", Value::Str(value.to_string())),
        ("count", json::num(count as f64)),
        ("returned", json::num(rows.len() as f64)),
        ("truncated", Value::Bool(count > rows.len())),
        ("rows", Value::Arr(rows)),
    ]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_name_validation() {
        assert!(valid_snapshot_name("dev-reference"));
        assert!(valid_snapshot_name("nhtsa"));
        assert!(valid_snapshot_name("pack.v2"));
        assert!(!valid_snapshot_name(""));
        assert!(!valid_snapshot_name(".hidden"));
        assert!(!valid_snapshot_name("a/b"));
        assert!(!valid_snapshot_name("a b"));
    }
}
