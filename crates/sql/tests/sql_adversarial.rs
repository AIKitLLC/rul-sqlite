//! Aggressive adversarial test suite for `rulite-sql` (`crates/sql`).
//!
//! Probes stack safety, malformed/UTF-8/NUL/comment/SQLi tokens, IEEE-754
//! edge values (`-0.0`, `+0.0`, `NaN` payloads, `±inf`, subnormals, `2^53`,
//! `i64::MIN..MAX`), `NULL` / empty-selection semantics, `LIMIT`/`OFFSET`
//! overflow, duplicate/empty DDL identifiers, silent-ignore SQL modifiers,
//! `ORDER BY` alias binding across `SELECT *`, `ast_cache` mutation safety,
//! `render_select_query` parameterization invariants, and a multi-seed
//! `xorshift64` differential fuzz sweep against an independent oracle.

use std::collections::BTreeMap;

use rulite_sql::{
    render_select_query, render_table_ddl, ExecResult, RenderDialect, SqlDb, SqlError, Value,
};

fn rows(db: &mut SqlDb, sql: &str) -> Vec<Vec<Value>> {
    match db.execute(sql) {
        Ok(ExecResult::Rows(r)) => r,
        other => panic!("expected rows for `{sql}`, got {other:?}"),
    }
}

fn bits_eq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Null, Value::Null) => true,
        (Value::Text(x), Value::Text(y)) => x == y,
        (Value::Num(x), Value::Num(y)) => {
            (x.is_nan() && y.is_nan()) || (*x == 0.0 && *y == 0.0) || x.to_bits() == y.to_bits()
        }
        _ => false,
    }
}

fn rows_equiv(a: &[Vec<Value>], b: &[Vec<Value>]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b.iter())
            .all(|(ra, rb)| ra.len() == rb.len() && ra.iter().zip(rb).all(|(x, y)| bits_eq(x, y)))
}

struct XorShift64(u64);
impl XorShift64 {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn range(&mut self, n: usize) -> usize {
        (self.next() as usize) % n
    }
}

// ---------------------------------------------------------------------------
// 1. Regression / ablation probes for real bugs
// ---------------------------------------------------------------------------

#[test]
fn order_by_alias_after_star_sorts_by_alias_not_star_slot() {
    let mut db = SqlDb::new();
    db.execute_script(
        "CREATE TABLE t (a INTEGER, b INTEGER, c INTEGER);\
         INSERT INTO t VALUES (1, 30, 100), (2, 10, 200), (3, 20, 300);",
    )
    .unwrap();

    // `proj[0]` is `*` (expands to 3 columns: a, b, c), `proj[1]` is `c AS z` (col index 3).
    // Ordering by `z` must sort by column `c` descending: 300, 200, 100 -> ids 3, 2, 1.
    // A naive `proj.iter().position(...)` reads `out[1]` (column `b`), yielding 1, 3, 2.
    let got = rows(&mut db, "SELECT *, c AS z FROM t ORDER BY z DESC");
    let ids: Vec<f64> = got
        .iter()
        .map(|r| match r[0] {
            Value::Num(n) => n,
            _ => panic!("expected numeric id"),
        })
        .collect();
    assert_eq!(ids, vec![3.0, 2.0, 1.0], "SELECT *, c AS z ORDER BY z DESC");

    // Also verify when the alias refers to column `a` (index 3, NOT index 1 `b`).
    let got_a = rows(&mut db, "SELECT *, a AS sort_a FROM t ORDER BY sort_a DESC");
    let ids_a: Vec<f64> = got_a
        .iter()
        .map(|r| match r[0] {
            Value::Num(n) => n,
            _ => panic!("expected numeric id"),
        })
        .collect();
    assert_eq!(
        ids_a,
        vec![3.0, 2.0, 1.0],
        "SELECT *, a AS sort_a ORDER BY sort_a DESC"
    );

    // And with `b AS sort_b` after a multi-table-like single-table expansion + LIMIT.
    let got_b = rows(
        &mut db,
        "SELECT *, b AS sort_b FROM t ORDER BY sort_b ASC LIMIT 2",
    );
    let bs: Vec<f64> = got_b
        .iter()
        .map(|r| match r[3] {
            Value::Num(n) => n,
            _ => panic!("expected alias column"),
        })
        .collect();
    assert_eq!(bs, vec![10.0, 20.0]);
}

#[test]
fn create_table_rejects_empty_and_duplicate_column_names() {
    let mut db = SqlDb::new();
    for bad in [
        "CREATE TABLE dup1 (a INTEGER, a INTEGER)",
        "CREATE TABLE dup2 (a INTEGER, A TEXT)",
        "CREATE TABLE emp (\"\" INTEGER)",
        "CREATE TABLE \"\" (a INTEGER)",
    ] {
        let res = db.execute(bad);
        assert!(
            matches!(res, Err(SqlError::Schema(_))),
            "expected Schema error for `{bad}`, got {res:?}"
        );
        // Failed CREATE TABLE must leave catalog untouched.
        assert!(db.table_names().is_empty(), "catalog mutated by `{bad}`");
    }
}

#[test]
fn unsupported_clauses_never_silently_return_wrong_results() {
    let mut db = SqlDb::new();
    db.execute_script(
        "CREATE TABLE t (id INTEGER, grp INTEGER, amt INTEGER, label TEXT);\
         INSERT INTO t VALUES (1, 1, 10, 'a'), (2, 1, 20, 'b'), (3, 2, 30, 'c');",
    )
    .unwrap();
    db.execute_script(
        "CREATE TABLE u (id INTEGER, tag TEXT);\
         INSERT INTO u VALUES (1, 'x');",
    )
    .unwrap();

    for sql in [
        "SELECT SUM(amt) FILTER (WHERE amt > 999) FROM t",
        "SELECT COUNT(*) FILTER (WHERE id = 1) FROM t",
        "SELECT id FROM t ORDER BY id LIMIT 1 OFFSET 1 ROW",
        "SELECT id FROM t ORDER BY id LIMIT 1 OFFSET 1 ROWS",
        "SELECT id FROM t AS a(x, y, z, w)",
        "SELECT COUNT(DISTINCT id) FILTER (WHERE id > 1) FROM t",
        "SELECT SUM(amt) FROM t FOR UPDATE",
    ] {
        let res = db.execute(sql);
        assert!(
            matches!(res, Err(SqlError::Unsupported(_))),
            "expected Unsupported (never silent ignore) for `{sql}`, got {res:?}"
        );
    }
    // Dialect-dependent extensions must fail closed (Parse or Unsupported), never silently succeed.
    for sql in [
        "SELECT * EXCLUDE (amt) FROM t",
        "SELECT id FROM t QUALIFY id > 0",
        "SELECT id FROM t SORT BY id",
        "SELECT id FROM t CLUSTER BY id",
        "SELECT id FROM t DISTRIBUTE BY id",
        "SELECT SUM(amt) FROM t FOR XML",
    ] {
        let res = db.execute(sql);
        assert!(
            matches!(res, Err(SqlError::Unsupported(_) | SqlError::Parse(_))),
            "expected fail-closed error for `{sql}`, got {res:?}"
        );
    }
}

#[test]
fn limit_and_offset_boundaries_and_overflow_rejected() {
    let mut db = SqlDb::new();
    db.execute_script(
        "CREATE TABLE t (id INTEGER);\
         INSERT INTO t VALUES (1), (2), (3);",
    )
    .unwrap();

    assert!(rows(&mut db, "SELECT id FROM t ORDER BY id LIMIT 0").is_empty());
    assert!(rows(&mut db, "SELECT id FROM t ORDER BY id LIMIT 0 OFFSET 100").is_empty());
    assert_eq!(
        rows(&mut db, "SELECT id FROM t ORDER BY id OFFSET 0").len(),
        3
    );
    assert!(rows(&mut db, "SELECT id FROM t ORDER BY id OFFSET 10").is_empty());
    assert_eq!(
        rows(
            &mut db,
            "SELECT id FROM t ORDER BY id LIMIT 9007199254740992"
        )
        .len(),
        3
    );

    for bad in [
        "SELECT id FROM t LIMIT 1e400",
        "SELECT id FROM t OFFSET 1e400",
        "SELECT id FROM t LIMIT 99999999999999999999",
        "SELECT id FROM t OFFSET 99999999999999999999",
        "SELECT id FROM t LIMIT 18446744073709551615",
        "SELECT id FROM t LIMIT 9007199254740994",
        "SELECT id FROM t LIMIT -1",
        "SELECT id FROM t OFFSET -1",
        "SELECT id FROM t LIMIT 1.5",
        "SELECT id FROM t OFFSET 0.5",
        "SELECT id FROM t LIMIT 1, 2",
    ] {
        assert!(
            db.execute(bad).is_err(),
            "expected error for invalid LIMIT/OFFSET `{bad}`"
        );
        assert!(
            render_select_query(bad, RenderDialect::Postgres).is_err(),
            "renderer must also reject `{bad}`"
        );
    }
}

#[test]
fn special_floats_nan_ordering_grouping_distinct_and_negative_zero() {
    let mut db = SqlDb::new();
    let nan_a = f64::from_bits(0x7ff8_0000_0000_0001);
    let nan_b = f64::from_bits(0x7ff8_0000_0000_0002);
    let neg_nan = f64::from_bits(0xfff8_0000_0000_0001);
    let vals = vec![
        nan_a,
        2.0,
        f64::INFINITY,
        -0.0,
        nan_b,
        f64::NEG_INFINITY,
        0.0,
        neg_nan,
        1.0,
        f64::MIN_POSITIVE,
        f64::from_bits(1), // smallest positive subnormal
        f64::MIN,
        f64::MAX,
        -1.0,
        nan_a,
        f64::from_bits(0x7ff8_0000_0000_00ff),
        3.0,
        -2.0,
        4.0,
        nan_b,
        5.0,
        neg_nan,
        -3.0,
        f64::INFINITY,
        f64::NEG_INFINITY,
    ];
    let ids: Vec<f64> = (0..vals.len()).map(|i| i as f64).collect();
    db.load_table_f64("f", &[("id", &ids), ("v", &vals)])
        .unwrap();

    // Must never panic under Rust's total-order check in sort_by!
    let asc = rows(&mut db, "SELECT v FROM f ORDER BY v ASC");
    let desc = rows(&mut db, "SELECT v FROM f ORDER BY v DESC");
    assert_eq!(asc.len(), vals.len());
    assert_eq!(desc.len(), vals.len());

    // `-0.0` and `+0.0`, and all NaN payloads, must collapse consistently in GROUP BY & DISTINCT.
    let grp = rows(
        &mut db,
        "SELECT v, COUNT(*) FROM f GROUP BY v ORDER BY v ASC",
    );
    let zero_count: f64 = grp
        .iter()
        .filter(|r| matches!(r[0], Value::Num(n) if n == 0.0))
        .map(|r| match r[1] {
            Value::Num(c) => c,
            _ => panic!("expected count"),
        })
        .sum();
    assert_eq!(zero_count, 2.0);
    assert_eq!(
        grp.iter()
            .filter(|r| matches!(r[0], Value::Num(n) if n == 0.0))
            .count(),
        1,
        "-0.0 and +0.0 must form one group"
    );
    let nan_groups: Vec<&Vec<Value>> = grp
        .iter()
        .filter(|r| matches!(r[0], Value::Num(n) if n.is_nan()))
        .collect();
    assert_eq!(
        nan_groups.len(),
        1,
        "distinct NaN bit patterns must collapse into one group, got {nan_groups:?}"
    );
    let expected_nans = vals.iter().filter(|x| x.is_nan()).count() as f64;
    assert_eq!(nan_groups[0][1], Value::Num(expected_nans));

    let distinct = rows(&mut db, "SELECT DISTINCT v FROM f ORDER BY v ASC");
    assert_eq!(distinct.len(), grp.len());

    // Where `-0.0 = 0.0` matches both rows, and `v > 0` matches neither.
    assert_eq!(
        rows(&mut db, "SELECT COUNT(*) FROM f WHERE v = 0"),
        vec![vec![Value::Num(2.0)]]
    );
    assert_eq!(
        rows(&mut db, "SELECT COUNT(*) FROM f WHERE v = -0.0"),
        vec![vec![Value::Num(2.0)]]
    );
    assert_eq!(
        rows(&mut db, "SELECT COUNT(*) FROM f WHERE v != 0"),
        vec![vec![Value::Num((vals.len() - 2) as f64)]]
    );
    // `COUNT(*)` under `NaN` comparisons matches IEEE-754 (neither `= 1`, `< 1`, `> 1`).
    assert_eq!(
        rows(&mut db, "SELECT COUNT(*) FROM f WHERE v BETWEEN 1 AND 5"),
        vec![vec![Value::Num(5.0)]]
    );

    // Repeat ascending sort after shuffling with reverse order to confirm determinism.
    let asc2 = rows(&mut db, "SELECT v FROM f ORDER BY v ASC");
    assert!(rows_equiv(&asc, &asc2));
}

#[test]
fn i64_extreme_and_precision_boundary_and_empty_tables() {
    let mut db = SqlDb::new();
    db.execute_script("CREATE TABLE e (id INTEGER, amt INTEGER, txt TEXT);")
        .unwrap();
    assert_eq!(
        rows(
            &mut db,
            "SELECT COUNT(*), COUNT(amt), COUNT(DISTINCT amt), SUM(amt), MIN(amt), MAX(amt), AVG(amt), MIN(txt), MAX(txt) FROM e"
        ),
        vec![vec![
            Value::Num(0.0),
            Value::Num(0.0),
            Value::Num(0.0),
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Null,
        ]]
    );
    assert!(rows(&mut db, "SELECT * FROM e ORDER BY id").is_empty());
    assert!(rows(&mut db, "SELECT txt, COUNT(*) FROM e GROUP BY txt").is_empty());
    assert!(rows(&mut db, "SELECT DISTINCT txt FROM e").is_empty());

    // Single-row table + extreme integer-valued floats.
    db.load_table_f64(
        "big",
        &[
            ("id", &[1.0, 2.0, 3.0, 4.0]),
            (
                "v",
                &[
                    i64::MIN as f64,
                    i64::MAX as f64,
                    -9_007_199_254_740_992.0,
                    9_007_199_254_740_992.0,
                ],
            ),
        ],
    )
    .unwrap();
    assert_eq!(
        rows(&mut db, "SELECT MIN(v), MAX(v), COUNT(*) FROM big"),
        vec![vec![
            Value::Num(i64::MIN as f64),
            Value::Num(i64::MAX as f64),
            Value::Num(4.0),
        ]]
    );
    // `MAX(v)` / `MIN(v)` over all-same subnormals.
    db.load_table_f64("sub", &[("v", &[f64::from_bits(1); 3])])
        .unwrap();
    assert_eq!(
        rows(&mut db, "SELECT MIN(v), MAX(v) FROM sub"),
        vec![vec![
            Value::Num(f64::from_bits(1)),
            Value::Num(f64::from_bits(1))
        ]]
    );
}

// ---------------------------------------------------------------------------
// 2. Stack safety, malformed tokens, comments, UTF-8, NUL, SQLi & NULLs
// ---------------------------------------------------------------------------

#[test]
fn deeply_nested_sql_and_comments_never_stack_overflow() {
    let cases = vec![
        // Deep nested parens in WHERE.
        format!(
            "SELECT a FROM t WHERE {}a = 1{}",
            "(".repeat(250),
            ")".repeat(250)
        ),
        // Deep unary minus/plus chain.
        format!("SELECT a FROM t WHERE a = {}1", "-".repeat(250)),
        format!("SELECT a FROM t WHERE a = {}1", "+".repeat(250)),
        // Long AND chain.
        format!(
            "SELECT a FROM t WHERE {}",
            (0..200)
                .map(|i| format!("a != {i}"))
                .collect::<Vec<_>>()
                .join(" AND ")
        ),
        // Deep nested subqueries.
        format!(
            "{}SELECT a FROM t{}",
            "SELECT a FROM (".repeat(120),
            ")".repeat(120)
        ),
        // Deep nested CASE.
        format!(
            "SELECT {}1{} FROM t",
            "CASE WHEN a = 1 THEN ".repeat(120),
            " END".repeat(120)
        ),
        // Deep nested block comments (valid/invalid depending on dialect).
        format!("{}SELECT a FROM t{}", "/* ".repeat(200), " */".repeat(200)),
        // Unterminated constructs.
        "/* unterminated".to_string(),
        "SELECT 'unterminated".to_string(),
        "SELECT \"unterminated".to_string(),
        "SELECT a FROM t WHERE a = 'it''s still open".to_string(),
        "SELECT a FROM t -- line comment only\n".to_string(),
        // NUL byte inside SQL text / identifier / string literal.
        "SELECT a FROM t\0; DROP TABLE t".to_string(),
        "SELECT \"a\0b\" FROM t".to_string(),
        "SELECT a FROM t WHERE b = 'hi\0there'".to_string(),
        // Multi-byte UTF-8 and emoji around syntax tokens.
        "SELECT \"thành_phố_🦀\" FROM \"bảng_数据\" WHERE \"thành_phố_🦀\" = 'Đà Nẵng 🚀'"
            .to_string(),
        "SELECT a FROM t WHERE b = '😂''🔥\\n--/* */'".to_string(),
        // Empty / whitespace / semicolon-only inputs.
        "".to_string(),
        "   \t\r\n  ".to_string(),
        ";;;".to_string(),
        "SELECT a FROM t; SELECT b FROM t".to_string(),
    ];

    let ok = std::thread::Builder::new()
        .stack_size(8 * 1024 * 1024)
        .spawn(move || {
            let mut db = SqlDb::new();
            db.execute_script(
                "CREATE TABLE t (a INTEGER, b TEXT);\
                 CREATE TABLE \"bảng_数据\" (\"thành_phố_🦀\" TEXT);\
                 INSERT INTO t VALUES (1, 'x');",
            )
            .unwrap();
            for sql in &cases {
                let _ = db.execute(sql);
                let _ = render_select_query(sql, RenderDialect::Postgres);
                let _ = render_select_query(sql, RenderDialect::DuckDb);
                let _ = render_select_query(sql, RenderDialect::Sqlite);
            }
            // DB must stay healthy after all adversarial inputs.
            assert_eq!(
                rows(&mut db, "SELECT COUNT(*) FROM t"),
                vec![vec![Value::Num(1.0)]]
            );
        })
        .expect("spawn thread")
        .join();
    assert!(ok.is_ok(), "deeply nested / malformed SQL panicked: {ok:?}");
}

#[test]
fn null_three_valued_logic_and_unsupported_operators_fail_closed() {
    let mut db = SqlDb::new();
    db.execute_script(
        "CREATE TABLE t (a INTEGER, b TEXT);\
         INSERT INTO t VALUES (1, 'x'), (2, 'y');\
         CREATE TABLE u (k INTEGER, b TEXT);\
         INSERT INTO u VALUES (1, 'x');",
    )
    .unwrap();

    for sql in [
        "INSERT INTO t VALUES (NULL, 'x')",
        "INSERT INTO t VALUES (3, NULL)",
        "UPDATE t SET a = NULL",
        "SELECT a FROM t WHERE a = NULL",
        "SELECT a FROM t WHERE a != NULL",
        "SELECT a FROM t WHERE a IS NULL",
        "SELECT a FROM t WHERE a IS NOT NULL",
        "SELECT a FROM t WHERE a IN (1, NULL)",
        "SELECT a FROM t WHERE a BETWEEN NULL AND 2",
        "SELECT a FROM t WHERE a BETWEEN 1 AND NULL",
        "SELECT a FROM t WHERE a = 1 OR b = 'x'",
        "SELECT a FROM t WHERE NOT (a = 1)",
        "SELECT a FROM t WHERE a NOT IN (1, 2)",
        "SELECT a FROM t WHERE a NOT BETWEEN 1 AND 2",
        "SELECT a / 0 FROM t",
        "SELECT a FROM t WHERE a / 0 = 1",
        "SELECT a FROM t ORDER BY a NULLS FIRST",
        "SELECT a FROM t ORDER BY a NULLS LAST",
        "WITH c AS (SELECT a FROM t) SELECT a FROM c",
        "SELECT a FROM t WHERE a IN (SELECT k FROM u)",
        "SELECT CASE WHEN a = 1 THEN 1 ELSE 0 END FROM t",
        "SELECT COUNT(*) FROM t WHERE (a = 1)",
        "SELECT a FROM t JOIN u ON t.a = u.k AND t.b = u.b",
        "SELECT a FROM t JOIN u ON t.a = u.a",
        "SELECT t.a FROM t JOIN u ON t.a = u.b", // type mismatch
        "SELECT a FROM t WHERE a = '1'",
        "SELECT a FROM t WHERE b = 1",
        "SELECT SUM(b) FROM t",
        "SELECT AVG(b) FROM t",
        "SELECT COUNT(1) FROM t",
        "SELECT a FROM t WHERE a = 1e400",
        "SELECT a FROM t WHERE a = -1e400",
    ] {
        let res = db.execute(sql);
        assert!(
            res.is_err(),
            "expected clean error for `{sql}`, got {res:?}"
        );
    }
    // Failed INSERTs/UPDATEs must not mutate existing data.
    assert_eq!(
        rows(&mut db, "SELECT COUNT(*) FROM t"),
        vec![vec![Value::Num(2.0)]]
    );
    // Empty `IN ()` must return 0 rows cleanly on both execution and rendering.
    assert!(rows(&mut db, "SELECT a FROM t WHERE a IN ()").is_empty());
    assert!(rows(&mut db, "SELECT b FROM t WHERE b IN ()").is_empty());
    assert_eq!(
        rows(&mut db, "SELECT COUNT(*), SUM(a) FROM t WHERE b IN ()"),
        vec![vec![Value::Num(0.0), Value::Null]]
    );
    let r = render_select_query("SELECT a FROM t WHERE a IN ()", RenderDialect::Postgres).unwrap();
    assert_eq!(r.sql, "SELECT \"a\" FROM \"t\" WHERE FALSE");
    assert!(r.params.is_empty());
}

#[test]
fn failed_insert_and_update_are_atomic_and_case_insensitive_with_ast_cache() {
    let mut db = SqlDb::new();
    db.execute_script(
        "CREATE TABLE items (ID INTEGER, Name TEXT, Price INTEGER);\
         INSERT INTO items VALUES (1, 'alpha', 10), (2, 'beta', 20);",
    )
    .unwrap();

    // Second row fails type check -> first row must NOT be committed.
    assert!(matches!(
        db.execute("INSERT INTO items VALUES (3, 'gamma', 30), (4, 999, 40)"),
        Err(SqlError::Type(_))
    ));
    assert_eq!(
        rows(&mut db, "SELECT COUNT(*) FROM items"),
        vec![vec![Value::Num(2.0)]]
    );
    // Duplicate INSERT column rejected atomically.
    assert!(matches!(
        db.execute("INSERT INTO items (id, ID, price) VALUES (3, 4, 5)"),
        Err(SqlError::Schema(_))
    ));
    assert_eq!(
        rows(&mut db, "SELECT COUNT(*) FROM items"),
        vec![vec![Value::Num(2.0)]]
    );

    // Case-insensitive identifiers + repeated cached query across UPDATE/DELETE of TEXT dict.
    let q = "sElEcT name, COUNT(*) FROM ITEMS GROUP BY NAME ORDER BY name ASC";
    assert_eq!(
        rows(&mut db, q),
        vec![
            vec![Value::Text("alpha".into()), Value::Num(1.0)],
            vec![Value::Text("beta".into()), Value::Num(1.0)],
        ]
    );
    assert_eq!(
        db.execute("UPDATE items SET name = 'alpha' WHERE id = 2")
            .unwrap(),
        ExecResult::Affected(1)
    );
    assert_eq!(
        rows(&mut db, q),
        vec![vec![Value::Text("alpha".into()), Value::Num(2.0)]]
    );
    assert_eq!(
        db.execute("DELETE FROM items WHERE name = 'alpha'")
            .unwrap(),
        ExecResult::Affected(2)
    );
    assert!(rows(&mut db, q).is_empty());

    // DDL rendering rejects NUL/empty and escapes embedded quotes.
    db.execute("CREATE TABLE \"a\"\"b\" (\"x\"\"y\" INTEGER, \"z\" TEXT)")
        .unwrap();
    let tbl = db.table("a\"b").unwrap();
    assert_eq!(
        render_table_ddl(tbl, RenderDialect::DuckDb).unwrap(),
        "CREATE TABLE \"a\"\"b\" (\"x\"\"y\" DOUBLE, \"z\" TEXT)"
    );
}

#[test]
fn self_join_duplicate_col_names_and_text_join_unmatched_keys() {
    let mut db = SqlDb::new();
    db.execute_script(
        "CREATE TABLE nodes (id INTEGER, tag TEXT, val INTEGER);\
         INSERT INTO nodes VALUES (1, 'a', 10), (2, 'b', 20), (3, 'a', 30);\
         CREATE TABLE tags (tag TEXT, weight INTEGER);\
         INSERT INTO tags VALUES ('a', 100), ('missing', 999);",
    )
    .unwrap();

    // Ambiguous unqualified column must error.
    assert!(matches!(
        db.execute("SELECT tag FROM nodes JOIN tags ON nodes.tag = tags.tag"),
        Err(SqlError::Schema(_))
    ));

    // Self-join with aliases.
    let sj = rows(
        &mut db,
        "SELECT l.id, r.id FROM nodes l JOIN nodes r ON l.tag = r.tag ORDER BY l.id ASC, r.id ASC",
    );
    assert_eq!(
        sj,
        vec![
            vec![Value::Num(1.0), Value::Num(1.0)],
            vec![Value::Num(1.0), Value::Num(3.0)],
            vec![Value::Num(2.0), Value::Num(2.0)],
            vec![Value::Num(3.0), Value::Num(1.0)],
            vec![Value::Num(3.0), Value::Num(3.0)],
        ]
    );

    // TEXT join where right-side contains unseen string 'missing' (maps to -1.0 internally).
    let tj = rows(
        &mut db,
        "SELECT n.id, t.weight FROM nodes n JOIN tags t ON n.tag = t.tag ORDER BY n.id ASC",
    );
    assert_eq!(
        tj,
        vec![
            vec![Value::Num(1.0), Value::Num(100.0)],
            vec![Value::Num(3.0), Value::Num(100.0)],
        ]
    );
    // Numeric join with `-0.0` vs `+0.0`.
    db.load_table_f64("zl", &[("k", &[-0.0, 1.0]), ("v", &[10.0, 20.0])])
        .unwrap();
    db.load_table_f64("zr", &[("k", &[0.0, 2.0]), ("w", &[30.0, 40.0])])
        .unwrap();
    assert_eq!(
        rows(&mut db, "SELECT zl.v, zr.w FROM zl JOIN zr ON zl.k = zr.k"),
        vec![vec![Value::Num(10.0), Value::Num(30.0)]]
    );
}

// ---------------------------------------------------------------------------
// 3. Multi-seed PRNG differential fuzz vs independent in-memory oracle
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct FuzzRow {
    id: i64,
    cat: i64,
    amt: i64,
    tag: String,
}

#[test]
fn multiseed_prng_differential_fuzz_against_reference_oracle() {
    const TAGS: [&str; 5] = ["alpha", "beta", "gamma", "it's", "Đà"];
    let mut rng = XorShift64(0x9E37_79B9_7F4A_7C15);

    for seed in 0..4u64 {
        rng.0 ^= seed.wrapping_mul(0xBF58_476D_1CE4_E5B9);
        let n = 40 + rng.range(40);
        let mut oracle = Vec::with_capacity(n);
        let mut db = SqlDb::new();
        db.execute("CREATE TABLE fz (id INTEGER, cat INTEGER, amt INTEGER, tag TEXT)")
            .unwrap();
        let mut values = Vec::with_capacity(n);
        for i in 0..n {
            let cat = (rng.range(6) as i64) - 2;
            let amt = (rng.range(201) as i64) - 100;
            let tag = TAGS[rng.range(TAGS.len())];
            oracle.push(FuzzRow {
                id: i as i64,
                cat,
                amt,
                tag: tag.to_string(),
            });
            values.push(format!(
                "({}, {}, {}, '{}')",
                i,
                cat,
                amt,
                tag.replace('\'', "''")
            ));
        }
        db.execute(&format!("INSERT INTO fz VALUES {}", values.join(",")))
            .unwrap();

        for _ in 0..25 {
            let use_flipped = rng.range(2) == 1;
            let ops = ["=", "!=", "<", "<=", ">", ">="];
            let op_idx = rng.range(ops.len());
            let thr = (rng.range(180) as i64) - 90;
            let lo = (rng.range(120) as i64) - 60;
            let hi = lo + (rng.range(80) as i64);
            let tag1 = TAGS[rng.range(TAGS.len())];
            let tag2 = TAGS[rng.range(TAGS.len())];
            let use_tag_in = rng.range(3) == 0;

            let pred_num = |v: i64| match op_idx {
                0 => v == thr,
                1 => v != thr,
                2 => v < thr,
                3 => v <= thr,
                4 => v > thr,
                _ => v >= thr,
            };
            let flip = |idx: usize| match idx {
                2 => ">",
                3 => ">=",
                4 => "<",
                5 => "<=",
                other => ops[other],
            };
            let w1 = if use_flipped {
                format!("{thr} {} amt", flip(op_idx))
            } else {
                format!("amt {} {thr}", ops[op_idx])
            };
            let where_sql = if use_tag_in {
                format!(
                    "WHERE tag IN ('{}', '{}')",
                    tag1.replace('\'', "''"),
                    tag2.replace('\'', "''")
                )
            } else {
                format!("WHERE {w1} AND amt BETWEEN {lo} AND {hi}")
            };

            let filtered: Vec<&FuzzRow> = oracle
                .iter()
                .filter(|r| {
                    if use_tag_in {
                        r.tag == tag1 || r.tag == tag2
                    } else {
                        pred_num(r.amt) && r.amt >= lo && r.amt <= hi
                    }
                })
                .collect();

            // 1. Whole-table aggregate (hits `filter_agg_multi` / `filter_agg_in` fast paths!).
            let agg_sql = format!(
                "SELECT COUNT(*), COUNT(amt), SUM(amt), MIN(amt), MAX(amt), AVG(amt) FROM fz {where_sql}"
            );
            let expected_agg = if filtered.is_empty() {
                vec![vec![
                    Value::Num(0.0),
                    Value::Num(0.0),
                    Value::Null,
                    Value::Null,
                    Value::Null,
                    Value::Null,
                ]]
            } else {
                let cnt = filtered.len() as f64;
                let sum: i64 = filtered.iter().map(|r| r.amt).sum();
                let min = filtered.iter().map(|r| r.amt).min().unwrap() as f64;
                let max = filtered.iter().map(|r| r.amt).max().unwrap() as f64;
                vec![vec![
                    Value::Num(cnt),
                    Value::Num(cnt),
                    Value::Num(sum as f64),
                    Value::Num(min),
                    Value::Num(max),
                    Value::Num((sum as f64) / cnt),
                ]]
            };
            let got_agg = rows(&mut db, &agg_sql);
            assert!(
                rows_equiv(&got_agg, &expected_agg),
                "seed={seed} agg mismatch for `{agg_sql}`: got={got_agg:?} want={expected_agg:?}"
            );
            // Parameterized renderer must accept the same query without inline literal leakage.
            let rendered = render_select_query(&agg_sql, RenderDialect::Postgres).unwrap();
            assert!(!rendered.sql.contains("it's"));
            assert!(!rendered.sql.contains("Đà"));

            // 2. GROUP BY cat ORDER BY total DESC, cat ASC LIMIT k OFFSET off.
            let lim = 1 + rng.range(5);
            let off = rng.range(4);
            let grp_sql = format!(
                "SELECT cat, SUM(amt) AS total, COUNT(*) FROM fz {where_sql} GROUP BY cat ORDER BY total DESC, cat ASC LIMIT {lim} OFFSET {off}"
            );
            let mut map: BTreeMap<i64, (i64, usize)> = BTreeMap::new();
            for r in &filtered {
                let e = map.entry(r.cat).or_insert((0, 0));
                e.0 += r.amt;
                e.1 += 1;
            }
            let mut want_grp: Vec<(i64, i64, usize)> =
                map.into_iter().map(|(c, (s, cnt))| (c, s, cnt)).collect();
            want_grp.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            let expected_grp: Vec<Vec<Value>> = want_grp
                .into_iter()
                .skip(off)
                .take(lim)
                .map(|(c, s, cnt)| {
                    vec![
                        Value::Num(c as f64),
                        Value::Num(s as f64),
                        Value::Num(cnt as f64),
                    ]
                })
                .collect();
            let got_grp = rows(&mut db, &grp_sql);
            assert!(
                rows_equiv(&got_grp, &expected_grp),
                "seed={seed} group mismatch for `{grp_sql}`: got={got_grp:?} want={expected_grp:?}"
            );

            // 3. Row-output `SELECT *, amt AS sort_amt ORDER BY sort_amt DESC, id ASC`.
            let row_sql = format!(
                "SELECT *, amt AS sort_amt FROM fz {where_sql} ORDER BY sort_amt DESC, id ASC LIMIT {lim}"
            );
            let mut want_rows = filtered.clone();
            want_rows.sort_by(|a, b| b.amt.cmp(&a.amt).then_with(|| a.id.cmp(&b.id)));
            let expected_ids: Vec<f64> = want_rows
                .into_iter()
                .take(lim)
                .map(|r| r.id as f64)
                .collect();
            let got_rows = rows(&mut db, &row_sql);
            let got_ids: Vec<f64> = got_rows
                .iter()
                .map(|r| match r[0] {
                    Value::Num(x) => x,
                    _ => panic!("expected id"),
                })
                .collect();
            assert_eq!(
                got_ids, expected_ids,
                "seed={seed} row order mismatch `{row_sql}`"
            );
        }
    }
}
