//! Exact-equality gates for Slice 1 (issue #100).
//!
//! Every gate compares the frame path against the naive reference
//! oracle on the same trace. A frame/reference disagreement fails
//! the gate — the frame path is presumed wrong until proven
//! otherwise. No tolerances anywhere: counts are integers and
//! flip_rate is a ratio of integers by one fixed formula.

use rulite_test_xray::analyze::{first_divergence, flake_stats, DivergenceKind};
use rulite_test_xray::gen::{clone_run_stream, plant_divergence, synthetic_trace, to_jsonl};
use rulite_test_xray::reference::{reference_first_divergence, reference_flake_stats};
use rulite_test_xray::{parse_jsonl, Event, TestResult, Trace, TraceSnapshot};

const TEST0: &str = "com.xray.Fixture0#test_0";

fn snap(trace: &Trace) -> TraceSnapshot {
    TraceSnapshot::from_trace(trace)
}

fn assert_divergence_agrees(
    trace: &Trace,
    test: &str,
    a: &str,
    b: &str,
) -> rulite_test_xray::analyze::Divergence {
    let frame = first_divergence(&snap(trace), test, a, b);
    let oracle = reference_first_divergence(trace, test, a, b);
    assert_eq!(
        frame, oracle,
        "frame vs reference divergence for {a} vs {b}"
    );
    frame
}

#[test]
fn gate_identical_streams() {
    let mut trace = synthetic_trace(3, 4, 50, 42);
    clone_run_stream(&mut trace, "run-0", "run-b");
    let d = assert_divergence_agrees(&trace, TEST0, "run-0", "run-b");
    assert_eq!(d.kind, DivergenceKind::Identical);
    assert_eq!(d.position, 50);
}

#[test]
fn gate_divergence_at_known_positions() {
    for pos in [0usize, 1, 25, 49] {
        let mut trace = synthetic_trace(3, 4, 50, 42);
        clone_run_stream(&mut trace, "run-0", "run-b");
        plant_divergence(&mut trace, "run-b", TEST0, pos);
        let d = assert_divergence_agrees(&trace, TEST0, "run-0", "run-b");
        assert_eq!(d.kind, DivergenceKind::EventMismatch, "pos {pos}");
        assert_eq!(d.position, pos, "pos {pos}");
        // the planted change is payload +1 on the b side
        assert_eq!(
            d.b.unwrap().payload_i64,
            d.a.unwrap().payload_i64 + 1,
            "pos {pos}"
        );
    }
}

#[test]
fn gate_length_mismatch() {
    let mut trace = synthetic_trace(3, 4, 50, 42);
    clone_run_stream(&mut trace, "run-0", "run-b");
    // drop the last event of run-b's TEST0 stream
    let last = trace
        .events
        .iter()
        .rposition(|e| e.run_id == "run-b" && e.test_id == TEST0)
        .unwrap();
    trace.events.remove(last);
    let d = assert_divergence_agrees(&trace, TEST0, "run-0", "run-b");
    assert_eq!(d.kind, DivergenceKind::LengthMismatch);
    assert_eq!(d.position, 49);
    assert!(d.a.is_some() && d.b.is_none());
}

#[test]
fn gate_empty_trace() {
    let trace = Trace::default();
    let d = assert_divergence_agrees(&trace, TEST0, "run-0", "run-b");
    assert_eq!(d.kind, DivergenceKind::Identical);
    assert!(flake_stats(&snap(&trace)).is_empty());
    assert_eq!(flake_stats(&snap(&trace)), reference_flake_stats(&trace));
}

#[test]
fn gate_single_event() {
    let ev = |payload: i64| Event {
        run_id: "r".into(),
        test_id: "t".into(),
        thread_id: 1,
        logical_seq: 0,
        event_kind: "FIELD_WRITE".into(),
        object_id: 1,
        field_id: 1,
        location_id: "A.java:1".into(),
        vc_hash: 9,
        payload_i64: payload,
    };
    let mut trace = Trace::default();
    trace.events.push(ev(5));
    let mut other = ev(5);
    other.run_id = "r2".into();
    trace.events.push(other);
    let d = assert_divergence_agrees(&trace, "t", "r", "r2");
    assert_eq!(d.kind, DivergenceKind::Identical);

    // flip the single event's payload in r2
    trace.events[1].payload_i64 = 6;
    let d = assert_divergence_agrees(&trace, "t", "r", "r2");
    assert_eq!(d.kind, DivergenceKind::EventMismatch);
    assert_eq!(d.position, 0);
}

#[test]
fn gate_flake_stats_exact_counts() {
    // 14 runs x 10 tests; generator rule: test t fails in run r iff
    // (r + t) % 7 == 3.
    let trace = synthetic_trace(14, 10, 5, 7);
    let frame = flake_stats(&snap(&trace));
    let oracle = reference_flake_stats(&trace);
    assert_eq!(frame, oracle);
    assert_eq!(frame.len(), 10);
    let t0 = frame.iter().find(|s| s.test_id == TEST0).unwrap();
    assert_eq!(
        (t0.runs, t0.passes, t0.fails),
        (14, 12, 2),
        "t0 fails at r=3,10"
    );
    assert!(t0.flaky);
    assert_eq!(t0.flip_rate, 4.0 / 14.0);
    // every test flips exactly twice in 14 runs under this pattern
    assert!(frame.iter().all(|s| s.flaky && s.fails == 2));
}

#[test]
fn gate_flake_stats_no_flip() {
    let mut trace = Trace::default();
    for r in 0..3 {
        trace.results.push(TestResult {
            run_id: format!("run-{r}"),
            test_id: "always.green".into(),
            passed: true,
        });
    }
    let frame = flake_stats(&snap(&trace));
    assert_eq!(frame, reference_flake_stats(&trace));
    assert_eq!(frame.len(), 1);
    assert!(!frame[0].flaky);
    assert_eq!(frame[0].flip_rate, 0.0);
}

#[test]
fn gate_jsonl_round_trip() {
    let mut trace = synthetic_trace(4, 3, 20, 99);
    clone_run_stream(&mut trace, "run-1", "run-b");
    plant_divergence(&mut trace, "run-b", TEST0, 7);
    let parsed = parse_jsonl(&to_jsonl(&trace)).expect("round-trip parse");
    assert_eq!(parsed, trace, "JSONL round-trip must be lossless");
    // analyses on the round-tripped trace still agree, and the
    // planted divergence is found at exactly position 7
    let d = assert_divergence_agrees(&parsed, TEST0, "run-1", "run-b");
    assert_eq!(d.position, 7);
    assert_eq!(flake_stats(&snap(&parsed)), reference_flake_stats(&parsed));
}

#[test]
fn gate_unknown_run_is_empty_stream() {
    let trace = synthetic_trace(2, 2, 10, 5);
    let d = assert_divergence_agrees(&trace, TEST0, "run-0", "no-such-run");
    assert_eq!(d.kind, DivergenceKind::LengthMismatch);
    assert_eq!(d.position, 0);
    let d2 = assert_divergence_agrees(&trace, TEST0, "nope", "also-nope");
    assert_eq!(d2.kind, DivergenceKind::Identical);
}

#[test]
fn gate_loader_rejects_malformed_lines() {
    assert!(parse_jsonl("{\"run\":\"r\"}\nnot json\n").is_err());
    assert!(parse_jsonl(
        "{\"type\":\"result\",\"run\":\"r\",\"test\":\"t\",\"outcome\":\"maybe\"}\n"
    )
    .is_err());
    // blank lines are fine, missing optional fields default
    let t = parse_jsonl("\n{\"run\":\"r\",\"test\":\"t\",\"kind\":\"WAIT\"}\n\n").unwrap();
    assert_eq!(t.events.len(), 1);
    assert_eq!(t.events[0].event_kind, "WAIT");
    assert_eq!(t.events[0].payload_i64, 0);
}
