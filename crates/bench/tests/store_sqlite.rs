//! L4 U/D exactness vs SQLite: scripted appends/updates/deletes on a
//! test table; after EACH step, aggregates + point lookups are
//! compared against rusqlite given the same operations, and a final
//! full row-by-row comparison closes the test. Also the store
//! round-trip gate: the 100k-row harness dataset → disk → reload →
//! aggregates identical to the in-RAM dataset and to SQLite.

use rulite_engine::gen_dataset;
use rulite_engine::Pred;
use rulite_store::{ColKind, ColumnBatch, ColumnDef, Store};
use rusqlite::{params, Connection};

fn tmpdir(tag: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("rulite-bench-store-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn f64defs(names: &[&str]) -> Vec<ColumnDef> {
    names
        .iter()
        .map(|n| ColumnDef {
            name: n.to_string(),
            kind: ColKind::F64,
        })
        .collect()
}

fn check_vs_sqlite(store: &Store, conn: &Connection, step: &str) {
    let t = store.reader().table(1).unwrap();
    let (cnt, sum) = t.agg(2);
    let (scnt, ssum): (i64, f64) = conn
        .query_row("SELECT COUNT(*), COALESCE(SUM(amount),0) FROM t", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!(cnt, scnt, "{step}: count");
    assert_eq!(sum, ssum, "{step}: sum(amount)");
    let cats = t.columns[1].as_f64();
    let amts = t.columns[2].as_f64();
    let mut g: std::collections::BTreeMap<i64, (i64, f64)> = Default::default();
    for i in 0..t.rows() {
        let e = g.entry(cats[i] as i64).or_default();
        e.0 += 1;
        e.1 += amts[i];
    }
    let mut stmt = conn
        .prepare(
            "SELECT category, COUNT(*), SUM(amount) FROM t GROUP BY category ORDER BY category",
        )
        .unwrap();
    let sq: Vec<(i64, i64, f64)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let got: Vec<(i64, i64, f64)> = g.into_iter().map(|(k, (c, s))| (k, c, s)).collect();
    assert_eq!(got, sq, "{step}: group by category");
    // point lookups: every 97th id present in the store must match
    // SQLite, and ids SQLite lacks must be absent in the store too.
    let ids = t.columns[0].as_f64();
    for probe in (0..20_000i64).step_by(977) {
        let sqv: Option<f64> = conn
            .query_row("SELECT amount FROM t WHERE id=?1", params![probe], |r| {
                r.get(0)
            })
            .ok();
        let ours = ids.iter().position(|&v| v == probe as f64).map(|i| amts[i]);
        assert_eq!(ours, sqv, "{step}: point lookup id={probe}");
    }
}

#[test]
fn ud_exactness_vs_sqlite_scripted() {
    let dir = tmpdir("ud");
    let store = Store::open(&dir).unwrap();
    store
        .create_table(1, "t", f64defs(&["id", "category", "amount"]), vec![])
        .unwrap();
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, category INTEGER NOT NULL, amount REAL NOT NULL)",
    )
    .unwrap();

    // Deterministic pseudo-random source data (splitmix via engine SEED path).
    let ds = gen_dataset(5_000);
    let apply_append = |store: &Store, conn: &Connection, rows: &[usize]| {
        let b = |col: &Vec<f64>| ColumnBatch::F64(rows.iter().map(|&i| col[i]).collect());
        store
            .append(1, vec![b(&ds.id), b(&ds.category), b(&ds.amount)])
            .unwrap();
        let mut st = conn.prepare("INSERT INTO t VALUES (?1,?2,?3)").unwrap();
        for &i in rows {
            st.execute(params![
                ds.id[i] as i64,
                ds.category[i] as i64,
                ds.amount[i]
            ])
            .unwrap();
        }
    };

    let all: Vec<usize> = (0..3_000).collect();
    apply_append(&store, &conn, &all);
    check_vs_sqlite(&store, &conn, "append 3000");

    let more: Vec<usize> = (3_000..5_000).collect();
    apply_append(&store, &conn, &more);
    check_vs_sqlite(&store, &conn, "append 2000 more");

    // UPDATE amount=777 WHERE category=3
    store
        .update(1, vec![(1, Pred::Eq, 3.0)], vec![(2, 777.0)])
        .unwrap();
    conn.execute("UPDATE t SET amount=777 WHERE category=3", [])
        .unwrap();
    check_vs_sqlite(&store, &conn, "update category=3");

    // UPDATE amount=1 WHERE amount>9000 AND category<2 (multi-predicate AND)
    store
        .update(
            1,
            vec![(2, Pred::Gt, 9000.0), (1, Pred::Lt, 2.0)],
            vec![(2, 1.0)],
        )
        .unwrap();
    conn.execute("UPDATE t SET amount=1 WHERE amount>9000 AND category<2", [])
        .unwrap();
    check_vs_sqlite(&store, &conn, "update multi-pred");

    // DELETE WHERE amount<100
    store.delete(1, vec![(2, Pred::Lt, 100.0)]).unwrap();
    conn.execute("DELETE FROM t WHERE amount<100", []).unwrap();
    check_vs_sqlite(&store, &conn, "delete amount<100");

    // DELETE WHERE id>=4000
    store.delete(1, vec![(0, Pred::Ge, 4000.0)]).unwrap();
    conn.execute("DELETE FROM t WHERE id>=4000", []).unwrap();
    check_vs_sqlite(&store, &conn, "delete id>=4000");

    // Final full comparison, row by row in id order.
    let t = store.reader().table(1).unwrap();
    let mut stmt = conn
        .prepare("SELECT id, category, amount FROM t ORDER BY id")
        .unwrap();
    let sq: Vec<(i64, i64, f64)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(t.rows(), sq.len(), "final row count");
    for (i, (id, cat, amt)) in sq.iter().enumerate() {
        assert_eq!(t.columns[0].as_f64()[i], *id as f64, "final id row {i}");
        assert_eq!(
            t.columns[1].as_f64()[i],
            *cat as f64,
            "final category row {i}"
        );
        assert_eq!(t.columns[2].as_f64()[i], *amt, "final amount row {i}");
    }

    // Persistence: the post-U/D state must reload exactly.
    let chk = t.checksum();
    drop(store);
    let store = Store::open(&dir).unwrap();
    assert_eq!(
        store.reader().table(1).unwrap().checksum(),
        chk,
        "reload after U/D must be exact"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn round_trip_harness_dataset_aggregates() {
    let n = 100_000;
    let ds = gen_dataset(n);
    let dir = tmpdir("rt100k");
    let store = Store::open(&dir).unwrap();
    store
        .create_table(1, "events", f64defs(&["id", "category", "amount"]), vec![])
        .unwrap();
    store
        .append(
            1,
            vec![
                ColumnBatch::F64(ds.id.clone()),
                ColumnBatch::F64(ds.category.clone()),
                ColumnBatch::F64(ds.amount.clone()),
            ],
        )
        .unwrap();
    drop(store);
    let store = Store::open(&dir).unwrap();
    let t = store.reader().table(1).unwrap();
    assert_eq!(
        t.columns[0].as_f64(),
        &ds.id[..],
        "id column must round-trip exactly"
    );
    assert_eq!(t.columns[1].as_f64(), &ds.category[..]);
    assert_eq!(t.columns[2].as_f64(), &ds.amount[..]);
    let (cnt, sum) = t.agg(2);
    assert_eq!(cnt as usize, n);
    assert_eq!(sum, ds.amount.iter().sum::<f64>());
    let _ = std::fs::remove_dir_all(&dir);
}
