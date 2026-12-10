//! rulite-sql — tiny CLI/harness entry for the L3 SQL frontend.
//!
//! Usage: `rulite-sql [file.sql]` — executes the statements in the
//! file (or stdin) against a fresh in-memory database and prints
//! result rows as `v1 | v2 | ...` (NULL for nulls). This is the
//! re-runnable manual harness; the automated parity suite lives in
//! `crates/sql/tests/sqlite_parity.rs` (`cargo test -p rulite-sql`).

use std::io::Read;

use rulite_sql::{ExecResult, SqlDb, Value};

fn fmt(v: &Value) -> String {
    match v {
        Value::Num(n) => {
            if *n == n.trunc() && n.abs() < 1e15 {
                format!("{}", *n as i64)
            } else {
                format!("{n}")
            }
        }
        Value::Text(s) => s.clone(),
        Value::Null => "NULL".to_string(),
    }
}

fn main() {
    let mut input = String::new();
    match std::env::args().nth(1) {
        Some(path) => {
            input = std::fs::read_to_string(&path).unwrap_or_else(|e| {
                eprintln!("cannot read {path}: {e}");
                std::process::exit(2);
            });
        }
        None => {
            std::io::stdin()
                .read_to_string(&mut input)
                .expect("read stdin");
        }
    }
    let mut db = SqlDb::new();
    match db.execute_script(&input) {
        Ok(results) => {
            for r in results {
                match r {
                    ExecResult::Rows(rows) => {
                        for row in rows {
                            println!("{}", row.iter().map(fmt).collect::<Vec<_>>().join(" | "));
                        }
                    }
                    ExecResult::Affected(n) => println!("-- {n} row(s) affected"),
                    ExecResult::Ok => println!("-- ok"),
                }
            }
        }
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    }
}
