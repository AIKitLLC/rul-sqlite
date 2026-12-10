//! L2 edge cases: exact equality vs SQLite (rusqlite, in-memory) on
//! hand-built two-table datasets covering the cases the 1M-row
//! harness gates cannot isolate: duplicate keys on BOTH sides
//! (cross-product semantics, pair-for-pair), keys present on one
//! side only (inner join drops them), empty left / empty right /
//! both empty, a fan-out GROUP BY by a column from the fact side,
//! and aggregates over columns from either side.

use rulite_engine::{agg_over_indices, gather_f64, group_by_multi, hash_join_pairs, JoinPairs};
use rusqlite::{params, Connection};

/// Left: events(id, key, amount). Right: facts(key, score, region).
/// Keys: left has {1,2,2,3,5}, right has {2,2,4,5,5,5} — key 1 and 3
/// are left-only, key 4 is right-only, key 2 duplicates on both
/// sides (2×2 cross product), key 5 is 1×3.
const L_KEY: [f64; 5] = [1.0, 2.0, 2.0, 3.0, 5.0];
const L_AMT: [f64; 5] = [10.0, 20.0, 30.0, 40.0, 50.0];
const R_KEY: [f64; 6] = [2.0, 2.0, 4.0, 5.0, 5.0, 5.0];
const R_SCORE: [f64; 6] = [100.0, 200.0, 300.0, 400.0, 500.0, 600.0];
const R_REGION: [f64; 6] = [0.0, 1.0, 0.0, 1.0, 1.0, 0.0];

fn sqlite_conn() -> Connection {
    let conn = Connection::open_in_memory().expect("sqlite mem");
    conn.execute_batch(
        "CREATE TABLE l(id INTEGER PRIMARY KEY, k REAL NOT NULL, amount REAL NOT NULL);
         CREATE TABLE r(k REAL NOT NULL, score REAL NOT NULL, region REAL NOT NULL);",
    )
    .expect("schema");
    for i in 0..L_KEY.len() {
        conn.execute(
            "INSERT INTO l(id, k, amount) VALUES (?1, ?2, ?3)",
            params![i as i64, L_KEY[i], L_AMT[i]],
        )
        .expect("insert l");
    }
    for i in 0..R_KEY.len() {
        conn.execute(
            "INSERT INTO r(k, score, region) VALUES (?1, ?2, ?3)",
            params![R_KEY[i], R_SCORE[i], R_REGION[i]],
        )
        .expect("insert r");
    }
    conn
}

fn sorted_pairs(p: &JoinPairs) -> Vec<(u32, u32)> {
    let mut v: Vec<(u32, u32)> = p
        .left
        .iter()
        .copied()
        .zip(p.right.iter().copied())
        .collect();
    v.sort_unstable();
    v
}

#[test]
fn pair_multiset_exact_incl_cross_product() {
    let conn = sqlite_conn();
    let mut stmt = conn
        .prepare("SELECT l.id, r.rowid - 1 FROM l JOIN r ON r.k = l.k")
        .expect("prep");
    let mut sq: Vec<(u32, u32)> = stmt
        .query_map([], |row| {
            Ok((row.get::<_, i64>(0)? as u32, row.get::<_, i64>(1)? as u32))
        })
        .expect("q")
        .collect::<Result<_, _>>()
        .expect("rows");
    drop(stmt);
    sq.sort_unstable();
    let pairs = hash_join_pairs(&L_KEY, &R_KEY);
    // key 2: left rows {1,2} × right rows {0,1} = 4; key 5: {4} × {3,4,5} = 3
    assert_eq!(pairs.len(), 7);
    assert_eq!(
        sorted_pairs(&pairs),
        sq,
        "joined pair multiset must equal SQLite's exactly"
    );
    // build side is the smaller table (left, 5 < 6)
    assert!(pairs.build_on_left);
}

#[test]
fn aggregates_over_join_exact_both_sides() {
    let conn = sqlite_conn();
    let pairs = hash_join_pairs(&L_KEY, &R_KEY);
    let (c, s_amt, s_score, mn, mx, av): (i64, f64, f64, f64, f64, f64) = conn
        .query_row(
            "SELECT COUNT(*), SUM(l.amount), SUM(r.score), MIN(r.score), MAX(l.amount), AVG(r.score) \
             FROM l JOIN r ON r.k = l.k",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
        )
        .expect("sqlite join agg");
    let agg_amt = agg_over_indices(&pairs.left, &L_AMT);
    let agg_score = agg_over_indices(&pairs.right, &R_SCORE);
    assert_eq!(agg_amt.count, c);
    assert_eq!(agg_amt.sum, s_amt);
    assert_eq!(agg_amt.max, Some(mx));
    assert_eq!(agg_score.sum, s_score);
    assert_eq!(agg_score.min, Some(mn));
    assert_eq!(agg_score.avg(), Some(av));
}

#[test]
fn group_by_over_join_exact_both_sides() {
    let conn = sqlite_conn();
    let pairs = hash_join_pairs(&L_KEY, &R_KEY);
    // GROUP BY a left-side column (the join key), value from the right
    let mut stmt = conn
        .prepare("SELECT l.k, COUNT(*), SUM(r.score) FROM l JOIN r ON r.k = l.k GROUP BY l.k ORDER BY l.k")
        .expect("prep");
    let sq: Vec<(f64, i64, f64)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .expect("q")
        .collect::<Result<_, _>>()
        .expect("rows");
    drop(stmt);
    let gk = gather_f64(&pairs.left, &L_KEY);
    let gv = gather_f64(&pairs.right, &R_SCORE);
    let got: Vec<(f64, i64, f64)> = group_by_multi(&[&gk], &gv)
        .into_iter()
        .map(|(k, c, s)| (k[0], c, s))
        .collect();
    assert_eq!(got, sq, "group by left key over join");
    // GROUP BY a right-side attribute (region), value from the left
    let mut stmt = conn
        .prepare("SELECT r.region, COUNT(*), SUM(l.amount) FROM l JOIN r ON r.k = l.k GROUP BY r.region ORDER BY r.region")
        .expect("prep");
    let sq: Vec<(f64, i64, f64)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .expect("q")
        .collect::<Result<_, _>>()
        .expect("rows");
    drop(stmt);
    let gk = gather_f64(&pairs.right, &R_REGION);
    let gv = gather_f64(&pairs.left, &L_AMT);
    let got: Vec<(f64, i64, f64)> = group_by_multi(&[&gk], &gv)
        .into_iter()
        .map(|(k, c, s)| (k[0], c, s))
        .collect();
    assert_eq!(got, sq, "group by right attribute over join");
}

#[test]
fn empty_side_and_no_match_edges() {
    let conn = sqlite_conn();
    let cnt = |sql: &str| {
        conn.query_row(sql, [], |r| r.get::<_, i64>(0))
            .expect("cnt")
    };
    // no-match key sets: SQLite inner join is empty, and so is ours
    assert_eq!(
        cnt("SELECT COUNT(*) FROM l JOIN r ON r.k = l.k WHERE l.k = 1"),
        0
    );
    let p = hash_join_pairs(&[1.0, 3.0], &[4.0]);
    assert!(p.is_empty());
    let agg = agg_over_indices(&p.left, &L_AMT);
    assert_eq!(agg.count, 0);
    assert_eq!(agg.avg(), None, "AVG of an empty join is NULL in SQLite");
    // empty left / empty right / both empty
    assert!(hash_join_pairs(&[], &R_KEY).is_empty());
    assert!(hash_join_pairs(&L_KEY, &[]).is_empty());
    assert!(hash_join_pairs(&[], &[]).is_empty());
    // empty-table join in SQLite agrees (count 0)
    conn.execute_batch("CREATE TABLE empty_t(k REAL NOT NULL, v REAL NOT NULL);")
        .expect("empty schema");
    assert_eq!(
        cnt("SELECT COUNT(*) FROM l JOIN empty_t ON empty_t.k = l.k"),
        0
    );
}
