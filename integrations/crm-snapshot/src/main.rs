//! CRM reporting snapshot example (issue #86, integrations path 6).
//!
//! A nexus-crm-shaped reporting projection — synthetic data only
//! (fixed-seed LCG; no real CRM data) — is built once from a
//! source-shaped SQLite database and materialised into rulite. The
//! source database is then re-opened READ-ONLY and acts as the
//! exact-equality oracle for the standard reporting aggregates.
//! The example asserts the source file is byte-identical before and
//! after the run, so the projection is provably read-only.
//!
//! Data convention follows the project: money is integer cents, so
//! f64 results are exact in both engines.
//!
//! Run: `cargo run --release --manifest-path integrations/crm-snapshot/Cargo.toml`

use rulite_sql::{ExecResult, SqlDb, Value};
use std::time::Instant;

const SEGMENTS: [&str; 4] = ["smb", "mid", "enterprise", "public"];
const REGIONS: [&str; 4] = ["north", "south", "east", "west"];
const STAGES: [&str; 5] = ["prospect", "qualified", "proposal", "won", "lost"];
const ROWS: usize = 3000;

/// Fixed-seed LCG (Numerical Recipes constants) — deterministic
/// synthetic CRM data, identical on every machine and run.
struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0 >> 33
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

fn setup_sql() -> String {
    let mut rng = Lcg(0x86_2026_1218);
    let mut rows = Vec::with_capacity(ROWS);
    for i in 0..ROWS {
        let segment = SEGMENTS[(rng.below(4)) as usize];
        let region = REGIONS[(rng.below(4)) as usize];
        let stage = STAGES[(rng.below(5)) as usize];
        let amount_cents = 1_000 + rng.below(499_000); // $10.00–$5,000.00, integer cents
        let close_month = 1 + rng.below(12);
        let seats = 1 + rng.below(200);
        rows.push(format!(
            "({i},'{segment}','{region}','{stage}',{amount_cents},{close_month},{seats})"
        ));
    }
    format!(
        "CREATE TABLE deal_report (id INTEGER, segment TEXT, region TEXT, stage TEXT, \
         amount_cents INTEGER, close_month INTEGER, seats INTEGER);\n\
         INSERT INTO deal_report VALUES {};\n",
        rows.join(",")
    )
}

/// The standard reporting questions for a CRM snapshot: won revenue
/// by segment and by region, open pipeline by stage, monthly won
/// trend, deal volume by segment, and overdue open deals by region.
fn questions() -> Vec<(&'static str, &'static str)> {
    vec![
        (
            "Q1 won revenue by segment",
            "SELECT segment, COUNT(*), SUM(amount_cents) FROM deal_report \
             WHERE stage = 'won' GROUP BY segment ORDER BY segment",
        ),
        (
            "Q2 open pipeline by stage",
            // Open stages = not won and not lost. Written with AND/!=
            // because the L3 subset composes WHERE with AND only
            // (no OR) — same set, stated in the engine's own terms.
            "SELECT stage, COUNT(*), SUM(amount_cents) FROM deal_report \
             WHERE stage != 'won' AND stage != 'lost' \
             GROUP BY stage ORDER BY stage",
        ),
        (
            "Q3 won revenue by region",
            "SELECT region, COUNT(*), SUM(amount_cents), SUM(seats) FROM deal_report \
             WHERE stage = 'won' GROUP BY region ORDER BY region",
        ),
        (
            "Q4 monthly won revenue trend",
            "SELECT close_month, SUM(amount_cents), COUNT(*) FROM deal_report \
             WHERE stage = 'won' GROUP BY close_month ORDER BY close_month",
        ),
        (
            "Q5 deal volume by segment (all stages)",
            "SELECT segment, COUNT(*), SUM(seats) FROM deal_report \
             GROUP BY segment ORDER BY segment",
        ),
        (
            "Q6 overdue open deals by region (close_month < 7, not won/lost)",
            "SELECT region, COUNT(*), SUM(amount_cents) FROM deal_report \
             WHERE close_month < 7 AND stage != 'won' AND stage != 'lost' \
             GROUP BY region ORDER BY region",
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

/// FNV-1a hash of the source DB file — used to prove the example
/// never writes to the source-shaped database.
fn file_hash(path: &std::path::Path) -> u64 {
    let bytes = std::fs::read(path).unwrap();
    let mut h: u64 = 0xcbf29ce484222325;
    for b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

fn main() {
    let setup = setup_sql();

    // 1) Build the source-shaped SQLite database on disk, then close it.
    let src_path = std::env::temp_dir().join("rulite_crm_snapshot_source.db");
    let _ = std::fs::remove_file(&src_path);
    {
        let conn = rusqlite::Connection::open(&src_path).unwrap();
        conn.execute_batch(&setup).unwrap();
    }
    let hash_before = file_hash(&src_path);

    // 2) Re-open the source READ-ONLY: it is the oracle, never a target.
    let oracle = rusqlite::Connection::open_with_flags(
        &src_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();

    // 3) Materialise the same projection into rulite.
    let mut rulite = SqlDb::new();
    rulite.execute_script(&setup).expect("rulite setup");
    println!(
        "materialised deal_report: {ROWS} synthetic rows into rulite; \
         source SQLite DB opened read-only as oracle"
    );

    let mut all_equal = true;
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
        println!("\n{name}: exact-equal = {equal}");
        println!("    {}", fmt_rows(&r));
        println!(
            "    median of 15: rulite {t_rulite:.3} ms · SQLite {t_sqlite:.3} ms \
             (this machine only — see docs/benchmark_protocol.md for claim scope)"
        );
    }

    // 4) Read-only proof: source file bytes unchanged by the whole run.
    drop(oracle);
    let hash_after = file_hash(&src_path);
    assert_eq!(
        hash_before, hash_after,
        "FAIL: source database changed during the run — projection is not read-only"
    );
    println!("\nread-only proof: source DB file hash unchanged ({hash_before:#x})");
    let _ = std::fs::remove_file(&src_path);

    assert!(all_equal, "FAIL: at least one answer differs from SQLite");
    println!("PASS: 6/6 answers exact-equal rulite vs read-only SQLite oracle");
}
