//! parallel_bench — measurement harness for docs/parallel_and_wasm_2026-12-09.md.
//!
//! NOT part of the product. It reuses the same query->rul-program machinery
//! as src/main.rs (copied, trimmed: no clustered layout, no column files) to
//! measure two different things that are often confused:
//!
//!   Part A (intra-query): ONE query, single-core vs rul MultiCore vs a
//!   chunked std::thread glue group-by, at 1M / 4M / 16M rows.
//!
//!   Part B (concurrency): N independent clients in parallel — the only
//!   parallelism stock SQLite has (it never parallelises a single query).
//!   SQLite: N connections on one WAL DB file. rul-sqlite: N threads over
//!   shared in-memory columns + the v2 PK index.
//!
//! Select part with PARBENCH_PART=a|b (default: all). All datasets use the
//! same splitmix64 seed and integer-valued data as the main harness, so
//! every SUM is exact in f64 and results are checked for exact equality.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use rul::bytecode::{ExecPolicy, Opcode, RulProgram, ScheduleHint, TypeLane, CAP_NONE};
use rul::engine::{execute_tier2_fused, RuntimeValue};
use rul::transpiler::SymbolicGraphBuilder;
use rusqlite::{params, Connection, OpenFlags};

// ---------------------------------------------------------------------------
// Data generation (same as src/main.rs)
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
}

fn gen_dataset(n: usize) -> Dataset {
    let mut rng = SplitMix64(SEED);
    let mut id = Vec::with_capacity(n);
    let mut category = Vec::with_capacity(n);
    let mut amount = Vec::with_capacity(n);
    for i in 0..n {
        id.push(i as f64);
        category.push((rng.next_u64() % 16) as f64);
        amount.push((1 + rng.next_u64() % 10_000) as f64);
    }
    Dataset { n, id, category, amount }
}

// ---------------------------------------------------------------------------
// Query -> rul program machinery (copied from src/main.rs, trimmed)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pred {
    Gt,
    #[allow(dead_code)]
    Lt,
    #[allow(dead_code)]
    Eq,
}

#[derive(Clone, Debug)]
enum Query {
    SumAll { value_col: usize },
    FilterAgg { filter_col: usize, pred: Pred, thr: f64, count: bool },
    GroupAgg { group: f64, count: bool },
}

fn sched_mc() -> ScheduleHint {
    ScheduleHint { fusion_group: 1, policy: ExecPolicy::MultiCore }
}

fn layout(q: &Query) -> Vec<usize> {
    match *q {
        Query::SumAll { value_col } => vec![value_col],
        Query::FilterAgg { filter_col, .. } => {
            if filter_col == 2 { vec![2] } else { vec![filter_col, 2] }
        }
        Query::GroupAgg { .. } => vec![1, 2],
    }
}

fn arena_of(q: &Query, dataset_col: usize) -> u32 {
    layout(q).iter().position(|&c| c == dataset_col).expect("col in layout") as u32
}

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
    }
}

fn run_scalar(prog: &RulProgram, inputs: &[&[f64]]) -> f64 {
    let rep = execute_tier2_fused(prog, inputs).expect("rul tier2 execution");
    match rep.output {
        RuntimeValue::Scalar(v) => v,
        other => panic!("expected scalar output, got {other:?}"),
    }
}

fn inputs_for<'a>(q: &Query, ds: &'a Dataset) -> Vec<&'a [f64]> {
    let cols: Vec<&'a [f64]> = vec![&ds.id, &ds.category, &ds.amount];
    layout(q).iter().map(|&ci| cols[ci]).collect()
}

// ---------------------------------------------------------------------------
// Group-by: v3 single-pass glue + a chunked parallel prototype
// ---------------------------------------------------------------------------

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

/// PROTOTYPE ONLY (measurement, not production code): split both columns
/// into `threads` contiguous chunks, each thread accumulates private
/// [16] count/sum arrays, then merge. Exactness holds because all sums
/// are integer-valued f64 < 2^53.
fn group_by_parallel(cat_u8: &[u8], amount: &[f64], threads: usize) -> ([i64; 16], [f64; 16]) {
    let n = amount.len();
    let chunk = n.div_ceil(threads);
    let partials: Vec<([i64; 16], [f64; 16])> = std::thread::scope(|s| {
        let mut handles = Vec::new();
        for t in 0..threads {
            let lo = t * chunk;
            if lo >= n {
                break;
            }
            let hi = ((t + 1) * chunk).min(n);
            let c = &cat_u8[lo..hi];
            let a = &amount[lo..hi];
            handles.push(s.spawn(move || group_by_single_pass(c, a)));
        }
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    let mut counts = [0i64; 16];
    let mut sums = [0f64; 16];
    for (pc, ps) in partials {
        for g in 0..16 {
            counts[g] += pc[g];
            sums[g] += ps[g];
        }
    }
    (counts, sums)
}

// ---------------------------------------------------------------------------
// PK index (v2 glue, point lookups only here)
// ---------------------------------------------------------------------------

struct PkIndex {
    ids: Vec<f64>,
    amounts: Vec<f64>,
}

fn build_pk_index(ds: &Dataset) -> PkIndex {
    let mut order: Vec<usize> = (0..ds.n).collect();
    order.sort_by(|&a, &b| ds.id[a].partial_cmp(&ds.id[b]).unwrap());
    let ids: Vec<f64> = order.iter().map(|&i| ds.id[i]).collect();
    let amounts: Vec<f64> = order.iter().map(|&i| ds.amount[i]).collect();
    PkIndex { ids, amounts }
}

impl PkIndex {
    fn point(&self, target: f64) -> Option<f64> {
        self.ids
            .binary_search_by(|v| v.partial_cmp(&target).unwrap())
            .ok()
            .map(|i| self.amounts[i])
    }
}

// ---------------------------------------------------------------------------
// Timing helpers
// ---------------------------------------------------------------------------

fn median_time<F: FnMut()>(reps: usize, mut f: F) -> Duration {
    for _ in 0..2 {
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

// ---------------------------------------------------------------------------
// Part A — intra-query scaling
// ---------------------------------------------------------------------------

fn part_a() {
    println!("\n==== PART A: intra-query scaling (one query; medians) ====");
    for &n in &[1_000_000usize, 4_000_000, 16_000_000] {
        let ds = gen_dataset(n);
        let cat_u8: Vec<u8> = ds.category.iter().map(|&v| v as u8).collect();

        // Q1 = COUNT+SUM as two rul programs (count = amount>0 count prog).
        let q_sum = Query::SumAll { value_col: 2 };
        let q_cnt = Query::FilterAgg { filter_col: 2, pred: Pred::Gt, thr: 0.0, count: true };
        let (p_sum, _) = build_program(n, &q_sum, false);
        let p_sum = p_sum.unwrap();
        let (_, p_cnt) = build_program(n, &q_cnt, false);
        let p_cnt = p_cnt.unwrap();
        let (p_sum_mc, _) = build_program(n, &q_sum, true);
        let p_sum_mc = p_sum_mc.unwrap();
        let (_, p_cnt_mc) = build_program(n, &q_cnt, true);
        let p_cnt_mc = p_cnt_mc.unwrap();
        let inp_sum = inputs_for(&q_sum, &ds);
        let inp_cnt = inputs_for(&q_cnt, &ds);

        // correctness vs plain Rust reference
        let ref_sum: f64 = ds.amount.iter().sum();
        assert_eq!(run_scalar(&p_sum, &inp_sum), ref_sum, "Q1 sum mismatch n={n}");
        assert_eq!(run_scalar(&p_sum_mc, &inp_sum), ref_sum, "Q1 MC sum mismatch n={n}");
        assert_eq!(run_scalar(&p_cnt, &inp_cnt) as i64, n as i64, "Q1 count mismatch n={n}");
        assert_eq!(run_scalar(&p_cnt_mc, &inp_cnt) as i64, n as i64, "Q1 MC count mismatch n={n}");

        let reps_q1 = if n >= 16_000_000 { 9 } else { 15 };
        let t_q1_1 = median_time(reps_q1, || {
            std::hint::black_box(run_scalar(&p_sum, &inp_sum));
            std::hint::black_box(run_scalar(&p_cnt, &inp_cnt));
        });
        let t_q1_mc = median_time(reps_q1, || {
            std::hint::black_box(run_scalar(&p_sum_mc, &inp_sum));
            std::hint::black_box(run_scalar(&p_cnt_mc, &inp_cnt));
        });
        println!(
            "n={n:>9}  Q1 COUNT+SUM (2 progs): single={}  multicore={}  mc/single={:.2}",
            fmt_ms(t_q1_1),
            fmt_ms(t_q1_mc),
            t_q1_mc.as_secs_f64() / t_q1_1.as_secs_f64()
        );

        // Q5 group-by: rul 32 programs (16 sum + 16 count), single vs MC.
        let mk_progs = |mc: bool| -> Vec<(RulProgram, RulProgram)> {
            (0..16)
                .map(|g| {
                    let qs = Query::GroupAgg { group: g as f64, count: false };
                    let (ps, _) = build_program(n, &qs, mc);
                    let qc = Query::GroupAgg { group: g as f64, count: true };
                    let (_, pc) = build_program(n, &qc, mc);
                    (ps.unwrap(), pc.unwrap())
                })
                .collect()
        };
        let progs_1 = mk_progs(false);
        let progs_mc = mk_progs(true);
        let inp5 = inputs_for(&Query::GroupAgg { group: 0.0, count: false }, &ds);
        let run32 = |progs: &Vec<(RulProgram, RulProgram)>| {
            for (ps, pc) in progs {
                std::hint::black_box(run_scalar(ps, &inp5));
                std::hint::black_box(run_scalar(pc, &inp5));
            }
        };
        // correctness: rul 32-pass vs glue single-pass
        let (gc, gs) = group_by_single_pass(&cat_u8, &ds.amount);
        for (g, (ps, pc)) in progs_1.iter().enumerate() {
            assert_eq!(run_scalar(pc, &inp5) as i64, gc[g], "Q5 count mismatch n={n} g={g}");
            assert_eq!(run_scalar(ps, &inp5), gs[g], "Q5 sum mismatch n={n} g={g}");
        }
        let (pc4, ps4) = group_by_parallel(&cat_u8, &ds.amount, 4);
        assert_eq!((pc4, ps4), (gc, gs), "Q5 parallel glue mismatch n={n}");

        let reps_q5 = if n >= 16_000_000 { 3 } else if n >= 4_000_000 { 5 } else { 7 };
        let t_q5_1 = median_time(reps_q5, || run32(&progs_1));
        let t_q5_mc = median_time(reps_q5, || run32(&progs_mc));
        let reps_glue = if n >= 16_000_000 { 7 } else { 11 };
        let t_gb_1 = median_time(reps_glue, || {
            std::hint::black_box(group_by_single_pass(&cat_u8, &ds.amount));
        });
        let t_gb_p2 = median_time(reps_glue, || {
            std::hint::black_box(group_by_parallel(&cat_u8, &ds.amount, 2));
        });
        let t_gb_p4 = median_time(reps_glue, || {
            std::hint::black_box(group_by_parallel(&cat_u8, &ds.amount, 4));
        });
        let t_gb_p8 = median_time(reps_glue, || {
            std::hint::black_box(group_by_parallel(&cat_u8, &ds.amount, 8));
        });
        println!(
            "n={n:>9}  Q5 rul 32-pass: single={}  multicore={}  mc/single={:.2}",
            fmt_ms(t_q5_1),
            fmt_ms(t_q5_mc),
            t_q5_mc.as_secs_f64() / t_q5_1.as_secs_f64()
        );
        println!(
            "n={n:>9}  Q5 glue group-by: 1T={}  2T={}  4T={}  8T={}  (4T speedup vs 1T: {:.2}x)",
            fmt_ms(t_gb_1),
            fmt_ms(t_gb_p2),
            fmt_ms(t_gb_p4),
            fmt_ms(t_gb_p8),
            t_gb_1.as_secs_f64() / t_gb_p4.as_secs_f64()
        );
        drop(ds);
        drop(cat_u8);
    }
}

// ---------------------------------------------------------------------------
// Part B — concurrency throughput: N clients vs the original SQLite
// ---------------------------------------------------------------------------

const B_N: usize = 1_000_000;
const B_SECS: f64 = 3.0;

/// Spawn `clients` threads; each builds its OWN worker closure via
/// `make_work(client_idx)` (so each SQLite client owns its connection —
/// rusqlite Connection is Send but not Sync). Workers warm up until the
/// `go` flag, then run until `stop`; returns aggregate ops/sec over the
/// measured window.
fn run_clients<W, F>(clients: usize, make_work: W) -> f64
where
    W: Fn(usize) -> F + Sync,
    F: FnMut(),
{
    let go = AtomicBool::new(false);
    let stop = AtomicBool::new(false);
    let ops = AtomicU64::new(0);
    let dur = std::thread::scope(|s| {
        let mut handles = Vec::new();
        for c in 0..clients {
            let go = &go;
            let stop = &stop;
            let ops = &ops;
            let make_work = &make_work;
            handles.push(s.spawn(move || {
                let mut work = make_work(c);
                // warmup: run the real work (uncounted — main resets the
                // counter before opening the measured window)
                while !go.load(Ordering::Relaxed) {
                    work();
                }
                while !stop.load(Ordering::Relaxed) {
                    work();
                    ops.fetch_add(1, Ordering::Relaxed);
                }
            }));
        }
        std::thread::sleep(Duration::from_millis(500));
        ops.store(0, Ordering::Relaxed);
        go.store(true, Ordering::Relaxed);
        let t = Instant::now();
        std::thread::sleep(Duration::from_secs_f64(B_SECS));
        stop.store(true, Ordering::Relaxed);
        let elapsed = t.elapsed();
        for h in handles {
            h.join().unwrap();
        }
        elapsed
    });
    ops.load(Ordering::Relaxed) as f64 / dur.as_secs_f64()
}

fn sqlite_ref(conn: &Connection) -> (i64, f64) {
    conn.query_row("SELECT COUNT(*), SUM(amount) FROM events_pk", [], |r| {
        Ok((r.get(0)?, r.get(1)?))
    })
    .unwrap()
}

fn part_b(db_path: &PathBuf) {
    println!("\n==== PART B: concurrency throughput ({B_N} rows, {B_SECS}s windows) ====");
    let ds = gen_dataset(B_N);
    let pk = build_pk_index(&ds);
    let q_sum = Query::SumAll { value_col: 2 };
    let (p_sum, _) = build_program(B_N, &q_sum, false);
    let p_sum = p_sum.unwrap();
    let inp_sum: Vec<&[f64]> = vec![&ds.amount];
    let ref_sum: f64 = ds.amount.iter().sum();
    assert_eq!(run_scalar(&p_sum, &inp_sum), ref_sum);

    // deterministic per-client key streams
    let mk_keys = |seed: u64| -> Vec<i64> {
        let mut rng = SplitMix64(seed);
        (0..4096).map(|_| (rng.next_u64() % (B_N as u64)) as i64).collect()
    };

    // correctness spot check: sqlite vs rul index on the same key
    {
        let k0 = mk_keys(0xB000)[0];
        let conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .expect("open ro sqlite");
        let got: f64 = conn
            .query_row("SELECT amount FROM events_pk WHERE id = ?1", params![k0], |r| r.get(0))
            .unwrap();
        assert_eq!(got, pk.point(k0 as f64).unwrap(), "part B sqlite/rul point mismatch");
        let (cnt, sum) = sqlite_ref(&conn);
        assert_eq!(cnt as usize, B_N);
        assert_eq!(sum, ref_sum);
    }

    for &clients in &[1usize, 2, 4, 8] {
        // --- SQLite point lookups: one read-only connection per client ---
        let ops = run_clients(clients, |c| {
            let conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
                .expect("open ro sqlite");
            let keys = mk_keys(0xB000 + c as u64);
            let mut i = 0usize;
            move || {
                let k = keys[i % 4096];
                i += 1;
                let mut st = conn
                    .prepare_cached("SELECT amount FROM events_pk WHERE id = ?1")
                    .unwrap();
                let v: f64 = st.query_row(params![k], |r| r.get(0)).unwrap();
                std::hint::black_box(v);
            }
        });
        println!("clients={clients}  SQLite point lookups: {ops:.0} ops/s aggregate");

        // --- rul-sqlite point lookups: threads over the shared index ---
        let ops = run_clients(clients, |c| {
            let keys = mk_keys(0xB000 + c as u64);
            let pk = &pk;
            let mut i = 0usize;
            move || {
                let k = keys[i % 4096];
                i += 1;
                std::hint::black_box(pk.point(k as f64));
            }
        });
        println!("clients={clients}  rul-sqlite index point lookups: {ops:.0} ops/s aggregate");
    }

    for &clients in &[1usize, 2, 4, 8] {
        // --- SQLite full scans, one connection per client ---
        let ops = run_clients(clients, |_c| {
            let conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
                .expect("open ro sqlite");
            move || {
                let v: (i64, f64) = conn
                    .query_row("SELECT COUNT(*), SUM(amount) FROM events_pk", [], |r| {
                        Ok((r.get(0)?, r.get(1)?))
                    })
                    .unwrap();
                std::hint::black_box(v);
            }
        });
        println!("clients={clients}  SQLite full-scan COUNT+SUM: {ops:.2} ops/s aggregate");

        // --- rul-sqlite full scans, threads over shared columns ---
        let ops = run_clients(clients, |_c| {
            let p_sum = &p_sum;
            let inp_sum = &inp_sum;
            move || {
                std::hint::black_box(run_scalar(p_sum, inp_sum));
            }
        });
        println!("clients={clients}  rul-sqlite Q1 SUM scans: {ops:.2} ops/s aggregate");
    }
}

fn main() {
    let cores = std::thread::available_parallelism().map(|v| v.get()).unwrap_or(1);
    println!("# parallel_bench");
    println!(
        "available_parallelism = {cores}; loadavg = {}",
        std::fs::read_to_string("/proc/loadavg").unwrap_or_default().trim()
    );
    let part = std::env::var("PARBENCH_PART").unwrap_or_else(|_| "all".to_string());
    if part == "a" || part == "all" {
        part_a();
    }
    if part == "b" || part == "all" {
        let db = PathBuf::from(
            std::env::var("PARBENCH_DB").unwrap_or_else(|_| "data/par_events.db".to_string()),
        );
        part_b(&db);
    }
    println!("\nparallel_bench done");
}
