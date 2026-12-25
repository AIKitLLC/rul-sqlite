//! Live execution roundtrip parity for `rulite_sql::render`:
//! creates SQLite tables using `render_table_ddl`, executes parameterized
//! SQL from `render_select_query(sql, RenderDialect::Sqlite)` against in-memory
//! `rusqlite`, and asserts bit-exact parity with `SqlDb::execute`.

use rulite_sql::{
    render_select_query, render_table_ddl, ExecResult, RenderDialect, RenderedSql, SqlDb, SqlError,
    Value,
};
use rusqlite::types::Value as SqliteValue;

const CITIES: [&str; 5] = ["Oslo", "Zürich", "", "New York", "Đà Nẵng"];
const STATUSES: [&str; 3] = ["paid", "unpaid", "pending"];
/// Largest exact integer magnitude in IEEE-754 `f64` (`2^53`).
const MAX_EXACT_INT_F64: f64 = 9_007_199_254_740_992.0;

fn setup_sql() -> String {
    let mut s = String::new();
    s.push_str("CREATE TABLE events (id INTEGER, category INTEGER, amount INTEGER, bucket INTEGER, city TEXT, status TEXT);\n");
    s.push_str("CREATE TABLE dim (k INTEGER, bonus INTEGER, label TEXT);\n");
    s.push_str("CREATE TABLE empty_t (id INTEGER, amount INTEGER, city TEXT);\n");

    let mut rows = Vec::new();
    for i in 0..40usize {
        rows.push(format!(
            "({},{},{},{},'{}','{}')",
            i,
            i % 4,
            (i * 37) % 900 + 10,
            i % 5,
            CITIES[i % 5],
            STATUSES[i % 3]
        ));
    }
    s.push_str(&format!("INSERT INTO events VALUES {};\n", rows.join(",")));
    s.push_str("INSERT INTO dim VALUES (0,10,'alpha'),(1,20,'beta'),(2,30,'gamma'),(3,40,'delta'),(4,50,'orphan');\n");
    s
}

fn to_sqlite_param(v: &Value) -> SqliteValue {
    match v {
        Value::Num(n) => {
            if n.is_finite()
                && n.fract() == 0.0
                && *n >= -MAX_EXACT_INT_F64
                && *n <= MAX_EXACT_INT_F64
            {
                SqliteValue::Integer(*n as i64)
            } else {
                SqliteValue::Real(*n)
            }
        }
        Value::Text(s) => SqliteValue::Text(s.clone()),
        Value::Null => SqliteValue::Null,
    }
}

fn exec_rendered_sqlite(conn: &rusqlite::Connection, rendered: &RenderedSql) -> Vec<Vec<Value>> {
    let mut stmt = conn.prepare(&rendered.sql).unwrap_or_else(|e| {
        panic!("sqlite prepare failed for `{}`: {e}", rendered.sql);
    });
    let ncol = stmt.column_count();
    let params: Vec<SqliteValue> = rendered.params.iter().map(to_sqlite_param).collect();
    let rows = stmt
        .query_map(rusqlite::params_from_iter(params.iter()), |row| {
            let mut out = Vec::with_capacity(ncol);
            for i in 0..ncol {
                out.push(match row.get::<_, SqliteValue>(i)? {
                    SqliteValue::Integer(n) => Value::Num(n as f64),
                    SqliteValue::Real(x) => Value::Num(x),
                    SqliteValue::Text(t) => Value::Text(t),
                    SqliteValue::Null => Value::Null,
                    other => panic!("unexpected sqlite value {other:?}"),
                });
            }
            Ok(out)
        })
        .unwrap_or_else(|e| panic!("sqlite query failed for `{}`: {e}", rendered.sql));
    rows.collect::<Result<Vec<_>, _>>().unwrap()
}

fn rulite_rows(db: &mut SqlDb, sql: &str) -> Vec<Vec<Value>> {
    match db.execute(sql) {
        Ok(ExecResult::Rows(r)) => r,
        other => panic!("rulite failed on `{sql}`: {other:?}"),
    }
}

fn canon(rows: &[Vec<Value>]) -> Vec<String> {
    let mut v: Vec<String> = rows
        .iter()
        .map(|r| {
            r.iter()
                .map(|x| match x {
                    Value::Num(n) => format!("N{n:?}"),
                    Value::Text(t) => format!("T{t}"),
                    Value::Null => "NULL".to_string(),
                })
                .collect::<Vec<_>>()
                .join(",")
        })
        .collect();
    v.sort();
    v
}

#[test]
fn rendered_ddl_and_select_roundtrip_matches_rulite_bit_exact() {
    let mut db = SqlDb::new();
    db.execute_script(&setup_sql()).unwrap();

    let conn = rusqlite::Connection::open_in_memory().unwrap();
    // Create every table in SQLite via render_table_ddl (not raw setup DDL).
    for name in db.table_names() {
        let table = db.table(&name).unwrap();
        let ddl = render_table_ddl(table, RenderDialect::Sqlite).unwrap();
        conn.execute(&ddl, []).unwrap();
    }
    // Load identical data rows into SQLite via parameterized INSERTs.
    for name in db.table_names() {
        let rows = rulite_rows(&mut db, &format!("SELECT * FROM \"{name}\""));
        if rows.is_empty() {
            continue;
        }
        let ncols = rows[0].len();
        let phs: Vec<String> = (1..=ncols).map(|i| format!("?{i}")).collect();
        let ins_sql = format!("INSERT INTO \"{name}\" VALUES ({})", phs.join(", "));
        let mut stmt = conn.prepare(&ins_sql).unwrap();
        for row in rows {
            let params: Vec<SqliteValue> = row.iter().map(to_sqlite_param).collect();
            stmt.execute(rusqlite::params_from_iter(params.iter()))
                .unwrap();
        }
    }

    let queries: &[(&str, bool)] = &[
        // Filters & comparisons
        ("SELECT id, amount FROM events WHERE amount > 400 ORDER BY id", true),
        ("SELECT id, amount FROM events WHERE amount >= 400 ORDER BY id", true),
        ("SELECT id, amount FROM events WHERE amount < 200 ORDER BY id", true),
        ("SELECT id, amount FROM events WHERE amount <= 200 ORDER BY id", true),
        ("SELECT id, amount FROM events WHERE amount = 410 ORDER BY id", true),
        ("SELECT id, amount FROM events WHERE amount != 410 ORDER BY id", true),
        ("SELECT id, amount FROM events WHERE 400 < amount ORDER BY id", true),
        ("SELECT id, city FROM events WHERE city = 'Đà Nẵng' ORDER BY id", true),
        ("SELECT id, city FROM events WHERE city = '' ORDER BY id", true),
        // IN & BETWEEN & AND
        ("SELECT id, category FROM events WHERE category IN (1, 3) ORDER BY id", true),
        ("SELECT id, city FROM events WHERE city IN ('Oslo', 'Zürich', 'Nowhere') ORDER BY id", true),
        ("SELECT COUNT(*) FROM events WHERE city IN ()", false),
        ("SELECT id, amount FROM events WHERE amount BETWEEN 200 AND 600 ORDER BY id", true),
        ("SELECT id, city FROM events WHERE city BETWEEN 'A' AND 'P' ORDER BY id", true),
        ("SELECT id, amount FROM events WHERE status = 'paid' AND city IN ('Oslo', 'New York') AND amount BETWEEN 50 AND 950 ORDER BY id", true),
        // Aggregates & COUNT(DISTINCT)
        ("SELECT COUNT(*), COUNT(amount), SUM(amount), MIN(amount), MAX(amount), AVG(amount) FROM events", false),
        ("SELECT COUNT(DISTINCT category), COUNT(DISTINCT city) FROM events", false),
        ("SELECT COUNT(*), SUM(amount), MIN(amount), MAX(amount), AVG(amount) FROM empty_t", false),
        ("SELECT MIN(city), MAX(city) FROM events WHERE amount > 999999", false),
        // GROUP BY
        ("SELECT category, COUNT(*), SUM(amount), MIN(amount), MAX(amount), AVG(amount) FROM events GROUP BY category ORDER BY category", true),
        ("SELECT category, status, COUNT(*) AS n, SUM(amount) AS total FROM events GROUP BY category, status ORDER BY total DESC, category ASC", true),
        ("SELECT category, COUNT(DISTINCT city) AS cities FROM events GROUP BY category ORDER BY category", true),
        // JOIN (single inner equi-join)
        ("SELECT e.category, d.label, COUNT(*) AS n, SUM(e.amount) AS s, SUM(d.bonus) AS b FROM events AS e INNER JOIN dim AS d ON e.category = d.k WHERE e.amount >= 200 GROUP BY e.category, d.label ORDER BY e.category", true),
        ("SELECT COUNT(*), SUM(events.amount), SUM(dim.bonus) FROM events JOIN dim ON events.category = dim.k", false),
        // DISTINCT, ORDER BY, LIMIT/OFFSET
        ("SELECT DISTINCT category FROM events ORDER BY category", true),
        ("SELECT DISTINCT city, status FROM events", false),
        ("SELECT id AS x, amount AS y FROM events ORDER BY y DESC, x ASC LIMIT 5 OFFSET 3", true),
        ("SELECT id FROM events ORDER BY 1 DESC LIMIT 4", true),
        ("SELECT id FROM events ORDER BY id LIMIT 5 OFFSET 38", true),
    ];

    for &(sql, ordered) in queries {
        let expected = rulite_rows(&mut db, sql);
        let rendered = render_select_query(sql, RenderDialect::Sqlite)
            .unwrap_or_else(|e| panic!("render failed for `{sql}`: {e}"));
        let actual = exec_rendered_sqlite(&conn, &rendered);
        if ordered {
            assert_eq!(
                actual, expected,
                "ordered mismatch for `{sql}` -> `{}`",
                rendered.sql
            );
        } else {
            assert_eq!(
                canon(&actual),
                canon(&expected),
                "unordered mismatch for `{sql}` -> `{}`",
                rendered.sql
            );
        }
    }
}

#[test]
fn live_sqlite_sqli_and_quoted_keyword_identifiers() {
    let mut db = SqlDb::new();
    db.execute("CREATE TABLE \"select\" (\"order\" INTEGER, \"group\" TEXT, \"a\"\"b\" TEXT)")
        .unwrap();
    let payload = "'; DROP TABLE \"select\"; --";
    let nul_str = "alpha\0beta";
    db.execute(
        "INSERT INTO \"select\" VALUES (1, '''; DROP TABLE \"select\"; --', 'it''s \\quoted'), (2, 'alpha\0beta', 'plain')",
    )
    .unwrap();

    let table = db.table("select").unwrap();
    let ddl = render_table_ddl(table, RenderDialect::Sqlite).unwrap();
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute(&ddl, []).unwrap();

    // Seed SQLite with the exact same rows via parameters.
    let mut ins = conn
        .prepare("INSERT INTO \"select\" VALUES (?1, ?2, ?3)")
        .unwrap();
    ins.execute(rusqlite::params![1i64, payload, "it's \\quoted"])
        .unwrap();
    ins.execute(rusqlite::params![2i64, nul_str, "plain"])
        .unwrap();

    // Execute SQLi payload lookup via render_select_query.
    let q = "SELECT \"order\", \"group\", \"a\"\"b\" FROM \"select\" WHERE \"group\" = '''; DROP TABLE \"select\"; --'";
    let rendered = render_select_query(q, RenderDialect::Sqlite).unwrap();
    assert!(!rendered.sql.contains("DROP TABLE"));
    assert_eq!(rendered.params, vec![Value::Text(payload.into())]);

    let actual = exec_rendered_sqlite(&conn, &rendered);
    let expected = rulite_rows(&mut db, q);
    assert_eq!(actual, expected);
    assert_eq!(actual.len(), 1);

    // Confirm the table still exists and holds both rows.
    let all_q =
        render_select_query("SELECT COUNT(*) FROM \"select\"", RenderDialect::Sqlite).unwrap();
    assert_eq!(
        exec_rendered_sqlite(&conn, &all_q),
        vec![vec![Value::Num(2.0)]]
    );

    // NUL byte inside string literal stays in params, never in SQL.
    let q_nul = "SELECT \"order\" FROM \"select\" WHERE \"group\" = 'alpha\0beta'";
    let rendered_nul = render_select_query(q_nul, RenderDialect::Sqlite).unwrap();
    assert!(!rendered_nul.sql.contains('\0'));
    assert_eq!(rendered_nul.params, vec![Value::Text(nul_str.into())]);
    // Note: SQLite's C layer truncates bound text only if embedded via C string;
    // rusqlite uses sqlite3_bind_text with explicit byte length.
    let rows_nul = exec_rendered_sqlite(&conn, &rendered_nul);
    assert_eq!(rows_nul, vec![vec![Value::Num(2.0)]]);

    // NUL byte in identifier must be rejected before SQL execution.
    assert!(matches!(
        render_select_query("SELECT \"a\0b\" FROM \"select\"", RenderDialect::Sqlite),
        Err(SqlError::Schema(_))
    ));
}
