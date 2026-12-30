//! BEFORE/AFTER microbenchmark for issue #500 (Ref: lumilink-be#8033 Core
//! Principles v1.1 `initialize.instructions`, `server/discover`,
//! `resources/list`, and `resources/read`).
//!
//! Uses a `CountingAlloc` global allocator (example-only) and AB/BA interleaved
//! timing to measure wire bytes, per-call latency (median / min / max / p95 in
//! µs), and heap allocations per call.
//!
//! Run:
//! `CARGO_TARGET_DIR=... cargo run --release --offline --locked -p rulite-mcp --example mcp_principles_bench`

use std::alloc::{GlobalAlloc, Layout, System};
use std::hint::black_box;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use rulite_mcp::{
    json::{self, Value},
    server_version, McpServer,
};

struct CountingAlloc;

static ALLOC_COUNT: AtomicU64 = AtomicU64::new(0);
static ALLOC_BYTES: AtomicU64 = AtomicU64::new(0);

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

// SAFETY: pure counter delegation to `std::alloc::System`.
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
        ALLOC_BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
        ALLOC_BYTES.fetch_add(new_size as u64, Ordering::Relaxed);
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

fn reset_allocs() {
    ALLOC_COUNT.store(0, Ordering::Relaxed);
    ALLOC_BYTES.store(0, Ordering::Relaxed);
}

fn read_allocs() -> (u64, u64) {
    (
        ALLOC_COUNT.load(Ordering::Relaxed),
        ALLOC_BYTES.load(Ordering::Relaxed),
    )
}

/// Exact pre-#500 (`094415b`) `initialize` response builder (no `resources`, no `instructions`).
fn baseline_init_094415b(line: &str) -> String {
    let req = json::parse(line).unwrap();
    let id = req.get("id").cloned().unwrap();
    let resp = json::obj(vec![
        ("jsonrpc", Value::Str("2.0".into())),
        ("id", id),
        (
            "result",
            json::obj(vec![
                ("protocolVersion", Value::Str("2024-11-05".into())),
                (
                    "capabilities",
                    json::obj(vec![("tools", json::obj(vec![]))]),
                ),
                (
                    "serverInfo",
                    json::obj(vec![
                        ("name", Value::Str("rulite-mcp".into())),
                        ("version", Value::Str(server_version())),
                    ]),
                ),
            ]),
        ),
    ]);
    json::stringify(&resp)
}

/// Exact pre-#500 (`094415b`) `server/discover` response builder (no `resources`, no `instructions`).
fn baseline_discover_094415b(line: &str) -> String {
    let req = json::parse(line).unwrap();
    let id = req.get("id").cloned().unwrap();
    let info = json::obj(vec![
        ("name", Value::Str("rulite-mcp".into())),
        ("version", Value::Str(server_version())),
    ]);
    let resp = json::obj(vec![
        ("jsonrpc", Value::Str("2.0".into())),
        ("id", id),
        (
            "result",
            json::obj(vec![
                (
                    "supportedVersions",
                    Value::Arr(vec![
                        Value::Str("2026-07-28".into()),
                        Value::Str("2024-11-05".into()),
                    ]),
                ),
                (
                    "capabilities",
                    json::obj(vec![("tools", json::obj(vec![]))]),
                ),
                ("resultType", Value::Str("complete".into())),
                (
                    "_meta",
                    json::obj(vec![("io.modelcontextprotocol/serverInfo", info)]),
                ),
                ("ttlMs", json::num(0.0)),
                ("cacheScope", Value::Str("private".into())),
            ]),
        ),
    ]);
    json::stringify(&resp)
}

fn stats_us(mut xs: Vec<f64>) -> (f64, f64, f64, f64) {
    xs.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let n = xs.len();
    let med = xs[n / 2];
    let min = xs[0];
    let max = xs[n - 1];
    let p95 = xs[((n as f64 * 0.95).ceil() as usize)
        .saturating_sub(1)
        .min(n - 1)];
    (med, min, max, p95)
}

fn bench_ab_ba(
    label: &str,
    rounds: usize,
    iters_per_round: usize,
    mut before: impl FnMut() -> String,
    mut after: impl FnMut() -> String,
) {
    // Warm up caches / OnceLocks.
    let b_sample = before();
    let a_sample = after();
    for _ in 0..200 {
        black_box(before());
        black_box(after());
    }

    reset_allocs();
    for _ in 0..iters_per_round {
        black_box(before());
    }
    let (b_cnt, b_bytes) = read_allocs();

    reset_allocs();
    for _ in 0..iters_per_round {
        black_box(after());
    }
    let (a_cnt, a_bytes) = read_allocs();

    let mut tb = Vec::with_capacity(rounds);
    let mut ta = Vec::with_capacity(rounds);
    for r in 0..rounds {
        if r % 2 == 0 {
            let t0 = Instant::now();
            for _ in 0..iters_per_round {
                black_box(before());
            }
            tb.push(t0.elapsed().as_secs_f64() * 1e6 / iters_per_round as f64);

            let t1 = Instant::now();
            for _ in 0..iters_per_round {
                black_box(after());
            }
            ta.push(t1.elapsed().as_secs_f64() * 1e6 / iters_per_round as f64);
        } else {
            let t1 = Instant::now();
            for _ in 0..iters_per_round {
                black_box(after());
            }
            ta.push(t1.elapsed().as_secs_f64() * 1e6 / iters_per_round as f64);

            let t0 = Instant::now();
            for _ in 0..iters_per_round {
                black_box(before());
            }
            tb.push(t0.elapsed().as_secs_f64() * 1e6 / iters_per_round as f64);
        }
    }
    let (bmed, bmin, bmax, bp95) = stats_us(tb);
    let (amed, amin, amax, ap95) = stats_us(ta);
    println!(
        "| {label} | {} -> {} ({:+} B) | {bmed:.2} [{bmin:.2}-{bmax:.2}, p95 {bp95:.2}] | {amed:.2} [{amin:.2}-{amax:.2}, p95 {ap95:.2}] | {:.1} / {:.0} -> {:.1} / {:.0} |",
        b_sample.len(),
        a_sample.len(),
        a_sample.len() as isize - b_sample.len() as isize,
        b_cnt as f64 / iters_per_round as f64,
        b_bytes as f64 / iters_per_round as f64,
        a_cnt as f64 / iters_per_round as f64,
        a_bytes as f64 / iters_per_round as f64,
    );
}

fn bench_single(label: &str, rounds: usize, iters_per_round: usize, mut f: impl FnMut() -> String) {
    let sample = f();
    for _ in 0..200 {
        black_box(f());
    }
    reset_allocs();
    for _ in 0..iters_per_round {
        black_box(f());
    }
    let (cnt, bytes) = read_allocs();
    let mut ts = Vec::with_capacity(rounds);
    for _ in 0..rounds {
        let t0 = Instant::now();
        for _ in 0..iters_per_round {
            black_box(f());
        }
        ts.push(t0.elapsed().as_secs_f64() * 1e6 / iters_per_round as f64);
    }
    let (med, min, max, p95) = stats_us(ts);
    println!(
        "| {label} | {} B | n/a | {med:.2} [{min:.2}-{max:.2}, p95 {p95:.2}] | {:.1} / {:.0} |",
        sample.len(),
        cnt as f64 / iters_per_round as f64,
        bytes as f64 / iters_per_round as f64,
    );
}

fn main() {
    let srv = McpServer::new(0);
    let init_req = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05"}}"#;
    let discover_req = r#"{"jsonrpc":"2.0","id":2,"method":"server/discover","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientInfo":{"name":"bench","version":"1"},"io.modelcontextprotocol/clientCapabilities":{}}}}"#;
    let list_req = r#"{"jsonrpc":"2.0","id":3,"method":"resources/list","params":{}}"#;
    let read_core_req = r#"{"jsonrpc":"2.0","id":4,"method":"resources/read","params":{"uri":"rulite://principles/core"}}"#;
    let read_sum_req = r#"{"jsonrpc":"2.0","id":5,"method":"resources/read","params":{"uri":"rulite://catalog/summary"}}"#;
    let read_bad_req = r#"{"jsonrpc":"2.0","id":6,"method":"resources/read","params":{"uri":"rulite://unknown/missing"}}"#;

    let rounds = 21;
    let iters = 200;
    println!("# mcp_principles_bench (rounds={rounds}, iters/round={iters}, AB/BA interleaved)");
    println!(
        "instructions_bytes: {}",
        rulite_mcp::principles::instructions().len()
    );
    println!(
        "core_principles_json_bytes: {}",
        rulite_mcp::principles::core_principles_json().len()
    );
    println!(
        "catalog_summary_json_bytes: {}",
        srv.catalog_summary_json().len()
    );
    println!(
        "principles_sha256: {}",
        rulite_mcp::principles::sha256_digest()
    );
    println!();
    println!("| Method | Wire Bytes (B->A) | BEFORE us med [min-max, p95] | AFTER us med [min-max, p95] | Allocs / Bytes (per call) |");
    println!("|---|---:|---:|---:|---:|");

    bench_ab_ba(
        "initialize (2024-11-05)",
        rounds,
        iters,
        || baseline_init_094415b(init_req),
        || srv.handle(init_req).unwrap(),
    );
    bench_ab_ba(
        "server/discover (2026-07-28)",
        rounds,
        iters,
        || baseline_discover_094415b(discover_req),
        || srv.handle(discover_req).unwrap(),
    );
    bench_single("resources/list", rounds, iters, || {
        srv.handle(list_req).unwrap()
    });
    bench_single("resources/read (principles/core)", rounds, iters, || {
        srv.handle(read_core_req).unwrap()
    });
    bench_single("resources/read (catalog/summary)", rounds, iters, || {
        srv.handle(read_sum_req).unwrap()
    });
    bench_single("resources/read (unknown -32002)", rounds, iters, || {
        srv.handle(read_bad_req).unwrap()
    });
}
