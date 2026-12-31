//! rulite-interchange — F7 data interchange (roadmap F7, issue #11).
//!
//! Formats:
//! - **CSV ingest** — header row, numeric + text columns. Type
//!   inference: a column is `f64` iff every value in it parses as
//!   `f64` without silently losing integer precision (plain integer
//!   tokens outside `[-2^53, 2^53]` — including integers wider than
//!   `i128` — fall back to lossless dictionary TEXT), otherwise
//!   dictionary TEXT (the project's f64 + dictionary model). Malformed rows (wrong field count, unparseable numeric
//!   once a column is numeric in an earlier row is *not* an error —
//!   inference is whole-column; wrong field count and unterminated
//!   quotes are) fail with the 1-based file row number (header = 1).
//! - **TSV ingest** — PostgreSQL COPY-style TSV (the NHTSA vPIC
//!   dump dialect): `#`-prefixed header line, plain tab split, **no
//!   quote handling and no escape decoding** — field text is stored
//!   verbatim (a literal `\N` stays `\N`; a `"` is data, not
//!   quoting). See the `tsv` module docs for WHY/WHAT/HOW.
//! - **JSONL ingest** — one flat JSON object per line, numeric or
//!   string values only. Keys come from the first line; every later
//!   line must have exactly the same keys: a **missing field is an
//!   error** (chosen over a silent default; row/line number in the
//!   error), as are extra fields, mixed types in a column, booleans
//!   and nulls.
//! - **Arrow IPC** (feature `arrow-parquet`, enabled by default) —
//!   **file format** (not stream format) for both
//!   export and import, via `arrow-ipc` 57. f64 columns export as
//!   Float64; TEXT columns export as Dictionary(UInt32, Utf8) built
//!   from the store dictionary + codes, so a round-trip is bit-exact
//!   for f64 and exact (values *and* dictionary, which is
//!   first-appearance ordered on both sides) for TEXT. Import also
//!   accepts plain Utf8/LargeUtf8 and integer columns (converted to
//!   f64; exact for |v| < 2^53, the project's exactness premise).
//! - **Parquet** (feature `arrow-parquet`, enabled by default) —
//!   import AND export via the `parquet` crate's Arrow
//!   bridge (57). Import converts each RecordBatch column to f64 or
//!   dictionary TEXT; export writes the same RecordBatch shape as
//!   Arrow IPC export (TEXT as plain Utf8 in Parquet — Parquet has
//!   no dictionary column type; dictionary encoding is a Parquet
//!   page-level encoding the writer applies itself).
//! - **SQLite `.db` bulk import** (opt-in feature `import-sqlite`,
//!   non-`wasm32` targets only) — read-only importer via bundled
//!   `rusqlite`, strictly excluded from default and WASM builds.
//!   Rejects `NULL` and `BLOB` explicitly with `IxError::Format`.
//!
//! All imports use the durable store writer. File-backed Parquet
//! publishes the initial rows with the schema in one epoch. Stream
//! imports retain separate create and append commits. Arrow inputs
//! must have explicit replacements for missing values before import.
//!
//! rul-lang gaps: none — this crate is IO glue over the store API;
//! no rul programs are built or executed here.

#[cfg(feature = "arrow-parquet")]
use std::io::{Read, Seek, Write};
#[cfg(feature = "arrow-parquet")]
use std::sync::Arc;

#[cfg(feature = "arrow-parquet")]
use arrow_array::{Array, ArrayRef, DictionaryArray, Float64Array, RecordBatch, StringArray};
#[cfg(feature = "arrow-parquet")]
use arrow_schema::{DataType, Field, Schema};
use rulite_store::{ColKind, ColumnBatch, ColumnDef, Store};
#[cfg(feature = "arrow-parquet")]
use rulite_store::{Column, TableData};

#[cfg(feature = "arrow-parquet")]
pub mod ask;
#[cfg(feature = "arrow-parquet")]
pub mod range_reader;
#[cfg(all(feature = "import-sqlite", not(target_arch = "wasm32")))]
pub mod sqlite_import;
pub mod tsv;
#[cfg(feature = "arrow-parquet")]
pub use range_reader::{
    import_parquet_range, import_parquet_range_async, read_parquet_metadata_async,
    read_parquet_range, read_parquet_range_async, AsyncRangeReader, BytesRangeReader,
    CountingRangeReader, FileRangeReader, ParquetRangeOptions, ParquetRangeResult, RangeColumn,
    RangePred, RangeReadStats, RangeReader, RowGroupFilter, SyncRangeAdapter,
};
#[cfg(all(feature = "import-sqlite", not(target_arch = "wasm32")))]
pub use sqlite_import::{import_sqlite_table, list_sqlite_tables};
#[cfg(all(feature = "import-sqlite", target_arch = "wasm32"))]
compile_error!("feature `import-sqlite` requires a non-wasm32 target");
pub use rulite_columns::{
    validate_refinement_str, FixedSizeBinaryColumn, FixedWidth, RefinementError, RefinementKind,
    SafeInt53, U256Column, MAX_SAFE_INT53, U256,
};
pub use tsv::{ingest_tsv_file, ingest_tsv_str};

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub enum IxError {
    Store(rulite_store::StoreError),
    Format(String),
    #[cfg(feature = "arrow-parquet")]
    Arrow(arrow_schema::ArrowError),
    #[cfg(feature = "arrow-parquet")]
    Parquet(parquet::errors::ParquetError),
}
impl std::fmt::Display for IxError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            IxError::Store(e) => write!(f, "{e}"),
            IxError::Format(m) => write!(f, "{m}"),
            #[cfg(feature = "arrow-parquet")]
            IxError::Arrow(e) => write!(f, "arrow: {e}"),
            #[cfg(feature = "arrow-parquet")]
            IxError::Parquet(e) => write!(f, "parquet: {e}"),
        }
    }
}
impl std::error::Error for IxError {}
impl From<rulite_store::StoreError> for IxError {
    fn from(e: rulite_store::StoreError) -> Self {
        IxError::Store(e)
    }
}
impl From<std::io::Error> for IxError {
    fn from(e: std::io::Error) -> Self {
        IxError::Format(format!("io: {e}"))
    }
}
#[cfg(feature = "arrow-parquet")]
impl From<arrow_schema::ArrowError> for IxError {
    fn from(e: arrow_schema::ArrowError) -> Self {
        IxError::Arrow(e)
    }
}
#[cfg(feature = "arrow-parquet")]
impl From<parquet::errors::ParquetError> for IxError {
    fn from(e: parquet::errors::ParquetError) -> Self {
        IxError::Parquet(e)
    }
}
pub type Result<T> = std::result::Result<T, IxError>;

fn fmt_err(msg: impl Into<String>) -> IxError {
    IxError::Format(msg.into())
}

// ---------------------------------------------------------------------------
// Shared: parsed columnar input -> store table via the writer path
// ---------------------------------------------------------------------------

enum InCol {
    F64(Vec<f64>),
    Text(Vec<String>),
}

struct InTable {
    defs: Vec<ColumnDef>,
    cols: Vec<InCol>,
}

fn land(store: &Store, id: u64, name: &str, t: InTable) -> Result<u64> {
    publish(store, id, name, t, false)
}

fn publish(store: &Store, id: u64, name: &str, t: InTable, atomic: bool) -> Result<u64> {
    let mut names = std::collections::HashSet::new();
    for def in &t.defs {
        if !names.insert(&def.name) {
            return Err(fmt_err(format!("duplicate column name: {}", def.name)));
        }
    }
    let populated = t
        .cols
        .first()
        .map(|c| match c {
            InCol::F64(v) => v.len(),
            InCol::Text(v) => v.len(),
        })
        .unwrap_or(0)
        > 0;
    let batch = t
        .cols
        .into_iter()
        .map(|c| match c {
            InCol::F64(v) => ColumnBatch::F64(v),
            InCol::Text(v) => ColumnBatch::Text(v),
        })
        .collect();
    if atomic {
        return Ok(store.create_table_with_batch(id, name, t.defs, batch)?);
    }
    store.create_table(id, name, t.defs, vec![])?;
    if populated {
        store.append(id, batch)?;
    }
    Ok(store.epoch())
}

// ---------------------------------------------------------------------------
// CSV
// ---------------------------------------------------------------------------

/// Split CSV text into records. Supports quoted fields, `""` escapes,
/// commas/newlines inside quotes, CRLF. Returns (records, error row).
fn parse_csv(text: &str) -> Result<Vec<Vec<String>>> {
    let mut records: Vec<Vec<String>> = Vec::new();
    let mut field = String::new();
    let mut record: Vec<String> = Vec::new();
    let mut in_quotes = false;
    let mut field_started = false;
    let mut record_had_quotes = false;
    let mut last_record_had_quotes = false;
    let mut chars = text.chars().peekable();
    let mut line = 1usize; // current 1-based line (header = 1)
    let mut record_start = 1usize;
    macro_rules! end_field {
        () => {{
            record.push(std::mem::take(&mut field));
            field_started = false;
        }};
    }
    macro_rules! end_record {
        () => {{
            end_field!();
            records.push(std::mem::take(&mut record));
            last_record_had_quotes = record_had_quotes;
            record_had_quotes = false;
        }};
    }
    while let Some(c) = chars.next() {
        if in_quotes {
            match c {
                '"' => {
                    if chars.peek() == Some(&'"') {
                        chars.next();
                        field.push('"');
                    } else {
                        in_quotes = false;
                    }
                }
                '\n' => {
                    line += 1;
                    field.push(c);
                }
                _ => field.push(c),
            }
        } else {
            match c {
                '"' if !field_started => {
                    in_quotes = true;
                    field_started = true;
                    record_had_quotes = true;
                }
                ',' => {
                    end_field!();
                }
                '\r' => {
                    if chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                    end_record!();
                    line += 1;
                    record_start = line;
                }
                '\n' => {
                    end_record!();
                    line += 1;
                    record_start = line;
                }
                _ => {
                    field.push(c);
                    field_started = true;
                }
            }
        }
    }
    if in_quotes {
        return Err(fmt_err(format!(
            "row {record_start}: unterminated quoted field"
        )));
    }
    if field_started || !record.is_empty() || !field.is_empty() {
        // Final flush, inlined rather than end_record!(): the
        // macro's `field_started = false` reset would be a dead
        // assignment here, as nothing reads it after the loop.
        record.push(std::mem::take(&mut field));
        records.push(std::mem::take(&mut record));
        last_record_had_quotes = record_had_quotes;
    }
    // Drop a trailing fully-empty unquoted record (file ending with newline
    // already handled; this covers a blank final line while preserving `""`).
    if let Some(last) = records.last() {
        if last.len() == 1 && last[0].is_empty() && !last_record_had_quotes && records.len() > 1 {
            records.pop();
        }
    }
    Ok(records)
}

/// Maximum magnitude of an integer guaranteed exact in IEEE-754 `f64` (`2^53`).
const MAX_SAFE_F64_INT: i128 = 1_i128 << 53;

/// Parses `token` as `f64` iff it does not silently truncate an integer outside
/// `[-2^53, 2^53]` (including integers wider than `i128`, such as 256-bit wei values).
/// Returns `None` so whole-column inference keeps the column as lossless `ColKind::Text`.
fn parse_exact_f64_token(token: &str) -> Option<f64> {
    if token.is_empty() {
        return None;
    }
    let digits = token.strip_prefix(['+', '-']).unwrap_or(token);
    if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
        let i = token.parse::<i128>().ok()?;
        if !(-MAX_SAFE_F64_INT..=MAX_SAFE_F64_INT).contains(&i) {
            return None;
        }
    }
    token.parse::<f64>().ok()
}

/// Whole-column type inference shared by CSV and TSV ingest: `ColKind::F64` iff the column
/// is non-empty and every cell parses via [`parse_exact_f64_token`], else `ColKind::Text`.
pub(crate) fn infer_text_or_f64_columns(
    header: &[String],
    raw: &[Vec<String>],
) -> (Vec<ColumnDef>, Vec<InCol>) {
    let mut defs = Vec::with_capacity(header.len());
    let mut cols = Vec::with_capacity(header.len());
    for (c, colname) in header.iter().enumerate() {
        let parsed = if raw[c].is_empty() {
            None
        } else {
            raw[c]
                .iter()
                .map(|v| parse_exact_f64_token(v))
                .collect::<Option<Vec<f64>>>()
        };
        if let Some(vals) = parsed {
            defs.push(ColumnDef {
                name: colname.clone(),
                kind: ColKind::F64,
            });
            cols.push(InCol::F64(vals));
        } else {
            defs.push(ColumnDef {
                name: colname.clone(),
                kind: ColKind::Text,
            });
            cols.push(InCol::Text(raw[c].clone()));
        }
    }
    (defs, cols)
}

/// Ingest CSV text into a new store table. Header row = column names.
pub fn ingest_csv_str(store: &Store, id: u64, name: &str, text: &str) -> Result<u64> {
    let records = parse_csv(text)?;
    if records.is_empty() {
        return Err(fmt_err("row 1: empty CSV (no header row)"));
    }
    let header = records[0].clone();
    if header.iter().any(|h| h.is_empty()) {
        return Err(fmt_err("row 1: empty column name in header"));
    }
    let ncol = header.len();
    let mut raw: Vec<Vec<String>> = vec![Vec::new(); ncol];
    for (i, rec) in records.iter().enumerate().skip(1) {
        let rowno = i + 1; // 1-based file row (header = 1)
        if rec.len() != ncol {
            return Err(fmt_err(format!(
                "row {rowno}: expected {ncol} fields, found {}",
                rec.len()
            )));
        }
        for (c, v) in rec.iter().enumerate() {
            raw[c].push(v.clone());
        }
    }
    let (defs, cols) = infer_text_or_f64_columns(&header, &raw);
    land(store, id, name, InTable { defs, cols })
}

/// Ingest CSV text into a new store table with explicit per-column [`RefinementKind`]
/// checks enforced fail-closed in a single `O(N)` pass at the ingest boundary (#361, #363).
///
/// - Columns listed in `refinements` are validated on every row before committing:
///   - [`RefinementKind::SafeInt53`]: parsed via [`SafeInt53::parse_str`] and stored as exact
///     `ColKind::F64` (rejecting any integer outside `[-2^53, 2^53]` or non-integer).
///   - [`RefinementKind::U256`]: validated via [`validate_refinement_str`] and pinned to
///     lossless `ColKind::Text` even when all rows in a batch are small integers (preventing
///     cross-partition schema drift between `F64` and `Text`).
///   - [`RefinementKind::FixedSizeBinary`]: validated via [`validate_refinement_str`] for exact
///     20-byte address or 32-byte hash hex width and pinned to lossless `ColKind::Text`.
/// - Unlisted columns fall back to [`infer_text_or_f64_columns`] (lossless for integers outside
///   `[-2^53, 2^53]`).
/// - Unknown or duplicate column names in `refinements` fail closed before writing to `store`.
pub fn ingest_csv_str_with_refinements(
    store: &Store,
    id: u64,
    name: &str,
    text: &str,
    refinements: &[(&str, RefinementKind)],
) -> Result<u64> {
    let records = parse_csv(text)?;
    if records.is_empty() {
        return Err(fmt_err("row 1: empty CSV (no header row)"));
    }
    let header = records[0].clone();
    if header.iter().any(|h| h.is_empty()) {
        return Err(fmt_err("row 1: empty column name in header"));
    }
    let ncol = header.len();

    let mut col_refinements: Vec<Option<RefinementKind>> = vec![None; ncol];
    for &(col_name, kind) in refinements {
        let Some(idx) = header.iter().position(|h| h == col_name) else {
            return Err(fmt_err(format!(
                "refinement column {col_name:?} not found in CSV header"
            )));
        };
        if col_refinements[idx].is_some() {
            return Err(fmt_err(format!(
                "duplicate refinement specified for column {col_name:?}"
            )));
        }
        col_refinements[idx] = Some(kind);
    }

    let mut raw: Vec<Vec<String>> = vec![Vec::new(); ncol];
    for (i, rec) in records.iter().enumerate().skip(1) {
        let rowno = i + 1;
        if rec.len() != ncol {
            return Err(fmt_err(format!(
                "row {rowno}: expected {ncol} fields, found {}",
                rec.len()
            )));
        }
        for (c, v) in rec.iter().enumerate() {
            raw[c].push(v.clone());
        }
    }

    let mut defs = Vec::with_capacity(ncol);
    let mut cols = Vec::with_capacity(ncol);
    for (c, colname) in header.iter().enumerate() {
        match col_refinements[c] {
            Some(RefinementKind::SafeInt53) => {
                let mut vals = Vec::with_capacity(raw[c].len());
                for (r, token) in raw[c].iter().enumerate() {
                    let safe = SafeInt53::parse_str(token).map_err(|e| {
                        fmt_err(format!(
                            "row {} column {colname:?} failed SafeInt53 refinement: {e}",
                            r + 2
                        ))
                    })?;
                    vals.push(safe.as_f64());
                }
                defs.push(ColumnDef {
                    name: colname.clone(),
                    kind: ColKind::F64,
                });
                cols.push(InCol::F64(vals));
            }
            Some(kind @ (RefinementKind::U256 | RefinementKind::FixedSizeBinary(_))) => {
                for (r, token) in raw[c].iter().enumerate() {
                    validate_refinement_str(kind, token).map_err(|e| {
                        fmt_err(format!(
                            "row {} column {colname:?} failed {kind:?} refinement: {e}",
                            r + 2
                        ))
                    })?;
                }
                defs.push(ColumnDef {
                    name: colname.clone(),
                    kind: ColKind::Text,
                });
                cols.push(InCol::Text(raw[c].clone()));
            }
            None => {
                let (mut d, mut cs) =
                    infer_text_or_f64_columns(std::slice::from_ref(colname), &raw[c..=c]);
                defs.push(d.remove(0));
                cols.push(cs.remove(0));
            }
        }
    }

    land(store, id, name, InTable { defs, cols })
}

/// File-backed wrapper around [`ingest_csv_str_with_refinements`].
pub fn ingest_csv_file_with_refinements(
    store: &Store,
    id: u64,
    name: &str,
    path: &std::path::Path,
    refinements: &[(&str, RefinementKind)],
) -> Result<u64> {
    let text = std::fs::read_to_string(path).map_err(|e| fmt_err(format!("csv read: {e}")))?;
    ingest_csv_str_with_refinements(store, id, name, &text, refinements)
}

pub fn ingest_csv_file(store: &Store, id: u64, name: &str, path: &std::path::Path) -> Result<u64> {
    let text = std::fs::read_to_string(path).map_err(|e| fmt_err(format!("csv read: {e}")))?;
    ingest_csv_str(store, id, name, &text)
}

// ---------------------------------------------------------------------------
// JSONL (hand-rolled flat-object parser; no serde dependency)
// ---------------------------------------------------------------------------

enum JVal {
    Num(f64),
    Str(String),
}

struct JParser<'a> {
    b: &'a [u8],
    i: usize,
    line: usize,
}
impl<'a> JParser<'a> {
    fn err(&self, m: &str) -> IxError {
        fmt_err(format!("row {}: {m}", self.line))
    }
    fn ws(&mut self) {
        while self.i < self.b.len() && (self.b[self.i] as char).is_whitespace() {
            self.i += 1;
        }
    }
    fn peek(&self) -> Option<u8> {
        self.b.get(self.i).copied()
    }
    fn expect(&mut self, c: u8) -> Result<()> {
        self.ws();
        if self.peek() == Some(c) {
            self.i += 1;
            Ok(())
        } else {
            Err(self.err(&format!("expected '{}'", c as char)))
        }
    }
    /// Read exactly four ASCII hex digits of a `\u` escape.
    fn hex4(&mut self) -> Result<u32> {
        let hex = self
            .b
            .get(self.i..self.i + 4)
            // `from_str_radix` alone would also accept a leading '+'.
            .filter(|h| h.iter().all(u8::is_ascii_hexdigit))
            .and_then(|h| std::str::from_utf8(h).ok())
            .ok_or_else(|| self.err("bad \\u escape"))?;
        let cp = u32::from_str_radix(hex, 16).map_err(|_| self.err("bad \\u escape"))?;
        self.i += 4;
        Ok(cp)
    }
    fn string(&mut self) -> Result<String> {
        self.ws();
        if self.peek() != Some(b'"') {
            return Err(self.err("expected string"));
        }
        self.i += 1;
        let mut out = String::new();
        loop {
            let c = *self
                .b
                .get(self.i)
                .ok_or_else(|| self.err("unterminated string"))?;
            self.i += 1;
            match c {
                b'"' => return Ok(out),
                b'\\' => {
                    let e = *self.b.get(self.i).ok_or_else(|| self.err("bad escape"))?;
                    self.i += 1;
                    match e {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'n' => out.push('\n'),
                        b't' => out.push('\t'),
                        b'r' => out.push('\r'),
                        b'b' => out.push('\u{8}'),
                        b'f' => out.push('\u{c}'),
                        b'u' => {
                            let mut cp = self.hex4()?;
                            // A high surrogate is only valid with a low one right after it.
                            if (0xD800..0xDC00).contains(&cp)
                                && self.b[self.i..].starts_with(b"\\u")
                            {
                                self.i += 2;
                                let lo = self.hex4()?;
                                if !(0xDC00..0xE000).contains(&lo) {
                                    return Err(self.err("bad \\u codepoint"));
                                }
                                cp = 0x1_0000 + ((cp - 0xD800) << 10) + (lo - 0xDC00);
                            }
                            out.push(
                                char::from_u32(cp).ok_or_else(|| self.err("bad \\u codepoint"))?,
                            );
                        }
                        _ => return Err(self.err("bad escape")),
                    }
                }
                _ => {
                    // Consume one full UTF-8 char.
                    let start = self.i - 1;
                    let len = utf8_len(c);
                    let end = start + len;
                    let s = std::str::from_utf8(&self.b[start..end.min(self.b.len())])
                        .map_err(|_| self.err("invalid utf8"))?;
                    out.push_str(s);
                    self.i = end;
                }
            }
        }
    }
    fn value(&mut self) -> Result<JVal> {
        self.ws();
        match self.peek() {
            Some(b'"') => Ok(JVal::Str(self.string()?)),
            Some(c) if c == b'-' || c.is_ascii_digit() => {
                let start = self.i;
                while let Some(c) = self.peek() {
                    if c.is_ascii_digit() || matches!(c, b'-' | b'+' | b'.' | b'e' | b'E') {
                        self.i += 1;
                    } else {
                        break;
                    }
                }
                let s = std::str::from_utf8(&self.b[start..self.i]).unwrap();
                s.parse::<f64>()
                    .map(JVal::Num)
                    .map_err(|_| self.err(&format!("bad number {s:?}")))
            }
            _ => {
                Err(self.err("only flat numeric/string values are supported (no bool/null/nested)"))
            }
        }
    }
    fn object(&mut self) -> Result<Vec<(String, JVal)>> {
        let mut out = Vec::new();
        self.expect(b'{')?;
        self.ws();
        if self.peek() == Some(b'}') {
            self.i += 1;
            return Ok(out);
        }
        loop {
            let k = self.string()?;
            self.expect(b':')?;
            let v = self.value()?;
            out.push((k, v));
            self.ws();
            match self.peek() {
                Some(b',') => {
                    self.i += 1;
                }
                Some(b'}') => {
                    self.i += 1;
                    return Ok(out);
                }
                _ => return Err(self.err("expected ',' or '}'")),
            }
        }
    }
}

fn utf8_len(first: u8) -> usize {
    if first < 0x80 {
        1
    } else if first >> 5 == 0b110 {
        2
    } else if first >> 4 == 0b1110 {
        3
    } else {
        4
    }
}

/// Ingest JSONL text into a new store table. **Missing field = error**
/// (documented choice); extra fields, mixed column types, bool/null/
/// nested values are also errors, each with the 1-based line number.
pub fn ingest_jsonl_str(store: &Store, id: u64, name: &str, text: &str) -> Result<u64> {
    let mut keys: Option<Vec<String>> = None;
    let mut kinds: Vec<Option<ColKind>> = Vec::new();
    let mut f64cols: Vec<Vec<f64>> = Vec::new();
    let mut textcols: Vec<Vec<String>> = Vec::new();
    for (li, line) in text.lines().enumerate() {
        let lineno = li + 1;
        if line.trim().is_empty() {
            continue;
        }
        let mut p = JParser {
            b: line.as_bytes(),
            i: 0,
            line: lineno,
        };
        let obj = p.object()?;
        p.ws();
        if p.i != line.len() {
            return Err(fmt_err(format!(
                "row {lineno}: trailing characters after object"
            )));
        }
        // Preserve first-object key order (do NOT sort keys).
        let map: Vec<(String, JVal)> = obj;
        let get = |k: &str| map.iter().find(|(kk, _)| kk == k).map(|(_, v)| v);
        match &keys {
            None => {
                let ks: Vec<String> = map.iter().map(|(k, _)| k.clone()).collect();
                kinds = vec![None; ks.len()];
                f64cols = vec![Vec::new(); ks.len()];
                textcols = vec![Vec::new(); ks.len()];
                keys = Some(ks);
            }
            Some(ks) => {
                for k in ks {
                    if get(k).is_none() {
                        return Err(fmt_err(format!("row {lineno}: missing field {k:?} (missing fields are an error, not a default)")));
                    }
                }
                if map.len() != ks.len() {
                    return Err(fmt_err(format!(
                        "row {lineno}: extra field(s) not in first row's key set"
                    )));
                }
            }
        }
        let ks = keys.as_ref().unwrap();
        for (ci, k) in ks.iter().enumerate() {
            match get(k).unwrap() {
                JVal::Num(v) => {
                    if kinds[ci] == Some(ColKind::Text) {
                        return Err(fmt_err(format!(
                            "row {lineno}: field {k:?} mixes string and numeric values"
                        )));
                    }
                    kinds[ci] = Some(ColKind::F64);
                    f64cols[ci].push(*v);
                }
                JVal::Str(s) => {
                    if kinds[ci] == Some(ColKind::F64) {
                        return Err(fmt_err(format!(
                            "row {lineno}: field {k:?} mixes numeric and string values"
                        )));
                    }
                    kinds[ci] = Some(ColKind::Text);
                    textcols[ci].push(s.clone());
                }
            }
        }
    }
    let ks = keys.ok_or_else(|| fmt_err("row 1: empty JSONL (no objects)".to_string()))?;
    let mut defs = Vec::new();
    let mut cols = Vec::new();
    for (ci, k) in ks.iter().enumerate() {
        match kinds[ci] {
            Some(ColKind::F64) => {
                defs.push(ColumnDef {
                    name: k.clone(),
                    kind: ColKind::F64,
                });
                cols.push(InCol::F64(std::mem::take(&mut f64cols[ci])));
            }
            _ => {
                defs.push(ColumnDef {
                    name: k.clone(),
                    kind: ColKind::Text,
                });
                cols.push(InCol::Text(std::mem::take(&mut textcols[ci])));
            }
        }
    }
    land(store, id, name, InTable { defs, cols })
}

pub fn ingest_jsonl_file(
    store: &Store,
    id: u64,
    name: &str,
    path: &std::path::Path,
) -> Result<u64> {
    let text = std::fs::read_to_string(path).map_err(|e| fmt_err(format!("jsonl read: {e}")))?;
    ingest_jsonl_str(store, id, name, &text)
}

// ---------------------------------------------------------------------------
// Table -> RecordBatch (shared by Arrow IPC + Parquet export)
// ---------------------------------------------------------------------------

/// `dict_text`: TEXT as Dictionary(UInt32, Utf8) (Arrow IPC shape).
/// Parquet export passes false (plain Utf8; Parquet encodes it).
#[cfg(feature = "arrow-parquet")]
pub fn table_to_batch(t: &TableData, dict_text: bool) -> Result<RecordBatch> {
    let mut fields = Vec::new();
    let mut arrays: Vec<ArrayRef> = Vec::new();
    for (def, col) in t.defs.iter().zip(&t.columns) {
        match col {
            Column::F64(v) => {
                fields.push(Field::new(&def.name, DataType::Float64, false));
                arrays.push(Arc::new(Float64Array::from(v.clone())));
            }
            Column::Vector(_) => {
                // F2 v1: vector columns have no Arrow shape in this
                // crate yet — a hard error, never a silent drop.
                return Err(fmt_err(
                    "vector columns are not exportable via Arrow/Parquet in F2 v1",
                ));
            }
            Column::Text(tc) => {
                if dict_text {
                    fields.push(Field::new(
                        &def.name,
                        DataType::Dictionary(Box::new(DataType::UInt32), Box::new(DataType::Utf8)),
                        false,
                    ));
                    let keys = arrow_array::UInt32Array::from(
                        tc.codes.iter().map(|&c| c as u32).collect::<Vec<u32>>(),
                    );
                    let values = StringArray::from(tc.dict.values().to_vec());
                    arrays.push(Arc::new(DictionaryArray::new(keys, Arc::new(values))));
                } else {
                    fields.push(Field::new(&def.name, DataType::Utf8, false));
                    arrays.push(Arc::new(StringArray::from(tc.decode_all())));
                }
            }
        }
    }
    Ok(RecordBatch::try_new(Arc::new(Schema::new(fields)), arrays)?)
}

/// Decode the common Arrow IPC and Parquet input before publication.
#[cfg(feature = "arrow-parquet")]
fn decode_batches(batches: &[RecordBatch]) -> Result<InTable> {
    if batches.is_empty() {
        return Err(fmt_err("no record batches"));
    }
    let schema = batches[0].schema();
    // Reading Arrow values directly would silently use the backing value
    // beneath a null. The store has no null bitmap.
    for b in batches {
        for (field, column) in schema.fields().iter().zip(b.columns()) {
            if column.logical_null_count() != 0 {
                return Err(fmt_err(format!(
                    "column {}: null values unsupported",
                    field.name()
                )));
            }
        }
    }
    let mut defs = Vec::new();
    let mut cols: Vec<InCol> = Vec::new();
    for (ci, field) in schema.fields().iter().enumerate() {
        let is_text = matches!(field.data_type(), DataType::Utf8 | DataType::LargeUtf8)
            || matches!(field.data_type(), DataType::Dictionary(_, v) if matches!(**v, DataType::Utf8 | DataType::LargeUtf8));
        if is_text {
            defs.push(ColumnDef {
                name: field.name().clone(),
                kind: ColKind::Text,
            });
            let mut vals = Vec::new();
            for b in batches {
                let arr = b.column(ci);
                if let Some(d) = arr
                    .as_any()
                    .downcast_ref::<DictionaryArray<arrow_array::types::UInt32Type>>()
                {
                    let dict = d
                        .values()
                        .as_any()
                        .downcast_ref::<StringArray>()
                        .ok_or_else(|| fmt_err("dictionary values not Utf8".to_string()))?;
                    for k in d.keys() {
                        vals.push(
                            dict.value(
                                k.ok_or_else(|| fmt_err("null dictionary key".to_string()))?
                                    as usize,
                            )
                            .to_string(),
                        );
                    }
                } else if let Some(s) = arr.as_any().downcast_ref::<StringArray>() {
                    for i in 0..s.len() {
                        vals.push(s.value(i).to_string());
                    }
                } else {
                    return Err(fmt_err(format!(
                        "column {}: unsupported text array type {:?}",
                        field.name(),
                        arr.data_type()
                    )));
                }
            }
            cols.push(InCol::Text(vals));
        } else {
            defs.push(ColumnDef {
                name: field.name().clone(),
                kind: ColKind::F64,
            });
            let mut vals: Vec<f64> = Vec::new();
            for b in batches {
                let arr = b.column(ci);
                match arr.data_type() {
                    DataType::Float64 => vals.extend(
                        arr.as_any()
                            .downcast_ref::<Float64Array>()
                            .unwrap()
                            .values()
                            .iter()
                            .copied(),
                    ),
                    DataType::Float32 => vals.extend(
                        arr.as_any()
                            .downcast_ref::<arrow_array::Float32Array>()
                            .unwrap()
                            .values()
                            .iter()
                            .map(|&v| v as f64),
                    ),
                    DataType::Int64 => vals.extend(
                        arr.as_any()
                            .downcast_ref::<arrow_array::Int64Array>()
                            .unwrap()
                            .values()
                            .iter()
                            .map(|&v| v as f64),
                    ),
                    DataType::Int32 => vals.extend(
                        arr.as_any()
                            .downcast_ref::<arrow_array::Int32Array>()
                            .unwrap()
                            .values()
                            .iter()
                            .map(|&v| v as f64),
                    ),
                    DataType::UInt64 => vals.extend(
                        arr.as_any()
                            .downcast_ref::<arrow_array::UInt64Array>()
                            .unwrap()
                            .values()
                            .iter()
                            .map(|&v| v as f64),
                    ),
                    DataType::UInt32 => vals.extend(
                        arr.as_any()
                            .downcast_ref::<arrow_array::UInt32Array>()
                            .unwrap()
                            .values()
                            .iter()
                            .map(|&v| v as f64),
                    ),
                    other => {
                        return Err(fmt_err(format!(
                            "column {}: unsupported numeric type {other:?}",
                            field.name()
                        )))
                    }
                }
            }
            cols.push(InCol::F64(vals));
        }
    }
    Ok(InTable { defs, cols })
}

// ---------------------------------------------------------------------------
// Arrow IPC — FILE format
// ---------------------------------------------------------------------------

/// Export a store table to Arrow IPC **file format**.
#[cfg(feature = "arrow-parquet")]
pub fn export_arrow_ipc<W: Write>(t: &TableData, w: W) -> Result<()> {
    let batch = table_to_batch(t, true)?;
    let mut writer = arrow_ipc::writer::FileWriter::try_new(w, &batch.schema())?;
    writer.write(&batch)?;
    writer.finish()?;
    Ok(())
}

/// Import an Arrow IPC **file-format** payload into a new store table.
#[cfg(feature = "arrow-parquet")]
pub fn import_arrow_ipc<R: Read + Seek>(store: &Store, id: u64, name: &str, r: R) -> Result<u64> {
    let reader = arrow_ipc::reader::FileReader::try_new(r, None)?;
    let mut batches = Vec::new();
    for b in reader {
        batches.push(b?);
    }
    land(store, id, name, decode_batches(&batches)?)
}

// ---------------------------------------------------------------------------
// Parquet
// ---------------------------------------------------------------------------

/// Export a store table to Parquet (Arrow bridge writer).
#[cfg(feature = "arrow-parquet")]
pub fn export_parquet<W: Write + Send>(t: &TableData, w: W) -> Result<()> {
    let batch = table_to_batch(t, false)?;
    let props = parquet::file::properties::WriterProperties::builder().build();
    let mut writer =
        parquet::arrow::arrow_writer::ArrowWriter::try_new(w, batch.schema(), Some(props))?;
    writer.write(&batch)?;
    writer.close()?;
    Ok(())
}

/// Export a store table to Parquet using an explicit, validated
/// [`rulite_store::CompressionConfig`] (dictionary-encoded text + Zstd level
/// when enabled, uncompressed when `CompressionProfile::None`).
#[cfg(feature = "arrow-parquet")]
pub fn export_parquet_with_config<W: Write + Send>(
    t: &TableData,
    w: W,
    cfg: &rulite_store::CompressionConfig,
) -> Result<()> {
    cfg.validate()
        .map_err(|m| fmt_err(format!("invalid compression config: {m}")))?;
    let batch = table_to_batch(t, cfg.is_enabled())?;
    let compression = if cfg.is_enabled() {
        let level = parquet::basic::ZstdLevel::try_new(cfg.zstd_level)
            .map_err(|e| fmt_err(format!("invalid parquet zstd level: {e}")))?;
        parquet::basic::Compression::ZSTD(level)
    } else {
        parquet::basic::Compression::UNCOMPRESSED
    };
    let props = parquet::file::properties::WriterProperties::builder()
        .set_compression(compression)
        .set_dictionary_enabled(cfg.is_enabled())
        .build();
    let mut writer =
        parquet::arrow::arrow_writer::ArrowWriter::try_new(w, batch.schema(), Some(props))?;
    writer.write(&batch)?;
    writer.close()?;
    Ok(())
}

/// Import a Parquet file into a new store table. Takes any `Read`:
/// the payload is buffered in memory because parquet 57's
/// `ChunkReader` is implemented only for `File` and `Bytes`.
#[cfg(feature = "arrow-parquet")]
pub fn import_parquet<R: Read>(store: &Store, id: u64, name: &str, mut r: R) -> Result<u64> {
    let mut buf = Vec::new();
    r.read_to_end(&mut buf)
        .map_err(|e| fmt_err(format!("parquet read: {e}")))?;
    let table = decode_parquet(bytes::Bytes::from(buf), None)?;
    land(store, id, name, table)
}

/// Import an immutable local Parquet file without first copying the encoded
/// file into a Vec. Decoded batches are materialized and the populated
/// table becomes visible in one commit, with no intermediate empty epoch.
#[cfg(feature = "arrow-parquet")]
pub fn import_parquet_file(store: &Store, id: u64, name: &str, file: std::fs::File) -> Result<u64> {
    let table = decode_parquet(file, Some(65536))?;
    publish(store, id, name, table, true)
}

#[cfg(feature = "arrow-parquet")]
fn decode_parquet<T: parquet::file::reader::ChunkReader + 'static>(
    input: T,
    batch_size: Option<usize>,
) -> Result<InTable> {
    use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
    let builder = ParquetRecordBatchReaderBuilder::try_new(input)?;
    let reader = match batch_size {
        Some(n) => builder.with_batch_size(n),
        None => builder,
    }
    .build()?;
    let mut batches = Vec::new();
    for b in reader {
        batches.push(b?);
    }
    decode_batches(&batches)
}

#[cfg(all(test, feature = "arrow-parquet"))]
mod tests {
    use super::*;
    use rulite_store::{ColKind, ColumnBatch, ColumnDef, CompressionConfig};

    #[test]
    fn export_parquet_with_config_max_transfer_roundtrips_and_shrinks() {
        let dir =
            std::env::temp_dir().join(format!("rulite_interchange_zstd_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Store::open(&dir).unwrap();
        store
            .create_table(
                1,
                "events",
                vec![
                    ColumnDef {
                        name: "id".into(),
                        kind: ColKind::F64,
                    },
                    ColumnDef {
                        name: "msg".into(),
                        kind: ColKind::Text,
                    },
                ],
                vec![],
            )
            .unwrap();
        let rows = 8_192usize;
        let ids: Vec<f64> = (0..rows).map(|i| i as f64).collect();
        let msgs: Vec<String> = (0..rows)
            .map(|i| {
                format!(
                    "org=acme;proj=edge-{:02};status={};payload=segment_{:03}",
                    i % 8,
                    if i % 5 == 0 { "warn" } else { "ok" },
                    i % 64
                )
            })
            .collect();
        store
            .append(
                1,
                vec![
                    ColumnBatch::F64(ids.clone()),
                    ColumnBatch::Text(msgs.clone()),
                ],
            )
            .unwrap();
        let td = store.reader().table(1).unwrap();

        let mut raw_pq = Vec::new();
        export_parquet_with_config(&td, &mut raw_pq, &CompressionConfig::none()).unwrap();
        let mut max_pq = Vec::new();
        export_parquet_with_config(&td, &mut max_pq, &CompressionConfig::max_transfer()).unwrap();
        assert!(
            max_pq.len() < raw_pq.len(),
            "expected max_transfer parquet ({}) < none ({})",
            max_pq.len(),
            raw_pq.len()
        );

        let rt_dir = dir.join("rt");
        let rt_store = Store::open(&rt_dir).unwrap();
        import_parquet(&rt_store, 1, "events", max_pq.as_slice()).unwrap();
        let rt_td = rt_store.reader().table(1).unwrap();
        assert_eq!(rt_td.columns[0].as_f64(), ids.as_slice());
        assert_eq!(rt_td.rows(), rows);

        let bad = CompressionConfig::fast().with_level(99);
        assert!(export_parquet_with_config(&td, Vec::new(), &bad).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
