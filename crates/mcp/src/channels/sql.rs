//! SQL channel — the `sql_query` operation over `rulite-sql`
//! (module boundary: SQL channel; see `super` for the shared
//! registry/helpers).

use std::cell::RefMut;

use rulite_engine::Dataset;
use rulite_sql::{ExecResult, SqlDb};

use crate::json;
use crate::json::Value;
use crate::McpServer;

impl McpServer {
    // -------------------------------------------------------------
    // SQL channel
    // -------------------------------------------------------------

    fn sql_db(&self) -> RefMut<'_, SqlDb> {
        let mut slot = self.sqldb.borrow_mut();
        if slot.is_none() {
            // The bridge build cannot fail on the generated
            // snapshot (fixed schema, finite integer-valued data);
            // if it ever did, surface it as an empty-db error at
            // execute time instead of panicking at first use.
            *slot = Some(build_snapshot_sqldb(self.engine().dataset()));
        }
        RefMut::map(slot, |o| o.as_mut().expect("sqldb built above"))
    }

    /// the `sql_query` operation — run one SQL statement (the L3 subset)
    /// over the snapshot's SQL bridge. Statements execute against
    /// the bridge copy only; the frame snapshot is never mutated.
    pub fn sql_query(&self, sql: &str) -> Result<Value, String> {
        let res = self
            .sql_db()
            .execute(sql)
            .map_err(|e| format!("sql: {e}"))?;
        Ok(sql_result_json(&res))
    }
}

/// its public SQL surface (CREATE + chunked multi-row INSERT, the
/// same path the sql crate's parity tests use). Cost is
/// O(rows) text — paid lazily, once, on the first `sql_query`.
pub fn build_snapshot_sqldb(ds: &Dataset) -> SqlDb {
    let mut db = SqlDb::new();
    db.execute("CREATE TABLE events (id INTEGER, category INTEGER, amount INTEGER)")
        .expect("bridge CREATE TABLE");
    const CHUNK: usize = 2_000;
    let fmt = |v: f64| -> String {
        if v.fract() == 0.0 && v.abs() < 9_007_199_254_740_992.0 {
            format!("{}", v as i64)
        } else {
            format!("{v}")
        }
    };
    let mut start = 0;
    while start < ds.n {
        let end = (start + CHUNK).min(ds.n);
        let mut s = String::with_capacity((end - start) * 24);
        s.push_str("INSERT INTO events VALUES ");
        for i in start..end {
            if i > start {
                s.push(',');
            }
            s.push_str(&format!(
                "({},{},{})",
                fmt(ds.id[i]),
                fmt(ds.category[i]),
                fmt(ds.amount[i])
            ));
        }
        db.execute(&s).expect("bridge INSERT chunk");
        start = end;
    }
    db
}

/// Convert a `rulite-sql` result into the MCP JSON shape.
pub fn sql_result_json(res: &ExecResult) -> Value {
    match res {
        ExecResult::Rows(rows) => json::obj(vec![
            (
                "rows",
                Value::Arr(
                    rows.iter()
                        .map(|r| Value::Arr(r.iter().map(sql_value_json).collect()))
                        .collect(),
                ),
            ),
            ("row_count", json::num(rows.len() as f64)),
        ]),
        ExecResult::Affected(n) => json::obj(vec![("affected", json::num(*n as f64))]),
        ExecResult::Ok => json::obj(vec![("ok", Value::Bool(true))]),
    }
}

fn sql_value_json(v: &rulite_sql::Value) -> Value {
    match v {
        rulite_sql::Value::Num(n) => json::num(*n),
        rulite_sql::Value::Text(s) => Value::Str(s.clone()),
        rulite_sql::Value::Null => Value::Null,
    }
}
