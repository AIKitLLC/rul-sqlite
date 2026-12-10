//! ask_csv — "ask a CSV anything" (issue #90, pool theme 48).
//!
//! Ingests a user-supplied CSV through the F7 path
//! (`rulite_interchange::ingest_csv_file`, which lands via the normal
//! store writer/epoch path) into a throwaway store, then answers
//! aggregate questions through the frame/glue path — the same
//! `rulite_kernels` single-pass aggregates the engine facade composes
//! (`filter_agg_multi`, `group_by_codes`, `group_by_multi`). No new
//! engine features: anything the frame path cannot express is a clear
//! UNSUPPORTED-style error, never a row-by-row fallback.
//!
//! Usage:
//!   ask_csv <file.csv> [--count] [--sum <col>] [--min <col>]
//!                      [--max <col>] [--avg <col>] [--group-by <col>]
//!
//! Output is one stable, machine-readable line per aggregate, so it
//! can be diffed against a reference:
//!   count=8
//!   sum(amount)=1250
//!   group city="Danang" count=2 sum(amount)=125
//!
//! With --group-by, groups print in BINARY key order (the L1 GROUP BY
//! semantics), count always, sum when --sum is given. Aggregates over
//! an empty table follow SQLite semantics: count=0, the rest NULL.

use std::path::{Path, PathBuf};

use rulite_interchange::ingest_csv_file;
use rulite_kernels::{filter_agg_multi, group_by_codes, group_by_multi};
use rulite_store::{Column, Store, TableData};

const USAGE: &str = "usage: ask_csv <file.csv> [--count] [--sum <col>] [--min <col>] [--max <col>] [--avg <col>] [--group-by <col>]";

/// Stable number formatting: integral values print as integers,
/// everything else via f64 Display — deterministic for diffing.
fn fmt_num(v: f64) -> String {
    if v == v.trunc() && v.abs() < 9_007_199_254_740_992.0 {
        format!("{}", v as i64)
    } else {
        format!("{v}")
    }
}

fn fmt_opt(v: Option<f64>) -> String {
    v.map(fmt_num).unwrap_or_else(|| "NULL".to_string())
}

struct Args {
    file: String,
    count: bool,
    sum: Option<String>,
    min: Option<String>,
    max: Option<String>,
    avg: Option<String>,
    group_by: Option<String>,
}

fn parse_args() -> Result<Args, String> {
    let mut a = Args {
        file: String::new(),
        count: false,
        sum: None,
        min: None,
        max: None,
        avg: None,
        group_by: None,
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let mut take = |slot: &mut Option<String>| -> Result<(), String> {
            *slot = Some(
                it.next()
                    .ok_or_else(|| format!("flag {arg} needs a column name\n{USAGE}"))?,
            );
            Ok(())
        };
        match arg.as_str() {
            "--count" => a.count = true,
            "--sum" => take(&mut a.sum)?,
            "--min" => take(&mut a.min)?,
            "--max" => take(&mut a.max)?,
            "--avg" => take(&mut a.avg)?,
            "--group-by" => take(&mut a.group_by)?,
            "-h" | "--help" => return Err(USAGE.to_string()),
            s if s.starts_with('-') => return Err(format!("UNSUPPORTED flag {s}\n{USAGE}")),
            s if a.file.is_empty() => a.file = s.to_string(),
            s => return Err(format!("unexpected argument {s}\n{USAGE}")),
        }
    }
    if a.file.is_empty() {
        return Err(format!("no CSV file given\n{USAGE}"));
    }
    if !a.count
        && a.sum.is_none()
        && a.min.is_none()
        && a.max.is_none()
        && a.avg.is_none()
        && a.group_by.is_none()
    {
        return Err(format!(
            "nothing to compute: pass at least one aggregate flag\n{USAGE}"
        ));
    }
    Ok(a)
}

fn col_idx(t: &TableData, name: &str) -> Result<usize, String> {
    t.defs.iter().position(|d| d.name == name).ok_or_else(|| {
        format!(
            "no such column: {name} (columns: {})",
            t.defs
                .iter()
                .map(|d| d.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )
    })
}

fn numeric_col<'t>(t: &'t TableData, name: &str, agg: &str) -> Result<&'t [f64], String> {
    let i = col_idx(t, name)?;
    match &t.columns[i] {
        Column::F64(v) => Ok(v),
        Column::Text(_) => Err(format!("UNSUPPORTED: {agg} over TEXT column {name} (frame aggregates are numeric; TEXT supports equality/IN/GROUP BY via dictionary codes)")),
        Column::Vector(_) => Err(format!("UNSUPPORTED: {agg} over vector column {name} (use the NearestK path)")),
    }
}

fn run() -> Result<(), String> {
    let args = parse_args()?;
    // Throwaway store in a unique temp dir; removed on exit.
    let dir: PathBuf = std::env::temp_dir().join(format!("rulite-ask-csv-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let result = run_inner(&args, &dir);
    let _ = std::fs::remove_dir_all(&dir);
    result
}

fn run_inner(args: &Args, dir: &Path) -> Result<(), String> {
    let store = Store::open(dir).map_err(|e| format!("store: {e}"))?;
    // F7 ingest: row-numbered errors propagate verbatim; nothing is
    // printed before every requested aggregate has been computed, so
    // a failed run never emits partial results.
    ingest_csv_file(&store, 1, "ask_csv", std::path::Path::new(&args.file))
        .map_err(|e| format!("{e}"))?;
    let reader = store.reader();
    let t = reader.table(1).ok_or("ingested table missing")?;
    let n = t.rows();

    let mut out: Vec<String> = Vec::new();
    if args.count {
        out.push(format!("count={n}"));
    }
    // One single-pass AggSet per requested numeric column role; the
    // common case (several aggregates over one column) computes once.
    let agg_for = |name: &str, agg: &str| -> Result<rulite_kernels::AggSet, String> {
        Ok(filter_agg_multi(&[], numeric_col(&t, name, agg)?))
    };
    if let Some(c) = &args.sum {
        if args.group_by.is_none() {
            out.push(format!("sum({c})={}", fmt_num(agg_for(c, "sum")?.sum)));
        }
    }
    if let Some(c) = &args.min {
        out.push(format!("min({c})={}", fmt_opt(agg_for(c, "min")?.min)));
    }
    if let Some(c) = &args.max {
        out.push(format!("max({c})={}", fmt_opt(agg_for(c, "max")?.max)));
    }
    if let Some(c) = &args.avg {
        out.push(format!("avg({c})={}", fmt_opt(agg_for(c, "avg")?.avg())));
    }

    if let Some(g) = &args.group_by {
        let gi = col_idx(&t, g)?;
        // Value column for per-group sums (zeros when --sum is absent:
        // counts are still exact, the sum is simply not printed).
        let (value, sum_name): (Vec<f64>, Option<&str>) = match &args.sum {
            Some(c) => (
                numeric_col(&t, c, "group-by sum")?.to_vec(),
                Some(c.as_str()),
            ),
            None => (vec![0.0; n], None),
        };
        let mut lines: Vec<String> = Vec::new();
        match &t.columns[gi] {
            Column::Text(tc) => {
                // L1 dictionary path: group over the f64 code column,
                // decode keys only for output, print in BINARY order.
                let mut groups: Vec<(String, i64, f64)> = group_by_codes(&tc.codes, &value)
                    .into_iter()
                    .map(|(code, cnt, s)| (tc.dict.value(code).unwrap_or("").to_string(), cnt, s))
                    .collect();
                groups.sort_by(|a, b| a.0.cmp(&b.0));
                for (key, cnt, s) in groups {
                    let mut line = format!("group {g}=\"{key}\" count={cnt}");
                    if let Some(sn) = sum_name {
                        line += &format!(" sum({sn})={}", fmt_num(s));
                    }
                    lines.push(line);
                }
            }
            Column::F64(keys) => {
                for (k, cnt, s) in group_by_multi(&[keys], &value) {
                    let mut line = format!("group {g}={} count={cnt}", fmt_num(k[0]));
                    if let Some(sn) = sum_name {
                        line += &format!(" sum({sn})={}", fmt_num(s));
                    }
                    lines.push(line);
                }
            }
            Column::Vector(_) => {
                return Err(format!("UNSUPPORTED: group-by over vector column {g}"))
            }
        }
        out.extend(lines);
    }

    for line in out {
        println!("{line}");
    }
    Ok(())
}

fn main() {
    std::process::exit(match run() {
        Ok(()) => 0,
        Err(m) => {
            eprintln!("error: {m}");
            1
        }
    });
}
