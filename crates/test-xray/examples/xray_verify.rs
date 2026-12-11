//! xray_verify — Slice 2 verification bridge (issue #100).
//!
//! Loads two JVM-produced trace files (the Slice 2 scheduler's
//! JSONL output) into one Slice 1 snapshot and prints the
//! first-divergence between two runs of one test, as computed by
//! the frame path. The Slice 2 gate script cross-checks the
//! reported position against a naive line-by-line diff of the two
//! files — the same frame-vs-oracle discipline as Slice 1's gates,
//! applied across the JVM/Rust boundary.
//!
//! Usage: xray_verify <trace-a.jsonl> <trace-b.jsonl> <test-id> <run-a> <run-b>
//!
//! Output (one line): kind=<Identical|EventMismatch|LengthMismatch>
//! position=<0-based stream index> events_a=<n> events_b=<n>, plus
//! one summary line per side when a differing event exists.

use rulite_test_xray::analyze::{first_divergence, DivergenceKind};
use rulite_test_xray::{parse_jsonl, TraceSnapshot};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 6 {
        eprintln!("usage: xray_verify <trace-a.jsonl> <trace-b.jsonl> <test-id> <run-a> <run-b>");
        std::process::exit(2);
    }
    let (fa, fb, test, run_a, run_b) = (&args[1], &args[2], &args[3], &args[4], &args[5]);
    let mut text = std::fs::read_to_string(fa).unwrap_or_else(|e| panic!("read {fa}: {e}"));
    text.push_str(&std::fs::read_to_string(fb).unwrap_or_else(|e| panic!("read {fb}: {e}")));
    let trace = parse_jsonl(&text).unwrap_or_else(|e| panic!("parse: {e}"));
    let snap = TraceSnapshot::from_trace(&trace);

    let count = |run: &str| -> usize {
        match (snap.run_code_of(run), snap.test_code_of(test)) {
            (Some(rc), Some(tc)) => snap.run_rows(rc, tc).len(),
            _ => 0,
        }
    };
    let div = first_divergence(&snap, test, run_a, run_b);
    let kind = match div.kind {
        DivergenceKind::Identical => "Identical",
        DivergenceKind::EventMismatch => "EventMismatch",
        DivergenceKind::LengthMismatch => "LengthMismatch",
    };
    println!(
        "kind={} position={} events_a={} events_b={}",
        kind,
        div.position,
        count(run_a),
        count(run_b)
    );
    if let Some(a) = &div.a {
        println!(
            "a seq={} thread={} kind={} object={} loc={} vc={} payload={}",
            a.seq, a.thread_id, a.kind, a.object_id, a.loc, a.vc_hash, a.payload_i64
        );
    }
    if let Some(b) = &div.b {
        println!(
            "b seq={} thread={} kind={} object={} loc={} vc={} payload={}",
            b.seq, b.thread_id, b.kind, b.object_id, b.loc, b.vc_hash, b.payload_i64
        );
    }
}
