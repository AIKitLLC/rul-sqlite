//! WASM spike for rul-sqlite (see docs/parallel_and_wasm_2026-12-09.md).
//!
//! Engine-only surface: rul Tier-2 execute + our SoA glue (single-pass
//! group-by). Deliberately NO std::fs, NO Instant, NO rusqlite — timing is
//! done by the JS host, data is generated in-memory with the same
//! splitmix64 seed as the native harness, so results are directly
//! comparable (Q1 sum for 1M rows must be 5005159729).

use std::sync::Mutex;

use rul::bytecode::{ExecPolicy, Opcode, RulProgram, ScheduleHint, TypeLane, CAP_NONE};
use rul::engine::{execute_tier2_fused, RuntimeValue};
use rul::transpiler::SymbolicGraphBuilder;

// ---------------------------------------------------------------------------
// Data generation — identical to src/main.rs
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

// ---------------------------------------------------------------------------
// Program building — trimmed copy of the main harness machinery
// (SumAll + GroupAgg only; single-core schedule hints only)
// ---------------------------------------------------------------------------

fn builder(n: u32, ncols: usize) -> (SymbolicGraphBuilder, ScheduleHint) {
    let mut b = SymbolicGraphBuilder::new(CAP_NONE);
    for _ in 0..ncols {
        b.add_arena(n, TypeLane::F64X8, false);
    }
    (b, ScheduleHint::fused_simd(1))
}

fn build_sum_all(n: usize) -> RulProgram {
    let (mut b, s) = builder(n as u32, 1);
    b.emit_arena_input("$v", 0, 1, s).expect("arena input");
    b.emit_unary_op("$sum", Opcode::ReduceSum, TypeLane::F64_SCALAR, "$v", s).expect("reduce");
    b.finish("$sum").expect("finish")
}

fn build_group(n: usize, group: f64, count: bool) -> RulProgram {
    let (mut b, s) = builder(n as u32, 2);
    b.emit_arena_input("$cat", 0, 1, s).expect("cat input");
    b.emit_arena_input("$amt", 1, 1, s).expect("amt input");
    b.emit_const_f64("$g", group, s).expect("g");
    b.emit_binary_op("$m", Opcode::CmpEq, TypeLane::MASKX8, "$cat", "$g", s).expect("cmp");
    if count {
        b.emit_const_f64("$one", 1.0, s).expect("one");
        b.emit_binary_op("$sel", Opcode::SelectZero, TypeLane::F64X8, "$m", "$one", s).expect("sel");
    } else {
        b.emit_binary_op("$sel", Opcode::SelectZero, TypeLane::F64X8, "$m", "$amt", s).expect("sel");
    }
    b.emit_unary_op("$sum", Opcode::ReduceSum, TypeLane::F64_SCALAR, "$sel", s).expect("reduce");
    b.finish("$sum").expect("finish")
}

fn run_scalar(prog: &RulProgram, inputs: &[&[f64]]) -> f64 {
    let rep = execute_tier2_fused(prog, inputs).expect("rul tier2 execution");
    match rep.output {
        RuntimeValue::Scalar(v) => v,
        other => panic!("expected scalar output, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// Glue group-by (v3 single-pass, same as product)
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

// ---------------------------------------------------------------------------
// State + exported ABI (plain C ABI, driven by a small JS host — no
// wasm-bindgen, to keep the spike about the ENGINE, not the bindings)
// ---------------------------------------------------------------------------

struct State {
    n: usize,
    category: Vec<f64>,
    amount: Vec<f64>,
    cat_u8: Vec<u8>,
    p_sum: RulProgram,
    group_progs: Vec<(RulProgram, RulProgram)>,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

/// Generate `n` rows in-memory and build all programs. Returns n.
#[no_mangle]
pub extern "C" fn spike_init(n: u32) -> u32 {
    let n = n as usize;
    let mut rng = SplitMix64(SEED);
    let mut category = Vec::with_capacity(n);
    let mut amount = Vec::with_capacity(n);
    for _ in 0..n {
        category.push((rng.next_u64() % 16) as f64);
        amount.push((1 + rng.next_u64() % 10_000) as f64);
    }
    let cat_u8: Vec<u8> = category.iter().map(|&v| v as u8).collect();
    let p_sum = build_sum_all(n);
    let group_progs = (0..16)
        .map(|g| (build_group(n, g as f64, false), build_group(n, g as f64, true)))
        .collect();
    *STATE.lock().unwrap() = Some(State { n, category, amount, cat_u8, p_sum, group_progs });
    n as u32
}

/// Q1 SUM(amount) via rul Tier-2 (single program).
#[no_mangle]
pub extern "C" fn spike_q1_sum() -> f64 {
    let guard = STATE.lock().unwrap();
    let st = guard.as_ref().expect("init first");
    run_scalar(&st.p_sum, &[&st.amount])
}

/// Q5 via rul: 32 programs (16 sum + 16 count). Returns checksum
/// sum(all group sums) + sum(all group counts) for host verification.
#[no_mangle]
pub extern "C" fn spike_q5_rul() -> f64 {
    let guard = STATE.lock().unwrap();
    let st = guard.as_ref().expect("init first");
    let inputs: Vec<&[f64]> = vec![&st.category, &st.amount];
    let mut total = 0.0f64;
    for (ps, pc) in &st.group_progs {
        total += run_scalar(ps, &inputs);
        total += run_scalar(pc, &inputs);
    }
    total
}

/// Q5 via glue single-pass group-by. Same checksum as spike_q5_rul.
#[no_mangle]
pub extern "C" fn spike_q5_glue() -> f64 {
    let guard = STATE.lock().unwrap();
    let st = guard.as_ref().expect("init first");
    let (counts, sums) = group_by_single_pass(&st.cat_u8, &st.amount);
    sums.iter().sum::<f64>() + counts.iter().sum::<i64>() as f64
}

/// Sanity export so the host can confirm the module really is the engine
/// (MultiCore policy constant exists in the bytecode API; not executed —
/// wasm32-unknown-unknown has no threads).
#[no_mangle]
pub extern "C" fn spike_mc_policy_marker() -> u32 {
    let _ = ExecPolicy::MultiCore;
    1
}
