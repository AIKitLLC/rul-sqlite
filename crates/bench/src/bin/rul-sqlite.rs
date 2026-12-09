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
    build_zone_map, gen_dataset, gen_text_dataset, group_by_multi as glue_group_by_multi,
    group_by_single_pass, mc_allowed, program_size_bytes, read_col, run_scalar, run_scalar_zm,
    verify_program, write_col, Agg, Dataset, Engine, Pred, Query, RulProgram, SplitMix64,
    TextEngine, COL_CITY, COL_STATUS,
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
        if let Ok(cnt) = conn.query_row("SELECT COUNT(*) FROM events_text", [], |r| r.get::<_, i64>(0)) {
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
            st.execute(params![tds.base.id[i] as i64, tds.city.value_at(i), tds.status.value_at(i), tds.base.amount[i]])
                .expect("insert text");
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

    let mut engine = Engine::new(ds);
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

    // ================= Phase 1 gates (Q6–Q10) =================
    // Q6 MIN/MAX — whole column (rul ReduceMin/ReduceMax) and filtered
    // (masked reduce programs), incl. the empty-selection NULL case.
    let (sq_min, sq_max): (Option<f64>, Option<f64>) = conn
        .query_row("SELECT MIN(amount), MAX(amount) FROM events_pk", [], |r| Ok((r.get(0)?, r.get(1)?)))
        .expect("sqlite min/max");
    assert_eq!(engine.minmax_all(2, false), sq_min, "Q6 min mismatch");
    assert_eq!(engine.minmax_all(2, true), sq_max, "Q6 max mismatch");
    let (sq_fmin, sq_fmax): (Option<f64>, Option<f64>) = conn
        .query_row("SELECT MIN(amount), MAX(amount) FROM events_pk WHERE amount > ?1", params![thr], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .expect("sqlite filtered min/max");
    let fr = |agg: Agg| Query::FilterReduce { filter_col: 2, pred: Pred::Gt, thr, agg };
    assert_eq!(engine.filter_reduce(&fr(Agg::Min)), sq_fmin, "Q6 filtered min mismatch");
    assert_eq!(engine.filter_reduce(&fr(Agg::Max)), sq_fmax, "Q6 filtered max mismatch");
    let (sq_emin, sq_emax): (Option<f64>, Option<f64>) = conn
        .query_row("SELECT MIN(amount), MAX(amount) FROM events_pk WHERE amount > 20000", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .expect("sqlite empty min/max");
    assert_eq!((sq_emin, sq_emax), (None, None), "sqlite empty min/max should be NULL");
    let fre = |agg: Agg| Query::FilterReduce { filter_col: 2, pred: Pred::Gt, thr: 20_000.0, agg };
    assert_eq!(engine.filter_reduce(&fre(Agg::Min)), None, "Q6 empty min must be None");
    assert_eq!(engine.filter_reduce(&fre(Agg::Max)), None, "Q6 empty max must be None");
    assert_eq!(engine.filter_reduce(&fre(Agg::Sum)), None, "Q6 empty sum must be None (SQLite NULL)");
    assert_eq!(engine.filter_reduce(&fre(Agg::Avg)), None, "Q6 empty avg must be None (SQLite NULL)");
    assert_eq!(engine.filter_reduce(&fre(Agg::Count)), Some(0.0), "Q6 empty count must be 0");
    println!("Q6 PASS min={} max={} filtered min={} max={} (empty selection → NULL semantics exact)", sq_min.unwrap(), sq_max.unwrap(), sq_fmin.unwrap(), sq_fmax.unwrap());

    // Q7 AVG — native composed frame (SUM+COUNT in one engine call),
    // whole column and filtered.
    let sq_avg: Option<f64> = conn.query_row("SELECT AVG(amount) FROM events_pk", [], |r| r.get(0)).expect("sqlite avg");
    assert_eq!(engine.avg_all(2), sq_avg, "Q7 avg mismatch");
    let sq_favg: Option<f64> = conn
        .query_row("SELECT AVG(amount) FROM events_pk WHERE amount > ?1", params![thr], |r| r.get(0))
        .expect("sqlite filtered avg");
    assert_eq!(engine.filter_reduce(&fr(Agg::Avg)), sq_favg, "Q7 filtered avg mismatch");
    println!("Q7 PASS avg={} filtered avg={}", sq_avg.unwrap(), sq_favg.unwrap());

    // Q8 exact COUNT DISTINCT (glue hash-set kernel) on category and amount.
    let sq_dc_cat: i64 = conn.query_row("SELECT COUNT(DISTINCT category) FROM events_pk", [], |r| r.get(0)).expect("sqlite distinct cat");
    let sq_dc_amt: i64 = conn.query_row("SELECT COUNT(DISTINCT amount) FROM events_pk", [], |r| r.get(0)).expect("sqlite distinct amt");
    assert_eq!(engine.count_distinct(1), sq_dc_cat, "Q8 distinct category mismatch");
    assert_eq!(engine.count_distinct(2), sq_dc_amt, "Q8 distinct amount mismatch");
    println!("Q8 PASS count-distinct category={sq_dc_cat} amount={sq_dc_amt}");

    // Q9 multi-predicate AND (amount>5000 AND category=7 AND id in
    // [100000, 200000)) feeding COUNT/SUM/MIN/MAX/AVG — rul programs
    // and the single-pass glue AggSet, both vs SQLite.
    let (sq9_cnt, sq9_sum, sq9_min, sq9_max, sq9_avg): (i64, f64, f64, f64, f64) = conn
        .query_row(
            "SELECT COUNT(*), SUM(amount), MIN(amount), MAX(amount), AVG(amount) FROM events_pk \
             WHERE amount > 5000 AND category = 7 AND id >= 100000 AND id < 200000",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .expect("sqlite multi-pred");
    let mf = |agg: Agg| Query::MultiFilterAgg {
        preds: vec![
            (2, Pred::Gt, 5000.0),
            (1, Pred::Eq, 7.0),
            (0, Pred::Ge, 100_000.0),
            (0, Pred::Lt, 200_000.0),
        ],
        agg,
    };
    assert_eq!(engine.filter_reduce(&mf(Agg::Count)), Some(sq9_cnt as f64), "Q9 count mismatch");
    assert_eq!(engine.filter_reduce(&mf(Agg::Sum)), Some(sq9_sum), "Q9 sum mismatch");
    assert_eq!(engine.filter_reduce(&mf(Agg::Min)), Some(sq9_min), "Q9 min mismatch");
    assert_eq!(engine.filter_reduce(&mf(Agg::Max)), Some(sq9_max), "Q9 max mismatch");
    assert_eq!(engine.filter_reduce(&mf(Agg::Avg)), Some(sq9_avg), "Q9 avg mismatch");
    let glue9 = engine.filter_agg_glue(&mf(Agg::Count));
    assert_eq!(glue9.count, sq9_cnt, "Q9 glue count mismatch");
    assert_eq!(glue9.sum, sq9_sum, "Q9 glue sum mismatch");
    assert_eq!(glue9.min, Some(sq9_min), "Q9 glue min mismatch");
    assert_eq!(glue9.max, Some(sq9_max), "Q9 glue max mismatch");
    assert_eq!(glue9.avg(), Some(sq9_avg), "Q9 glue avg mismatch");
    println!("Q9 PASS multi-pred AND count={sq9_cnt} sum={sq9_sum} min={sq9_min} max={sq9_max} avg={sq9_avg} (rul + glue)");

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
    let got10b: Vec<(f64, f64, i64, f64)> = glue_group_by_multi(&[&ds.category, &bucket], &ds.amount)
        .into_iter()
        .map(|(k, c, s)| (k[0], k[1], c, s))
        .collect();
    assert_eq!(got10b, sq10b, "Q10 (category, bucket) group-by mismatch");
    println!("Q10 PASS multi-column group-by: {} (category,amount) groups, {} (category,bucket) groups", got10.len(), got10b.len());

    // ================= L1 gates (Q11–Q14) — dictionary TEXT =================
    // Same rows as the numeric table (identical base columns), city
    // ~200 distinct values (incl. unicode + empty string), status 12
    // duplicate-heavy values. Every shape exact vs SQLite TEXT.
    let tengine = TextEngine::new(gen_text_dataset(n));
    let tds = tengine.text_dataset();
    assert_eq!(tds.base.amount, ds.amount, "text dataset base must equal the numeric dataset");
    println!(
        "L1 text dataset: city cardinality {}, status cardinality {} (dictionary + f64 code columns)",
        tds.city.dict.len(),
        tds.status.dict.len()
    );
    let t_load = Instant::now();
    let tconn = setup_sqlite_text(&tengine, &data_dir.join("events_text.db"));
    println!("sqlite text db ready in {:?} (includes one-time insert if db was absent)", t_load.elapsed());

    // Q11 text equality filter feeding COUNT/SUM/MIN/MAX/AVG — rul
    // masked-reduce programs over the code column + glue cross-check.
    let probe_city = tds.city.value_at(123_456).to_string();
    let agg_row = |conn: &Connection, sql: &str, p: &[&dyn rusqlite::ToSql]| -> (i64, Option<f64>, Option<f64>, Option<f64>, Option<f64>) {
        conn.query_row(sql, p, |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))).expect("sqlite text agg")
    };
    let check_eq = |col: usize, colname: &str, value: &str| {
        let sql = format!("SELECT COUNT(*), SUM(amount), MIN(amount), MAX(amount), AVG(amount) FROM events_text WHERE {colname} = ?1");
        let (c, s, mn, mx, av) = agg_row(&tconn, &sql, &[&value]);
        assert_eq!(tengine.text_eq_agg(col, value, Agg::Count), Some(c as f64), "Q11 count {colname}={value:?}");
        assert_eq!(tengine.text_eq_agg(col, value, Agg::Sum), s, "Q11 sum {colname}={value:?}");
        assert_eq!(tengine.text_eq_agg(col, value, Agg::Min), mn, "Q11 min {colname}={value:?}");
        assert_eq!(tengine.text_eq_agg(col, value, Agg::Max), mx, "Q11 max {colname}={value:?}");
        assert_eq!(tengine.text_eq_agg(col, value, Agg::Avg), av, "Q11 avg {colname}={value:?}");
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
    let placeholders = in_values.iter().enumerate().map(|(i, _)| format!("?{}", i + 1)).collect::<Vec<_>>().join(",");
    let sql12 = format!(
        "SELECT COUNT(*), SUM(amount), MIN(amount), MAX(amount), AVG(amount) FROM events_text WHERE city IN ({placeholders})"
    );
    let params12: Vec<&dyn rusqlite::ToSql> = in_values.iter().map(|v| v as &dyn rusqlite::ToSql).collect();
    let (c12, s12, mn12, mx12, av12) = agg_row(&tconn, &sql12, &params12);
    assert_eq!(tengine.text_in_agg(COL_CITY, &in_values, Agg::Count), Some(c12 as f64), "Q12 count");
    assert_eq!(tengine.text_in_agg(COL_CITY, &in_values, Agg::Sum), s12, "Q12 sum");
    assert_eq!(tengine.text_in_agg(COL_CITY, &in_values, Agg::Min), mn12, "Q12 min");
    assert_eq!(tengine.text_in_agg(COL_CITY, &in_values, Agg::Max), mx12, "Q12 max");
    assert_eq!(tengine.text_in_agg(COL_CITY, &in_values, Agg::Avg), av12, "Q12 avg");
    // IN over only-missing values and IN () → empty selection semantics
    assert_eq!(tengine.text_in_agg(COL_CITY, &["NoSuchCity-xyz"], Agg::Count), Some(0.0));
    assert_eq!(tengine.text_in_agg(COL_CITY, &["NoSuchCity-xyz"], Agg::Sum), None);
    assert_eq!(tengine.text_in_agg(COL_CITY, &[], Agg::Count), Some(0.0));
    println!("Q12 PASS text IN agg count={c12} sum={} (incl. missing-value and empty-IN cases)", s12.unwrap());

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
        println!("Q13 PASS group-by {colname}: {} groups, string keys exact", got.len());
    }

    // Q14 point lookup by text key (dictionary + code index, no scan)
    // and range access over the code column via the code index.
    let (sq_row, sq_amt): (i64, f64) = tconn
        .query_row("SELECT id, amount FROM events_text WHERE city = ?1 ORDER BY id LIMIT 1", params!["Zürich"], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .expect("sqlite text point");
    let (row14, amt14) = tengine.text_point(COL_CITY, "Zürich").expect("Zürich must exist");
    assert_eq!(row14 as i64, sq_row, "Q14 first-row mismatch");
    assert_eq!(amt14, sq_amt, "Q14 amount mismatch");
    assert_eq!(tengine.text_point(COL_CITY, "NoSuchCity-xyz"), None, "Q14 missing key must be None");
    let all_zurich = tengine.text_rows(COL_CITY, "Zürich");
    let sq_zurich: i64 = tconn
        .query_row("SELECT COUNT(*) FROM events_text WHERE city = 'Zürich'", [], |r| r.get(0))
        .expect("sqlite zurich count");
    assert_eq!(all_zurich.len() as i64, sq_zurich, "Q14 rows-for-key count mismatch");
    // code range [0, 10) over the city code column == the IN set of
    // the first 10 dictionary strings, counted and summed both ways.
    let range_rows = tengine.text_code_range(COL_CITY, 0, 10);
    let range_sum: f64 = range_rows.iter().map(|&r| tds.base.amount[r]).sum();
    let first10: Vec<&str> = (0..10).map(|c| tds.city.dict.value(c).unwrap()).collect();
    let ph10 = first10.iter().enumerate().map(|(i, _)| format!("?{}", i + 1)).collect::<Vec<_>>().join(",");
    let sql14 = format!("SELECT COUNT(*), SUM(amount) FROM events_text WHERE city IN ({ph10})");
    let params14: Vec<&dyn rusqlite::ToSql> = first10.iter().map(|v| v as &dyn rusqlite::ToSql).collect();
    let (sq_rc, sq_rs) = sqlite_count_sum(&tconn, &sql14, &params14);
    assert_eq!(range_rows.len() as i64, sq_rc, "Q14 code-range count mismatch");
    assert_eq!(range_sum, sq_rs, "Q14 code-range sum mismatch");
    println!("Q14 PASS text point lookup (first row {sq_row}, {} rows for key) + code range [0,10) count={sq_rc}", all_zurich.len());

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

    // Phase 1 timing rows (new shapes; not part of the Q1–Q5 gate set).
    add("Q6 min/max full scan", "SQLite (single pass)", median_time(21, || {
        std::hint::black_box(conn.query_row("SELECT MIN(amount), MAX(amount) FROM events_pk", [], |r| {
            Ok((r.get::<_, f64>(0)?, r.get::<_, f64>(1)?))
        }).expect("sqlite minmax"));
    }));
    add("Q6 min/max full scan", "rul Tier2 (ReduceMin+ReduceMax, plan-cached)", median_time(21, || {
        std::hint::black_box(engine.minmax_all(2, false));
        std::hint::black_box(engine.minmax_all(2, true));
    }));
    add("Q7 avg full scan", "SQLite (single pass)", median_time(21, || {
        std::hint::black_box(conn.query_row("SELECT AVG(amount) FROM events_pk", [], |r| r.get::<_, f64>(0)).expect("sqlite avg"));
    }));
    add("Q7 avg full scan", "rul Tier2 (composed SUM+COUNT frame, plan-cached)", median_time(21, || {
        std::hint::black_box(engine.avg_all(2));
    }));
    add("Q8 count-distinct amount", "SQLite (single pass)", median_time(11, || {
        std::hint::black_box(conn.query_row("SELECT COUNT(DISTINCT amount) FROM events_pk", [], |r| r.get::<_, i64>(0)).expect("sqlite distinct"));
    }));
    add("Q8 count-distinct amount", "rul-sqlite glue (exact hash-set)", median_time(11, || {
        std::hint::black_box(engine.count_distinct(2));
    }));
    add("Q9 multi-pred AND all aggs", "SQLite (single pass, 5 aggs)", median_time(21, || {
        std::hint::black_box(conn.query_row(
            "SELECT COUNT(*), SUM(amount), MIN(amount), MAX(amount), AVG(amount) FROM events_pk \
             WHERE amount > 5000 AND category = 7 AND id >= 100000 AND id < 200000",
            [],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, f64>(1)?, r.get::<_, f64>(2)?, r.get::<_, f64>(3)?, r.get::<_, f64>(4)?)),
        ).expect("sqlite q9"));
    }));
    add("Q9 multi-pred AND all aggs", "rul-sqlite glue (single-pass AggSet)", median_time(21, || {
        std::hint::black_box(engine.filter_agg_glue(&mf(Agg::Count)));
    }));
    add("Q9 multi-pred AND all aggs", "rul Tier2 (5 reduce calls, plan-cached)", median_time(21, || {
        for a in [Agg::Count, Agg::Sum, Agg::Min, Agg::Max, Agg::Avg] {
            std::hint::black_box(engine.filter_reduce(&mf(a)));
        }
    }));
    add("Q10 group-by (category, bucket)", "SQLite (single pass)", median_time(11, || {
        let mut st = conn.prepare_cached("SELECT category, CAST(amount/1000 AS INTEGER), COUNT(*), SUM(amount) FROM events_pk GROUP BY category, CAST(amount/1000 AS INTEGER)").expect("prep");
        let v: Vec<(i64, i64, i64, f64)> = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).expect("q").collect::<Result<_, _>>().expect("rows");
        std::hint::black_box(v);
    }));
    add("Q10 group-by (category, bucket)", "rul-sqlite glue (single-pass multi-key)", median_time(11, || {
        std::hint::black_box(glue_group_by_multi(&[&ds.category, &bucket], &ds.amount));
    }));
    // L1 timing rows (new shapes; not part of the Q1–Q5 gate set).
    add("Q11 text eq agg (city)", "SQLite (index on city)", median_time(21, || {
        std::hint::black_box(sqlite_count_sum(&tconn, "SELECT COUNT(*), SUM(amount) FROM events_text WHERE city = ?1", &[&probe_city.as_str()]));
    }));
    add("Q11 text eq agg (city)", "rul Tier2 (code-equality masked reduce, plan-cached)", median_time(21, || {
        std::hint::black_box(tengine.text_eq_agg(COL_CITY, &probe_city, Agg::Count));
        std::hint::black_box(tengine.text_eq_agg(COL_CITY, &probe_city, Agg::Sum));
    }));
    add("Q13 text group-by city", "SQLite (index-ordered scan, per EXPLAIN)", median_time(11, || {
        let mut st = tconn.prepare_cached("SELECT city, COUNT(*), SUM(amount) FROM events_text GROUP BY city ORDER BY city").expect("prep");
        let v: Vec<(String, i64, f64)> = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).expect("q").collect::<Result<_, _>>().expect("rows");
        std::hint::black_box(v);
    }));
    add("Q13 text group-by city", "rul-sqlite glue (group-by codes, keys decoded once)", median_time(11, || {
        std::hint::black_box(tengine.text_group_by(COL_CITY));
    }));
    add("Q14 text point lookup", "SQLite (B-tree index on city)", median_time(201, || {
        let _: (i64, f64) = tconn.query_row("SELECT id, amount FROM events_text WHERE city = ?1 ORDER BY id LIMIT 1", params!["Zürich"], |r| Ok((r.get(0)?, r.get(1)?))).expect("text point");
    }));
    add("Q14 text point lookup", "rul-sqlite (dictionary + code index, no scan)", median_time(201, || {
        std::hint::black_box(tengine.text_point(COL_CITY, "Zürich"));
    }));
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
