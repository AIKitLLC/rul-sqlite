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

/// Build a `SqlDb` directly over the snapshot's columnar `f64` slices
/// (zero text formatting or `INSERT` SQL parsing). Cost is O(rows) copy
/// — paid lazily, once, on the first `sql_query`.
pub fn build_snapshot_sqldb(ds: &Dataset) -> SqlDb {
    let mut db = SqlDb::new();
    db.load_table_f64(
        "events",
        &[
            ("id", &ds.id),
            ("category", &ds.category),
            ("amount", &ds.amount),
        ],
    )
    .expect("bridge load_table_f64");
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

#[cfg(test)]
mod tests {
    use super::*;
    use rulite_engine::gen_dataset;

    #[test]
    fn build_snapshot_sqldb_matches_insert_oracle() {
        let ds = gen_dataset(64);
        let mut fast = build_snapshot_sqldb(&ds);
        let mut oracle = SqlDb::new();
        oracle
            .execute("CREATE TABLE events (id INTEGER, category INTEGER, amount INTEGER)")
            .unwrap();
        let mut ins = String::from("INSERT INTO events VALUES ");
        for i in 0..ds.n {
            if i > 0 {
                ins.push(',');
            }
            ins.push_str(&format!(
                "({},{},{})",
                ds.id[i] as i64, ds.category[i] as i64, ds.amount[i] as i64
            ));
        }
        oracle.execute(&ins).unwrap();

        for q in [
            "SELECT id, category, amount FROM events ORDER BY id",
            "SELECT category, COUNT(*), SUM(amount) FROM events GROUP BY category ORDER BY category",
        ] {
            assert_eq!(fast.execute(q).unwrap(), oracle.execute(q).unwrap(), "{q}");
        }
    }
}
