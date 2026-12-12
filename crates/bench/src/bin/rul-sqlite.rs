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
    build_zone_map, gen_dataset, gen_join_dataset, gen_text_dataset,
    group_by_multi as glue_group_by_multi, group_by_single_pass, mc_allowed, program_size_bytes,
    read_col, run_scalar, run_scalar_zm, verify_program, write_col, Agg, Dataset, Engine,
    JoinEngine, Pred, Query, RulProgram, SplitMix64, TextEngine, COL_CITY, COL_STATUS,
};
use rusqlite::{params, Connection};

// ---------------------------------------------------------------------------
// SQLite setup (harness-only: the reference opponent)
// ---------------------------------------------------------------------------

fn setup_sqlite(ds: &Dataset, db_path: &Path) -> Connection {
    if db_path.exists() {
        let conn = Connection::open(db_path).expect("open existing db");
        if let Ok(cnt) =
            conn.query_row("SELECT COUNT(*) FROM events_pk", [], |r| r.get::<_, i64>(0))
        {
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
        let mut st = tx
            .prepare("INSERT INTO events_pk(id, category, amount) VALUES (?1, ?2, ?3)")
            .expect("prep pk");
        for i in 0..ds.n {
            st.execute(params![
                ds.id[i] as i64,
                ds.category[i] as i64,
                ds.amount[i]
            ])
            .expect("insert pk");
        }
        let cl = ds.clustered();
        let mut st2 = tx
            .prepare("INSERT INTO events_clustered(id, category, amount) VALUES (?1, ?2, ?3)")
            .expect("prep clustered");
        for i in 0..ds.n {
            st2.execute(params![
                cl.id[i] as i64,
                cl.category[i] as i64,
                cl.amount[i]
            ])
            .expect("insert clustered");
        }
    }
    tx.commit().expect("commit");
    conn
}

/// L1: the text table for the SQLite side — same rows as the text
/// dataset (id joins the numeric table), strings stored as TEXT,
/// amount duplicated as REAL so single-table aggregates compare
/// directly. A B-tree index on city gives SQLite its fair best case
/// for the point lookup, mirroring the pre-built code index on our
/// side (both builds are one-time and outside query timings).
fn setup_sqlite_text(te: &TextEngine, db_path: &Path) -> Connection {
    let tds = te.text_dataset();
    if db_path.exists() {
        let conn = Connection::open(db_path).expect("open existing text db");
        if let Ok(cnt) = conn.query_row("SELECT COUNT(*) FROM events_text", [], |r| {
            r.get::<_, i64>(0)
        }) {
            if cnt as usize == tds.base.n {
                return conn;
            }
        }
        drop(conn);
        std::fs::remove_file(db_path).unwrap();
    }
    let mut conn = Connection::open(db_path).expect("create text db");
    conn.execute_batch(
        "PRAGMA journal_mode=OFF; PRAGMA synchronous=OFF;
         CREATE TABLE events_text(id INTEGER PRIMARY KEY, city TEXT NOT NULL, status TEXT NOT NULL, amount REAL NOT NULL);
         CREATE INDEX idx_text_city ON events_text(city);",
    )
    .expect("text schema");
    let tx = conn.transaction().expect("tx");
    {
        let mut st = tx
            .prepare("INSERT INTO events_text(id, city, status, amount) VALUES (?1, ?2, ?3, ?4)")
            .expect("prep text");
        for i in 0..tds.base.n {
            st.execute(params![
                tds.base.id[i] as i64,
                tds.city.value_at(i),
                tds.status.value_at(i),
                tds.base.amount[i]
            ])
            .expect("insert text");
        }
    }
    tx.commit().expect("commit");
    conn
}

/// L2: the join tables for the SQLite side — the same rows as the
/// JoinDataset: events (with its bucket key materialised), the dim
/// table, and the fact table. Indexes on every join key give SQLite
/// its fair best case (both builds are one-time, outside timings);
/// SQLite has no hash join, so its plan is index nested-loop.
fn setup_sqlite_join(jds: &rulite_engine::JoinDataset, db_path: &Path) -> Connection {
    if db_path.exists() {
        let conn = Connection::open(db_path).expect("open existing join db");
        if let Ok(cnt) = conn.query_row("SELECT COUNT(*) FROM events_j", [], |r| r.get::<_, i64>(0))
        {
            if cnt as usize == jds.events.n {
                return conn;
            }
        }
        drop(conn);
        std::fs::remove_file(db_path).unwrap();
    }
    let mut conn = Connection::open(db_path).expect("create join db");
    conn.execute_batch(
        "PRAGMA journal_mode=OFF; PRAGMA synchronous=OFF;
         CREATE TABLE events_j(id INTEGER PRIMARY KEY, category INTEGER NOT NULL, amount REAL NOT NULL, bucket INTEGER NOT NULL);
         CREATE TABLE dim_j(category INTEGER PRIMARY KEY, bonus REAL NOT NULL, tier INTEGER NOT NULL);
         CREATE TABLE facts_j(bucket INTEGER NOT NULL, score REAL NOT NULL, region INTEGER NOT NULL);
         CREATE INDEX idx_events_j_cat ON events_j(category);
         CREATE INDEX idx_events_j_bucket ON events_j(bucket);
         CREATE INDEX idx_facts_j_bucket ON facts_j(bucket);",
    )
    .expect("join schema");
    let tx = conn.transaction().expect("tx");
    {
        let mut st = tx
            .prepare("INSERT INTO events_j(id, category, amount, bucket) VALUES (?1, ?2, ?3, ?4)")
            .expect("prep events_j");
        for i in 0..jds.events.n {
            st.execute(params![
                jds.events.id[i] as i64,
                jds.events.category[i] as i64,
                jds.events.amount[i],
                jds.bucket[i] as i64
            ])
            .expect("insert events_j");
        }
        let mut st = tx
            .prepare("INSERT INTO dim_j(category, bonus, tier) VALUES (?1, ?2, ?3)")
            .expect("prep dim_j");
        for i in 0..jds.dim_key.len() {
            st.execute(params![
                jds.dim_key[i] as i64,
                jds.dim_bonus[i],
                jds.dim_tier[i] as i64
            ])
            .expect("insert dim_j");
        }
        let mut st = tx
            .prepare("INSERT INTO facts_j(bucket, score, region) VALUES (?1, ?2, ?3)")
            .expect("prep facts_j");
        for i in 0..jds.fact_key.len() {
            st.execute(params![
                jds.fact_key[i] as i64,
                jds.fact_score[i],
                jds.fact_region[i] as i64
            ])
            .expect("insert facts_j");
        }
    }
    tx.commit().expect("commit");
    conn
}

// COUNT stays non-null even when the fixed Q9 range misses every row.
type MultiAgg = (i64, Option<f64>, Option<f64>, Option<f64>, Option<f64>);

fn sqlite_multi_pred(conn: &Connection) -> MultiAgg {
    conn.query_row(
        "SELECT COUNT(*), SUM(amount), MIN(amount), MAX(amount), AVG(amount) FROM events_pk \
             WHERE amount > 5000 AND category = 7 AND id >= 100000 AND id < 200000",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
    )
    .expect("sqlite multi-pred")
}

fn sqlite_count_sum(conn: &Connection, sql: &str, p: &[&dyn rusqlite::ToSql]) -> (i64, f64) {
    conn.query_row(sql, p, |r| Ok((r.get::<_, i64>(0)?, r.get::<_, f64>(1)?)))
        .expect("sqlite count/sum query")
}

// ---------------------------------------------------------------------------
// Benchmark driver
// ---------------------------------------------------------------------------

fn main() {
    let n: usize = std::env::var("RULITE_N")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1_000_000);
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
        Dataset {
            n,
            id,
            category,
            amount,
        }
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
    println!(
        "v2 PK index built in {:?} (one-time, sorted SoA, {} rows)",
        pk_index.build_time,
        pk_index.ids.len()
    );
    let t_cat = Instant::now();
    let cat_u8: Vec<u8> = engine.categories_u8();
    println!(
        "v3 u8 category array built in {:?} (one-time, for single-pass group-by)",
        t_cat.elapsed()
    );
    println!("v3 MultiCore policy for this run: mc_allowed(n={n}) = {} (gate: n>=4,000,000 and >=4 cores)", mc_allowed(n));

    let t_load = Instant::now();
    let conn = setup_sqlite(ds, &data_dir.join("events.db"));
    println!(
        "sqlite db ready in {:?} (includes one-time insert if db was absent)",
        t_load.elapsed()
    );
    let sqlite_ver: String = conn
        .query_row("SELECT sqlite_version()", [], |r| r.get(0))
        .expect("sqlite version");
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
    let (sq_cnt, sq_sum) =
        sqlite_count_sum(&conn, "SELECT COUNT(*), SUM(amount) FROM events_pk", &[]);
    let q1 = Query::SumAll { value_col: 2 };
    let (p_sum, _) = engine.prepare(&q1, false);
    let p_sum = p_sum.unwrap();
    verify_program(&p_sum).expect("rul verify Q1");
    println!(
        "Q1 rul .rl program size: {} bytes",
        program_size_bytes(&p_sum)
    );
    let inp = engine.inputs(&q1, None);
    let rul_sum = run_scalar(&p_sum, &inp);
    assert_eq!(rul_sum, sq_sum, "Q1 sum mismatch");
    assert_eq!(ds.n as i64, sq_cnt);
    println!("Q1 PASS count={sq_cnt} sum={sq_sum}");

    // Q2 selective filter
    let (sq2_cnt, sq2_sum) = sqlite_count_sum(
        &conn,
        "SELECT COUNT(*), SUM(amount) FROM events_pk WHERE amount > ?1",
        &[&thr],
    );
    let q2 = Query::FilterAgg {
        filter_col: 2,
        pred: Pred::Gt,
        thr,
        count: false,
    };
    let (p2s, _) = engine.prepare(&q2, false);
    let p2s = p2s.unwrap();
    let q2c = Query::FilterAgg {
        filter_col: 2,
        pred: Pred::Gt,
        thr,
        count: true,
    };
    let (_, p2c) = engine.prepare(&q2c, false);
    let p2c = p2c.unwrap();
    println!(
        "Q2 rul .rl program size: {} bytes (sum), {} bytes (count)",
        program_size_bytes(&p2s),
        program_size_bytes(&p2c)
    );
    let inp2 = engine.inputs(&q2, None);
    let rul2_sum = run_scalar(&p2s, &inp2);
    let rul2_cnt = run_scalar(&p2c, &inp2) as i64;
    assert_eq!(rul2_sum, sq2_sum, "Q2 sum mismatch");
    assert_eq!(rul2_cnt, sq2_cnt, "Q2 count mismatch");
    println!(
        "Q2 PASS count={sq2_cnt} sum={sq2_sum} (selectivity {:.2}%)",
        100.0 * sq2_cnt as f64 / n as f64
    );

    let amount_gt = engine.prepare_amount_gt(thr).unwrap();
    assert_eq!(amount_gt.execute(), (sq2_cnt as u64, sq2_sum));
    println!("Q2 prepared exact, packed={}", amount_gt.is_packed());

    // Q2c clustered layout
    let (sq2c_cnt, sq2c_sum) = sqlite_count_sum(
        &conn,
        "SELECT COUNT(*), SUM(amount) FROM events_clustered WHERE amount > ?1",
        &[&thr],
    );
    let inp2c = engine.inputs(&q2, Some(&cl));
    assert_eq!(run_scalar(&p2s, &inp2c), sq2c_sum, "Q2c sum mismatch");
    assert_eq!(
        run_scalar(&p2c, &inp2c) as i64,
        sq2c_cnt,
        "Q2c count mismatch"
    );
    println!("Q2c PASS count={sq2c_cnt} sum={sq2c_sum}");

    // Q3 range on PK
    let (sq3_cnt, sq3_sum) = sqlite_count_sum(
        &conn,
        "SELECT COUNT(*), SUM(amount) FROM events_pk WHERE id >= ?1 AND id < ?2",
        &[&(range_lo as i64), &(range_hi as i64)],
    );
    let q3 = Query::RangeAgg {
        lo: range_lo,
        hi: range_hi,
        count: false,
    };
    let (p3s, _) = engine.prepare(&q3, false);
    let p3s = p3s.unwrap();
    let q3c = Query::RangeAgg {
        lo: range_lo,
        hi: range_hi,
        count: true,
    };
    let (_, p3c) = engine.prepare(&q3c, false);
    let p3c = p3c.unwrap();
    let inp3 = engine.inputs(&q3, None);
    assert_eq!(run_scalar(&p3s, &inp3), sq3_sum, "Q3 sum mismatch");
    assert_eq!(run_scalar(&p3c, &inp3) as i64, sq3_cnt, "Q3 count mismatch");
    println!("Q3 PASS count={sq3_cnt} sum={sq3_sum}");

    // Q3 v2 — PK index range: checked engine bounds + rul ReduceSum on slice.
    let (r_start, r_end) = engine.range_bounds(range_lo, range_hi);
    assert_eq!((r_end - r_start) as i64, sq3_cnt, "Q3 v2 count mismatch");
    let slice_len = r_end - r_start;
    let q3v2 = Query::SumAll { value_col: 2 };
    let (p3v2, _) = Engine::prepare_sized(slice_len, &q3v2, false);
    let p3v2 = p3v2.unwrap();
    verify_program(&p3v2).expect("rul verify Q3 v2");
    let slice_amounts = &pk_index.amounts[r_start..r_end];
    let rul3v2_sum = run_scalar(&p3v2, &[slice_amounts]);
    let tile_sum = rulite_engine::TileSum::prepare(slice_len);
    let reduce_range = |v: &[f64]| match &tile_sum {
        Some(plan) => plan.execute(v).expect("Q3 slice changed length"),
        None => run_scalar(&p3v2, &[v]),
    };
    assert_eq!(reduce_range(slice_amounts).to_bits(), rul3v2_sum.to_bits());
    assert_eq!(rul3v2_sum, sq3_sum, "Q3 v2 sum mismatch");
    println!("Q3-v2 PASS (index range) count={sq3_cnt} sum={sq3_sum}");

    // Q4 point lookup
    let sq4: f64 = conn
        .query_row(
            "SELECT amount FROM events_pk WHERE id = ?1",
            params![point_id as i64],
            |r| r.get(0),
        )
        .expect("sqlite point");
    let q4 = Query::PointLookup {
        target_id: point_id,
    };
    let (p4, _) = engine.prepare(&q4, false);
    let p4 = p4.unwrap();
    let inp4 = engine.inputs(&q4, None);
    assert_eq!(run_scalar(&p4, &inp4), sq4, "Q4 mismatch");
    println!("Q4 PASS amount={sq4}");

    // Q4 v2 — direct on certified dense IDs, binary search otherwise.
    let rul4v2 = engine.point(point_id).expect("Q4 v2 id not found");
    assert_eq!(rul4v2, sq4, "Q4 v2 mismatch");
    println!("Q4-v2 PASS (index point lookup) amount={sq4}");

    // Q5 group by category
    let mut stmt = conn.prepare("SELECT category, COUNT(*), SUM(amount) FROM events_pk GROUP BY category ORDER BY category").expect("prep group");
    let sq_groups: Vec<(i64, i64, f64)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .expect("group query")
        .collect::<Result<_, _>>()
        .expect("group rows");
    drop(stmt);
    assert_eq!(sq_groups.len(), 16);
    let mut group_progs: Vec<(RulProgram, RulProgram)> = Vec::new();
    for g in 0..16 {
        let qs = Query::GroupAgg {
            group: g as f64,
            count: false,
        };
        let (ps, _) = engine.prepare(&qs, false);
        let qc = Query::GroupAgg {
            group: g as f64,
            count: true,
        };
        let (_, pc) = engine.prepare(&qc, false);
        group_progs.push((ps.unwrap(), pc.unwrap()));
    }
    let inp5 = engine.inputs(
        &Query::GroupAgg {
            group: 0.0,
            count: false,
        },
        None,
    );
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

    // ================= Phase 1 gates (Q6–Q10) =================
    // Q6 MIN/MAX — whole column (rul ReduceMin/ReduceMax) and filtered
    // (masked reduce programs), incl. the empty-selection NULL case.
    let (sq_min, sq_max): (Option<f64>, Option<f64>) = conn
        .query_row("SELECT MIN(amount), MAX(amount) FROM events_pk", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .expect("sqlite min/max");
    assert_eq!(engine.minmax_all(2, false), sq_min, "Q6 min mismatch");
    assert_eq!(engine.minmax_all(2, true), sq_max, "Q6 max mismatch");
    let (sq_fmin, sq_fmax): (Option<f64>, Option<f64>) = conn
        .query_row(
            "SELECT MIN(amount), MAX(amount) FROM events_pk WHERE amount > ?1",
            params![thr],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .expect("sqlite filtered min/max");
    let fr = |agg: Agg| Query::FilterReduce {
        filter_col: 2,
        pred: Pred::Gt,
        thr,
        agg,
    };
    assert_eq!(
        engine.filter_reduce(&fr(Agg::Min)),
        sq_fmin,
        "Q6 filtered min mismatch"
    );
    assert_eq!(
        engine.filter_reduce(&fr(Agg::Max)),
        sq_fmax,
        "Q6 filtered max mismatch"
    );
    let (sq_emin, sq_emax): (Option<f64>, Option<f64>) = conn
        .query_row(
            "SELECT MIN(amount), MAX(amount) FROM events_pk WHERE amount > 20000",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .expect("sqlite empty min/max");
    assert_eq!(
        (sq_emin, sq_emax),
        (None, None),
        "sqlite empty min/max should be NULL"
    );
    let fre = |agg: Agg| Query::FilterReduce {
        filter_col: 2,
        pred: Pred::Gt,
        thr: 20_000.0,
        agg,
    };
    assert_eq!(
        engine.filter_reduce(&fre(Agg::Min)),
        None,
        "Q6 empty min must be None"
    );
    assert_eq!(
        engine.filter_reduce(&fre(Agg::Max)),
        None,
        "Q6 empty max must be None"
    );
    assert_eq!(
        engine.filter_reduce(&fre(Agg::Sum)),
        None,
        "Q6 empty sum must be None (SQLite NULL)"
    );
    assert_eq!(
        engine.filter_reduce(&fre(Agg::Avg)),
        None,
        "Q6 empty avg must be None (SQLite NULL)"
    );
    assert_eq!(
        engine.filter_reduce(&fre(Agg::Count)),
        Some(0.0),
        "Q6 empty count must be 0"
    );
    println!(
        "Q6 PASS min={} max={} filtered min={} max={} (empty selection → NULL semantics exact)",
        sq_min.unwrap(),
        sq_max.unwrap(),
        sq_fmin.unwrap(),
        sq_fmax.unwrap()
    );

    // Q7 AVG — native composed frame (SUM+COUNT in one engine call),
    // whole column and filtered.
    let sq_avg: Option<f64> = conn
        .query_row("SELECT AVG(amount) FROM events_pk", [], |r| r.get(0))
        .expect("sqlite avg");
    assert_eq!(engine.avg_all(2), sq_avg, "Q7 avg mismatch");
    let sq_favg: Option<f64> = conn
        .query_row(
            "SELECT AVG(amount) FROM events_pk WHERE amount > ?1",
            params![thr],
            |r| r.get(0),
        )
        .expect("sqlite filtered avg");
    assert_eq!(
        engine.filter_reduce(&fr(Agg::Avg)),
        sq_favg,
        "Q7 filtered avg mismatch"
    );
    println!(
        "Q7 PASS avg={} filtered avg={}",
        sq_avg.unwrap(),
        sq_favg.unwrap()
    );

    // Q8 exact COUNT DISTINCT (glue hash-set kernel) on category and amount.
    let sq_dc_cat: i64 = conn
        .query_row("SELECT COUNT(DISTINCT category) FROM events_pk", [], |r| {
            r.get(0)
        })
        .expect("sqlite distinct cat");
    let sq_dc_amt: i64 = conn
        .query_row("SELECT COUNT(DISTINCT amount) FROM events_pk", [], |r| {
            r.get(0)
        })
        .expect("sqlite distinct amt");
    assert_eq!(
        engine.count_distinct(1),
        sq_dc_cat,
        "Q8 distinct category mismatch"
    );
    assert_eq!(
        engine.count_distinct(2),
        sq_dc_amt,
        "Q8 distinct amount mismatch"
    );
    println!("Q8 PASS count-distinct category={sq_dc_cat} amount={sq_dc_amt}");

    // Q9 multi-predicate AND (amount>5000 AND category=7 AND id in
    // [100000, 200000)) feeding COUNT/SUM/MIN/MAX/AVG — rul programs
    // and the single-pass glue AggSet, both vs SQLite.
    let (sq9_cnt, sq9_sum, sq9_min, sq9_max, sq9_avg) = sqlite_multi_pred(&conn);
    let mf = |agg: Agg| Query::MultiFilterAgg {
        preds: vec![
            (2, Pred::Gt, 5000.0),
            (1, Pred::Eq, 7.0),
            (0, Pred::Ge, 100_000.0),
            (0, Pred::Lt, 200_000.0),
        ],
        agg,
    };
    assert_eq!(
        engine.filter_reduce(&mf(Agg::Count)),
        Some(sq9_cnt as f64),
        "Q9 count mismatch"
    );
    assert_eq!(
        engine.filter_reduce(&mf(Agg::Sum)),
        sq9_sum,
        "Q9 sum mismatch"
    );
    assert_eq!(
        engine.filter_reduce(&mf(Agg::Min)),
        sq9_min,
        "Q9 min mismatch"
    );
    assert_eq!(
        engine.filter_reduce(&mf(Agg::Max)),
        sq9_max,
        "Q9 max mismatch"
    );
    assert_eq!(
        engine.filter_reduce(&mf(Agg::Avg)),
        sq9_avg,
        "Q9 avg mismatch"
    );
    let glue9 = engine.filter_agg_glue(&mf(Agg::Count));
    assert_eq!(glue9.count, sq9_cnt, "Q9 glue count mismatch");
    assert_eq!(
        glue9.sum,
        sq9_sum.unwrap_or_default(),
        "Q9 glue sum mismatch"
    );
    assert_eq!(glue9.min, sq9_min, "Q9 glue min mismatch");
    assert_eq!(glue9.max, sq9_max, "Q9 glue max mismatch");
    assert_eq!(glue9.avg(), sq9_avg, "Q9 glue avg mismatch");
    println!("Q9 PASS multi-pred AND count={sq9_cnt} sum={sq9_sum:?} min={sq9_min:?} max={sq9_max:?} avg={sq9_avg:?} (rul + glue)");

    // Q10 multi-column GROUP BY (single-pass glue): (category, amount)
    // two real columns via the engine, and (category, amount-bucket)
    // with a materialised bucket column via the kernel directly.
    let mut stmt = conn
        .prepare("SELECT category, amount, COUNT(*), SUM(amount) FROM events_pk GROUP BY category, amount ORDER BY category, amount")
        .expect("prep group multi");
    let sq10: Vec<(f64, f64, i64, f64)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .expect("group multi query")
        .collect::<Result<_, _>>()
        .expect("group multi rows");
    drop(stmt);
    let got10: Vec<(f64, f64, i64, f64)> = engine
        .group_by_multi(&[1, 2])
        .into_iter()
        .map(|(k, c, s)| (k[0], k[1], c, s))
        .collect();
    assert_eq!(got10, sq10, "Q10 (category, amount) group-by mismatch");
    let bucket: Vec<f64> = ds.amount.iter().map(|&a| (a / 1000.0).floor()).collect();
    let mut stmt = conn
        .prepare("SELECT category, CAST(amount/1000 AS INTEGER), COUNT(*), SUM(amount) FROM events_pk GROUP BY category, CAST(amount/1000 AS INTEGER) ORDER BY category, 2")
        .expect("prep group bucket");
    let sq10b: Vec<(f64, f64, i64, f64)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .expect("group bucket query")
        .collect::<Result<_, _>>()
        .expect("group bucket rows");
    drop(stmt);
    let got10b: Vec<(f64, f64, i64, f64)> =
        glue_group_by_multi(&[&ds.category, &bucket], &ds.amount)
            .into_iter()
            .map(|(k, c, s)| (k[0], k[1], c, s))
            .collect();
    assert_eq!(got10b, sq10b, "Q10 (category, bucket) group-by mismatch");
    println!(
        "Q10 PASS multi-column group-by: {} (category,amount) groups, {} (category,bucket) groups",
        got10.len(),
        got10b.len()
    );

    // ================= L1 gates (Q11–Q14) — dictionary TEXT =================
    // Same rows as the numeric table (identical base columns), city
    // ~200 distinct values (incl. unicode + empty string), status 12
    // duplicate-heavy values. Every shape exact vs SQLite TEXT.
    let tengine = TextEngine::new(gen_text_dataset(n));
    let tds = tengine.text_dataset();
    assert_eq!(
        tds.base.amount, ds.amount,
        "text dataset base must equal the numeric dataset"
    );
    println!(
        "L1 text dataset: city cardinality {}, status cardinality {} (dictionary + f64 code columns)",
        tds.city.dict.len(),
        tds.status.dict.len()
    );
    let t_load = Instant::now();
    let tconn = setup_sqlite_text(&tengine, &data_dir.join("events_text.db"));
    println!(
        "sqlite text db ready in {:?} (includes one-time insert if db was absent)",
        t_load.elapsed()
    );

    // Q11 text equality filter feeding COUNT/SUM/MIN/MAX/AVG — rul
    // masked-reduce programs over the code column + glue cross-check.
    let probe_city = tds.city.value_at(123_456 % n).to_string();
    let agg_row = |conn: &Connection,
                   sql: &str,
                   p: &[&dyn rusqlite::ToSql]|
     -> (i64, Option<f64>, Option<f64>, Option<f64>, Option<f64>) {
        conn.query_row(sql, p, |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })
        .expect("sqlite text agg")
    };
    let check_eq = |col: usize, colname: &str, value: &str| {
        let sql = format!("SELECT COUNT(*), SUM(amount), MIN(amount), MAX(amount), AVG(amount) FROM events_text WHERE {colname} = ?1");
        let (c, s, mn, mx, av) = agg_row(&tconn, &sql, &[&value]);
        assert_eq!(
            tengine.text_eq_agg(col, value, Agg::Count),
            Some(c as f64),
            "Q11 count {colname}={value:?}"
        );
        assert_eq!(
            tengine.text_eq_agg(col, value, Agg::Sum),
            s,
            "Q11 sum {colname}={value:?}"
        );
        assert_eq!(
            tengine.text_eq_agg(col, value, Agg::Min),
            mn,
            "Q11 min {colname}={value:?}"
        );
        assert_eq!(
            tengine.text_eq_agg(col, value, Agg::Max),
            mx,
            "Q11 max {colname}={value:?}"
        );
        assert_eq!(
            tengine.text_eq_agg(col, value, Agg::Avg),
            av,
            "Q11 avg {colname}={value:?}"
        );
        let glue = tengine.text_eq_agg_glue(col, value);
        assert_eq!(glue.count, c, "Q11 glue count {colname}={value:?}");
        assert_eq!(glue.avg(), av, "Q11 glue avg {colname}={value:?}");
        if c > 0 {
            assert_eq!(Some(glue.sum), s, "Q11 glue sum {colname}={value:?}");
        }
    };
    check_eq(COL_CITY, "city", &probe_city);
    check_eq(COL_CITY, "city", "Zürich"); // unicode value
    check_eq(COL_CITY, "city", ""); // empty string is a value, not NULL
    check_eq(COL_STATUS, "status", "completed"); // duplicate-heavy column
    check_eq(COL_CITY, "city", "NoSuchCity-xyz"); // not in dictionary → empty result
    println!("Q11 PASS text equality agg (rul + glue) city={probe_city:?}, unicode, empty-string, status, missing-value cases exact");

    // Q12 IN filter over resolved codes (glue kernel), incl. a value
    // that is not in the dictionary (matches nothing, as in SQLite).
    let in_values: Vec<&str> = vec![
        tds.city.dict.value(0).unwrap(),
        tds.city.dict.value(1).unwrap(),
        tds.city.dict.value(2).unwrap(),
        tds.city.dict.value(100).unwrap(),
        "NoSuchCity-xyz",
    ];
    let placeholders = in_values
        .iter()
        .enumerate()
        .map(|(i, _)| format!("?{}", i + 1))
        .collect::<Vec<_>>()
        .join(",");
    let sql12 = format!(
        "SELECT COUNT(*), SUM(amount), MIN(amount), MAX(amount), AVG(amount) FROM events_text WHERE city IN ({placeholders})"
    );
    let params12: Vec<&dyn rusqlite::ToSql> = in_values
        .iter()
        .map(|v| v as &dyn rusqlite::ToSql)
        .collect();
    let (c12, s12, mn12, mx12, av12) = agg_row(&tconn, &sql12, &params12);
    assert_eq!(
        tengine.text_in_agg(COL_CITY, &in_values, Agg::Count),
        Some(c12 as f64),
        "Q12 count"
    );
    assert_eq!(
        tengine.text_in_agg(COL_CITY, &in_values, Agg::Sum),
        s12,
        "Q12 sum"
    );
    assert_eq!(
        tengine.text_in_agg(COL_CITY, &in_values, Agg::Min),
        mn12,
        "Q12 min"
    );
    assert_eq!(
        tengine.text_in_agg(COL_CITY, &in_values, Agg::Max),
        mx12,
        "Q12 max"
    );
    assert_eq!(
        tengine.text_in_agg(COL_CITY, &in_values, Agg::Avg),
        av12,
        "Q12 avg"
    );
    // IN over only-missing values and IN () → empty selection semantics
    assert_eq!(
        tengine.text_in_agg(COL_CITY, &["NoSuchCity-xyz"], Agg::Count),
        Some(0.0)
    );
    assert_eq!(
        tengine.text_in_agg(COL_CITY, &["NoSuchCity-xyz"], Agg::Sum),
        None
    );
    assert_eq!(tengine.text_in_agg(COL_CITY, &[], Agg::Count), Some(0.0));
    println!(
        "Q12 PASS text IN agg count={c12} sum={} (incl. missing-value and empty-IN cases)",
        s12.unwrap()
    );

    // Q13 GROUP BY on text columns returning string keys, full result
    // equality (SQLite GROUP BY + ORDER BY, BINARY collation).
    for (col, colname) in [(COL_CITY, "city"), (COL_STATUS, "status")] {
        let sql = format!("SELECT {colname}, COUNT(*), SUM(amount) FROM events_text GROUP BY {colname} ORDER BY {colname}");
        let mut stmt = tconn.prepare(&sql).expect("prep text group");
        let sq: Vec<(String, i64, f64)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .expect("text group query")
            .collect::<Result<_, _>>()
            .expect("text group rows");
        drop(stmt);
        let got = tengine.text_group_by(col);
        assert_eq!(got, sq, "Q13 group-by {colname} mismatch");
        println!(
            "Q13 PASS group-by {colname}: {} groups, string keys exact",
            got.len()
        );
    }

    // Q14 point lookup by text key (dictionary + code index, no scan)
    // and range access over the code column via the code index.
    let (sq_row, sq_amt): (i64, f64) = tconn
        .query_row(
            "SELECT id, amount FROM events_text WHERE city = ?1 ORDER BY id LIMIT 1",
            params!["Zürich"],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .expect("sqlite text point");
    let (row14, amt14) = tengine
        .text_point(COL_CITY, "Zürich")
        .expect("Zürich must exist");
    assert_eq!(row14 as i64, sq_row, "Q14 first-row mismatch");
    assert_eq!(amt14, sq_amt, "Q14 amount mismatch");
    assert_eq!(
        tengine.text_point(COL_CITY, "NoSuchCity-xyz"),
        None,
        "Q14 missing key must be None"
    );
    let all_zurich = tengine.text_rows(COL_CITY, "Zürich");
    let sq_zurich: i64 = tconn
        .query_row(
            "SELECT COUNT(*) FROM events_text WHERE city = 'Zürich'",
            [],
            |r| r.get(0),
        )
        .expect("sqlite zurich count");
    assert_eq!(
        all_zurich.len() as i64,
        sq_zurich,
        "Q14 rows-for-key count mismatch"
    );
    // code range [0, 10) over the city code column == the IN set of
    // the first 10 dictionary strings, counted and summed both ways.
    let range_rows = tengine.text_code_range(COL_CITY, 0, 10);
    let range_sum: f64 = range_rows.iter().map(|&r| tds.base.amount[r]).sum();
    let first10: Vec<&str> = (0..10).map(|c| tds.city.dict.value(c).unwrap()).collect();
    let ph10 = first10
        .iter()
        .enumerate()
        .map(|(i, _)| format!("?{}", i + 1))
        .collect::<Vec<_>>()
        .join(",");
    let sql14 = format!("SELECT COUNT(*), SUM(amount) FROM events_text WHERE city IN ({ph10})");
    let params14: Vec<&dyn rusqlite::ToSql> =
        first10.iter().map(|v| v as &dyn rusqlite::ToSql).collect();
    let (sq_rc, sq_rs) = sqlite_count_sum(&tconn, &sql14, &params14);
    assert_eq!(
        range_rows.len() as i64,
        sq_rc,
        "Q14 code-range count mismatch"
    );
    assert_eq!(range_sum, sq_rs, "Q14 code-range sum mismatch");
    println!("Q14 PASS text point lookup (first row {sq_row}, {} rows for key) + code range [0,10) count={sq_rc}", all_zurich.len());

    // ================= L2 gates (Q15–Q17) — hash JOIN =================
    // events ⋈ dim on category (dim keys 16..19 are dim-side only and
    // must drop out of the inner join) and events ⋈ facts on bucket
    // (duplicate keys on both sides → fan-out cross product per key;
    // fact keys 1000..1199 are fact-side only and must drop out).
    let jengine = JoinEngine::new(gen_join_dataset(n));
    let jds = jengine.join_dataset();
    assert_eq!(
        jds.events.amount, ds.amount,
        "join dataset events must equal the numeric dataset"
    );
    println!(
        "L2 join dataset: dim {} rows (keys 0..20), facts {} rows (keys 0..1200, non-unique)",
        jds.dim_key.len(),
        jds.fact_key.len()
    );
    let t_load = Instant::now();
    let jconn = setup_sqlite_join(jds, &data_dir.join("events_join.db"));
    println!(
        "sqlite join db ready in {:?} (includes one-time insert if db was absent)",
        t_load.elapsed()
    );

    // Q15 inner equi-join events ⋈ dim: COUNT/SUM/MIN/MAX/AVG over
    // columns from BOTH sides, exact vs SQLite.
    let (sq15_cnt, sq15_samt, sq15_sbonus, sq15_mn, sq15_mx, sq15_av): (i64, f64, f64, f64, f64, f64) = jconn
        .query_row(
            "SELECT COUNT(*), SUM(e.amount), SUM(d.bonus), MIN(e.amount), MAX(e.amount), AVG(e.amount) \
             FROM events_j e JOIN dim_j d ON d.category = e.category",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
        )
        .expect("sqlite q15");
    let pairs15 = jengine.events_dim_join();
    assert!(
        !pairs15.build_on_left,
        "Q15 dim side must be the build side"
    );
    assert_eq!(
        pairs15.len() as i64,
        sq15_cnt,
        "Q15 joined count mismatch (dim-only keys must drop out)"
    );
    let agg15_amt = jengine.join_agg_left(&pairs15, &jds.events.amount);
    let agg15_bonus = jengine.join_agg_right(&pairs15, &jds.dim_bonus);
    assert_eq!(agg15_amt.count, sq15_cnt, "Q15 count mismatch");
    assert_eq!(agg15_amt.sum, sq15_samt, "Q15 sum(amount) mismatch");
    assert_eq!(agg15_bonus.sum, sq15_sbonus, "Q15 sum(bonus) mismatch");
    assert_eq!(agg15_amt.min, Some(sq15_mn), "Q15 min mismatch");
    assert_eq!(agg15_amt.max, Some(sq15_mx), "Q15 max mismatch");
    assert_eq!(agg15_amt.avg(), Some(sq15_av), "Q15 avg mismatch");
    println!("Q15 PASS join events⋈dim count={sq15_cnt} sum(amount)={sq15_samt} sum(bonus)={sq15_sbonus} (build=dim, probe=events)");

    // Q16 fan-out join events ⋈ facts on bucket: duplicate keys on
    // both sides — the joined count is the per-key cross product,
    // exact vs SQLite, with aggregates over both sides' columns.
    let (sq16_cnt, sq16_samt, sq16_sscore, sq16_mn, sq16_mx, sq16_av): (i64, f64, f64, f64, f64, f64) = jconn
        .query_row(
            "SELECT COUNT(*), SUM(e.amount), SUM(f.score), MIN(f.score), MAX(f.score), AVG(e.amount) \
             FROM events_j e JOIN facts_j f ON f.bucket = e.bucket",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
        )
        .expect("sqlite q16");
    let pairs16 = jengine.events_facts_join();
    assert!(
        !pairs16.build_on_left,
        "Q16 fact side must be the build side"
    );
    assert_eq!(
        pairs16.len() as i64,
        sq16_cnt,
        "Q16 joined count mismatch (cross-product semantics)"
    );
    // With n/50 facts across 1200 keys, small fixtures can have more
    // unmatched events than duplicates. Keep the SQLite gates at every size.
    if jds.fact_key.len() >= 2 * rulite_columns::FACT_KEY_RANGE as usize {
        assert!(
            pairs16.len() > n,
            "Q16 must fan out beyond the events row count"
        );
    }
    let agg16_amt = jengine.join_agg_left(&pairs16, &jds.events.amount);
    let agg16_score = jengine.join_agg_right(&pairs16, &jds.fact_score);
    assert_eq!(agg16_amt.count, sq16_cnt, "Q16 count mismatch");
    assert_eq!(agg16_amt.sum, sq16_samt, "Q16 sum(amount) mismatch");
    assert_eq!(agg16_score.sum, sq16_sscore, "Q16 sum(score) mismatch");
    assert_eq!(agg16_score.min, Some(sq16_mn), "Q16 min mismatch");
    assert_eq!(agg16_score.max, Some(sq16_mx), "Q16 max mismatch");
    assert_eq!(agg16_amt.avg(), Some(sq16_av), "Q16 avg mismatch");
    println!(
        "Q16 PASS fan-out join events⋈facts count={sq16_cnt} (×{:.1} fan-out) sum(amount)={sq16_samt} sum(score)={sq16_sscore}",
        sq16_cnt as f64 / n as f64
    );

    // Q17 GROUP BY over the join result, key from either side:
    // (a) events-side key (category) over the dim join, (b) dim-side
    // key (tier) over the dim join, (c) fact-side key (region) over
    // the fan-out join — full result equality vs SQLite.
    let group_check = |label: &str, sql: &str, got: Vec<(Vec<f64>, i64, f64)>| {
        let mut stmt = jconn.prepare(sql).expect("prep join group");
        let sq: Vec<(f64, i64, f64)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .expect("join group query")
            .collect::<Result<_, _>>()
            .expect("join group rows");
        drop(stmt);
        let got: Vec<(f64, i64, f64)> = got.into_iter().map(|(k, c, s)| (k[0], c, s)).collect();
        assert_eq!(got, sq, "Q17 group-by {label} mismatch");
        println!("Q17 PASS group-by {label}: {} groups exact", got.len());
    };
    group_check(
        "category (events side, dim join)",
        "SELECT e.category, COUNT(*), SUM(e.amount) FROM events_j e JOIN dim_j d ON d.category = e.category GROUP BY e.category ORDER BY e.category",
        jengine.join_group_by(&pairs15, (&jds.events.category, true), (&jds.events.amount, true)),
    );
    group_check(
        "tier (dim side, dim join)",
        "SELECT d.tier, COUNT(*), SUM(e.amount) FROM events_j e JOIN dim_j d ON d.category = e.category GROUP BY d.tier ORDER BY d.tier",
        jengine.join_group_by(&pairs15, (&jds.dim_tier, false), (&jds.events.amount, true)),
    );
    group_check(
        "region (fact side, fan-out join)",
        "SELECT f.region, COUNT(*), SUM(e.amount) FROM events_j e JOIN facts_j f ON f.bucket = e.bucket GROUP BY f.region ORDER BY f.region",
        jengine.join_group_by(&pairs16, (&jds.fact_region, false), (&jds.events.amount, true)),
    );

    // Join build+probe time at this row count (pairs only, no
    // aggregates) — measured, reported, not gated; the SQLite
    // comparison numbers are the Q15/Q16 timing rows below.
    let join_probe15 = median_time(11, || {
        std::hint::black_box(jengine.events_dim_join());
    });
    let join_probe16 = median_time(5, || {
        std::hint::black_box(jengine.events_facts_join());
    });
    println!(
        "L2 join build+probe (pairs only, median): events⋈dim {} for {} joined rows; events⋈facts {} for {} joined rows",
        fmt_ms(join_probe15),
        pairs15.len(),
        fmt_ms(join_probe16),
        pairs16.len()
    );

    // ================= L4 gates (Q18–Q20) — store =================
    // Q18: the full harness dataset → disk (manifest + column files)
    // → reload → columns bit-exact and aggregates identical to the
    // in-RAM dataset / SQLite (this is the round-trip gate).
    {
        use rulite_store::{ColKind, ColumnBatch, ColumnDef, Store};
        let sdir = data_dir.join("store_q18");
        if sdir.exists() {
            std::fs::remove_dir_all(&sdir).unwrap();
        }
        let defs = |names: &[&str]| {
            names
                .iter()
                .map(|n| ColumnDef {
                    name: n.to_string(),
                    kind: ColKind::F64,
                })
                .collect::<Vec<_>>()
        };
        let store = Store::open(&sdir).unwrap();
        store
            .create_table(1, "events", defs(&["id", "category", "amount"]), vec![])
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
        let store = Store::open(&sdir).unwrap();
        let t = store.reader().table(1).unwrap();
        assert_eq!(t.columns[0].as_f64(), &ds.id[..], "Q18 id round-trip");
        assert_eq!(
            t.columns[1].as_f64(),
            &ds.category[..],
            "Q18 category round-trip"
        );
        assert_eq!(
            t.columns[2].as_f64(),
            &ds.amount[..],
            "Q18 amount round-trip"
        );
        let (q18_cnt, q18_sum) = t.agg(2);
        let (sq_cnt2, sq_sum2) =
            sqlite_count_sum(&conn, "SELECT COUNT(*), SUM(amount) FROM events_pk", &[]);
        assert_eq!(q18_cnt, sq_cnt2, "Q18 count vs SQLite");
        assert_eq!(q18_sum, sq_sum2, "Q18 sum vs SQLite");
        let cats18: Vec<u8> = t.columns[1].as_f64().iter().map(|&v| v as u8).collect();
        let (gc, gs) = group_by_single_pass(&cats18, t.columns[2].as_f64());
        for g in 0..16usize {
            let (sc, ss) = sqlite_count_sum(
                &conn,
                "SELECT COUNT(*), COALESCE(SUM(amount),0) FROM events_pk WHERE category=?1",
                &[&(g as i64)],
            );
            assert_eq!(gc[g], sc, "Q18 group {g} count");
            assert_eq!(gs[g], ss, "Q18 group {g} sum");
        }
        println!("Q18 PASS store round-trip {n} rows bit-exact, count={q18_cnt} sum={q18_sum}, 16 groups exact vs SQLite (epoch {})", store.epoch());

        // Q19: appends/UPDATE/DELETE on the store-backed dataset,
        // mirrored in a scratch SQLite table; aggregates exact after
        // each step (full scripted exactness lives in
        // crates/bench/tests/store_sqlite.rs).
        let scratch = data_dir.join("store_q19.db");
        if scratch.exists() {
            std::fs::remove_file(&scratch).unwrap();
        }
        let mut sconn = Connection::open(&scratch).unwrap();
        sconn.execute_batch("CREATE TABLE t(id INTEGER PRIMARY KEY, category INTEGER NOT NULL, amount REAL NOT NULL)").unwrap();
        {
            let tx = sconn.transaction().unwrap();
            let mut st = tx.prepare("INSERT INTO t VALUES (?1,?2,?3)").unwrap();
            for i in 0..ds.n {
                st.execute(params![
                    ds.id[i] as i64,
                    ds.category[i] as i64,
                    ds.amount[i]
                ])
                .unwrap();
            }
            drop(st);
            tx.commit().unwrap();
        }
        let check19 = |store: &Store, sconn: &Connection, step: &str| {
            let t = store.reader().table(1).unwrap();
            let (c, sm) = t.agg(2);
            let (sc, ss) = sqlite_count_sum(
                sconn,
                "SELECT COUNT(*), COALESCE(SUM(amount),0) FROM t",
                &[],
            );
            assert_eq!(c, sc, "Q19 {step} count");
            assert_eq!(sm, ss, "Q19 {step} sum");
            println!("Q19 PASS {step}: count={c} sum={sm} exact vs SQLite");
        };
        store
            .update(1, vec![(1, Pred::Eq, 3.0)], vec![(2, 777.0)])
            .unwrap();
        sconn
            .execute("UPDATE t SET amount=777 WHERE category=3", [])
            .unwrap();
        check19(&store, &sconn, "update category=3 set amount=777");
        store.delete(1, vec![(2, Pred::Lt, 100.0)]).unwrap();
        sconn.execute("DELETE FROM t WHERE amount<100", []).unwrap();
        check19(&store, &sconn, "delete amount<100");
        let extra: Vec<f64> = (0..1000).map(|i| (n + i) as f64).collect();
        store
            .append(
                1,
                vec![
                    ColumnBatch::F64(extra.clone()),
                    ColumnBatch::F64(extra.iter().map(|&i| (i as i64 % 16) as f64).collect()),
                    ColumnBatch::F64(extra.iter().map(|_| 500.0).collect()),
                ],
            )
            .unwrap();
        {
            let tx = sconn.transaction().unwrap();
            let mut st = tx.prepare("INSERT INTO t VALUES (?1,?2,?3)").unwrap();
            for &i in &extra {
                st.execute(params![i as i64, (i as i64 % 16), 500.0])
                    .unwrap();
            }
            drop(st);
            tx.commit().unwrap();
        }
        check19(&store, &sconn, "append 1000 rows");
        drop(sconn);
        std::fs::remove_file(&scratch).ok();

        // Q20: pinned-epoch reader + multi-table single-epoch publish.
        store
            .create_table(2, "shadow", defs(&["v"]), vec![])
            .unwrap();
        let pinned = store.reader();
        let pinned_rows = pinned.rows(1).unwrap();
        store
            .append_multi(vec![
                (
                    1,
                    vec![
                        ColumnBatch::F64(vec![0.0]),
                        ColumnBatch::F64(vec![0.0]),
                        ColumnBatch::F64(vec![1.0]),
                    ],
                ),
                (2, vec![ColumnBatch::F64(vec![1.0])]),
            ])
            .unwrap();
        assert_eq!(
            pinned.rows(1),
            Some(pinned_rows),
            "Q20 pinned reader must not move"
        );
        let now = store.reader();
        assert_eq!(
            now.rows(1),
            Some(pinned_rows + 1),
            "Q20 multi-table commit must publish table 1"
        );
        assert_eq!(
            now.rows(2),
            Some(1),
            "Q20 multi-table commit must publish table 2 in the same epoch"
        );
        println!(
            "Q20 PASS pinned epoch {} stable while multi-table commit published epoch {}",
            pinned.epoch(),
            now.epoch()
        );
    }

    // ================= F5 gates (Q21–Q23) — pruning & membership =================
    {
        use rulite_engine::{
            filter_agg_pruned, ColumnZoneMap, PrunePred, SparsePkIndex, TablePruning, TileBloom,
        };
        // Layout clustered by CATEGORY (a non-amount, non-arena-0-style
        // filter column): rows sorted by category, payloads permuted.
        let mut order: Vec<usize> = (0..ds.n).collect();
        order.sort_by(|&a, &b| {
            ds.category[a]
                .partial_cmp(&ds.category[b])
                .unwrap()
                .then(a.cmp(&b))
        });
        let pick = |col: &[f64]| order.iter().map(|&i| col[i]).collect::<Vec<f64>>();
        let (ccat, camt, cid) = (pick(&ds.category), pick(&ds.amount), pick(&ds.id));

        // Q21 generalised zone maps: filter on category (col 1) and on
        // id-range, clustered + random layouts, pruned == unpruned == SQLite.
        let (sq21_cnt, sq21_sum) = sqlite_count_sum(
            &conn,
            "SELECT COUNT(*), SUM(amount) FROM events_pk WHERE category = 7",
            &[],
        );
        for (label, fcol, vcol) in [
            ("clustered-by-category", &ccat, &camt),
            ("random layout", &ds.category, &ds.amount),
        ] {
            let zm = ColumnZoneMap::build(fcol);
            let (c_on, s_on, st) =
                filter_agg_pruned(fcol, vcol, PrunePred::Eq(7.0), Some(&zm), true);
            let (c_off, s_off, _) = filter_agg_pruned(fcol, vcol, PrunePred::Eq(7.0), None, false);
            assert_eq!(
                (c_on, s_on),
                (c_off, s_off),
                "Q21 pruned != unpruned ({label})"
            );
            assert_eq!(
                (c_on, s_on),
                (sq21_cnt, sq21_sum),
                "Q21 pruned != SQLite ({label})"
            );
            println!(
                "Q21 PASS ({label}) category=7 count={c_on} sum={s_on} exact; tiles skipped {}/{}",
                st.tiles_skipped, st.tiles_total
            );
            // A contiguous category can straddle two boundary tiles.
            // On tiny fixtures those alone can exceed 15% of the table.
            if label.starts_with("clustered") && st.tiles_total >= 32 {
                assert!(
                    st.tiles_skipped as f64 / st.tiles_total as f64 > 0.85,
                    "Q21 clustered must skip most tiles"
                );
            }
        }
        // every column gets a zone map (TableZoneMaps via TablePruning zones)
        let tp = TablePruning::build(&[&ds.id, &ds.category, &ds.amount]);
        assert_eq!(tp.columns.len(), 3);
        let (sq21b_cnt, sq21b_sum) = sqlite_count_sum(
            &conn,
            "SELECT COUNT(*), COALESCE(SUM(amount), 0) FROM events_pk WHERE id >= 100000 AND id < 200000",
            &[],
        );
        let (c21b, s21b, _) = filter_agg_pruned(
            &ds.id,
            &ds.amount,
            PrunePred::Range(100_000.0, 200_000.0),
            Some(&tp.columns[0].zone),
            true,
        );
        assert_eq!(
            (c21b, s21b),
            (sq21b_cnt, sq21b_sum),
            "Q21 id-range pruned != SQLite"
        );
        println!("Q21 PASS id-range [100000,200000) via zone map on column 0 of 3-column TablePruning: count={c21b} sum={s21b}");
        let _ = cid;

        // Q22 sparse PK index: tile bounds == PkIndex binary-search bounds.
        let sp = SparsePkIndex::build(&pk_index.ids);
        for (lo, hi) in [
            (0.0, n as f64),
            (500_000.0, 501_000.0),
            (731_947.0, 731_948.0),
            (999_999.0, 5_000_000.0),
            (0.5, 999.5),
            (400_000.0, 400_000.0),
        ] {
            assert_eq!(
                sp.range_bounds(&pk_index.ids, lo, hi),
                pk_index.range_bounds(lo, hi),
                "Q22 range {lo}..{hi}"
            );
        }
        let (sq22_cnt, sq22_sum) = sqlite_count_sum(
            &conn,
            "SELECT COUNT(*), COALESCE(SUM(amount), 0) FROM events_pk WHERE id >= 500000 AND id < 501000",
            &[],
        );
        let (s22, e22) = sp.range_bounds(&pk_index.ids, 500_000.0, 501_000.0);
        let sum22: f64 = pk_index.amounts[s22..e22].iter().sum();
        assert_eq!(
            ((e22 - s22) as i64, sum22),
            (sq22_cnt, sq22_sum),
            "Q22 sparse-PK slice != SQLite"
        );
        println!("Q22 PASS sparse PK index: bounds == binary-search bounds on 6 ranges; slice count={sq22_cnt} sum={sq22_sum} exact vs SQLite (tiles for range: {:?})", sp.tile_bounds(500_000.0, 501_000.0));

        // Q23 bloom membership at 1M rows: present keys always found;
        // missing keys (in-domain non-integers, certainly absent)
        // answered from bloom alone (0 column bytes) in >=99% of cases.
        let t_bloom = Instant::now();
        let bloom_amt = TileBloom::build(&ds.amount);
        println!(
            "F5 bloom over amount: {} tiles, {} bytes, built in {:?}",
            bloom_amt.tiles(),
            bloom_amt.memory_bytes(),
            t_bloom.elapsed()
        );
        for i in (0..ds.n).step_by(9_973) {
            let r = tp.exists(2, &ds.amount, ds.amount[i]);
            assert!(
                r.present,
                "Q23 false negative for present amount {}",
                ds.amount[i]
            );
        }
        let mut rng = SplitMix64(0xB100_0000_0001);
        let trials = 2_000usize;
        let mut zero_byte = 0usize;
        let mut fp_tiles = 0usize;
        // One SQLite scan proves every probe is absent, including duplicates.
        // Avoid adding an index that could change later benchmark plans.
        let probes: Vec<_> = (0..trials)
            .map(|_| (1 + rng.next_u64() % 10_000) as f64 + 0.5)
            .collect();
        let placeholders = vec!["?"; trials].join(",");
        let sq: i64 = conn
            .query_row(
                &format!("SELECT COUNT(*) FROM events_pk WHERE amount IN ({placeholders})"),
                rusqlite::params_from_iter(&probes),
                |r| r.get(0),
            )
            .expect("sqlite missing check");
        assert_eq!(sq, 0, "Q23 trial keys must all be missing in SQLite too");
        for missing in probes {
            let r = rulite_engine::exists_via_bloom(&ds.amount, &bloom_amt, missing);
            assert!(!r.present, "Q23 bloom path must never invent a row");
            fp_tiles += r.bloom_positive_tiles;
            if r.column_bytes_read == 0 {
                zero_byte += 1;
            }
        }
        let rate = zero_byte as f64 / trials as f64;
        println!("Q23 PASS bloom existence at {n} rows: {zero_byte}/{trials} missing keys answered with 0 column bytes read ({:.2}%), false-positive tiles total={fp_tiles}", 100.0 * rate);
        assert!(
            rate >= 0.99,
            "Q23 acceptance: >=99% bloom-only negatives, got {rate}"
        );
    }

    // ================= F4 gates (Q24–Q25) — approximate aggregates =================
    // APPROXIMATE gates, by design unlike every gate above: the
    // assertions are the roadmap F4 error BOUNDS (<2% / ≤1%), never
    // exact equality, and the exact references are SQLite (Q24) and
    // the exactly sorted column (Q25). Approx results never feed an
    // exact gate.
    {
        // Q24 approx COUNT DISTINCT (HyperLogLog) on amount + category.
        let sq24_amt: i64 = conn
            .query_row("SELECT COUNT(DISTINCT amount) FROM events_pk", [], |r| {
                r.get(0)
            })
            .expect("sqlite q24 amount");
        let sq24_cat: i64 = conn
            .query_row("SELECT COUNT(DISTINCT category) FROM events_pk", [], |r| {
                r.get(0)
            })
            .expect("sqlite q24 category");
        for (label, col, exact) in [("amount", 2usize, sq24_amt), ("category", 1usize, sq24_cat)] {
            let est = engine.approx_count_distinct(col);
            let rel = (est - exact as f64).abs() / exact as f64;
            println!("Q24 approx-count-distinct {label}: exact={exact} hll_est={est:.1} rel_err={:.4}% (bound <2%)", rel * 100.0);
            assert!(rel < 0.02, "Q24 {label} rel error {rel} >= 2%");
        }
        assert_eq!(
            engine.approx_count_distinct_sketch(2).state_bytes(),
            16_384,
            "Q24 HLL state must be exactly 16 KiB"
        );
        println!("Q24 PASS approx-count-distinct within 2% of SQLite exact on amount+category at {n} rows (HLL state 16384 B)");

        // Q25 approx quantiles (t-digest-style) on amount: rank error
        // vs the exactly sorted column (rank-interval definition —
        // see rulite_kernels::approx test docs), single-pass AND
        // merged-halves sketches.
        let mut sorted_amt = ds.amount.clone();
        sorted_amt.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let rank_err = |est: f64, q: f64| -> f64 {
            let lo = sorted_amt.partition_point(|&x| x < est) as f64;
            let hi = sorted_amt.partition_point(|&x| x <= est) as f64;
            let target = q * n as f64;
            let dist = if target < lo {
                lo - target
            } else if target > hi {
                target - hi
            } else {
                0.0
            };
            dist / n as f64
        };
        let mut sk = engine.approx_quantile_sketch(2);
        let mut merged = rulite_engine::QuantileSketch::from_column(&ds.amount[..n / 2]);
        merged.merge(&rulite_engine::QuantileSketch::from_column(
            &ds.amount[n / 2..],
        ));
        for q in [0.5, 0.9, 0.99] {
            let e1 = sk.quantile(q).unwrap();
            let err1 = rank_err(e1, q);
            let e2 = merged.quantile(q).unwrap();
            let err2 = rank_err(e2, q);
            println!("Q25 approx-quantile p{}: est={e1:.1} rank_err={:.4}% | merged est={e2:.1} rank_err={:.4}% (bound <=1%)", (q * 100.0) as i64, err1 * 100.0, err2 * 100.0);
            assert!(err1 <= 0.01, "Q25 p{} rank error {err1} > 1%", q * 100.0);
            assert!(
                err2 <= 0.01,
                "Q25 merged p{} rank error {err2} > 1%",
                q * 100.0
            );
        }
        let qstate = sk.state_bytes();
        assert!(qstate <= 16_384, "Q25 sketch state {qstate} > 16 KiB");
        println!("Q25 PASS approx-quantile p50/p90/p99 rank error <=1% at {n} rows, single-pass and merged (sketch state {qstate} B, {} centroids)", sk.centroid_count());

        // Informational timing (not gated): sketch build over 1M rows.
        let t_hll = median_time(11, || {
            std::hint::black_box(engine.approx_count_distinct(2));
        });
        let t_q = median_time(11, || {
            std::hint::black_box(engine.approx_quantile_sketch(2));
        });
        println!(
            "F4 sketch build over {n} rows (median): HLL {} | quantile sketch {}",
            fmt_ms(t_hll),
            fmt_ms(t_q)
        );
    }

    // ================= F2 gate (Q26) — exact vector search =================
    // EXACT gate (unlike Q24/Q25): NearestK results must be
    // IDENTICAL to an independent reference brute force (full
    // distance vec + full sort by (distance, row), written here in
    // the harness) — no SQLite involvement (SQLite has no vector
    // search). Gated scale is 100k x 128; the roadmap's full
    // 1M x 128 estimate scale runs once in vector_bench (see the
    // F2 PR body for both, plus the measured throughput).
    {
        use rulite_columns::{gen_embeddings, EMBED_SEED};
        use rulite_engine::{nearest_k, NearestK, Neighbor, VectorEngine, VectorMetric};
        let vcol = gen_embeddings(100_000, 128, EMBED_SEED);
        let vquery = gen_embeddings(1, 128, EMBED_SEED ^ 0x51EED).row(0).to_vec();
        let reference = |col: &rulite_columns::VectorColumn,
                         query: &[f32],
                         metric: VectorMetric,
                         k: usize,
                         filter: Option<&[u32]>|
         -> Vec<Neighbor> {
            let rows: Vec<u32> = match filter {
                Some(f) => {
                    let mut v = f.to_vec();
                    v.sort_unstable();
                    v.dedup();
                    v
                }
                None => (0..col.len() as u32).collect(),
            };
            let mut scored: Vec<Neighbor> = rows
                .iter()
                .map(|&r| {
                    let row = col.row(r as usize);
                    let d = match metric {
                        VectorMetric::L2Squared => row
                            .iter()
                            .zip(query.iter())
                            .map(|(&a, &b)| {
                                let df = a as f64 - b as f64;
                                df * df
                            })
                            .sum(),
                        VectorMetric::Cosine => {
                            let mut dot = 0.0f64;
                            let mut na = 0.0f64;
                            let mut nb = 0.0f64;
                            for i in 0..row.len() {
                                dot += row[i] as f64 * query[i] as f64;
                                na += (row[i] as f64) * (row[i] as f64);
                                nb += (query[i] as f64) * (query[i] as f64);
                            }
                            if na == 0.0 || nb == 0.0 {
                                1.0
                            } else {
                                1.0 - dot / (na.sqrt() * nb.sqrt())
                            }
                        }
                    };
                    Neighbor {
                        row: r,
                        distance: d,
                    }
                })
                .collect();
            scored.sort_by(|a, b| a.distance.total_cmp(&b.distance).then(a.row.cmp(&b.row)));
            scored.truncate(k);
            scored
        };
        let ve = VectorEngine::new(vcol.clone());
        for metric in [VectorMetric::L2Squared, VectorMetric::Cosine] {
            for k in [1usize, 10, 100] {
                let frame = NearestK {
                    vector_col: 0,
                    query: vquery.clone(),
                    k,
                    metric,
                    filter: None,
                };
                assert_eq!(
                    ve.nearest_k(&frame).unwrap(),
                    reference(&vcol, &vquery, metric, k, None),
                    "Q26 {metric:?} k={k}"
                );
            }
        }
        println!("Q26 PASS exact NearestK == reference brute force at 100k x 128 (L2Squared + Cosine, k=1/10/100)");
        // duplicates + query equal to a stored vector: distance-0
        // ties resolve by ascending row id.
        let a: &[f32] = &[1.0, 0.0, 0.0];
        let dup = rulite_columns::VectorColumn::from_rows(3, &[a, a, &[0.0, 1.0, 0.0], a]).unwrap();
        let got = nearest_k(
            &dup,
            &NearestK {
                vector_col: 0,
                query: a.to_vec(),
                k: 3,
                metric: VectorMetric::L2Squared,
                filter: None,
            },
        )
        .unwrap();
        assert_eq!(
            got.iter().map(|x| x.row).collect::<Vec<_>>(),
            vec![0, 1, 3],
            "Q26 tie-break"
        );
        println!("Q26 PASS duplicate vectors + query == stored vector: ties by row id (0,1,3)");
        // filtered: predicate selection over a companion column
        // (category = row % 16; select category == 7 via the kernels
        // predicate path), search must equal the reference over
        // exactly that subset.
        let category: Vec<f64> = (0..100_000).map(|i| (i % 16) as f64).collect();
        let spec = rulite_engine::PredSpec {
            col: &category,
            cmp: rulite_engine::cmp_eq,
            thr: 7.0,
        };
        let sel = rulite_engine::select_indices(&[spec], 100_000);
        let got = ve
            .nearest_k_filtered(&[spec], vquery.clone(), 10, VectorMetric::L2Squared)
            .unwrap();
        assert_eq!(
            got,
            reference(&vcol, &vquery, VectorMetric::L2Squared, 10, Some(&sel)),
            "Q26 filtered"
        );
        assert!(got.iter().all(|x| x.row % 16 == 7));
        println!("Q26 PASS filtered NearestK (category==7 selection, {} rows) == reference over the subset", sel.len());
        // Exit only after every reference comparison above has run. The
        // CI job checks the exit status and archives the comparison log.
        if std::env::args().any(|arg| arg == "--check-only") {
            return;
        }
        // informational throughput at the gated scale (the 1M
        // number lives in vector_bench).
        let frame = NearestK {
            vector_col: 0,
            query: vquery.clone(),
            k: 10,
            metric: VectorMetric::L2Squared,
            filter: None,
        };
        let t = median_time(21, || {
            std::hint::black_box(ve.nearest_k(&frame).unwrap());
        });
        println!(
            "F2 exact NearestK k=10 at 100k x 128 (median of 21): {} ({:.2} queries/s)",
            fmt_ms(t),
            1.0 / t.as_secs_f64()
        );
    }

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
    let mut add =
        |q: &str, eng: &str, d: std::time::Duration| rows.push((q.to_string(), eng.to_string(), d));

    add(
        "Q1 full-scan agg",
        "SQLite (row store, warm cache)",
        median_time(21, || {
            std::hint::black_box(sqlite_count_sum(
                &conn,
                "SELECT COUNT(*), SUM(amount) FROM events_pk",
                &[],
            ));
        }),
    );
    add(
        "Q1 full-scan agg",
        "rul Tier2 single-core",
        median_time(21, || {
            std::hint::black_box(run_scalar(&p_sum, &inp));
        }),
    );
    add(
        "Q1 full-scan agg",
        "rul Tier2 multicore",
        median_time(21, || {
            std::hint::black_box(run_scalar(&p1_mc, &inp));
        }),
    );

    add(
        "Q2 filter agg ~1%",
        "SQLite (full scan)",
        median_time(21, || {
            std::hint::black_box(sqlite_count_sum(
                &conn,
                "SELECT COUNT(*), SUM(amount) FROM events_pk WHERE amount > ?1",
                &[&thr],
            ));
        }),
    );
    add(
        "Q2 filter agg ~1%",
        "rul Tier2 single-core (2 programs)",
        median_time(21, || {
            std::hint::black_box(run_scalar(&p2s, &inp2));
            std::hint::black_box(run_scalar(&p2c, &inp2));
        }),
    );
    add(
        "Q2 filter agg ~1%",
        "rul Tier2 single-core + zonemap",
        median_time(21, || {
            std::hint::black_box(run_scalar_zm(&p2s, &inp2, &zm_amount));
            std::hint::black_box(run_scalar_zm(&p2c, &inp2, &zm_amount));
        }),
    );
    add(
        "Q2 filter agg ~1%",
        "rul Tier2 prepared amount GT",
        median_time(21, || {
            std::hint::black_box(amount_gt.execute());
        }),
    );
    add(
        "Q2 filter agg ~1%",
        "rul Tier2 multicore (2 programs)",
        median_time(21, || {
            std::hint::black_box(run_scalar(&p2_mc, &inp2));
            std::hint::black_box(run_scalar(&p2c_mc, &inp2));
        }),
    );

    add(
        "Q2c filter agg, clustered",
        "SQLite (scan, no index)",
        median_time(21, || {
            std::hint::black_box(sqlite_count_sum(
                &conn,
                "SELECT COUNT(*), SUM(amount) FROM events_clustered WHERE amount > ?1",
                &[&thr],
            ));
        }),
    );
    add(
        "Q2c filter agg, clustered",
        "rul Tier2 single-core (2 programs)",
        median_time(21, || {
            std::hint::black_box(run_scalar(&p2s, &inp2c));
            std::hint::black_box(run_scalar(&p2c, &inp2c));
        }),
    );
    add(
        "Q2c filter agg, clustered",
        "rul Tier2 single-core + zonemap",
        median_time(21, || {
            std::hint::black_box(run_scalar_zm(&p2s, &inp2c, &zm_amount_clustered));
            std::hint::black_box(run_scalar_zm(&p2c, &inp2c, &zm_amount_clustered));
        }),
    );

    // Diagnostic (NOT a like-for-like comparison): SUM-only rul program,
    // isolating the zonemap effect. SQLite always computes COUNT+SUM in one
    // statement above; a rul COUNT program cannot use the fast predicated
    // zonemap kernel (its value input is a constant, not the filtered
    // column), so count+sum totals hide most of the skipping effect.
    add(
        "Q2-diag SUM only, random layout",
        "rul Tier2 single-core",
        median_time(21, || {
            std::hint::black_box(run_scalar(&p2s, &inp2));
        }),
    );
    add(
        "Q2-diag SUM only, random layout",
        "rul Tier2 single-core + zonemap",
        median_time(21, || {
            std::hint::black_box(run_scalar_zm(&p2s, &inp2, &zm_amount));
        }),
    );
    add(
        "Q2c-diag SUM only, clustered",
        "rul Tier2 single-core",
        median_time(21, || {
            std::hint::black_box(run_scalar(&p2s, &inp2c));
        }),
    );
    add(
        "Q2c-diag SUM only, clustered",
        "rul Tier2 single-core + zonemap",
        median_time(21, || {
            std::hint::black_box(run_scalar_zm(&p2s, &inp2c, &zm_amount_clustered));
        }),
    );

    // F5 diagnostics: generalised zone map on a NON-amount filter
    // column (category), layout clustered by category — the case the
    // arena-0 rul zonemap cannot express. Plus bloom existence.
    {
        use rulite_engine::{
            exists_via_bloom, filter_agg_pruned, ColumnZoneMap, PrunePred, TileBloom,
        };
        let mut order: Vec<usize> = (0..ds.n).collect();
        order.sort_by(|&a, &b| {
            ds.category[a]
                .partial_cmp(&ds.category[b])
                .unwrap()
                .then(a.cmp(&b))
        });
        let ccat: Vec<f64> = order.iter().map(|&i| ds.category[i]).collect();
        let camt: Vec<f64> = order.iter().map(|&i| ds.amount[i]).collect();
        let zm_cat = ColumnZoneMap::build(&ccat);
        let zm_cat_random = ColumnZoneMap::build(&ds.category);
        let bloom_amt = TileBloom::build(&ds.amount);
        add(
            "Q21-diag filter cat=7 clustered-by-category",
            "rul-sqlite glue scan (no pruning)",
            median_time(21, || {
                std::hint::black_box(filter_agg_pruned(
                    &ccat,
                    &camt,
                    PrunePred::Eq(7.0),
                    None,
                    false,
                ));
            }),
        );
        add(
            "Q21-diag filter cat=7 clustered-by-category",
            "rul-sqlite glue + generalised zone map (any column)",
            median_time(21, || {
                std::hint::black_box(filter_agg_pruned(
                    &ccat,
                    &camt,
                    PrunePred::Eq(7.0),
                    Some(&zm_cat),
                    true,
                ));
            }),
        );
        add(
            "Q21-diag filter cat=7 random layout",
            "rul-sqlite glue scan (no pruning)",
            median_time(21, || {
                std::hint::black_box(filter_agg_pruned(
                    &ds.category,
                    &ds.amount,
                    PrunePred::Eq(7.0),
                    None,
                    false,
                ));
            }),
        );
        add(
            "Q21-diag filter cat=7 random layout",
            "rul-sqlite glue + generalised zone map (any column)",
            median_time(21, || {
                std::hint::black_box(filter_agg_pruned(
                    &ds.category,
                    &ds.amount,
                    PrunePred::Eq(7.0),
                    Some(&zm_cat_random),
                    true,
                ));
            }),
        );
        add(
            "Q23-diag bloom existence, missing key",
            "rul-sqlite bloom only (0 column bytes)",
            median_time(51, || {
                std::hint::black_box(exists_via_bloom(&ds.amount, &bloom_amt, 4242.5));
            }),
        );
        add(
            "Q23-diag bloom existence, missing key",
            "rul-sqlite full scan (reference)",
            median_time(21, || {
                std::hint::black_box(ds.amount.contains(&4242.5));
            }),
        );
    }

    add(
        "Q3 PK range 1000 rows",
        "SQLite (B-tree index)",
        median_time(51, || {
            std::hint::black_box(sqlite_count_sum(
                &conn,
                "SELECT COUNT(*), SUM(amount) FROM events_pk WHERE id >= ?1 AND id < ?2",
                &[&(range_lo as i64), &(range_hi as i64)],
            ));
        }),
    );
    // NOTE: `NOT INDEXED` does NOT force a scan for rowid lookups — the
    // rowid B-tree *is* the table. A genuine SQLite full scan needs a table
    // with no index at all: events_clustered (verified with EXPLAIN below).
    add(
        "Q3 PK range 1000 rows",
        "SQLite full scan (no-index table)",
        median_time(21, || {
            std::hint::black_box(sqlite_count_sum(
                &conn,
                "SELECT COUNT(*), SUM(amount) FROM events_clustered WHERE id >= ?1 AND id < ?2",
                &[&(range_lo as i64), &(range_hi as i64)],
            ));
        }),
    );
    add(
        "Q3 PK range 1000 rows",
        "rul Tier2 single-core (2 programs, full scan)",
        median_time(21, || {
            std::hint::black_box(run_scalar(&p3s, &inp3));
            std::hint::black_box(run_scalar(&p3c, &inp3));
        }),
    );
    add(
        "Q3 PK range 1000 rows",
        "rul-sqlite v2 (PK index bounds + rul slice sum)",
        median_time(51, || {
            let (s, e) = engine.range_bounds(range_lo, range_hi);
            std::hint::black_box(e - s);
            let slice_ref: &[f64] = &pk_index.amounts[s..e];
            std::hint::black_box(reduce_range(slice_ref));
        }),
    );

    add(
        "Q4 point lookup",
        "SQLite (B-tree index)",
        median_time(201, || {
            let _: f64 = conn
                .query_row(
                    "SELECT amount FROM events_pk WHERE id = ?1",
                    params![point_id as i64],
                    |r| r.get(0),
                )
                .expect("point");
        }),
    );
    add(
        "Q4 point lookup",
        "SQLite full scan (no-index table)",
        median_time(21, || {
            let _: f64 = conn
                .query_row(
                    "SELECT amount FROM events_clustered WHERE id = ?1",
                    params![point_id as i64],
                    |r| r.get(0),
                )
                .expect("point scan");
        }),
    );
    add(
        "Q4 point lookup",
        "rul Tier2 single-core (full scan, no index exists)",
        median_time(21, || {
            std::hint::black_box(run_scalar(&p4, &inp4));
        }),
    );
    add(
        "Q4 point lookup",
        "rul-sqlite v2 (PK index point)",
        median_time(201, || {
            std::hint::black_box(engine.point(point_id));
        }),
    );

    let group_progs_mc: Vec<(RulProgram, RulProgram)> = (0..16)
        .map(|g| {
            let qs = Query::GroupAgg {
                group: g as f64,
                count: false,
            };
            let (ps, _) = engine.prepare(&qs, true);
            let qc = Query::GroupAgg {
                group: g as f64,
                count: true,
            };
            let (_, pc) = engine.prepare(&qc, true);
            (ps.unwrap(), pc.unwrap())
        })
        .collect();
    add(
        "Q5 group-by 16 groups",
        "SQLite (single pass)",
        median_time(11, || {
            let mut st = conn.prepare_cached("SELECT category, COUNT(*), SUM(amount) FROM events_pk GROUP BY category ORDER BY category").expect("prep");
            let v: Vec<(i64, i64, f64)> = st
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .expect("q")
                .collect::<Result<_, _>>()
                .expect("rows");
            std::hint::black_box(v);
        }),
    );
    add(
        "Q5 group-by 16 groups",
        "rul Tier2 single-core (32 programs = 32 passes)",
        median_time(11, || {
            for (ps, pc) in &group_progs {
                std::hint::black_box(run_scalar(ps, &inp5));
                std::hint::black_box(run_scalar(pc, &inp5));
            }
        }),
    );
    add(
        "Q5 group-by 16 groups",
        "rul Tier2 multicore (32 programs)",
        median_time(11, || {
            for (ps, pc) in &group_progs_mc {
                std::hint::black_box(run_scalar(ps, &inp5));
                std::hint::black_box(run_scalar(pc, &inp5));
            }
        }),
    );
    add(
        "Q5 group-by 16 groups",
        "rul-sqlite v3 (single-pass glue group-by, u8 category)",
        median_time(11, || {
            std::hint::black_box(group_by_single_pass(&cat_u8, &ds.amount));
        }),
    );

    // Phase 1 timing rows (new shapes; not part of the Q1–Q5 gate set).
    add(
        "Q6 min/max full scan",
        "SQLite (single pass)",
        median_time(21, || {
            std::hint::black_box(
                conn.query_row("SELECT MIN(amount), MAX(amount) FROM events_pk", [], |r| {
                    Ok((r.get::<_, f64>(0)?, r.get::<_, f64>(1)?))
                })
                .expect("sqlite minmax"),
            );
        }),
    );
    add(
        "Q6 min/max full scan",
        "rul Tier2 (ReduceMin+ReduceMax, plan-cached)",
        median_time(21, || {
            std::hint::black_box(engine.minmax_all(2, false));
            std::hint::black_box(engine.minmax_all(2, true));
        }),
    );
    add(
        "Q7 avg full scan",
        "SQLite (single pass)",
        median_time(21, || {
            std::hint::black_box(
                conn.query_row("SELECT AVG(amount) FROM events_pk", [], |r| {
                    r.get::<_, f64>(0)
                })
                .expect("sqlite avg"),
            );
        }),
    );
    add(
        "Q7 avg full scan",
        "rul Tier2 (composed SUM+COUNT frame, plan-cached)",
        median_time(21, || {
            std::hint::black_box(engine.avg_all(2));
        }),
    );
    add(
        "Q8 count-distinct amount",
        "SQLite (single pass)",
        median_time(11, || {
            std::hint::black_box(
                conn.query_row("SELECT COUNT(DISTINCT amount) FROM events_pk", [], |r| {
                    r.get::<_, i64>(0)
                })
                .expect("sqlite distinct"),
            );
        }),
    );
    add(
        "Q8 count-distinct amount",
        "rul-sqlite glue (exact hash-set)",
        median_time(11, || {
            std::hint::black_box(engine.count_distinct(2));
        }),
    );
    add(
        "Q9 multi-pred AND all aggs",
        "SQLite (single pass, 5 aggs)",
        median_time(21, || {
            std::hint::black_box(sqlite_multi_pred(&conn));
        }),
    );
    add(
        "Q9 multi-pred AND all aggs",
        "rul-sqlite glue (single-pass AggSet)",
        median_time(21, || {
            std::hint::black_box(engine.filter_agg_glue(&mf(Agg::Count)));
        }),
    );
    add(
        "Q9 multi-pred AND all aggs",
        "rul Tier2 (5 reduce calls, plan-cached)",
        median_time(21, || {
            for a in [Agg::Count, Agg::Sum, Agg::Min, Agg::Max, Agg::Avg] {
                std::hint::black_box(engine.filter_reduce(&mf(a)));
            }
        }),
    );
    add(
        "Q10 group-by (category, bucket)",
        "SQLite (single pass)",
        median_time(11, || {
            let mut st = conn.prepare_cached("SELECT category, CAST(amount/1000 AS INTEGER), COUNT(*), SUM(amount) FROM events_pk GROUP BY category, CAST(amount/1000 AS INTEGER)").expect("prep");
            let v: Vec<(i64, i64, i64, f64)> = st
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
                .expect("q")
                .collect::<Result<_, _>>()
                .expect("rows");
            std::hint::black_box(v);
        }),
    );
    add(
        "Q10 group-by (category, bucket)",
        "rul-sqlite glue (single-pass multi-key)",
        median_time(11, || {
            std::hint::black_box(glue_group_by_multi(&[&ds.category, &bucket], &ds.amount));
        }),
    );
    // L1 timing rows (new shapes; not part of the Q1–Q5 gate set).
    add(
        "Q11 text eq agg (city)",
        "SQLite (index on city)",
        median_time(21, || {
            std::hint::black_box(sqlite_count_sum(
                &tconn,
                "SELECT COUNT(*), SUM(amount) FROM events_text WHERE city = ?1",
                &[&probe_city.as_str()],
            ));
        }),
    );
    add(
        "Q11 text eq agg (city)",
        "rul Tier2 (code-equality masked reduce, plan-cached)",
        median_time(21, || {
            std::hint::black_box(tengine.text_eq_agg(COL_CITY, &probe_city, Agg::Count));
            std::hint::black_box(tengine.text_eq_agg(COL_CITY, &probe_city, Agg::Sum));
        }),
    );
    add(
        "Q13 text group-by city",
        "SQLite (index-ordered scan, per EXPLAIN)",
        median_time(11, || {
            let mut st = tconn.prepare_cached("SELECT city, COUNT(*), SUM(amount) FROM events_text GROUP BY city ORDER BY city").expect("prep");
            let v: Vec<(String, i64, f64)> = st
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .expect("q")
                .collect::<Result<_, _>>()
                .expect("rows");
            std::hint::black_box(v);
        }),
    );
    add(
        "Q13 text group-by city",
        "rul-sqlite glue (group-by codes, keys decoded once)",
        median_time(11, || {
            std::hint::black_box(tengine.text_group_by(COL_CITY));
        }),
    );
    add(
        "Q14 text point lookup",
        "SQLite (B-tree index on city)",
        median_time(201, || {
            let _: (i64, f64) = tconn
                .query_row(
                    "SELECT id, amount FROM events_text WHERE city = ?1 ORDER BY id LIMIT 1",
                    params!["Zürich"],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .expect("text point");
        }),
    );
    add(
        "Q14 text point lookup",
        "rul-sqlite (dictionary + code index, no scan)",
        median_time(201, || {
            std::hint::black_box(tengine.text_point(COL_CITY, "Zürich"));
        }),
    );
    // L2 timing rows (new shapes; not part of the Q1–Q5 gate set).
    // SQLite gets indexes on every join key (its best case; it has no
    // hash join, so the plan is index nested-loop). The rul rows are
    // hash join (build+probe) + the aggregate pass(es) over pairs.
    add(
        "Q15 join agg events⋈dim",
        "SQLite (index nested-loop join)",
        median_time(11, || {
            std::hint::black_box(jconn.query_row(
            "SELECT COUNT(*), SUM(e.amount), SUM(d.bonus) FROM events_j e JOIN dim_j d ON d.category = e.category",
            [],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, f64>(1)?, r.get::<_, f64>(2)?)),
        ).expect("sqlite q15 timed"));
        }),
    );
    add(
        "Q15 join agg events⋈dim",
        "rul-sqlite glue (hash join + agg over pairs)",
        median_time(11, || {
            let p = jengine.events_dim_join();
            std::hint::black_box(jengine.join_agg_left(&p, &jds.events.amount));
            std::hint::black_box(jengine.join_agg_right(&p, &jds.dim_bonus));
        }),
    );
    add(
        "Q16 join agg fan-out ⋈facts",
        "SQLite (index nested-loop join)",
        median_time(5, || {
            std::hint::black_box(jconn.query_row(
            "SELECT COUNT(*), SUM(e.amount), SUM(f.score) FROM events_j e JOIN facts_j f ON f.bucket = e.bucket",
            [],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, f64>(1)?, r.get::<_, f64>(2)?)),
        ).expect("sqlite q16 timed"));
        }),
    );
    add(
        "Q16 join agg fan-out ⋈facts",
        "rul-sqlite glue (hash join + agg over pairs)",
        median_time(5, || {
            let p = jengine.events_facts_join();
            std::hint::black_box(jengine.join_agg_left(&p, &jds.events.amount));
            std::hint::black_box(jengine.join_agg_right(&p, &jds.fact_score));
        }),
    );
    add(
        "Q17 join group-by tier",
        "SQLite (index nested-loop join)",
        median_time(11, || {
            let mut st = jconn.prepare_cached("SELECT d.tier, COUNT(*), SUM(e.amount) FROM events_j e JOIN dim_j d ON d.category = e.category GROUP BY d.tier ORDER BY d.tier").expect("prep");
            let v: Vec<(i64, i64, f64)> = st
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .expect("q")
                .collect::<Result<_, _>>()
                .expect("rows");
            std::hint::black_box(v);
        }),
    );
    add(
        "Q17 join group-by tier",
        "rul-sqlite glue (hash join + gather + group-by)",
        median_time(11, || {
            let p = jengine.events_dim_join();
            std::hint::black_box(jengine.join_group_by(
                &p,
                (&jds.dim_tier, false),
                (&jds.events.amount, true),
            ));
        }),
    );
    {
        let (h, m, v, len) = engine.plan_cache_stats();
        println!("\nF8 plan cache after harness run: {len} entries, {h} hits, {m} misses, {v} verifications at our layer (rul still re-verifies internally per execute — no public skip-verify entry point at this rul rev)");
    }

    // Q4 diagnostic (audit DO NOW #4): mixed-key point lookups. The Q4
    // headline repeats ONE warm key; this diagnostic cycles 10,000
    // pseudo-random keys (splitmix64, fixed seed, all valid ids) and
    // reports the per-lookup average for both engines, SQLite via a
    // prepared statement (its fair best case). Labelled diagnostic —
    // it does not replace the headline rows above.
    {
        let mut rng = SplitMix64(0xD1A6_0000_0001);
        let keys: Vec<i64> = (0..10_000)
            .map(|_| (rng.next_u64() % (n as u64)) as i64)
            .collect();
        // check every mixed key before timing
        let mut st = conn
            .prepare_cached("SELECT amount FROM events_pk WHERE id = ?1")
            .expect("prep diag");
        for &k in &keys {
            let sq: f64 = st.query_row(params![k], |r| r.get(0)).expect("diag sqlite");
            assert_eq!(engine.point(k as f64), Some(sq), "Q4-diag mismatch key {k}");
        }
        let per_key = |f: &mut dyn FnMut(i64)| -> std::time::Duration {
            for _ in 0..3 {
                for &k in &keys {
                    f(k);
                }
            }
            let t = Instant::now();
            for &k in &keys {
                f(k);
            }
            t.elapsed() / (keys.len() as u32)
        };
        let d_index = per_key(&mut |k| {
            std::hint::black_box(engine.point(k as f64));
        });
        let d_sqlite = per_key(&mut |k| {
            let v: f64 = st
                .query_row(params![k], |r| r.get(0))
                .expect("diag sqlite timed");
            std::hint::black_box(v);
        });
        drop(st);
        println!("\n## Q4 mixed-key diagnostic (10,000 random keys, per-lookup average)");
        println!(
            "rul-sqlite v2 index: {} per lookup | SQLite prepared: {} per lookup",
            fmt_ms(d_index),
            fmt_ms(d_sqlite)
        );
        rows.push((
            "Q4-diag mixed keys (per lookup)".to_string(),
            "rul-sqlite v2 (PK index point)".to_string(),
            d_index,
        ));
        rows.push((
            "Q4-diag mixed keys (per lookup)".to_string(),
            "SQLite (prepared, B-tree)".to_string(),
            d_sqlite,
        ));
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

#[test]
fn multi_pred_handles_empty_and_partial_ranges() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE events_pk(id INTEGER PRIMARY KEY, category INTEGER, amount REAL);
         INSERT INTO events_pk VALUES (10000, 7, 6000);",
    )
    .unwrap();
    assert_eq!(sqlite_multi_pred(&conn), (0, None, None, None, None));

    conn.execute_batch(
        "INSERT INTO events_pk VALUES (100000, 7, 6000), (100001, 7, 8000),
                                      (100002, 7, 5000), (100003, 8, 7000);",
    )
    .unwrap();
    assert_eq!(
        sqlite_multi_pred(&conn),
        (2, Some(14000.0), Some(6000.0), Some(8000.0), Some(7000.0))
    );
}
