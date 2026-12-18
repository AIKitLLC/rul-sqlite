//! Fleet telemetry dogfood example (issue #84, integrations path 2).
//!
//! The dataset is a REAL extract, not synthetic data: the completed
//! GitHub Actions runs of AIKitLLC/rul-sqlite itself (the fleet's own
//! CI telemetry), pulled with `gh run list` on 2026-12-18 and
//! anonymised before commit — the extract keeps only workflow name,
//! triggering event, conclusion, whole-second duration, start date
//! and start hour (UTC). Run ids, actor, head SHA, branch and URLs
//! were stripped; nothing in the file identifies a person or a commit.
//! Regenerate with `extract.sh` in this directory.
//!
//! The extract is materialised into rulite and into a SQLite oracle
//! over the identical rows; the standard fleet questions are answered
//! on both engines and must be exact-equal before any timing prints.
//! Durations are whole seconds (integers), so f64 results are exact
//! in both engines.
//!
//! Run: `cargo run --release --manifest-path integrations/fleet-telemetry/Cargo.toml`

use rulite_sql::{ExecResult, SqlDb, Value};
use std::time::Instant;

const EXTRACT: &str = include_str!("../data/actions_extract_2026-12-18.csv");

/// Minimal CSV reader for this extract's shape: fields may be quoted
/// (one workflow name contains a comma); no embedded quotes/newlines.
fn parse_csv(text: &str) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    for line in text.lines() {
        if line.is_empty() {
            continue;
        }
        let mut fields = Vec::new();
        let mut cur = String::new();
        let mut quoted = false;
        for c in line.chars() {
            match (c, quoted) {
                ('"', true) => quoted = false,
                ('"', false) if cur.is_empty() => quoted = true,
                (',', false) => {
                    fields.push(std::mem::take(&mut cur));
                }
                _ => cur.push(c),
            }
        }
        fields.push(cur);
        rows.push(fields);
    }
    rows
}

fn setup_sql() -> (String, usize) {
    let rows = parse_csv(EXTRACT);
    assert_eq!(
        rows[0],
        ["workflow", "event", "conclusion", "duration_s", "started_date", "started_hour"]
            .iter()
            .map(|s| s.to_string())
            .collect::<Vec<_>>(),
        "extract header changed — regenerate and re-check the anonymisation"
    );
    let esc = |s: &str| s.replace('\'', "''");
    let mut values = Vec::with_capacity(rows.len() - 1);
    for (i, r) in rows[1..].iter().enumerate() {
        assert_eq!(r.len(), 6, "extract row {i} has {} fields", r.len());
        values.push(format!(
            "({i},'{}','{}','{}',{},'{}',{})",
            esc(&r[0]),
            esc(&r[1]),
            esc(&r[2]),
            r[3],
            esc(&r[4]),
            r[5]
        ));
    }
    let n = values.len();
    (
        format!(
            "CREATE TABLE ci_runs (id INTEGER, workflow TEXT, event TEXT, conclusion TEXT, \
             duration_s INTEGER, started_date TEXT, started_hour INTEGER);\n\
             INSERT INTO ci_runs VALUES {};\n",
            values.join(",")
        ),
        n,
    )
}

/// The standard fleet-telemetry questions: where the CI minutes go,
/// how reliable each workflow is, and when the fleet is busiest.
fn questions() -> Vec<(&'static str, &'static str)> {
    vec![
        (
            "Q1 runs and total duration by workflow",
            "SELECT workflow, COUNT(*), SUM(duration_s) FROM ci_runs \
             GROUP BY workflow ORDER BY workflow",
        ),
        (
            "Q2 runs by conclusion",
            "SELECT conclusion, COUNT(*), SUM(duration_s) FROM ci_runs \
             GROUP BY conclusion ORDER BY conclusion",
        ),
        (
            "Q3 failed runs by workflow",
            "SELECT workflow, COUNT(*) FROM ci_runs \
             WHERE conclusion = 'failure' GROUP BY workflow ORDER BY workflow",
        ),
        (
            "Q4 runs and total duration by event",
            "SELECT event, COUNT(*), SUM(duration_s) FROM ci_runs \
             GROUP BY event ORDER BY event",
        ),
        (
            "Q5 runs by day (fleet activity trend)",
            "SELECT started_date, COUNT(*), SUM(duration_s) FROM ci_runs \
             GROUP BY started_date ORDER BY started_date",
        ),
        (
            "Q6 slow runs (>= 300 s) by workflow",
            "SELECT workflow, COUNT(*), SUM(duration_s) FROM ci_runs \
             WHERE duration_s >= 300 GROUP BY workflow ORDER BY workflow",
        ),
    ]
}

fn rulite_rows(db: &mut SqlDb, sql: &str) -> Vec<Vec<Value>> {
    match db.execute(sql) {
        Ok(ExecResult::Rows(r)) => r,
        other => panic!("rulite failed on `{sql}`: {other:?}"),
    }
}

fn sqlite_rows(conn: &rusqlite::Connection, sql: &str) -> Vec<Vec<Value>> {
    let mut stmt = conn.prepare(sql).unwrap();
    let ncol = stmt.column_count();
    let rows = stmt
        .query_map([], |row| {
            let mut out = Vec::new();
            for i in 0..ncol {
                out.push(match row.get::<_, rusqlite::types::Value>(i)? {
                    rusqlite::types::Value::Integer(n) => Value::Num(n as f64),
                    rusqlite::types::Value::Real(x) => Value::Num(x),
                    rusqlite::types::Value::Text(t) => Value::Text(t),
                    rusqlite::types::Value::Null => Value::Null,
                    other => panic!("unexpected sqlite value {other:?}"),
                });
            }
            Ok(out)
        })
        .unwrap();
    rows.collect::<Result<Vec<_>, _>>().unwrap()
}

fn fmt_rows(rows: &[Vec<Value>]) -> String {
    rows.iter()
        .map(|r| {
            r.iter()
                .map(|v| match v {
                    Value::Num(n) => format!("{n:.0}"),
                    Value::Text(t) => t.clone(),
                    Value::Null => "NULL".to_string(),
                })
                .collect::<Vec<_>>()
                .join(" | ")
        })
        .collect::<Vec<_>>()
        .join("\n    ")
}

fn median_ms<F: FnMut()>(mut f: F, reps: usize) -> f64 {
    let mut times = Vec::with_capacity(reps);
    for _ in 0..reps {
        let t = Instant::now();
        f();
        times.push(t.elapsed().as_secs_f64() * 1000.0);
    }
    times.sort_by(|a, b| a.partial_cmp(b).unwrap());
    times[reps / 2]
}

fn main() {
    let (setup, n) = setup_sql();

    // Materialise the identical extract into both engines.
    let oracle = rusqlite::Connection::open_in_memory().unwrap();
    oracle.execute_batch(&setup).unwrap();
    let mut rulite = SqlDb::new();
    rulite.execute_script(&setup).expect("rulite setup");
    println!(
        "materialised ci_runs: {n} real completed GitHub Actions runs \
         (AIKitLLC/rul-sqlite, 2026-12-09 to 2026-12-18, anonymised extract) \
         into rulite + SQLite oracle"
    );

    let mut all_equal = true;
    let mut sqlite_wins = Vec::new();
    for (name, sql) in questions() {
        let r = rulite_rows(&mut rulite, sql);
        let s = sqlite_rows(&oracle, sql);
        // All 6 questions carry ORDER BY on the group key, so the
        // comparison is ordered and exact.
        let equal = r == s;
        all_equal &= equal;
        let t_rulite = median_ms(
            || {
                std::hint::black_box(rulite_rows(&mut rulite, sql));
            },
            15,
        );
        let t_sqlite = median_ms(
            || {
                std::hint::black_box(sqlite_rows(&oracle, sql));
            },
            15,
        );
        if t_sqlite < t_rulite {
            sqlite_wins.push(name);
        }
        println!("\n{name}: exact-equal = {equal}");
        println!("    {}", fmt_rows(&r));
        println!(
            "    median of 15: rulite {t_rulite:.3} ms · SQLite {t_sqlite:.3} ms \
             (this machine only — see docs/benchmark_protocol.md for claim scope)"
        );
    }

    // The acceptance asks where rulite loses, stated not hidden: at
    // 759 rows both engines are sub-millisecond and per-query setup
    // dominates, so the loser list is printed either way.
    if sqlite_wins.is_empty() {
        println!("\nSQLite wins: none of the 6 questions at this extract size");
    } else {
        println!("\nSQLite wins (median, this run): {}", sqlite_wins.join("; "));
    }

    assert!(all_equal, "FAIL: at least one answer differs from SQLite");
    println!("PASS: 6/6 answers exact-equal rulite vs SQLite oracle");
}
