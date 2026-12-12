//! TSV ingest — tab-separated values in the PostgreSQL COPY text
//! dialect (the shape `pg_dump`/NHTSA vPIC dumps ship in).
//!
//! # WHY
//!
//! Real datasets arrive as TSV, not CSV: the NHTSA vPIC dump behind
//! `AIKitLLC/nhtsa-edge-api` is 113 COPY-style TSV tables (2,421,618
//! rows). Before this module existed, landing that dataset in a rulite
//! store needed a throwaway adapter in a spike binary — and the CSV
//! path is *wrong* for it: vPIC fields legitimately contain `"`
//! characters (manufacturer `"ZMA" Inc. (Russia)`), which a CSV parser
//! treats as quoting and silently mangles (18 cell diffs in the spike,
//! all traced to quote handling in the converter, none to the store).
//! TSV ingest exists so this dialect lands through the same writer
//! path as every other format, with its own parser contract.
//!
//! # WHAT
//!
//! The dialect, exactly:
//!
//! - First line is the header. Column names have any leading `#`
//!   characters stripped (vPIC headers are `#id`, `#wmi`, … and the
//!   store's `valid_name` rejects `#`). A name that is empty after
//!   stripping is an error.
//! - Rows are split on `\t`. **No quote handling, no escape
//!   decoding**: field text is stored verbatim, so a literal `\N`
//!   stays the two characters `\` + `N` and a `"` is just data. This
//!   is deliberate — it is what makes the ingest byte-faithful to
//!   COPY text output. Callers who need `\N`-means-NULL semantics
//!   interpret the stored text downstream; the store has no NULL.
//! - Empty lines are skipped. A row with the wrong field count is an
//!   error carrying the 1-based file row number (header = 1), the
//!   same error style as CSV ingest. A trailing `\r` per line is
//!   tolerated (CRLF files).
//! - Type inference is the project's whole-column rule, identical to
//!   CSV ingest: a column is `f64` iff it is non-empty and every
//!   value in it is non-empty and parses as f64, otherwise dictionary
//!   TEXT. (So a numeric column containing one `\N` lands as TEXT —
//!   the values are still stored verbatim and exactly.)
//!
//! # HOW
//!
//! ```no_run
//! # use rulite_store::Store;
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let store = Store::open_compressed(std::path::Path::new("snapshot"))?;
//! let epoch = rulite_interchange::ingest_tsv_file(
//!     &store, 1, "wmi", std::path::Path::new("wmi.tsv"))?;
//! # let _ = epoch;
//! # Ok(()) }
//! ```
//!
//! Correctness evidence (the spike this module was promoted from):
//! all 113 vPIC tables ingested with 0 cell diffs against the source
//! TSVs, and a store built this way regenerated the runtime's 5,345
//! built JSON bucket files byte-identically through the original
//! build script (vPICList_lite_2026_11, measured 2026-12-11).

use rulite_store::{ColKind, ColumnDef, Store};

use super::{fmt_err, land, InCol, InTable, Result};

/// Split TSV text into records (header first). See the module docs
/// for the dialect: tab split only, no quote handling, `#`-prefix
/// stripped from header names, empty lines skipped.
fn parse_tsv(text: &str) -> Result<Vec<Vec<String>>> {
    let mut records: Vec<Vec<String>> = Vec::new();
    for (i, raw_line) in text.split('\n').enumerate() {
        let rowno = i + 1; // 1-based file row (header = 1)
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if line.is_empty() {
            continue;
        }
        if records.is_empty() {
            // Header: strip leading '#' from every column name.
            let header: Vec<String> = line
                .split('\t')
                .map(|h| h.trim_start_matches('#').to_string())
                .collect();
            if header.iter().any(|h| h.is_empty()) {
                return Err(fmt_err("row 1: empty column name in header"));
            }
            records.push(header);
            continue;
        }
        let fields: Vec<String> = line.split('\t').map(|s| s.to_string()).collect();
        if fields.len() != records[0].len() {
            return Err(fmt_err(format!(
                "row {rowno}: expected {} fields, found {}",
                records[0].len(),
                fields.len()
            )));
        }
        records.push(fields);
    }
    if records.is_empty() {
        return Err(fmt_err("row 1: empty TSV (no header row)"));
    }
    Ok(records)
}

/// Ingest TSV text into a new store table. Header row = column names
/// (leading `#` stripped). Lands via the shared writer path, exactly
/// like CSV ingest.
pub fn ingest_tsv_str(store: &Store, id: u64, name: &str, text: &str) -> Result<u64> {
    let records = parse_tsv(text)?;
    let header = records[0].clone();
    let ncol = header.len();
    let mut raw: Vec<Vec<String>> = vec![Vec::new(); ncol];
    for rec in records.iter().skip(1) {
        for (c, v) in rec.iter().enumerate() {
            raw[c].push(v.clone());
        }
    }
    // Whole-column inference: f64 iff every value parses as f64
    // (identical rule to CSV ingest).
    let mut defs = Vec::new();
    let mut cols = Vec::new();
    for (c, colname) in header.iter().enumerate() {
        let numeric = !raw[c].is_empty()
            && raw[c]
                .iter()
                .all(|v| !v.is_empty() && v.parse::<f64>().is_ok());
        if numeric {
            defs.push(ColumnDef {
                name: colname.clone(),
                kind: ColKind::F64,
            });
            cols.push(InCol::F64(
                raw[c].iter().map(|v| v.parse::<f64>().unwrap()).collect(),
            ));
        } else {
            defs.push(ColumnDef {
                name: colname.clone(),
                kind: ColKind::Text,
            });
            cols.push(InCol::Text(raw[c].clone()));
        }
    }
    land(store, id, name, InTable { defs, cols })
}

pub fn ingest_tsv_file(store: &Store, id: u64, name: &str, path: &std::path::Path) -> Result<u64> {
    let text = std::fs::read_to_string(path).map_err(|e| fmt_err(format!("tsv read: {e}")))?;
    ingest_tsv_str(store, id, name, &text)
}
