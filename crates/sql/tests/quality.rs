use rulite_sql::SqlDb;
fn db() -> SqlDb {
    let mut db = SqlDb::new();
    db.execute("CREATE TABLE t(id INTEGER, label TEXT)")
        .unwrap();
    db.execute("INSERT INTO t VALUES (1,'ok')").unwrap();
    db
}
#[test]
fn quality_atomic_insert() {
    let mut db = db();
    for sql in [
        "INSERT INTO t VALUES (2,'temp'),(3,4)",
        "INSERT INTO t VALUES (2,'temp'),(3)",
    ] {
        assert!(db.execute(sql).is_err());
        assert_eq!(db.table("t").unwrap().rows(), 1);
    }
    db.execute("INSERT INTO t(label,id) VALUES ('next',2)")
        .unwrap();
    assert_eq!(db.table("t").unwrap().rows(), 2);
}
#[test]
fn quality_duplicate_targets() {
    let mut db = db();
    assert!(db.execute("INSERT INTO t(id,id) VALUES (2,3)").is_err());
    assert_eq!(db.table("t").unwrap().rows(), 1);
}

// ---- L3 error-message quality matrix (issue #319) ------------------
// Every common construct outside the L3 subset must fail with the
// exact `SqlError::Unsupported` variant, a message that names the
// construct, and the shared `UNSUPPORTED (L3 subset):` display
// prefix — never a silent wrong result, never a generic error.
// Empty / whitespace-only input is a `Parse` error, asserted exactly.

use rulite_sql::SqlError;

fn matrix_db() -> SqlDb {
    let mut db = SqlDb::new();
    db.execute_script(
        "CREATE TABLE mt (id INTEGER, name TEXT);
         CREATE TABLE mu (id INTEGER, bonus INTEGER);
         INSERT INTO mt VALUES (1, 'alpha'), (2, 'beta');
         INSERT INTO mu VALUES (1, 10), (2, 20);",
    )
    .expect("setup");
    db
}

fn assert_unsupported(sql: &str, needle: &str) {
    let mut db = matrix_db();
    match db.execute(sql) {
        Err(SqlError::Unsupported(msg)) => {
            assert!(
                msg.contains(needle),
                "`{sql}`: message must name the construct ({needle:?}), got {msg:?}"
            );
            let shown = SqlError::Unsupported(msg).to_string();
            assert!(
                shown.starts_with("UNSUPPORTED (L3 subset): "),
                "`{sql}`: display must carry the L3 prefix, got {shown:?}"
            );
        }
        other => panic!("`{sql}`: expected Unsupported, got {other:?}"),
    }
}

#[test]
fn quality_unsupported_constructs_name_themselves() {
    assert_unsupported("SELECT id FROM mt WHERE id = 1 OR id = 2", "OR");
    assert_unsupported("SELECT id FROM mt WHERE NOT id = 1", "NOT");
    assert_unsupported("SELECT id FROM mt WHERE name LIKE 'a%'", "LIKE");
    assert_unsupported("SELECT id FROM mt WHERE name IS NULL", "NULL");
    assert_unsupported(
        "SELECT id, COUNT(*) FROM mt GROUP BY id HAVING COUNT(*) > 1",
        "HAVING",
    );
    assert_unsupported("SELECT mt.id FROM mt LEFT JOIN mu ON mt.id = mu.id", "LEFT");
    assert_unsupported("WITH x AS (SELECT id FROM mt) SELECT id FROM x", "CTE");
    assert_unsupported(
        "SELECT mt.id FROM mt JOIN mu ON mt.id > mu.id",
        "JOIN ON non-equality",
    );
    assert_unsupported("SELECT id FROM mt WHERE id = NULL", "NULL literal");
    assert_unsupported(
        "SELECT id FROM mt WHERE id IN (SELECT id FROM mu)",
        "subquery",
    );
}

#[test]
fn quality_empty_and_whitespace_input_are_parse_errors() {
    for sql in ["", "   ", " \n\t "] {
        let mut db = matrix_db();
        match db.execute(sql) {
            Err(SqlError::Parse(msg)) => {
                assert!(msg.contains("expected exactly one statement"), "{msg}")
            }
            other => panic!("`{sql:?}`: expected Parse error, got {other:?}"),
        }
    }
}

#[test]
fn quality_script_unsupported_statement_matches_execute_wording() {
    // Audit fix in #319: `execute_script` used a bare
    // `statement {kind} ` message while `execute` named the subset.
    let mut db = matrix_db();
    match db.execute_script("DROP TABLE mt") {
        Err(SqlError::Unsupported(msg)) => {
            assert!(
                msg.contains("only SELECT/CREATE TABLE/INSERT/UPDATE/DELETE"),
                "{msg}"
            )
        }
        other => panic!("expected Unsupported, got {other:?}"),
    }
}
