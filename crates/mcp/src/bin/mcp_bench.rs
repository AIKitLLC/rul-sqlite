//! mcp_bench — issue #93 BEFORE/AFTER bench.
//!
//! BEFORE: direct engine calls (prepare_cached + run_scalar), the
//! existing frame path. AFTER: the same queries as `run_frame`
//! operations through the `rulite.execute` meta-tool, over stdio
//! to a spawned `rulite-mcp` server process (JSON parse + catalog
//! dispatch + base64 + frame decode + engine + response, per
//! call). Identical dataset on both sides (deterministic generator,
//! 1,000,000 rows — the bench_compare dataset). Every AFTER result
//! is asserted bit-exact against the BEFORE result before its
//! timing is accepted. Reported per query set (Q1 = COUNT+SUM,
//! Q2 = filter sum+count, Q5 = 32 group programs): median of
//! ROUNDS rounds after warmup, plus the MCP overhead multiple.
//!
//! Server startup (dataset generation + PK index build) is
//! one-time and NOT timed, on either side.
//!
//! Re-measurement extension (2026-12-11, PR #105 debt): a third
//! path, `run_rul` over the same stdio transport — the client
//! sends the `.rul` source (decompiled from the same frame-built
//! program, authored ONCE before timing, like a hand-written
//! query a real client would resend) plus its arena column names;
//! the server pays assemble + verify + run per call. Dataset size
//! is selectable with `--rows N` (default 1,000,000, the original
//! measurement). All three paths are interleaved per round and
//! gated bit-exact against each other before any timing counts.
//!
//! Run: `cargo run --release -p rulite-mcp --bin mcp_bench [-- --rows N]`
//! (the server binary must sit next to this one — cargo run builds
//! both bins of the package into the same target dir).

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::Instant;

use rulite_engine::{
    build_program, gen_dataset, program_to_rul, run_verified_scalar, Engine, Pred, Query,
    VerifiedHandle,
};
use rulite_mcp::{base64, json};

const ROUNDS: usize = 15;

fn rows_arg() -> usize {
    let args: Vec<String> = std::env::args().collect();
    let mut rows = 1_000_000usize;
    let mut i = 1;
    while i < args.len() {
        if args[i] == "--rows" {
            if let Some(v) = args.get(i + 1) {
                rows = v.parse().expect("--rows value");
                i += 1;
            }
        }
        i += 1;
    }
    rows
}

/// Arena column names for a query's `.rul` form, in arena order —
/// the same mapping the lib.rs exact-gate tests use.
fn rul_columns(q: &Query) -> Vec<String> {
    match q {
        Query::GroupAgg { .. } => vec!["category".to_string(), "amount".to_string()],
        _ => vec!["amount".to_string()],
    }
}

fn q1() -> Vec<Query> {
    vec![
        Query::SumAll { value_col: 2 },
        Query::FilterAgg {
            filter_col: 2,
            pred: Pred::Gt,
            thr: 0.0,
            count: true,
        },
    ]
}
fn q2() -> Vec<Query> {
    vec![
        Query::FilterAgg {
            filter_col: 2,
            pred: Pred::Gt,
            thr: 9900.0,
            count: false,
        },
        Query::FilterAgg {
            filter_col: 2,
            pred: Pred::Gt,
            thr: 9900.0,
            count: true,
        },
    ]
}
fn q5() -> Vec<Query> {
    let mut v = Vec::new();
    for g in 0..16 {
        v.push(Query::GroupAgg {
            group: g as f64,
            count: false,
        });
        v.push(Query::GroupAgg {
            group: g as f64,
            count: true,
        });
    }
    v
}

fn frames_b64(q: &Query) -> String {
    let bytes: Vec<u8> = q.encode().iter().flat_map(|f| f.to_bytes()).collect();
    base64::encode(&bytes)
}

fn median(mut xs: Vec<f64>) -> f64 {
    xs.sort_by(|a, b| a.partial_cmp(b).unwrap());
    xs[xs.len() / 2]
}

struct Server {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl Server {
    fn spawn(rows: usize) -> Server {
        let exe = std::env::current_exe().expect("current exe");
        let server_exe = exe.with_file_name("rulite-mcp");
        let mut child = Command::new(&server_exe)
            .arg("--rows")
            .arg(rows.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap_or_else(|e| panic!("spawn {}: {e}", server_exe.display()));
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let mut s = Server {
            child,
            stdin,
            stdout,
            next_id: 0,
        };
        let _ = s.request("initialize", json::obj(vec![]));
        s
    }

    fn request(&mut self, method: &str, params: json::Value) -> json::Value {
        self.next_id += 1;
        let req = json::obj(vec![
            ("jsonrpc", json::Value::Str("2.0".into())),
            ("id", json::num(self.next_id as f64)),
            ("method", json::Value::Str(method.into())),
            ("params", params),
        ]);
        writeln!(self.stdin, "{}", json::stringify(&req)).expect("write request");
        self.stdin.flush().expect("flush");
        let mut line = String::new();
        let n = self.stdout.read_line(&mut line).expect("read response");
        assert!(n > 0, "server closed stdout");
        json::parse(&line).expect("response is JSON")
    }

    fn run_frame(&mut self, q: &Query) -> f64 {
        let resp = self.request(
            "tools/call",
            json::obj(vec![
                ("name", json::Value::Str("rulite.execute".into())),
                (
                    "arguments",
                    json::obj(vec![
                        ("op", json::Value::Str("run_frame".into())),
                        (
                            "arguments",
                            json::obj(vec![("frames_b64", json::Value::Str(frames_b64(q)))]),
                        ),
                    ]),
                ),
            ]),
        );
        let result = resp.get("result").expect("result");
        assert_ne!(
            result.get("isError"),
            Some(&json::Value::Bool(true)),
            "tool error: {resp:?}"
        );
        result
            .get("structuredContent")
            .and_then(|sc| sc.get("value"))
            .and_then(json::Value::as_f64)
            .expect("numeric value")
    }

    fn run_rul(&mut self, source: &str, columns: &[String]) -> f64 {
        let resp = self.request(
            "tools/call",
            json::obj(vec![
                ("name", json::Value::Str("rulite.execute".into())),
                (
                    "arguments",
                    json::obj(vec![
                        ("op", json::Value::Str("run_rul".into())),
                        (
                            "arguments",
                            json::obj(vec![
                                ("source", json::Value::Str(source.to_string())),
                                (
                                    "columns",
                                    json::Value::Arr(
                                        columns
                                            .iter()
                                            .map(|c| json::Value::Str(c.clone()))
                                            .collect(),
                                    ),
                                ),
                            ]),
                        ),
                    ]),
                ),
            ]),
        );
        let result = resp.get("result").expect("result");
        assert_ne!(
            result.get("isError"),
            Some(&json::Value::Bool(true)),
            "tool error: {resp:?}"
        );
        result
            .get("structuredContent")
            .and_then(|sc| sc.get("value"))
            .and_then(json::Value::as_f64)
            .expect("numeric value")
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn spread(xs: &[f64]) -> (f64, f64, f64) {
    let med = median(xs.to_vec());
    let min = xs.iter().copied().fold(f64::INFINITY, f64::min);
    let max = xs.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    (med, min, max)
}

fn main() {
    let n = rows_arg();
    println!("# rulite-mcp BEFORE/AFTER bench (issue #93, re-measured 2026-12-11)");
    println!("dataset: gen_dataset({n}) deterministic; rounds: median of {ROUNDS} after 3 warmup rounds\n");

    // ---------------- BEFORE: direct engine path ----------------
    let engine = Engine::new(gen_dataset(n));
    let sets: Vec<(&str, Vec<Query>)> = vec![
        ("Q1 COUNT+SUM(amount)", q1()),
        ("Q2 amount>9900 COUNT+SUM", q2()),
        ("Q5 GROUP BY category (32 programs)", q5()),
    ];
    // Pre-prepare every verified handle once (the plan cache path), then time
    // pure execution rounds (`verify_ns == 0`) — the same convention as the harness.
    let mut prepared: Vec<Vec<(std::sync::Arc<VerifiedHandle>, Vec<usize>)>> = Vec::new();
    for (_, qs) in &sets {
        let mut ps = Vec::new();
        for q in qs {
            let (s, c) = engine.prepare_verified(q, false);
            let prog = s.or(c).expect("program");
            ps.push((prog, rulite_frames::layout(q)));
        }
        prepared.push(ps);
    }
    let run_direct = |set: usize| -> Vec<f64> {
        let mut out = Vec::new();
        for (qi, q) in sets[set].1.iter().enumerate() {
            let (prog, _) = &prepared[set][qi];
            let inp = engine.inputs(q, None);
            out.push(run_verified_scalar(prog, &inp));
        }
        out
    };

    // ---------------- AFTER: MCP stdio paths ----------------
    let mut server = Server::spawn(n);
    let run_mcp = |server: &mut Server, set: usize| -> Vec<f64> {
        sets[set].1.iter().map(|q| server.run_frame(q)).collect()
    };
    // run_rul client payloads, authored once (decompile of the same
    // frame-built programs), resent verbatim every call.
    let rul_payloads: Vec<Vec<(String, Vec<String>)>> = sets
        .iter()
        .map(|(_, qs)| {
            qs.iter()
                .map(|q| {
                    let (s, c) = build_program(n, q, false);
                    let prog = s.or(c).expect("program");
                    (program_to_rul(&prog), rul_columns(q))
                })
                .collect()
        })
        .collect();
    let run_mcp_rul = |server: &mut Server, set: usize| -> Vec<f64> {
        rul_payloads[set]
            .iter()
            .map(|(src, cols)| server.run_rul(src, cols))
            .collect()
    };

    println!("| Query | direct (ms) med [min–max] | run_frame (ms) med [min–max] | run_rul (ms) med [min–max] | overhead frame | overhead rul | exact |");
    println!("|---|---|---|---|---:|---:|---|");
    for (set, set_data) in sets.iter().enumerate() {
        // exactness gate first: both AFTER paths must equal BEFORE bit-for-bit
        let before_vals = run_direct(set);
        let frame_vals = run_mcp(&mut server, set);
        assert_eq!(
            before_vals, frame_vals,
            "{} run_frame results differ",
            set_data.0
        );
        let rul_vals = run_mcp_rul(&mut server, set);
        assert_eq!(
            before_vals, rul_vals,
            "{} run_rul results differ",
            set_data.0
        );
        for _ in 0..3 {
            let _ = run_direct(set);
            let _ = run_mcp(&mut server, set);
            let _ = run_mcp_rul(&mut server, set);
        }
        let mut tb = Vec::new();
        let mut tf = Vec::new();
        let mut tr = Vec::new();
        for _ in 0..ROUNDS {
            let t = Instant::now();
            let _ = run_direct(set);
            tb.push(t.elapsed().as_secs_f64() * 1e3);
            let t = Instant::now();
            let _ = run_mcp(&mut server, set);
            tf.push(t.elapsed().as_secs_f64() * 1e3);
            let t = Instant::now();
            let _ = run_mcp_rul(&mut server, set);
            tr.push(t.elapsed().as_secs_f64() * 1e3);
        }
        let (mb, bmin, bmax) = spread(&tb);
        let (mf, fmin, fmax) = spread(&tf);
        let (mr, rmin, rmax) = spread(&tr);
        println!(
            "| {} | {mb:.3} [{bmin:.3}–{bmax:.3}] | {mf:.3} [{fmin:.3}–{fmax:.3}] | {mr:.3} [{rmin:.3}–{rmax:.3}] | {:.2}x | {:.2}x | PASS |",
            set_data.0,
            mf / mb,
            mr / mb
        );
    }
    println!(
        "\nexact-equality gate (run_frame == direct == run_rul, every program, bit-exact): PASS"
    );
    println!("note: MCP paths pay JSON + pipe round-trip per call on top of the same engine execution (run_frame adds base64 + frame decode; run_rul adds server-side assemble + verify of the resent .rul source); BEFORE is the direct frame path (prepare_verified + run_verified_scalar).");
}
