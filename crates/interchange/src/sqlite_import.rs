//! Feature-gated read-only SQLite `.db` bulk importer (issue #229 Part 2).
//!
//! Strictly excluded from default builds and from `wasm32` targets via
//! the opt-in `import-sqlite` Cargo feature.
//!
//! Contract:
//! - Opens the source database strictly read-only
//!   (`OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX`,
//!   without `SQLITE_OPEN_CREATE` or `SQLITE_OPEN_URI`) and sets
//!   `PRAGMA query_only = ON`. Never writes to or creates the source file.
//! - Inspects column definitions with parameterized `pragma_table_info(?1)`.
//! - Declared SQLite type mapping:
//!   - `BLOB` (anywhere in the declared type) -> rejected with `IxError::Format`.
//!   - `CHAR` / `CLOB` / `TEXT` -> dictionary `ColKind::Text`.
//!   - `INT` / `REAL` / `FLOA` / `DOUB` / `NUM` / `DEC` -> `ColKind::F64`
//!     (exact for integers with `|v| <= 2^53`, matching Arrow IPC / Parquet
//!     import in this crate).
//!   - Empty or unrecognized declared types -> rejected with `IxError::Format`.
//! - Per-cell runtime validation enforces SQLite's dynamic typing honestly:
//!   - `NULL` -> rejected with `IxError::Format` naming table, column, and
//!     1-based row number (the store has no null bitmap; matching JSONL,
//!     Arrow IPC, and Parquet import conventions in this crate).
//!   - `BLOB` cells in any column -> rejected with `IxError::Format`.
//!   - Type mismatches (text in a numeric column, numbers in a text column)
//!     and invalid UTF-8 in text cells -> rejected with `IxError::Format`.
//! - Publishes the materialized table atomically in one epoch via
//!   `Store::create_table_with_batch`. Any error leaves the store epoch
//!   unchanged and the destination table ID free.

use std::path::Path;

use rulite_store::{ColKind, ColumnDef, Store};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags};

use crate::{fmt_err, publish, InCol, InTable, IxError, Result};

struct SqliteCol {
    name: String,
    decl_type: String,
    kind: ColKind,
}

fn sqlite_err(ctx: &str, err: rusqlite::Error) -> IxError {
    fmt_err(format!("sqlite {ctx}: {err}"))
}

fn open_read_only(path: &Path) -> Result<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(path, flags)
        .map_err(|e| sqlite_err(&format!("open {}", path.display()), e))?;
    conn.execute_batch("PRAGMA query_only = ON;")
        .map_err(|e| sqlite_err("PRAGMA query_only", e))?;
    Ok(conn)
}

/// Double-quote a SQLite identifier, escaping embedded `"` as `""`.
/// Rejects NUL bytes because SQLite's C API truncates identifiers at `\0`.
fn quote_ident(ident: &str) -> Result<String> {
    if ident.contains('\0') {
        return Err(fmt_err("sqlite identifier contains NUL byte"));
    }
    let mut out = String::with_capacity(ident.len() + 2);
    out.push('"');
    for ch in ident.chars() {
        if ch == '"' {
            out.push('"');
        }
        out.push(ch);
    }
    out.push('"');
    Ok(out)
}

fn map_declared_type(table: &str, col_name: &str, raw_type: &str) -> Result<ColKind> {
    let upper = raw_type.trim().to_ascii_uppercase();
    if upper.contains("BLOB") {
        return Err(fmt_err(format!(
            "sqlite table {table:?} column {col_name:?}: BLOB columns are unsupported (declared type {raw_type:?})"
        )));
    }
    if upper.contains("CHAR") || upper.contains("CLOB") || upper.contains("TEXT") {
        return Ok(ColKind::Text);
    }
    if upper.contains("INT")
        || upper.contains("REAL")
        || upper.contains("FLOA")
        || upper.contains("DOUB")
        || upper.contains("NUM")
        || upper.contains("DEC")
    {
        return Ok(ColKind::F64);
    }
    Err(fmt_err(format!(
        "sqlite table {table:?} column {col_name:?}: unsupported or missing declared type {raw_type:?} (expected INTEGER/REAL/TEXT)"
    )))
}

fn inspect_table_schema(conn: &Connection, table: &str) -> Result<Vec<SqliteCol>> {
    if table.contains('\0') {
        return Err(fmt_err("sqlite table name contains NUL byte"));
    }
    let exists: Option<i64> = match conn.query_row(
        "SELECT 1 FROM sqlite_master WHERE type IN ('table', 'view') AND name = ?1 LIMIT 1",
        [table],
        |row| row.get(0),
    ) {
        Ok(v) => Some(v),
        Err(rusqlite::Error::QueryReturnedNoRows) => None,
        Err(e) => return Err(sqlite_err(&format!("lookup table {table:?}"), e)),
    };
    if exists.is_none() {
        return Err(fmt_err(format!("sqlite table not found: {table:?}")));
    }

    let mut stmt = conn
        .prepare("SELECT name, type FROM pragma_table_info(?1) ORDER BY cid")
        .map_err(|e| sqlite_err(&format!("pragma_table_info({table:?})"), e))?;
    let rows = stmt
        .query_map([table], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|e| sqlite_err(&format!("pragma_table_info({table:?})"), e))?;

    let mut cols = Vec::new();
    for item in rows {
        let (col_name, decl_type) =
            item.map_err(|e| sqlite_err(&format!("read schema for {table:?}"), e))?;
        let kind = map_declared_type(table, &col_name, &decl_type)?;
        cols.push(SqliteCol {
            name: col_name,
            decl_type,
            kind,
        });
    }
    if cols.is_empty() {
        return Err(fmt_err(format!("sqlite table {table:?} has no columns")));
    }
    Ok(cols)
}

/// List user tables (excluding internal `sqlite_%` tables) in a SQLite `.db`
/// file opened strictly read-only.
pub fn list_sqlite_tables(path: &Path) -> Result<Vec<String>> {
    let conn = open_read_only(path)?;
    let mut stmt = conn
        .prepare(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
        )
        .map_err(|e| sqlite_err("list tables", e))?;
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|e| sqlite_err("list tables", e))?;
    let mut tables = Vec::new();
    for item in rows {
        tables.push(item.map_err(|e| sqlite_err("read table name", e))?);
    }
    Ok(tables)
}

/// Bulk-import a single SQLite table (or view) from `path` into `store` under
/// destination table `id` / `name` in one atomic epoch commit.
///
/// `sqlite_table` is quoted safely and inspected via parameterized
/// `pragma_table_info(?1)`; it may contain spaces or punctuation even though
/// the destination `store` table and column names must satisfy
/// `rulite-store`'s `[A-Za-z0-9_-]+` naming rule.
///
/// `NULL` and `BLOB` values are rejected with `IxError::Format` because the
/// store has no null bitmap or blob column type. Normalize missing values in
/// SQLite before importing.
pub fn import_sqlite_table(
    store: &Store,
    id: u64,
    name: &str,
    path: &Path,
    sqlite_table: &str,
) -> Result<u64> {
    let conn = open_read_only(path)?;
    let schema = inspect_table_schema(&conn, sqlite_table)?;

    let mut select_list = String::new();
    let mut defs = Vec::with_capacity(schema.len());
    let mut cols = Vec::with_capacity(schema.len());
    for (ci, col) in schema.iter().enumerate() {
        if ci > 0 {
            select_list.push_str(", ");
        }
        select_list.push_str(&quote_ident(&col.name)?);
        defs.push(ColumnDef {
            name: col.name.clone(),
            kind: col.kind,
        });
        cols.push(match col.kind {
            ColKind::F64 => InCol::F64(Vec::new()),
            ColKind::Text => InCol::Text(Vec::new()),
            ColKind::Vector(_) => {
                return Err(fmt_err("unexpected vector kind during sqlite import"));
            }
        });
    }

    let sql = format!("SELECT {select_list} FROM {}", quote_ident(sqlite_table)?);
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| sqlite_err(&format!("prepare SELECT for {sqlite_table:?}"), e))?;
    let mut rows = stmt
        .query([])
        .map_err(|e| sqlite_err(&format!("query {sqlite_table:?}"), e))?;

    let mut row_num: usize = 0;
    while let Some(row) = rows
        .next()
        .map_err(|e| sqlite_err(&format!("fetch row from {sqlite_table:?}"), e))?
    {
        row_num += 1;
        for (ci, col) in schema.iter().enumerate() {
            let val = row.get_ref(ci).map_err(|e| {
                sqlite_err(
                    &format!("read {sqlite_table:?}.{} row {row_num}", col.name),
                    e,
                )
            })?;
            match (&mut cols[ci], val) {
                (_, ValueRef::Null) => {
                    return Err(fmt_err(format!(
                        "sqlite table {sqlite_table:?} column {:?} row {row_num}: null values unsupported (normalize NULLs before import; store has no null bitmap)",
                        col.name
                    )));
                }
                (_, ValueRef::Blob(_)) => {
                    return Err(fmt_err(format!(
                        "sqlite table {sqlite_table:?} column {:?} row {row_num}: BLOB values unsupported",
                        col.name
                    )));
                }
                (InCol::F64(out), ValueRef::Integer(i)) => out.push(i as f64),
                (InCol::F64(out), ValueRef::Real(f)) => out.push(f),
                (InCol::F64(_), ValueRef::Text(_)) => {
                    return Err(fmt_err(format!(
                        "sqlite table {sqlite_table:?} column {:?} row {row_num}: expected numeric value for declared type {:?}, found TEXT",
                        col.name, col.decl_type
                    )));
                }
                (InCol::Text(out), ValueRef::Text(bytes)) => {
                    let s = std::str::from_utf8(bytes).map_err(|_| {
                        fmt_err(format!(
                            "sqlite table {sqlite_table:?} column {:?} row {row_num}: invalid UTF-8 in TEXT value",
                            col.name
                        ))
                    })?;
                    out.push(s.to_owned());
                }
                (InCol::Text(_), ValueRef::Integer(_) | ValueRef::Real(_)) => {
                    return Err(fmt_err(format!(
                        "sqlite table {sqlite_table:?} column {:?} row {row_num}: expected TEXT value for declared type {:?}, found numeric",
                        col.name, col.decl_type
                    )));
                }
            }
        }
    }

    publish(store, id, name, InTable { defs, cols }, true)
}
