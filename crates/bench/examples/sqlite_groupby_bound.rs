//! SQLite GROUP BY cost bound — evidence for an upstream proposal.
//!
//! Why: on the bench dataset SQLite's `GROUP BY category` costs ~7x a
//! plain scan. The plan shows `USE TEMP B-TREE FOR GROUP BY` (a sorter)
//! even at 16 groups. A hash aggregate would remove the sort; this
//! example bounds what that could buy using SQLite itself:
//!
//!   (a) scan        SELECT COUNT(*), SUM(amount)            (floor)
//!   (b) sorter      GROUP BY on a rowid table              (today)
//!   (c) presorted   GROUP BY on WITHOUT ROWID PK(category, id): rows
//!                   arrive grouped, so no sorter — what a hash
//!                   aggregate approaches for few groups
//!   (d) covering    GROUP BY via index (category, amount)
//!
//! Exact equality of (b), (c), (d) is asserted before any timing.
//! Run: cargo run --release -p rulite-bench --example sqlite_groupby_bound

use rusqlite::Connection;
use std::time::Instant;

const ROWS: u64 = 1_000_000;
const GROUPS: u64 = 16;
const REPS: usize = 9;

fn splitmix(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn load(conn: &Connection) {
    conn.execute_batch(
        "PRAGMA journal_mode=OFF; PRAGMA synchronous=OFF;
         CREATE TABLE t_rowid(id INTEGER PRIMARY KEY, category INTEGER NOT NULL, amount INTEGER NOT NULL);
         CREATE TABLE t_sorted(id INTEGER NOT NULL, category INTEGER NOT NULL, amount INTEGER NOT NULL,
                               PRIMARY KEY(category, id)) WITHOUT ROWID;
         CREATE TABLE t_cover(id INTEGER PRIMARY KEY, category INTEGER NOT NULL, amount INTEGER NOT NULL);",
    )
    .unwrap();
    let tx = conn.unchecked_transaction().unwrap();
    {
        let mut ins: Vec<_> = ["t_rowid", "t_sorted", "t_cover"]
            .iter()
            .map(|t| {
                tx.prepare(&format!("INSERT INTO {t} VALUES(?1, ?2, ?3)"))
                    .unwrap()
            })
            .collect();
        let mut s = 0xA17_5EED_0000_0001u64;
        for id in 0..ROWS {
            let cat = splitmix(&mut s) % GROUPS;
            let amount = splitmix(&mut s) % 100_000;
            for st in ins.iter_mut() {
                st.execute((id as i64, cat as i64, amount as i64)).unwrap();
            }
        }
    }
    tx.commit().unwrap();
    conn.execute_batch("CREATE INDEX ix_cover ON t_cover(category, amount); ANALYZE;")
        .unwrap();
}

fn plan(conn: &Connection, sql: &str) -> String {
    let mut st = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
    let rows = st.query_map([], |r| r.get::<_, String>(3)).unwrap();
    rows.map(Result::unwrap).collect::<Vec<_>>().join(" ; ")
}

fn groups(conn: &Connection, sql: &str) -> Vec<(i64, i64, i64)> {
    let mut st = conn.prepare_cached(sql).unwrap();
    let rows = st
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap();
    rows.map(Result::unwrap).collect()
}

fn median_ms(mut f: impl FnMut()) -> f64 {
    f(); // warmup
    let mut xs: Vec<f64> = (0..REPS)
        .map(|_| {
            let t = Instant::now();
            f();
            t.elapsed().as_secs_f64() * 1e3
        })
        .collect();
    xs.sort_by(|a, b| a.partial_cmp(b).unwrap());
    xs[REPS / 2]
}

fn main() {
    let conn = Connection::open_in_memory().unwrap();
    println!("sqlite {}", rusqlite::version());
    load(&conn);

    let q = |t: &str| {
        format!(
            "SELECT category, COUNT(*), SUM(amount) FROM {t} GROUP BY category ORDER BY category"
        )
    };
    let (qb, qc) = (q("t_rowid"), q("t_sorted"));
    let qd = "SELECT category, COUNT(*), SUM(amount) FROM t_cover INDEXED BY ix_cover GROUP BY category ORDER BY category".to_string();

    let want = groups(&conn, &qb);
    assert_eq!(want.len() as u64, GROUPS);
    assert_eq!(groups(&conn, &qc), want, "presorted != sorter");
    assert_eq!(groups(&conn, &qd), want, "covering != sorter");
    let total: i64 = want.iter().map(|g| g.1).sum();
    assert_eq!(total as u64, ROWS);
    println!("exact-equality (b) == (c) == (d): PASS");

    let scan_sql = "SELECT COUNT(*), SUM(amount) FROM t_rowid";
    let a = median_ms(|| {
        conn.prepare_cached(scan_sql)
            .unwrap()
            .query_row([], |r| r.get::<_, i64>(1))
            .unwrap();
    });
    let b = median_ms(|| drop(groups(&conn, &qb)));
    let c = median_ms(|| drop(groups(&conn, &qc)));
    let d = median_ms(|| drop(groups(&conn, &qd)));

    println!("| shape | median ({REPS} reps) | vs scan | plan |");
    println!("|---|---:|---:|---|");
    println!(
        "| (a) scan | {a:.1} ms | 1.0x | {} |",
        plan(&conn, scan_sql)
    );
    println!(
        "| (b) GROUP BY, sorter | {b:.1} ms | {:.1}x | {} |",
        b / a,
        plan(&conn, &qb)
    );
    println!(
        "| (c) GROUP BY, presorted | {c:.1} ms | {:.1}x | {} |",
        c / a,
        plan(&conn, &qc)
    );
    println!(
        "| (d) GROUP BY, covering idx | {d:.1} ms | {:.1}x | {} |",
        d / a,
        plan(&conn, &qd)
    );
    println!(
        "sorter overhead vs presorted: {:.1} ms ({:.0}% of (b))",
        b - c,
        100.0 * (b - c) / b
    );
}
