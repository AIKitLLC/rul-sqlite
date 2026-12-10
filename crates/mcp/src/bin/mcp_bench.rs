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
//! Run: `cargo run --release -p rulite-mcp --bin mcp_bench`
//! (the server binary must sit next to this one — cargo run builds
//! both bins of the package into the same target dir).

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::Instant;

use rulite_engine::{gen_dataset, run_scalar, Engine, Pred, Query};
use rulite_mcp::{base64, json};

const N: usize = 1_000_000;
const ROUNDS: usize = 15;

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
    fn spawn() -> Server {
        let exe = std::env::current_exe().expect("current exe");
        let server_exe = exe.with_file_name("rulite-mcp");
        let mut child = Command::new(&server_exe)
            .arg("--rows")
            .arg(N.to_string())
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
                            json::obj(vec![(
                                "frames_b64",
                                json::Value::Str(frames_b64(q)),
                            )]),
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

fn main() {
    println!("# rulite-mcp BEFORE/AFTER bench (issue #93)");
    println!("dataset: gen_dataset({N}) deterministic; rounds: median of {ROUNDS} after 3 warmup rounds\n");

    // ---------------- BEFORE: direct engine path ----------------
    let engine = Engine::new(gen_dataset(N));
    let sets: Vec<(&str, Vec<Query>)> = vec![
        ("Q1 COUNT+SUM(amount)", q1()),
        ("Q2 amount>9900 COUNT+SUM", q2()),
        ("Q5 GROUP BY category (32 programs)", q5()),
    ];
    // Pre-prepare every program once (the plan cache path), then time
    // pure execution rounds — the same convention as the harness.
    let mut prepared: Vec<Vec<(rulite_engine::RulProgram, Vec<usize>)>> = Vec::new();
    for (_, qs) in &sets {
        let mut ps = Vec::new();
        for q in qs {
            let (s, c) = engine.prepare_cached(q, false);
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
            out.push(run_scalar(prog, &inp));
        }
        out
    };

    // ---------------- AFTER: MCP stdio path ----------------
    let mut server = Server::spawn();
    let run_mcp = |server: &mut Server, set: usize| -> Vec<f64> {
        sets[set].1.iter().map(|q| server.run_frame(q)).collect()
    };

    println!("| Query | BEFORE direct (ms) | AFTER MCP stdio (ms) | MCP overhead | exact |");
    println!("|---|---:|---:|---:|---|");
    for (set, set_data) in sets.iter().enumerate() {
        // exactness gate first: AFTER must equal BEFORE bit-for-bit
        let before_vals = run_direct(set);
        let after_vals = run_mcp(&mut server, set);
        assert_eq!(before_vals, after_vals, "{} results differ", set_data.0);
        for _ in 0..3 {
            let _ = run_direct(set);
            let _ = run_mcp(&mut server, set);
        }
        let mut tb = Vec::new();
        let mut ta = Vec::new();
        for _ in 0..ROUNDS {
            let t = Instant::now();
            let _ = run_direct(set);
            tb.push(t.elapsed().as_secs_f64() * 1e3);
            let t = Instant::now();
            let _ = run_mcp(&mut server, set);
            ta.push(t.elapsed().as_secs_f64() * 1e3);
        }
        let (mb, ma) = (median(tb), median(ta));
        println!(
            "| {} | {mb:.3} | {ma:.3} | {:.1}x | PASS |",
            set_data.0,
            ma / mb
        );
    }
    println!("\nexact-equality gate (AFTER == BEFORE, every program): PASS");
    println!("note: AFTER pays JSON + base64 + pipe round-trip per call on top of the same engine execution; BEFORE is the unchanged frame path (prepare_cached + run_scalar).");
}
