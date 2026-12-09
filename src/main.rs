//! rul-sqlite — a minimal columnar, SQLite-inspired query engine built on rul.
//!
//! Design (see README.md for the full story):
//!   * Data lives in SoA (structure-of-arrays) `f64` columns on disk as raw
//!     little-endian binary files — no text format anywhere.
//!   * Queries are NOT SQL text. A query is decoded from a typed `Query`
//!     value (see the QueryFrame byte layout documented in README) and
//!     translated into a real rul `.rl` program using rul's own
//!     `SymbolicGraphBuilder`, verified by rul's `verify_program`, and run by
//!     rul's Tier-2 fused columnar engine (`execute_tier2_fused` /
//!     `execute_tier2_with_zonemap`).
//!   * The same workloads are run against real SQLite (rusqlite, bundled
//!     amalgamation) on the same generated dataset, results are checked for
//!     EXACT equality, and median timings are reported.
//!
//! Dataset values are integer-valued on purpose (amounts are integer cents,
//! categories are small integers, ids are sequential), so every SUM is an
//! integer below 2^53 and is exact in f64 in *both* engines regardless of
//! summation order. That makes exact-equality correctness checks meaningful.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rul::bytecode::{ExecPolicy, Opcode, RulProgram, ScheduleHint, TypeLane, CAP_NONE};
use rul::engine::{execute_tier2_fused, execute_tier2_with_zonemap, ArenaZoneMap, RuntimeValue};
use rul::transpiler::SymbolicGraphBuilder;
use rul::verifier::verify_program;
use rusqlite::{params, Connection};

// ---------------------------------------------------------------------------
// Deterministic data generation (splitmix64)
// ---------------------------------------------------------------------------

struct SplitMix64(u64);

impl SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
}

const SEED: u64 = 0xA17_5EED_0000_0001;

struct Dataset {
    n: usize,
    id: Vec<f64>,
    category: Vec<f64>,
    amount: Vec<f64>,
    // Clustered-by-amount layout (same rows, reordered by amount ascending).
    c_id: Vec<f64>,
    c_category: Vec<f64>,
    c_amount: Vec<f64>,
}

fn clustered(id: &[f64], category: &[f64], amount: &[f64]) -> (Vec<f64>, Vec<f64>, Vec<f64>) {
    let mut order: Vec<usize> = (0..amount.len()).collect();
    order.sort_by(|&a, &b| amount[a].partial_cmp(&amount[b]).unwrap());
    let pick = |col: &[f64]| order.iter().map(|&i| col[i]).collect::<Vec<f64>>();
    (pick(id), pick(category), pick(amount))
}

// ---------------------------------------------------------------------------
// v2 upgrade — PK index layer (OUR glue, not rul).
//
// v1 lost Q3/Q4 by 29–107× for one reason: rul has no index, so every
// lookup was a full scan, while SQLite answered from its B-tree. v2 gives
// rul-sqlite the equivalent pre-built structure, first-principles style:
//
//   * The PK column is stored SORTED (ids ascending) in its own SoA arrays,
//     with the payload columns (amount, category) permuted to match.
//   * Point lookup  = binary search over the sorted id array: O(log n),
//     ~20 probes over 1M rows, then one direct payload fetch. No scan.
//   * Range lookup  = two binary searches (partition_point on lo/hi) to
//     find the contiguous slice [start, end), then the SUM over that slice
//     is computed by a genuine rul Tier-2 program built for the slice
//     length (ReduceSum over the amount sub-arena). COUNT is slice length.
//   * Index build is a one-time O(n log n) sort, timed and reported in the
//     harness output (never hidden inside query timings) — exactly like
//     SQLite's B-tree, which is also built before queries run (at CREATE
//     TABLE / INSERT time) and whose build cost is likewise not in the
//     query timings. Apples-to-apples: both engines get a pre-built index.
//
// Memory cost: 2 extra f64 arrays (sorted ids + sorted amounts) = 16 MB
// per 1M rows, plus the sort permutation. Category is not indexed in v2.
// ---------------------------------------------------------------------------

struct PkIndex {
    ids: Vec<f64>,     // sorted ascending, unique
    amounts: Vec<f64>, // payload, permuted with ids
    build_time: Duration,
}

fn build_pk_index(ds: &Dataset) -> PkIndex {
    let t = Instant::now();
    let mut order: Vec<usize> = (0..ds.n).collect();
    order.sort_by(|&a, &b| ds.id[a].partial_cmp(&ds.id[b]).unwrap());
    let ids: Vec<f64> = order.iter().map(|&i| ds.id[i]).collect();
    let amounts: Vec<f64> = order.iter().map(|&i| ds.amount[i]).collect();
    PkIndex { ids, amounts, build_time: t.elapsed() }
}

impl PkIndex {
    fn point(&self, target: f64) -> Option<f64> {
        self.ids
            .binary_search_by(|v| v.partial_cmp(&target).unwrap())
            .ok()
            .map(|i| self.amounts[i])
    }

    /// Contiguous [start, end) slice of rows with lo <= id < hi.
    fn range_bounds(&self, lo: f64, hi: f64) -> (usize, usize) {
        let start = self.ids.partition_point(|&v| v < lo);
        let end = self.ids.partition_point(|&v| v < hi);
        (start, end)
    }
}

/// v3 (audit DO NOW #3): MultiCore gate. The audit measured rul's
/// MultiCore schedule at +29-39% SLOWER than single-core at 1M rows on a
/// shared VM: the engine spawns up to 8 scoped threads per execute and only
/// engages at >=16,384 elements, so thread-spawn cost beats the parallel
/// gain unless the work per execute is large AND real cores exist. Policy:
/// multicore is allowed only for very large inputs on machines reporting
/// >=4-way parallelism; everything else runs the fused single-core path.
/// Callers that want the raw comparison can still build mc programs
/// explicitly (the benchmark keeps those rows, labelled as diagnostics).
fn mc_allowed(n: usize) -> bool {
    let cores = std::thread::available_parallelism().map(|v| v.get()).unwrap_or(1);
    n >= 4_000_000 && cores >= 4
}

/// v3 (audit DO NOW #1): single-pass group-by in glue. v1/v2 ran 32 rul
/// programs = 32 full passes over the category+amount columns (~37-78 ms
/// measured). This reads each row exactly once, accumulating count+sum for
/// all 16 groups in one pass over a u8 category array (built once, outside
/// timing) plus the f64 amount column: 2.31 ms with f64 categories and
/// 1.46 ms with u8 categories in the audit's harness. Sums are
/// integer-valued f64, so accumulation order does not affect exactness.
/// The rul 32-pass path is kept in the benchmark as the comparison row.
fn group_by_single_pass(cat_u8: &[u8], amount: &[f64]) -> ([i64; 16], [f64; 16]) {
    let mut counts = [0i64; 16];
    let mut sums = [0f64; 16];
    for (i, &a) in amount.iter().enumerate() {
        let g = cat_u8[i] as usize;
        counts[g] += 1;
        sums[g] += a;
    }
    (counts, sums)
}

fn gen_dataset(n: usize) -> Dataset {
    let mut rng = SplitMix64(SEED);
    let mut id = Vec::with_capacity(n);
    let mut category = Vec::with_capacity(n);
    let mut amount = Vec::with_capacity(n);
    for i in 0..n {
        id.push(i as f64);
        category.push((rng.next_u64() % 16) as f64);
        amount.push((1 + rng.next_u64() % 10_000) as f64); // integer cents 1..=10000
    }
    let (c_id, c_category, c_amount) = clustered(&id, &category, &amount);
    Dataset { n, id, category, amount, c_id, c_category, c_amount }
}

// ---------------------------------------------------------------------------
// Binary column files: 8-byte u64 row count + n * 8 bytes of f64 LE.
// ---------------------------------------------------------------------------

fn write_col(path: &Path, col: &[f64]) {
    let mut buf = Vec::with_capacity(8 + col.len() * 8);
    buf.extend_from_slice(&(col.len() as u64).to_le_bytes());
    for v in col {
        buf.extend_from_slice(&v.to_le_bytes());
    }
    std::fs::write(path, buf).expect("write column file");
}

fn read_col(path: &Path) -> Vec<f64> {
    let buf = std::fs::read(path).expect("read column file");
    let n = u64::from_le_bytes(buf[0..8].try_into().unwrap()) as usize;
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        out.push(f64::from_le_bytes(buf[8 + i * 8..16 + i * 8].try_into().unwrap()));
    }
    out
}

// ---------------------------------------------------------------------------
// Queries. A query frame is 16 bytes (documented in README):
//   byte 0 kind, byte 1 value column, byte 2 filter column, byte 3 predicate,
//   bytes 4..12 threshold f64 LE, bytes 12..16 aux f32 (unused here).
// Range queries are a pair of frames (Gt lo-1, Lt hi). This frame format is
// OUR glue — it is decoded into the typed `Query` below, which is then
// translated into a genuine rul .rl program. We never claim the frame is
// rul's own format.
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pred {
    Gt,
    Lt,
    Eq,
}

#[derive(Clone, Debug)]
enum Query {
    SumAll { value_col: usize },
    FilterAgg { filter_col: usize, pred: Pred, thr: f64, count: bool },
    RangeAgg { lo: f64, hi: f64, count: bool },
    GroupAgg { group: f64, count: bool },
    PointLookup { target_id: f64 },
}

fn sched_mc() -> ScheduleHint {
    ScheduleHint { fusion_group: 1, policy: ExecPolicy::MultiCore }
}

/// Arena layout per query: dataset column indices (0=id, 1=category,
/// 2=amount) in arena order. IMPORTANT, learned from rul's engine source
/// (`execute_l1_tile_plan`): the zone map passed to
/// `execute_tier2_with_zonemap` is applied ONLY when the filtered column is
/// arena 0 (`fast.arena_id == 0`). FilterAgg therefore puts its filter
/// column first, and when filter == value (Q2) the program is genuinely
/// single-arena, matching rul's fast predicated kernel shape.
fn layout(q: &Query) -> Vec<usize> {
    match *q {
        Query::SumAll { value_col } => vec![value_col],
        Query::FilterAgg { filter_col, .. } => {
            if filter_col == 2 { vec![2] } else { vec![filter_col, 2] }
        }
        Query::RangeAgg { .. } | Query::PointLookup { .. } => vec![0, 2],
        Query::GroupAgg { .. } => vec![1, 2],
    }
}

fn arena_of(q: &Query, dataset_col: usize) -> u32 {
    layout(q).iter().position(|&c| c == dataset_col).expect("col in layout") as u32
}

// ---------------------------------------------------------------------------
// Translating a Query into a real rul program via SymbolicGraphBuilder.
// One rul columnar program has exactly ONE scalar output, so COUNT+SUM in
// one SQL statement becomes TWO rul programs here. That asymmetry is part
// of the findings — see README.
// ---------------------------------------------------------------------------

fn builder(n: u32, ncols: usize, mc: bool) -> (SymbolicGraphBuilder, ScheduleHint) {
    let mut b = SymbolicGraphBuilder::new(CAP_NONE);
    for _ in 0..ncols {
        b.add_arena(n, TypeLane::F64X8, false);
    }
    let s = if mc { sched_mc() } else { ScheduleHint::fused_simd(1) };
    (b, s)
}

fn input(b: &mut SymbolicGraphBuilder, label: &str, arena: u32, s: ScheduleHint) {
    b.emit_arena_input(label, arena, 1, s).expect("arena input");
}

/// Returns (sum_program, count_program); exactly one is Some for filter-like
/// queries, only sum for SumAll/PointLookup.
fn build_program(n: usize, q: &Query, mc: bool) -> (Option<RulProgram>, Option<RulProgram>) {
    let n32 = n as u32;
    let wrap = |p: RulProgram, count: bool| if count { (None, Some(p)) } else { (Some(p), None) };
    match *q {
        Query::SumAll { value_col } => {
            let (mut b, s) = builder(n32, layout(q).len(), mc);
            input(&mut b, "$v", arena_of(q, value_col), s);
            b.emit_unary_op("$sum", Opcode::ReduceSum, TypeLane::F64_SCALAR, "$v", s).expect("reduce");
            (Some(b.finish("$sum").expect("finish")), None)
        }
        Query::FilterAgg { filter_col, pred, thr, count } => {
            let (mut b, s) = builder(n32, layout(q).len(), mc);
            input(&mut b, "$f", arena_of(q, filter_col), s);
            if filter_col != 2 {
                input(&mut b, "$amt", arena_of(q, 2), s);
            }
            b.emit_const_f64("$thr", thr, s).expect("const");
            let op = match pred { Pred::Gt => Opcode::CmpGt, Pred::Lt => Opcode::CmpLt, Pred::Eq => Opcode::CmpEq };
            b.emit_binary_op("$m", op, TypeLane::MASKX8, "$f", "$thr", s).expect("cmp");
            let val_sym = if filter_col == 2 { "$f" } else { "$amt" };
            if count {
                b.emit_const_f64("$one", 1.0, s).expect("one");
                b.emit_binary_op("$sel", Opcode::SelectZero, TypeLane::F64X8, "$m", "$one", s).expect("sel");
            } else {
                b.emit_binary_op("$sel", Opcode::SelectZero, TypeLane::F64X8, "$m", val_sym, s).expect("sel");
            }
            b.emit_unary_op("$sum", Opcode::ReduceSum, TypeLane::F64_SCALAR, "$sel", s).expect("reduce");
            wrap(b.finish("$sum").expect("finish"), count)
        }
        Query::RangeAgg { lo, hi, count } => {
            let (mut b, s) = builder(n32, layout(q).len(), mc);
            input(&mut b, "$id", arena_of(q, 0), s);
            input(&mut b, "$amt", arena_of(q, 2), s);
            b.emit_const_f64("$lo", lo - 1.0, s).expect("lo"); // id > lo-1 <=> id >= lo for integer ids
            b.emit_const_f64("$hi", hi, s).expect("hi");
            b.emit_binary_op("$mlo", Opcode::CmpGt, TypeLane::MASKX8, "$id", "$lo", s).expect("cmplo");
            b.emit_binary_op("$mhi", Opcode::CmpLt, TypeLane::MASKX8, "$id", "$hi", s).expect("cmphi");
            b.emit_binary_op("$m", Opcode::MaskAnd, TypeLane::MASKX8, "$mlo", "$mhi", s).expect("and");
            if count {
                b.emit_const_f64("$one", 1.0, s).expect("one");
                b.emit_binary_op("$sel", Opcode::SelectZero, TypeLane::F64X8, "$m", "$one", s).expect("sel");
            } else {
                b.emit_binary_op("$sel", Opcode::SelectZero, TypeLane::F64X8, "$m", "$amt", s).expect("sel");
            }
            b.emit_unary_op("$sum", Opcode::ReduceSum, TypeLane::F64_SCALAR, "$sel", s).expect("reduce");
            wrap(b.finish("$sum").expect("finish"), count)
        }
        Query::GroupAgg { group, count } => {
            let (mut b, s) = builder(n32, layout(q).len(), mc);
            input(&mut b, "$cat", arena_of(q, 1), s);
            input(&mut b, "$amt", arena_of(q, 2), s);
            b.emit_const_f64("$g", group, s).expect("g");
            b.emit_binary_op("$m", Opcode::CmpEq, TypeLane::MASKX8, "$cat", "$g", s).expect("cmp");
            if count {
                b.emit_const_f64("$one", 1.0, s).expect("one");
                b.emit_binary_op("$sel", Opcode::SelectZero, TypeLane::F64X8, "$m", "$one", s).expect("sel");
            } else {
                b.emit_binary_op("$sel", Opcode::SelectZero, TypeLane::F64X8, "$m", "$amt", s).expect("sel");
            }
            b.emit_unary_op("$sum", Opcode::ReduceSum, TypeLane::F64_SCALAR, "$sel", s).expect("reduce");
            wrap(b.finish("$sum").expect("finish"), count)
        }
        Query::PointLookup { target_id } => {
            // rul's columnar engine has NO index. This is a full scan whose
            // SUM over a unique-id equality mask returns the amount (valid
            // because exactly one row matches and amounts > 0). It is a
            // scan, NOT an index lookup — see README.
            let (mut b, s) = builder(n32, layout(q).len(), mc);
            input(&mut b, "$id", arena_of(q, 0), s);
            input(&mut b, "$amt", arena_of(q, 2), s);
            b.emit_const_f64("$t", target_id, s).expect("t");
            b.emit_binary_op("$m", Opcode::CmpEq, TypeLane::MASKX8, "$id", "$t", s).expect("cmp");
            b.emit_binary_op("$sel", Opcode::SelectZero, TypeLane::F64X8, "$m", "$amt", s).expect("sel");
            b.emit_unary_op("$sum", Opcode::ReduceSum, TypeLane::F64_SCALAR, "$sel", s).expect("reduce");
            (Some(b.finish("$sum").expect("finish")), None)
        }
    }
}

fn run_scalar(prog: &RulProgram, inputs: &[&[f64]]) -> f64 {
    let rep = execute_tier2_fused(prog, inputs).expect("rul tier2 execution");
    match rep.output {
        RuntimeValue::Scalar(v) => v,
        other => panic!("expected scalar output, got {other:?}"),
    }
}

fn run_scalar_zm(prog: &RulProgram, inputs: &[&[f64]], zm: &ArenaZoneMap) -> f64 {
    let rep = execute_tier2_with_zonemap(prog, inputs, Some(zm)).expect("rul tier2+zonemap");
    match rep.output {
        RuntimeValue::Scalar(v) => v,
        other => panic!("expected scalar output, got {other:?}"),
    }
}

/// Column slices in the query's arena order (see `layout`).
/// v3 (audit DO NOW #2): borrows the dataset columns — v1/v2 cloned every
/// column on every call (304-374us and 8MB alloc per 1M-row column,
/// measured in docs/perf_audit_2026-12-09.md). Zero-copy now: callers pass
/// the returned slices straight to the rul engine.
fn inputs_for<'a>(q: &Query, ds: &'a Dataset, clustered_layout: bool) -> Vec<&'a [f64]> {
    let cols: Vec<&'a [f64]> = if clustered_layout {
        vec![&ds.c_id, &ds.c_category, &ds.c_amount]
    } else {
        vec![&ds.id, &ds.category, &ds.amount]
    };
    layout(q).iter().map(|&ci| cols[ci]).collect()
}

// ---------------------------------------------------------------------------
// SQLite setup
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
        let mut st2 = tx.prepare("INSERT INTO events_clustered(id, category, amount) VALUES (?1, ?2, ?3)").expect("prep clustered");
        for i in 0..ds.n {
            st2.execute(params![ds.c_id[i] as i64, ds.c_category[i] as i64, ds.c_amount[i]]).expect("insert clustered");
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

fn median_time<F: FnMut()>(reps: usize, mut f: F) -> Duration {
    for _ in 0..3 {
        f();
    }
    let mut times: Vec<Duration> = Vec::with_capacity(reps);
    for _ in 0..reps {
        let t = Instant::now();
        f();
        times.push(t.elapsed());
    }
    times.sort();
    times[times.len() / 2]
}

fn fmt_ms(d: Duration) -> String {
    if d.as_micros() >= 1000 {
        format!("{:.3} ms", d.as_secs_f64() * 1000.0)
    } else if d.as_nanos() >= 1000 {
        format!("{} µs", d.as_micros())
    } else {
        format!("{} ns", d.as_nanos())
    }
}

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
        let (c_id, c_category, c_amount) = clustered(&id, &category, &amount);
        Dataset { n, id, category, amount, c_id, c_category, c_amount }
    } else {
        let ds = gen_dataset(n);
        write_col(&col_id, &ds.id);
        write_col(&col_cat, &ds.category);
        write_col(&col_amt, &ds.amount);
        ds
    };

    let pk_index = build_pk_index(&ds);
    println!("v2 PK index built in {:?} (one-time, sorted SoA, {} rows)", pk_index.build_time, pk_index.ids.len());
    let t_cat = Instant::now();
    let cat_u8: Vec<u8> = ds.category.iter().map(|&v| v as u8).collect();
    println!("v3 u8 category array built in {:?} (one-time, for single-pass group-by)", t_cat.elapsed());
    println!("v3 MultiCore policy for this run: mc_allowed(n={n}) = {} (gate: n>=4,000,000 and >=4 cores)", mc_allowed(n));

    let t_load = Instant::now();
    let conn = setup_sqlite(&ds, &data_dir.join("events.db"));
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
    let (p_sum, _) = build_program(n, &q1, false);
    let p_sum = p_sum.unwrap();
    verify_program(&p_sum).expect("rul verify Q1");
    println!("Q1 rul .rl program size: {} bytes", p_sum.to_rl_bytes().len());
    let inp = inputs_for(&q1, &ds, false);
    let rul_sum = run_scalar(&p_sum, &inp);
    assert_eq!(rul_sum, sq_sum, "Q1 sum mismatch");
    assert_eq!(ds.n as i64, sq_cnt);
    println!("Q1 PASS count={sq_cnt} sum={sq_sum}");

    // Q2 selective filter
    let (sq2_cnt, sq2_sum) = sqlite_count_sum(&conn, "SELECT COUNT(*), SUM(amount) FROM events_pk WHERE amount > ?1", &[&thr]);
    let q2 = Query::FilterAgg { filter_col: 2, pred: Pred::Gt, thr, count: false };
    let (p2s, _) = build_program(n, &q2, false);
    let p2s = p2s.unwrap();
    let q2c = Query::FilterAgg { filter_col: 2, pred: Pred::Gt, thr, count: true };
    let (_, p2c) = build_program(n, &q2c, false);
    let p2c = p2c.unwrap();
    println!("Q2 rul .rl program size: {} bytes (sum), {} bytes (count)", p2s.to_rl_bytes().len(), p2c.to_rl_bytes().len());
    let inp2 = inputs_for(&q2, &ds, false);
    let rul2_sum = run_scalar(&p2s, &inp2);
    let rul2_cnt = run_scalar(&p2c, &inp2) as i64;
    assert_eq!(rul2_sum, sq2_sum, "Q2 sum mismatch");
    assert_eq!(rul2_cnt, sq2_cnt, "Q2 count mismatch");
    println!("Q2 PASS count={sq2_cnt} sum={sq2_sum} (selectivity {:.2}%)", 100.0 * sq2_cnt as f64 / n as f64);

    // Q2c clustered layout
    let (sq2c_cnt, sq2c_sum) = sqlite_count_sum(&conn, "SELECT COUNT(*), SUM(amount) FROM events_clustered WHERE amount > ?1", &[&thr]);
    let inp2c = inputs_for(&q2, &ds, true);
    assert_eq!(run_scalar(&p2s, &inp2c), sq2c_sum, "Q2c sum mismatch");
    assert_eq!(run_scalar(&p2c, &inp2c) as i64, sq2c_cnt, "Q2c count mismatch");
    println!("Q2c PASS count={sq2c_cnt} sum={sq2c_sum}");

    // Q3 range on PK
    let (sq3_cnt, sq3_sum) = sqlite_count_sum(&conn, "SELECT COUNT(*), SUM(amount) FROM events_pk WHERE id >= ?1 AND id < ?2", &[&(range_lo as i64), &(range_hi as i64)]);
    let q3 = Query::RangeAgg { lo: range_lo, hi: range_hi, count: false };
    let (p3s, _) = build_program(n, &q3, false);
    let p3s = p3s.unwrap();
    let q3c = Query::RangeAgg { lo: range_lo, hi: range_hi, count: true };
    let (_, p3c) = build_program(n, &q3c, false);
    let p3c = p3c.unwrap();
    let inp3 = inputs_for(&q3, &ds, false);
    assert_eq!(run_scalar(&p3s, &inp3), sq3_sum, "Q3 sum mismatch");
    assert_eq!(run_scalar(&p3c, &inp3) as i64, sq3_cnt, "Q3 count mismatch");
    println!("Q3 PASS count={sq3_cnt} sum={sq3_sum}");

    // Q3 v2 — PK index range: binary-search bounds + rul ReduceSum on slice.
    let (r_start, r_end) = pk_index.range_bounds(range_lo, range_hi);
    assert_eq!((r_end - r_start) as i64, sq3_cnt, "Q3 v2 count mismatch");
    let slice_len = r_end - r_start;
    let q3v2 = Query::SumAll { value_col: 2 };
    let (p3v2, _) = build_program(slice_len, &q3v2, false);
    let p3v2 = p3v2.unwrap();
    verify_program(&p3v2).expect("rul verify Q3 v2");
    let slice_amounts: Vec<f64> = pk_index.amounts[r_start..r_end].to_vec();
    let rul3v2_sum = run_scalar(&p3v2, &[slice_amounts.as_slice()]);
    assert_eq!(rul3v2_sum, sq3_sum, "Q3 v2 sum mismatch");
    println!("Q3-v2 PASS (index range) count={sq3_cnt} sum={sq3_sum}");

    // Q4 point lookup
    let sq4: f64 = conn.query_row("SELECT amount FROM events_pk WHERE id = ?1", params![point_id as i64], |r| r.get(0)).expect("sqlite point");
    let q4 = Query::PointLookup { target_id: point_id };
    let (p4, _) = build_program(n, &q4, false);
    let p4 = p4.unwrap();
    let inp4 = inputs_for(&q4, &ds, false);
    assert_eq!(run_scalar(&p4, &inp4), sq4, "Q4 mismatch");
    println!("Q4 PASS amount={sq4}");

    // Q4 v2 — PK index point lookup: binary search, no scan.
    let rul4v2 = pk_index.point(point_id).expect("Q4 v2 id not found");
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
        let (ps, _) = build_program(n, &qs, false);
        let qc = Query::GroupAgg { group: g as f64, count: true };
        let (_, pc) = build_program(n, &qc, false);
        group_progs.push((ps.unwrap(), pc.unwrap()));
    }
    let inp5 = inputs_for(&Query::GroupAgg { group: 0.0, count: false }, &ds, false);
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

    let (p1_mc, _) = build_program(n, &q1, true);
    let p1_mc = p1_mc.unwrap();
    let (p2_mc, _) = build_program(n, &q2, true);
    let p2_mc = p2_mc.unwrap();
    let (_, p2c_mc) = build_program(n, &q2c, true);
    let p2c_mc = p2c_mc.unwrap();
    let zm_amount = ArenaZoneMap::build(&ds.amount);
    let zm_amount_clustered = ArenaZoneMap::build(&ds.c_amount);

    let mut rows: Vec<(String, String, Duration)> = Vec::new();
    let mut add = |q: &str, eng: &str, d: Duration| rows.push((q.to_string(), eng.to_string(), d));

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
            let (ps, _) = build_program(n, &qs, true);
            let qc = Query::GroupAgg { group: g as f64, count: true };
            let (_, pc) = build_program(n, &qc, true);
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
        let per_key = |f: &mut dyn FnMut(i64)| -> Duration {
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
