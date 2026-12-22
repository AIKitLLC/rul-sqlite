//! Scale-matrix benchmark binary for Issue #42 (1M / 10M / 100M rows).
//!
//! Zero `unsafe`, zero extra dependencies. Runs ONE isolated role per process
//! invocation so the parent harness (`scripts/bench_compare/scale_matrix.py`)
//! can capture OS-level peak RSS (`ru_maxrss`) per engine and per scale:
//!
//! - `--export <dir> --rows <N>`: streams `SplitMix64(SEED)` into compact LE
//!   binary columns (`id.i64`, `category.i32`, `amount.f64`) plus
//!   `reference.json` with exact integer `i128` ground-truth answers for Q1,
//!   Q2, Q5.
//! - `--engine rulite --rows <N> --threads <T> --warmup <W> --reps <R>`:
//!   generates the full 3-column `Dataset` (`id`, `category`, `amount`) +
//!   `cat_u8`, verifies exact equality against exact integer reference BEFORE
//!   timing, and prints single-line JSON timings.
//! - `--engine sqlite --rows <N> --warmup <W> --reps <R> [--max-secs <S>]`:
//!   streams `SplitMix64(SEED)` directly into an in-memory SQLite table (no
//!   extra `Dataset` allocation), verifies exact equality BEFORE timing, and
//!   prints single-line JSON timings (or explicit DNF if `--max-secs` is
//!   exceeded).

use std::env;
use std::fs::{self, File};
use std::hint::black_box;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::time::Instant;

use rulite_engine::{
    build_program, categories_u8, gen_dataset, group_by_parallel, group_by_single_pass,
    run_verified_scalar_workers, AmountGt, Query, SplitMix64, VerifiedHandle, SEED,
};
use rusqlite::{params, Connection};

const EXPORT_CHUNK_ROWS: usize = 2_000_000;
const Q2_THRESHOLD: f64 = 9900.0;
const Q2_THRESHOLD_I64: i64 = 9900;

struct RefAnswers {
    rows: u64,
    q1_count: u64,
    q1_sum: i128,
    q2_count: u64,
    q2_sum: i128,
    q5_counts: [u64; 16],
    q5_sums: [i128; 16],
}

impl RefAnswers {
    fn new(rows: u64) -> Self {
        Self {
            rows,
            q1_count: rows,
            q1_sum: 0,
            q2_count: 0,
            q2_sum: 0,
            q5_counts: [0; 16],
            q5_sums: [0; 16],
        }
    }

    #[inline]
    fn observe(&mut self, cat: usize, amt: i64) {
        let amt128 = amt as i128;
        self.q1_sum += amt128;
        if amt > Q2_THRESHOLD_I64 {
            self.q2_count += 1;
            self.q2_sum += amt128;
        }
        self.q5_counts[cat] += 1;
        self.q5_sums[cat] += amt128;
    }

    fn to_json(&self) -> String {
        let counts: Vec<String> = self.q5_counts.iter().map(|v| v.to_string()).collect();
        let sums: Vec<String> = self.q5_sums.iter().map(|v| v.to_string()).collect();
        format!(
            concat!(
                "{{\n",
                "  \"rows\": {},\n",
                "  \"seed\": \"0x{:016x}\",\n",
                "  \"Q1\": {{\"count\": {}, \"sum\": {}}},\n",
                "  \"Q2\": {{\"count\": {}, \"sum\": {}}},\n",
                "  \"Q5\": {{\"counts\": [{}], \"sums\": [{}]}}\n",
                "}}\n"
            ),
            self.rows,
            SEED,
            self.q1_count,
            self.q1_sum,
            self.q2_count,
            self.q2_sum,
            counts.join(", "),
            sums.join(", ")
        )
    }
}

fn assert_exact_f64_i128(label: &str, got: f64, want: i128) {
    assert!(
        got.is_finite() && got.trunc() == got,
        "{label}: non-integral or non-finite f64 result: {got}"
    );
    assert!(
        want <= (1i128 << 53),
        "{label}: reference sum {want} exceeds IEEE-754 f64 exact integer range 2^53"
    );
    assert_eq!(
        got as i128, want,
        "{label}: exact-equality mismatch: got {got} ({}), want {want}",
        got as i128
    );
}

struct TimingStats {
    median_ms: f64,
    min_ms: f64,
    max_ms: f64,
    samples_ms: Vec<f64>,
}

impl TimingStats {
    fn from_ns(mut ns: Vec<u128>) -> Self {
        assert!(!ns.is_empty());
        let samples_ms: Vec<f64> = ns.iter().map(|&x| x as f64 / 1_000_000.0).collect();
        ns.sort_unstable();
        let mid = ns.len() / 2;
        let median_ns = if ns.len() % 2 == 1 {
            ns[mid] as f64
        } else {
            (ns[mid - 1] as f64 + ns[mid] as f64) / 2.0
        };
        Self {
            median_ms: median_ns / 1_000_000.0,
            min_ms: ns[0] as f64 / 1_000_000.0,
            max_ms: ns[ns.len() - 1] as f64 / 1_000_000.0,
            samples_ms,
        }
    }

    fn to_json(&self) -> String {
        let samples: Vec<String> = self.samples_ms.iter().map(|v| format!("{v:.4}")).collect();
        format!(
            "{{\"median_ms\":{:.4},\"min_ms\":{:.4},\"max_ms\":{:.4},\"samples_ms\":[{}]}}",
            self.median_ms,
            self.min_ms,
            self.max_ms,
            samples.join(",")
        )
    }
}

fn time_loop<F, T>(warmup: usize, reps: usize, mut f: F) -> TimingStats
where
    F: FnMut() -> T,
{
    for _ in 0..warmup {
        black_box(f());
    }
    let mut ns = Vec::with_capacity(reps);
    for _ in 0..reps {
        let t0 = Instant::now();
        black_box(f());
        ns.push(t0.elapsed().as_nanos());
    }
    TimingStats::from_ns(ns)
}

fn cmd_export(dir: &Path, rows: usize) {
    fs::create_dir_all(dir).expect("create export dir");
    let t0 = Instant::now();

    let mut id_w = BufWriter::with_capacity(
        4 * 1024 * 1024,
        File::create(dir.join("id.i64")).expect("create id.i64"),
    );
    let mut cat_w = BufWriter::with_capacity(
        4 * 1024 * 1024,
        File::create(dir.join("category.i32")).expect("create category.i32"),
    );
    let mut amt_w = BufWriter::with_capacity(
        4 * 1024 * 1024,
        File::create(dir.join("amount.f64")).expect("create amount.f64"),
    );

    let mut id_buf = Vec::with_capacity(EXPORT_CHUNK_ROWS * 8);
    let mut cat_buf = Vec::with_capacity(EXPORT_CHUNK_ROWS * 4);
    let mut amt_buf = Vec::with_capacity(EXPORT_CHUNK_ROWS * 8);

    let mut rng = SplitMix64(SEED);
    let mut ref_ans = RefAnswers::new(rows as u64);

    let mut i = 0usize;
    while i < rows {
        let end = (i + EXPORT_CHUNK_ROWS).min(rows);
        id_buf.clear();
        cat_buf.clear();
        amt_buf.clear();
        for row_id in i..end {
            let cat = (rng.next_u64() % 16) as i32;
            let amt = (1 + rng.next_u64() % 10_000) as i64;
            ref_ans.observe(cat as usize, amt);
            id_buf.extend_from_slice(&(row_id as i64).to_le_bytes());
            cat_buf.extend_from_slice(&cat.to_le_bytes());
            amt_buf.extend_from_slice(&(amt as f64).to_le_bytes());
        }
        id_w.write_all(&id_buf).expect("write id.i64");
        cat_w.write_all(&cat_buf).expect("write category.i32");
        amt_w.write_all(&amt_buf).expect("write amount.f64");
        i = end;
    }
    id_w.flush().expect("flush id.i64");
    cat_w.flush().expect("flush category.i32");
    amt_w.flush().expect("flush amount.f64");

    let ref_json = ref_ans.to_json();
    fs::write(dir.join("reference.json"), &ref_json).expect("write reference.json");

    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    println!(
        "{{\"status\":\"OK\",\"mode\":\"export\",\"rows\":{},\"export_ms\":{:.2},\"q1_sum\":{},\"q2_count\":{},\"q2_sum\":{}}}",
        rows, elapsed_ms, ref_ans.q1_sum, ref_ans.q2_count, ref_ans.q2_sum
    );
}

fn cmd_rulite(rows: usize, threads: usize, warmup: usize, reps: usize) {
    let t_load = Instant::now();
    let ds = gen_dataset(rows);
    let cat_u8 = categories_u8(&ds.category);
    let load_ms = t_load.elapsed().as_secs_f64() * 1000.0;

    // Independent exact integer reference directly from the generated dataset.
    let mut ref_ans = RefAnswers::new(rows as u64);
    for i in 0..rows {
        let cat = ds.category[i] as usize;
        let amt = ds.amount[i] as i64;
        ref_ans.observe(cat, amt);
    }

    // Prepare plans outside query timing (standard frame-API setup).
    let t_prep = Instant::now();
    let q_sum = Query::SumAll { value_col: 2 };
    let q1_prog = build_program(rows, &q_sum, false).0.expect("Q1 program");
    let q1_handle = VerifiedHandle::prepare(q1_prog).expect("Q1 verify");
    let q2_plan = AmountGt::prepare(&ds.amount, Q2_THRESHOLD).expect("Q2 prepare");
    let prep_ms = t_prep.elapsed().as_secs_f64() * 1000.0;

    let q2_is_packed = q2_plan.is_packed();

    // --- EXACT EQUALITY GATE BEFORE TIMING ---
    let q1_got_sum = run_verified_scalar_workers(&q1_handle, &[&ds.amount], threads);
    assert_eq!(ds.n as u64, ref_ans.q1_count, "rulite Q1 count mismatch");
    assert_exact_f64_i128("rulite Q1 sum", q1_got_sum, ref_ans.q1_sum);

    let (q2_got_cnt, q2_got_sum) = q2_plan.execute_workers(threads);
    assert_eq!(q2_got_cnt, ref_ans.q2_count, "rulite Q2 count mismatch");
    assert_exact_f64_i128("rulite Q2 sum", q2_got_sum, ref_ans.q2_sum);

    let (q5_got_cnts, q5_got_sums) = if threads <= 1 {
        group_by_single_pass(&cat_u8, &ds.amount)
    } else {
        group_by_parallel(&cat_u8, &ds.amount, threads)
    };
    for g in 0..16 {
        assert_eq!(
            q5_got_cnts[g] as u64, ref_ans.q5_counts[g],
            "rulite Q5 count mismatch group {g}"
        );
        assert_exact_f64_i128(
            &format!("rulite Q5 sum group {g}"),
            q5_got_sums[g],
            ref_ans.q5_sums[g],
        );
    }

    // --- TIMED MEASUREMENTS ---
    let q1_stats = time_loop(warmup, reps, || {
        let s = run_verified_scalar_workers(&q1_handle, &[&ds.amount], threads);
        (ds.n as u64, s)
    });

    let q2_stats = time_loop(warmup, reps, || q2_plan.execute_workers(threads));

    let q5_stats = time_loop(warmup, reps, || {
        if threads <= 1 {
            group_by_single_pass(&cat_u8, &ds.amount)
        } else {
            group_by_parallel(&cat_u8, &ds.amount, threads)
        }
    });

    println!(
        "{{\"status\":\"OK\",\"engine\":\"rulite\",\"rows\":{},\"threads\":{},\"warmup\":{},\"reps\":{},\"load_ms\":{:.2},\"prepare_ms\":{:.2},\"q2_is_packed\":{},\"Q1\":{},\"Q2\":{},\"Q5\":{},\"verified\":{{\"q1_count\":{},\"q1_sum\":{},\"q2_count\":{},\"q2_sum\":{}}}}}",
        rows,
        threads,
        warmup,
        reps,
        load_ms,
        prep_ms,
        q2_is_packed,
        q1_stats.to_json(),
        q2_stats.to_json(),
        q5_stats.to_json(),
        ds.n as u64,
        q1_got_sum as i128,
        q2_got_cnt,
        q2_got_sum as i128
    );
}

fn cmd_sqlite(rows: usize, warmup: usize, reps: usize, max_secs: f64) {
    let t_start = Instant::now();
    let mut db = Connection::open_in_memory().expect("open sqlite in-memory");
    db.execute_batch(
        "PRAGMA synchronous=OFF; PRAGMA journal_mode=OFF; \
         CREATE TABLE events(id INTEGER PRIMARY KEY, category INTEGER, amount REAL);",
    )
    .expect("create sqlite table");

    let mut rng = SplitMix64(SEED);
    let mut ref_ans = RefAnswers::new(rows as u64);

    let t_load = Instant::now();
    {
        let tx = db.transaction().expect("begin tx");
        {
            let mut stmt = tx
                .prepare("INSERT INTO events VALUES (?,?,?)")
                .expect("prepare insert");
            for i in 0..rows {
                if i & 0xFFFFF == 0 && i > 0 && t_start.elapsed().as_secs_f64() > max_secs {
                    println!(
                        "{{\"status\":\"DNF\",\"engine\":\"sqlite\",\"version\":\"{}\",\"rows\":{},\"reason\":\"exceeded max_secs ({:.0}s) during load at row {}\",\"elapsed_s\":{:.2}}}",
                        rusqlite::version(),
                        rows,
                        max_secs,
                        i,
                        t_start.elapsed().as_secs_f64()
                    );
                    return;
                }
                let cat = (rng.next_u64() % 16) as i64;
                let amt = (1 + rng.next_u64() % 10_000) as i64;
                ref_ans.observe(cat as usize, amt);
                stmt.execute(params![i as i64, cat, amt as f64])
                    .expect("insert row");
            }
        }
        tx.commit().expect("commit tx");
    }
    let load_ms = t_load.elapsed().as_secs_f64() * 1000.0;

    let mut stmt_q1 = db
        .prepare("SELECT COUNT(*), SUM(amount) FROM events")
        .expect("prep Q1");
    let mut stmt_q2 = db
        .prepare("SELECT COUNT(*), SUM(amount) FROM events WHERE amount > 9900")
        .expect("prep Q2");
    let mut stmt_q5 = db
        .prepare("SELECT category, COUNT(*), SUM(amount) FROM events GROUP BY category ORDER BY category")
        .expect("prep Q5");

    let run_q1 = |stmt: &mut rusqlite::Statement<'_>| -> (u64, f64) {
        stmt.query_row([], |r| {
            Ok((r.get::<_, i64>(0)? as u64, r.get::<_, f64>(1)?))
        })
        .expect("exec Q1")
    };
    let run_q2 = |stmt: &mut rusqlite::Statement<'_>| -> (u64, f64) {
        stmt.query_row([], |r| {
            Ok((r.get::<_, i64>(0)? as u64, r.get::<_, f64>(1)?))
        })
        .expect("exec Q2")
    };
    let run_q5 = |stmt: &mut rusqlite::Statement<'_>| -> Vec<(i64, u64, f64)> {
        let mut out = Vec::with_capacity(16);
        let mut iter = stmt.query([]).expect("exec Q5");
        while let Some(r) = iter.next().expect("row Q5") {
            out.push((
                r.get::<_, i64>(0).expect("c0"),
                r.get::<_, i64>(1).expect("c1") as u64,
                r.get::<_, f64>(2).expect("c2"),
            ));
        }
        out
    };

    // --- EXACT EQUALITY GATE BEFORE TIMING ---
    let (q1_cnt, q1_sum) = run_q1(&mut stmt_q1);
    assert_eq!(q1_cnt, ref_ans.q1_count, "sqlite Q1 count mismatch");
    assert_exact_f64_i128("sqlite Q1 sum", q1_sum, ref_ans.q1_sum);

    let (q2_cnt, q2_sum) = run_q2(&mut stmt_q2);
    assert_eq!(q2_cnt, ref_ans.q2_count, "sqlite Q2 count mismatch");
    assert_exact_f64_i128("sqlite Q2 sum", q2_sum, ref_ans.q2_sum);

    let q5_rows = run_q5(&mut stmt_q5);
    assert_eq!(q5_rows.len(), 16, "sqlite Q5 group count mismatch");
    for (g, &(cat, cnt, sum)) in q5_rows.iter().enumerate() {
        assert_eq!(cat as usize, g, "sqlite Q5 category order mismatch");
        assert_eq!(cnt, ref_ans.q5_counts[g], "sqlite Q5 count mismatch {g}");
        assert_exact_f64_i128(&format!("sqlite Q5 sum {g}"), sum, ref_ans.q5_sums[g]);
    }

    if t_start.elapsed().as_secs_f64() > max_secs {
        println!(
            "{{\"status\":\"DNF\",\"engine\":\"sqlite\",\"version\":\"{}\",\"rows\":{},\"reason\":\"exceeded max_secs ({:.0}s) after correctness pass\",\"load_ms\":{:.2},\"elapsed_s\":{:.2}}}",
            rusqlite::version(),
            rows,
            max_secs,
            load_ms,
            t_start.elapsed().as_secs_f64()
        );
        return;
    }

    // --- TIMED MEASUREMENTS ---
    let q1_stats = time_loop(warmup, reps, || run_q1(&mut stmt_q1));
    let q2_stats = time_loop(warmup, reps, || run_q2(&mut stmt_q2));
    let q5_stats = time_loop(warmup, reps, || run_q5(&mut stmt_q5));

    println!(
        "{{\"status\":\"OK\",\"engine\":\"sqlite\",\"version\":\"{}\",\"rows\":{},\"threads\":1,\"warmup\":{},\"reps\":{},\"load_ms\":{:.2},\"Q1\":{},\"Q2\":{},\"Q5\":{},\"verified\":{{\"q1_count\":{},\"q1_sum\":{},\"q2_count\":{},\"q2_sum\":{}}}}}",
        rusqlite::version(),
        rows,
        warmup,
        reps,
        load_ms,
        q1_stats.to_json(),
        q2_stats.to_json(),
        q5_stats.to_json(),
        q1_cnt,
        q1_sum as i128,
        q2_cnt,
        q2_sum as i128
    );
}

fn parse_arg(args: &[String], flag: &str) -> Option<String> {
    args.windows(2).find(|w| w[0] == flag).map(|w| w[1].clone())
}

fn main() {
    let args: Vec<String> = env::args().collect();
    if let Some(dir) = parse_arg(&args, "--export") {
        let rows: usize = parse_arg(&args, "--rows")
            .expect("missing --rows")
            .parse()
            .expect("invalid --rows");
        cmd_export(Path::new(&dir), rows);
        return;
    }
    let engine = parse_arg(&args, "--engine").expect("missing --engine or --export");
    let rows: usize = parse_arg(&args, "--rows")
        .expect("missing --rows")
        .parse()
        .expect("invalid --rows");
    let warmup: usize = parse_arg(&args, "--warmup")
        .unwrap_or_else(|| "1".to_string())
        .parse()
        .expect("invalid --warmup");
    let reps: usize = parse_arg(&args, "--reps")
        .unwrap_or_else(|| "5".to_string())
        .parse()
        .expect("invalid --reps");

    match engine.as_str() {
        "rulite" => {
            let threads: usize = parse_arg(&args, "--threads")
                .unwrap_or_else(|| "1".to_string())
                .parse()
                .expect("invalid --threads");
            cmd_rulite(rows, threads, warmup, reps);
        }
        "sqlite" => {
            let max_secs: f64 = parse_arg(&args, "--max-secs")
                .unwrap_or_else(|| "240".to_string())
                .parse()
                .expect("invalid --max-secs");
            cmd_sqlite(rows, warmup, reps, max_secs);
        }
        other => panic!("unknown --engine {other:?}; expected rulite or sqlite"),
    }
}
