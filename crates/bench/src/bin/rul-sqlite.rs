//! rul-sqlite — benchmark harness for the modular rul-sqlite engine.
//!
//! Design (see README.md for the full story):
//!   * Data lives in SoA (structure-of-arrays) `f64` columns on disk as
//!     raw little-endian binary files — no text format anywhere
//!     (rulite-columns).
//!   * Queries are NOT SQL text. A query is a typed `Query` value
//!     (rulite-frames; serialisable to 16-byte frames) translated into a
//!     real rul `.rl` program by rulite-rul — the only crate that
//!     depends on rul — verified by rul's `verify_program`, and run by
//!     rul's Tier-2 fused columnar engine. The v2 PK index lives in
//!     rulite-index; the v3 single-pass group-by in rulite-kernels;
//!     rulite-engine composes them into the API used below.
//!   * The same workloads are run against real SQLite (rusqlite, bundled
//!     amalgamation) on the same generated dataset, results are checked
//!     for EXACT equality, and median timings are reported. SQLite lives
//!     ONLY in this harness crate — never in the engine crates.
//!
//! Dataset values are integer-valued on purpose (amounts are integer
//! cents, categories are small integers, ids are sequential), so every
//! SUM is an integer below 2^53 and is exact in f64 in *both* engines
//! regardless of summation order. That makes exact-equality correctness
//! checks meaningful.

use std::path::{Path, PathBuf};
use std::time::Instant;

use rulite_bench::{fmt_ms, median_time};
use rulite_engine::{
    build_zone_map, gen_dataset, group_by_single_pass, mc_allowed, program_size_bytes,
    read_col, run_scalar, run_scalar_zm, verify_program, write_col, Dataset, Engine, Pred, Query,
    RulProgram, SplitMix64,
};
use rusqlite::{params, Connection};

// ---------------------------------------------------------------------------
// SQLite setup (harness-only: the reference opponent)
// ---------------------------------------------------------------------------

fn setup_sqlite(ds: &Dataset, db_path: &Path) -> Connection {
    if db_path.exists() {
        let conn = Connection::open(db_path).expect("open existing db");
        if let Ok(cnt) = conn.query_row("SELECT COUNT(*) FROM events_pk", [], |r| r.get::<_, i64>(0)) {
            if cnt as usize == ds.n {
                return conn;
            }
        }
        drop(conn);
        std::fs::remove_file(db_path).unwrap();
    }
    let mut conn = Connection::open(db_path).expect("create db");
    conn.execute_batch(
        "PRAGMA journal_mode=OFF; PRAGMA synchronous=OFF;
         CREATE TABLE events_pk(id INTEGER PRIMARY KEY, category INTEGER NOT NULL, amount REAL NOT NULL);
         CREATE TABLE events_clustered(id INTEGER NOT NULL, category INTEGER NOT NULL, amount REAL NOT NULL);",
    )
    .expect("schema");
    let tx = conn.transaction().expect("tx");
    {
        let mut st = tx.prepare("INSERT INTO events_pk(id, category, amount) VALUES (?1, ?2, ?3)").expect("prep pk");
        for i in 0..ds.n {
            st.execute(params![ds.id[i] as i64, ds.category[i] as i64, ds.amount[i]]).expect("insert pk");
        }
        let cl = ds.clustered();
        let mut st2 = tx.prepare("INSERT INTO events_clustered(id, category, amount) VALUES (?1, ?2, ?3)").expect("prep clustered");
        for i in 0..ds.n {
            st2.execute(params![cl.id[i] as i64, cl.category[i] as i64, cl.amount[i]]).expect("insert clustered");
        }
    }
    tx.commit().expect("commit");
    conn
}

fn sqlite_count_sum(conn: &Connection, sql: &str, p: &[&dyn rusqlite::ToSql]) -> (i64, f64) {
    conn.query_row(sql, p, |r| Ok((r.get::<_, i64>(0)?, r.get::<_, f64>(1)?)))
        .expect("sqlite count/sum query")
}

// ---------------------------------------------------------------------------
// Benchmark driver
// ---------------------------------------------------------------------------

fn main() {
    let n: usize = std::env::var("RULITE_N").ok().and_then(|v| v.parse().ok()).unwrap_or(1_000_000);
    let root = PathBuf::from(std::env::var("RULITE_HOME").unwrap_or_else(|_| ".".to_string()));
    let data_dir = root.join("data");
    std::fs::create_dir_all(&data_dir).expect("mkdir data");

    println!("# rul-sqlite benchmark");
    println!("rows: {n}");

    let col_id = data_dir.join("id.f64");
    let col_cat = data_dir.join("category.f64");
    let col_amt = data_dir.join("amount.f64");
    let ds = if col_id.exists() && col_amt.exists() && read_col(&col_id).len() == n {
        let id = read_col(&col_id);
        let category = read_col(&col_cat);
        let amount = read_col(&col_amt);
        Dataset { n, id, category, amount }
    } else {
        let ds = gen_dataset(n);
        write_col(&col_id, &ds.id);
        write_col(&col_cat, &ds.category);
        write_col(&col_amt, &ds.amount);
        ds
    };
    let cl = ds.clustered();

    let engine = Engine::new(ds);
    let ds = engine.dataset();
    let pk_index = engine.pk_index();
    println!("v2 PK index built in {:?} (one-time, sorted SoA, {} rows)", pk_index.build_time, pk_index.ids.len());
    let t_cat = Instant::now();
    let cat_u8: Vec<u8> = engine.categories_u8();
    println!("v3 u8 category array built in {:?} (one-time, for single-pass group-by)", t_cat.elapsed());
    println!("v3 MultiCore policy for this run: mc_allowed(n={n}) = {} (gate: n>=4,000,000 and >=4 cores)", mc_allowed(n));

    let t_load = Instant::now();
    let conn = setup_sqlite(ds, &data_dir.join("events.db"));
    println!("sqlite db ready in {:?} (includes one-time insert if db was absent)", t_load.elapsed());
    let sqlite_ver: String = conn.query_row("SELECT sqlite_version()", [], |r| r.get(0)).expect("sqlite version");
    println!("sqlite version (rusqlite bundled amalgamation): {sqlite_ver}");

    let thr = 9900.0f64;
    let range_lo = (n / 2) as f64;
    let range_hi = range_lo + 1000.0;
    // Deliberately NOT n/2: a binary search's first probe is the middle
    // element, so a median target would be a 1-probe cherry-pick.
    let point_id = 731_947.0f64.min((n - 1) as f64);

    // ======================= correctness =======================
    println!("\n## correctness (exact equality vs SQLite required)");

    // Q1 full scan
    let (sq_cnt, sq_sum) = sqlite_count_sum(&conn, "SELECT COUNT(*), SUM(amount) FROM events_pk", &[]);
    let q1 = Query::SumAll { value_col: 2 };
    let (p_sum, _) = engine.prepare(&q1, false);
    let p_sum = p_sum.unwrap();
    verify_program(&p_sum).expect("rul verify Q1");
    println!("Q1 rul .rl program size: {} bytes", program_size_bytes(&p_sum));
    let inp = engine.inputs(&q1, None);
    let rul_sum = run_scalar(&p_sum, &inp);
    assert_eq!(rul_sum, sq_sum, "Q1 sum mismatch");
    assert_eq!(ds.n as i64, sq_cnt);
    println!("Q1 PASS count={sq_cnt} sum={sq_sum}");

    // Q2 selective filter
    let (sq2_cnt, sq2_sum) = sqlite_count_sum(&conn, "SELECT COUNT(*), SUM(amount) FROM events_pk WHERE amount > ?1", &[&thr]);
    let q2 = Query::FilterAgg { filter_col: 2, pred: Pred::Gt, thr, count: false };
    let (p2s, _) = engine.prepare(&q2, false);
    let p2s = p2s.unwrap();
    let q2c = Query::FilterAgg { filter_col: 2, pred: Pred::Gt, thr, count: true };
    let (_, p2c) = engine.prepare(&q2c, false);
    let p2c = p2c.unwrap();
    println!("Q2 rul .rl program size: {} bytes (sum), {} bytes (count)", program_size_bytes(&p2s), program_size_bytes(&p2c));
    let inp2 = engine.inputs(&q2, None);
    let rul2_sum = run_scalar(&p2s, &inp2);
    let rul2_cnt = run_scalar(&p2c, &inp2) as i64;
    assert_eq!(rul2_sum, sq2_sum, "Q2 sum mismatch");
    assert_eq!(rul2_cnt, sq2_cnt, "Q2 count mismatch");
    println!("Q2 PASS count={sq2_cnt} sum={sq2_sum} (selectivity {:.2}%)", 100.0 * sq2_cnt as f64 / n as f64);

    // Q2c clustered layout
    let (sq2c_cnt, sq2c_sum) = sqlite_count_sum(&conn, "SELECT COUNT(*), SUM(amount) FROM events_clustered WHERE amount > ?1", &[&thr]);
    let inp2c = engine.inputs(&q2, Some(&cl));
    assert_eq!(run_scalar(&p2s, &inp2c), sq2c_sum, "Q2c sum mismatch");
    assert_eq!(run_scalar(&p2c, &inp2c) as i64, sq2c_cnt, "Q2c count mismatch");
    println!("Q2c PASS count={sq2c_cnt} sum={sq2c_sum}");

    // Q3 range on PK
    let (sq3_cnt, sq3_sum) = sqlite_count_sum(&conn, "SELECT COUNT(*), SUM(amount) FROM events_pk WHERE id >= ?1 AND id < ?2", &[&(range_lo as i64), &(range_hi as i64)]);
    let q3 = Query::RangeAgg { lo: range_lo, hi: range_hi, count: false };
    let (p3s, _) = engine.prepare(&q3, false);
    let p3s = p3s.unwrap();
    let q3c = Query::RangeAgg { lo: range_lo, hi: range_hi, count: true };
    let (_, p3c) = engine.prepare(&q3c, false);
    let p3c = p3c.unwrap();
    let inp3 = engine.inputs(&q3, None);
    assert_eq!(run_scalar(&p3s, &inp3), sq3_sum, "Q3 sum mismatch");
    assert_eq!(run_scalar(&p3c, &inp3) as i64, sq3_cnt, "Q3 count mismatch");
    println!("Q3 PASS count={sq3_cnt} sum={sq3_sum}");

    // Q3 v2 — PK index range: binary-search bounds + rul ReduceSum on slice.
    let (r_start, r_end) = engine.range_bounds(range_lo, range_hi);
    assert_eq!((r_end - r_start) as i64, sq3_cnt, "Q3 v2 count mismatch");
    let slice_len = r_end - r_start;
    let q3v2 = Query::SumAll { value_col: 2 };
    let (p3v2, _) = Engine::prepare_sized(slice_len, &q3v2, false);
    let p3v2 = p3v2.unwrap();
    verify_program(&p3v2).expect("rul verify Q3 v2");
    let slice_amounts: Vec<f64> = pk_index.amounts[r_start..r_end].to_vec();
    let rul3v2_sum = run_scalar(&p3v2, &[slice_amounts.as_slice()]);
    assert_eq!(rul3v2_sum, sq3_sum, "Q3 v2 sum mismatch");
    println!("Q3-v2 PASS (index range) count={sq3_cnt} sum={sq3_sum}");

    // Q4 point lookup
    let sq4: f64 = conn.query_row("SELECT amount FROM events_pk WHERE id = ?1", params![point_id as i64], |r| r.get(0)).expect("sqlite point");
    let q4 = Query::PointLookup { target_id: point_id };
    let (p4, _) = engine.prepare(&q4, false);
    let p4 = p4.unwrap();
    let inp4 = engine.inputs(&q4, None);
    assert_eq!(run_scalar(&p4, &inp4), sq4, "Q4 mismatch");
    println!("Q4 PASS amount={sq4}");

    // Q4 v2 — PK index point lookup: binary search, no scan.
    let rul4v2 = engine.point(point_id).expect("Q4 v2 id not found");
    assert_eq!(rul4v2, sq4, "Q4 v2 mismatch");
    println!("Q4-v2 PASS (index point lookup) amount={sq4}");

    // Q5 group by category
    let mut stmt = conn.prepare("SELECT category, COUNT(*), SUM(amount) FROM events_pk GROUP BY category ORDER BY category").expect("prep group");
    let sq_groups: Vec<(i64, i64, f64)> = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).expect("group query").collect::<Result<_, _>>().expect("group rows");
    drop(stmt);
    assert_eq!(sq_groups.len(), 16);
    let mut group_progs: Vec<(RulProgram, RulProgram)> = Vec::new();
    for g in 0..16 {
        let qs = Query::GroupAgg { group: g as f64, count: false };
        let (ps, _) = engine.prepare(&qs, false);
        let qc = Query::GroupAgg { group: g as f64, count: true };
        let (_, pc) = engine.prepare(&qc, false);
        group_progs.push((ps.unwrap(), pc.unwrap()));
    }
    let inp5 = engine.inputs(&Query::GroupAgg { group: 0.0, count: false }, None);
    for (g, (ps, pc)) in group_progs.iter().enumerate() {
        let s = run_scalar(ps, &inp5);
        let c = run_scalar(pc, &inp5) as i64;
        let (sg, sc, ss) = sq_groups[g];
        assert_eq!(sg, g as i64);
        assert_eq!(c, sc, "Q5 count mismatch group {g}");
        assert_eq!(s, ss, "Q5 sum mismatch group {g}");
    }
    println!("Q5 PASS 16 groups, counts and sums exact");

    // Q5 v3 — single-pass glue group-by, same exact-equality gate.
    let (gb_counts, gb_sums) = group_by_single_pass(&cat_u8, &ds.amount);
    for g in 0..16 {
        let (_, sc, ss) = sq_groups[g];
        assert_eq!(gb_counts[g], sc, "Q5 v3 count mismatch group {g}");
        assert_eq!(gb_sums[g], ss, "Q5 v3 sum mismatch group {g}");
    }
    println!("Q5-v3 PASS (single-pass glue group-by) 16 groups exact");

    // ======================= timing =======================
    println!("\n## timings (median; warmup 3; rul includes per-run verify)");

    let (p1_mc, _) = engine.prepare(&q1, true);
    let p1_mc = p1_mc.unwrap();
    let (p2_mc, _) = engine.prepare(&q2, true);
    let p2_mc = p2_mc.unwrap();
    let (_, p2c_mc) = engine.prepare(&q2c, true);
    let p2c_mc = p2c_mc.unwrap();
    let zm_amount = build_zone_map(&ds.amount);
    let zm_amount_clustered = build_zone_map(&cl.amount);

    let mut rows: Vec<(String, String, std::time::Duration)> = Vec::new();
    let mut add = |q: &str, eng: &str, d: std::time::Duration| rows.push((q.to_string(), eng.to_string(), d));

    add("Q1 full-scan agg", "SQLite (row store, warm cache)", median_time(21, || {
        std::hint::black_box(sqlite_count_sum(&conn, "SELECT COUNT(*), SUM(amount) FROM events_pk", &[]));
    }));
    add("Q1 full-scan agg", "rul Tier2 single-core", median_time(21, || {
        std::hint::black_box(run_scalar(&p_sum, &inp));
    }));
    add("Q1 full-scan agg", "rul Tier2 multicore", median_time(21, || {
        std::hint::black_box(run_scalar(&p1_mc, &inp));
    }));

    add("Q2 filter agg ~1%", "SQLite (full scan)", median_time(21, || {
        std::hint::black_box(sqlite_count_sum(&conn, "SELECT COUNT(*), SUM(amount) FROM events_pk WHERE amount > ?1", &[&thr]));
    }));
    add("Q2 filter agg ~1%", "rul Tier2 single-core (2 programs)", median_time(21, || {
        std::hint::black_box(run_scalar(&p2s, &inp2));
        std::hint::black_box(run_scalar(&p2c, &inp2));
    }));
    add("Q2 filter agg ~1%", "rul Tier2 single-core + zonemap", median_time(21, || {
        std::hint::black_box(run_scalar_zm(&p2s, &inp2, &zm_amount));
        std::hint::black_box(run_scalar_zm(&p2c, &inp2, &zm_amount));
    }));
    add("Q2 filter agg ~1%", "rul Tier2 multicore (2 programs)", median_time(21, || {
        std::hint::black_box(run_scalar(&p2_mc, &inp2));
        std::hint::black_box(run_scalar(&p2c_mc, &inp2));
    }));

    add("Q2c filter agg, clustered", "SQLite (scan, no index)", median_time(21, || {
        std::hint::black_box(sqlite_count_sum(&conn, "SELECT COUNT(*), SUM(amount) FROM events_clustered WHERE amount > ?1", &[&thr]));
    }));
    add("Q2c filter agg, clustered", "rul Tier2 single-core (2 programs)", median_time(21, || {
        std::hint::black_box(run_scalar(&p2s, &inp2c));
        std::hint::black_box(run_scalar(&p2c, &inp2c));
    }));
    add("Q2c filter agg, clustered", "rul Tier2 single-core + zonemap", median_time(21, || {
        std::hint::black_box(run_scalar_zm(&p2s, &inp2c, &zm_amount_clustered));
        std::hint::black_box(run_scalar_zm(&p2c, &inp2c, &zm_amount_clustered));
    }));

    // Diagnostic (NOT a like-for-like comparison): SUM-only rul program,
    // isolating the zonemap effect. SQLite always computes COUNT+SUM in one
    // statement above; a rul COUNT program cannot use the fast predicated
    // zonemap kernel (its value input is a constant, not the filtered
    // column), so count+sum totals hide most of the skipping effect.
    add("Q2-diag SUM only, random layout", "rul Tier2 single-core", median_time(21, || {
        std::hint::black_box(run_scalar(&p2s, &inp2));
    }));
    add("Q2-diag SUM only, random layout", "rul Tier2 single-core + zonemap", median_time(21, || {
        std::hint::black_box(run_scalar_zm(&p2s, &inp2, &zm_amount));
    }));
    add("Q2c-diag SUM only, clustered", "rul Tier2 single-core", median_time(21, || {
        std::hint::black_box(run_scalar(&p2s, &inp2c));
    }));
    add("Q2c-diag SUM only, clustered", "rul Tier2 single-core + zonemap", median_time(21, || {
        std::hint::black_box(run_scalar_zm(&p2s, &inp2c, &zm_amount_clustered));
    }));

    add("Q3 PK range 1000 rows", "SQLite (B-tree index)", median_time(51, || {
        std::hint::black_box(sqlite_count_sum(&conn, "SELECT COUNT(*), SUM(amount) FROM events_pk WHERE id >= ?1 AND id < ?2", &[&(range_lo as i64), &(range_hi as i64)]));
    }));
    // NOTE: `NOT INDEXED` does NOT force a scan for rowid lookups — the
    // rowid B-tree *is* the table. A genuine SQLite full scan needs a table
    // with no index at all: events_clustered (verified with EXPLAIN below).
    add("Q3 PK range 1000 rows", "SQLite full scan (no-index table)", median_time(21, || {
        std::hint::black_box(sqlite_count_sum(&conn, "SELECT COUNT(*), SUM(amount) FROM events_clustered WHERE id >= ?1 AND id < ?2", &[&(range_lo as i64), &(range_hi as i64)]));
    }));
    add("Q3 PK range 1000 rows", "rul Tier2 single-core (2 programs, full scan)", median_time(21, || {
        std::hint::black_box(run_scalar(&p3s, &inp3));
        std::hint::black_box(run_scalar(&p3c, &inp3));
    }));
    add("Q3 PK range 1000 rows", "rul-sqlite v2 (PK index bounds + rul slice sum)", median_time(51, || {
        let (s, e) = pk_index.range_bounds(range_lo, range_hi);
        std::hint::black_box(e - s);
        let slice_ref: &[f64] = &pk_index.amounts[s..e];
        std::hint::black_box(run_scalar(&p3v2, &[slice_ref]));
    }));

    add("Q4 point lookup", "SQLite (B-tree index)", median_time(201, || {
        let _: f64 = conn.query_row("SELECT amount FROM events_pk WHERE id = ?1", params![point_id as i64], |r| r.get(0)).expect("point");
    }));
    add("Q4 point lookup", "SQLite full scan (no-index table)", median_time(21, || {
        let _: f64 = conn.query_row("SELECT amount FROM events_clustered WHERE id = ?1", params![point_id as i64], |r| r.get(0)).expect("point scan");
    }));
    add("Q4 point lookup", "rul Tier2 single-core (full scan, no index exists)", median_time(21, || {
        std::hint::black_box(run_scalar(&p4, &inp4));
    }));
    add("Q4 point lookup", "rul-sqlite v2 (PK index binary search)", median_time(201, || {
        std::hint::black_box(pk_index.point(point_id));
    }));

    let group_progs_mc: Vec<(RulProgram, RulProgram)> = (0..16)
        .map(|g| {
            let qs = Query::GroupAgg { group: g as f64, count: false };
            let (ps, _) = engine.prepare(&qs, true);
            let qc = Query::GroupAgg { group: g as f64, count: true };
            let (_, pc) = engine.prepare(&qc, true);
            (ps.unwrap(), pc.unwrap())
        })
        .collect();
    add("Q5 group-by 16 groups", "SQLite (single pass)", median_time(11, || {
        let mut st = conn.prepare_cached("SELECT category, COUNT(*), SUM(amount) FROM events_pk GROUP BY category ORDER BY category").expect("prep");
        let v: Vec<(i64, i64, f64)> = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).expect("q").collect::<Result<_, _>>().expect("rows");
        std::hint::black_box(v);
    }));
    add("Q5 group-by 16 groups", "rul Tier2 single-core (32 programs = 32 passes)", median_time(11, || {
        for (ps, pc) in &group_progs {
            std::hint::black_box(run_scalar(ps, &inp5));
            std::hint::black_box(run_scalar(pc, &inp5));
        }
    }));
    add("Q5 group-by 16 groups", "rul Tier2 multicore (32 programs)", median_time(11, || {
        for (ps, pc) in &group_progs_mc {
            std::hint::black_box(run_scalar(ps, &inp5));
            std::hint::black_box(run_scalar(pc, &inp5));
        }
    }));
    add("Q5 group-by 16 groups", "rul-sqlite v3 (single-pass glue group-by, u8 category)", median_time(11, || {
        std::hint::black_box(group_by_single_pass(&cat_u8, &ds.amount));
    }));

    // Q4 diagnostic (audit DO NOW #4): mixed-key point lookups. The Q4
    // headline repeats ONE warm key; this diagnostic cycles 10,000
    // pseudo-random keys (splitmix64, fixed seed, all valid ids) and
    // reports the per-lookup average for both engines, SQLite via a
    // prepared statement (its fair best case). Labelled diagnostic —
    // it does not replace the headline rows above.
    {
        let mut rng = SplitMix64(0xD1A6_0000_0001);
        let keys: Vec<i64> = (0..10_000).map(|_| (rng.next_u64() % (n as u64)) as i64).collect();
        // correctness spot-check on the first 100 keys
        let mut st = conn.prepare_cached("SELECT amount FROM events_pk WHERE id = ?1").expect("prep diag");
        for &k in keys.iter().take(100) {
            let sq: f64 = st.query_row(params![k], |r| r.get(0)).expect("diag sqlite");
            assert_eq!(pk_index.point(k as f64), Some(sq), "Q4-diag mismatch key {k}");
        }
        let per_key = |f: &mut dyn FnMut(i64)| -> std::time::Duration {
            for _ in 0..3 { for &k in &keys { f(k); } }
            let t = Instant::now();
            for &k in &keys { f(k); }
            t.elapsed() / (keys.len() as u32)
        };
        let d_index = per_key(&mut |k| { std::hint::black_box(pk_index.point(k as f64)); });
        let d_sqlite = per_key(&mut |k| {
            let v: f64 = st.query_row(params![k], |r| r.get(0)).expect("diag sqlite timed");
            std::hint::black_box(v);
        });
        drop(st);
        println!("\n## Q4 mixed-key diagnostic (10,000 random keys, per-lookup average)");
        println!("rul-sqlite v2 index: {} per lookup | SQLite prepared: {} per lookup", fmt_ms(d_index), fmt_ms(d_sqlite));
        rows.push(("Q4-diag mixed keys (per lookup)".to_string(), "rul-sqlite v2 (PK index binary search)".to_string(), d_index));
        rows.push(("Q4-diag mixed keys (per lookup)".to_string(), "SQLite (prepared, B-tree)".to_string(), d_sqlite));
    }

    println!("\n## sqlite query plans (proof the index/scan labels are real)");
    for (label, sql) in [
        ("Q3 indexed", "EXPLAIN QUERY PLAN SELECT COUNT(*), SUM(amount) FROM events_pk WHERE id >= 500000 AND id < 501000"),
        ("Q3 scan", "EXPLAIN QUERY PLAN SELECT COUNT(*), SUM(amount) FROM events_clustered WHERE id >= 500000 AND id < 501000"),
        ("Q4 indexed", "EXPLAIN QUERY PLAN SELECT amount FROM events_pk WHERE id = 500000"),
        ("Q4 scan", "EXPLAIN QUERY PLAN SELECT amount FROM events_clustered WHERE id = 500000"),
    ] {
        let mut st = conn.prepare(sql).expect("explain prep");
        let plan: Vec<String> = st.query_map([], |r| r.get::<_, String>(3)).expect("explain").collect::<Result<_, _>>().expect("plan rows");
        println!("{label}: {}", plan.join(" | "));
    }

    println!("\n| query | engine | median |");
    println!("|---|---|---:|");
    for (q, e, d) in &rows {
        println!("| {q} | {e} | {} |", fmt_ms(*d));
    }
}
