//! Adversarial & boundary-condition tests for `rulite-test-xray` (Refs #100).
//!
//! Complements `tests/gates.rs` by exercising:
//! 1. Deterministic seed replay byte-equality and snapshot rebuild determinism.
//! 2. First-divergence localization across every `EventSig` field, `logical_seq`,
//!    multi-mutation earliest-position selection, symmetry, reflexivity, and
//!    unsorted input arrival orders.
//! 3. Empty, single-thread, sparse-seq, duplicate-seq, and degenerate traces.
//! 4. Malformed JSONL handling (exact line numbers, escapes, missing/typed keys).
//! 5. Large-ID / full-width integer (`i64::MIN`/`MAX`, `u64::MAX`, `> 2^53`) boundaries.
//! 6. Schedule-mutation kill-matrix invariants built purely on Slice 1 APIs.
//!
//! Real defects found in `rulite-test-xray` are recorded honestly as
//! `#[ignore = "known gap: ..."]` tests without weakening assertions.

use rulite_test_xray::analyze::{
    first_divergence, flake_stats, Divergence, DivergenceKind, EventSummary, FlakeStat,
};
use rulite_test_xray::gen::{
    clone_run_stream, plant_divergence, synthetic_trace, to_jsonl, SplitMix64, KINDS,
};
use rulite_test_xray::reference::{reference_first_divergence, reference_flake_stats};
use rulite_test_xray::{parse_jsonl, Event, TestResult, Trace, TraceSnapshot};

const TEST0: &str = "com.xray.Fixture0#test_0";
const TEST1: &str = "com.xray.Fixture1#test_1";

fn base_ev(run_id: &str, test_id: &str, logical_seq: u64) -> Event {
    Event {
        run_id: run_id.to_string(),
        test_id: test_id.to_string(),
        thread_id: 1,
        logical_seq,
        event_kind: "FIELD_WRITE".to_string(),
        object_id: 1,
        field_id: 1,
        location_id: "A.java:1".to_string(),
        vc_hash: 0,
        payload_i64: 0,
    }
}

fn assert_div_exact(trace: &Trace, test: &str, a: &str, b: &str) -> Divergence {
    let snap = TraceSnapshot::from_trace(trace);
    let frame = first_divergence(&snap, test, a, b);
    let oracle = reference_first_divergence(trace, test, a, b);
    assert_eq!(frame, oracle, "frame vs oracle for {test} ({a} vs {b})");
    frame
}

fn assert_flake_exact(trace: &Trace) -> Vec<FlakeStat> {
    let snap = TraceSnapshot::from_trace(trace);
    let frame = flake_stats(&snap);
    let oracle = reference_flake_stats(trace);
    assert_eq!(frame.len(), oracle.len(), "flake_stats len mismatch");
    for (f, o) in frame.iter().zip(oracle.iter()) {
        assert_eq!(f.test_id, o.test_id);
        assert_eq!(f.runs, o.runs);
        assert_eq!(f.passes, o.passes);
        assert_eq!(f.fails, o.fails);
        assert_eq!(f.flaky, o.flaky);
        assert_eq!(
            f.flip_rate.to_bits(),
            o.flip_rate.to_bits(),
            "flip_rate bit pattern mismatch for {}",
            f.test_id
        );
    }
    frame
}

fn assert_summary_eq_event(sum: &EventSummary, e: &Event) {
    assert_eq!(sum.seq, e.logical_seq);
    assert_eq!(sum.thread_id, e.thread_id);
    assert_eq!(sum.kind, e.event_kind);
    assert_eq!(sum.object_id, e.object_id);
    assert_eq!(sum.field_id, e.field_id);
    assert_eq!(sum.loc, e.location_id);
    assert_eq!(sum.vc_hash, e.vc_hash);
    assert_eq!(sum.payload_i64, e.payload_i64);
}

fn assert_stream_ranges_valid(trace: &Trace, snap: &TraceSnapshot) {
    assert_eq!(snap.rows, trace.events.len());
    assert_eq!(snap.order.len(), trace.events.len());

    let mut covered = 0usize;
    let mut prev: Option<(u32, u32, u32)> = None;
    for r in &snap.stream_ranges {
        assert!(r.start < r.end, "non-empty range invariant");
        if let Some((pr, pt, pend)) = prev {
            assert!((pr, pt) < (r.run_code, r.test_code), "sorted keys");
            assert_eq!(pend, r.start, "contiguous ranges");
        }
        // Check ascending logical_seq within the range.
        let slice = &snap.order[r.start as usize..r.end as usize];
        for w in slice.windows(2) {
            let (i0, i1) = (w[0] as usize, w[1] as usize);
            assert_eq!(snap.run_code[i0] as u32, r.run_code);
            assert_eq!(snap.test_code[i0] as u32, r.test_code);
            assert_eq!(snap.run_code[i1] as u32, r.run_code);
            assert_eq!(snap.test_code[i1] as u32, r.test_code);
            assert!(
                snap.logical_seq[i0] <= snap.logical_seq[i1],
                "logical_seq non-decreasing within stream"
            );
        }
        covered += (r.end - r.start) as usize;
        prev = Some((r.run_code, r.test_code, r.end));
    }
    assert_eq!(covered, trace.events.len());
}

/// Deterministic Fisher-Yates shuffle using SplitMix64 (local test helper).
fn shuffle<T>(items: &mut [T], seed: u64) {
    let mut rng = SplitMix64(seed);
    for i in (1..items.len()).rev() {
        let j = (rng.next_u64() as usize) % (i + 1);
        items.swap(i, j);
    }
}

// ---------------------------------------------------------------------------
// 1. Deterministic seed replay byte-equality
// ---------------------------------------------------------------------------

#[test]
fn deterministic_seed_replay_is_byte_identical() {
    for seed in [0u64, 1, 42, 0xDEAD_BEEF_CAFE_BABE, u64::MAX] {
        let t1 = synthetic_trace(5, 4, 25, seed);
        let t2 = synthetic_trace(5, 4, 25, seed);
        assert_eq!(t1, t2, "seed {seed} must replay identical traces");

        let j1 = to_jsonl(&t1);
        let j2 = to_jsonl(&t2);
        assert_eq!(
            j1.as_bytes(),
            j2.as_bytes(),
            "seed {seed} must produce byte-identical JSONL"
        );

        let p1 = parse_jsonl(&j1).expect("parse j1");
        let p2 = parse_jsonl(&j2).expect("parse j2");
        assert_eq!(p1, p2);
        assert_eq!(p1, t1);

        let s1 = TraceSnapshot::from_trace(&p1);
        let s2 = TraceSnapshot::from_trace(&p2);
        assert_eq!(s1.order, s2.order);
        assert_eq!(s1.stream_ranges, s2.stream_ranges);
        assert_eq!(s1.vc_hash, s2.vc_hash);
        assert_eq!(s1.logical_seq, s2.logical_seq);
        assert_eq!(s1.payload_i64, s2.payload_i64);
        assert_eq!(s1.thread_id, s2.thread_id);

        let f1 = flake_stats(&s1);
        let f2 = flake_stats(&s2);
        assert_eq!(f1.len(), f2.len());
        for (a, b) in f1.iter().zip(f2.iter()) {
            assert_eq!(a.test_id, b.test_id);
            assert_eq!(a.runs, b.runs);
            assert_eq!(a.passes, b.passes);
            assert_eq!(a.fails, b.fails);
            assert_eq!(a.flip_rate.to_bits(), b.flip_rate.to_bits());
        }
    }

    // Distinct seeds must produce distinct JSONL bytes.
    let a = to_jsonl(&synthetic_trace(3, 2, 10, 100));
    let b = to_jsonl(&synthetic_trace(3, 2, 10, 101));
    assert_ne!(a.as_bytes(), b.as_bytes());
}

#[test]
fn splitmix64_determinism_and_seed_sensitivity() {
    let mut r1 = SplitMix64(12345);
    let mut r2 = SplitMix64(12345);
    let mut r3 = SplitMix64(12346);
    for step in 0..64 {
        let v1 = r1.next_u64();
        let v2 = r2.next_u64();
        let v3 = r3.next_u64();
        assert_eq!(v1, v2, "step {step} replay");
        assert_ne!(v1, v3, "step {step} distinct seed");
    }
}

#[test]
fn global_event_shuffle_preserves_analysis_results() {
    let mut base = synthetic_trace(5, 4, 20, 777);
    clone_run_stream(&mut base, "run-0", "run-copy");
    plant_divergence(&mut base, "run-copy", TEST0, 11);

    let mut shuffled = base.clone();
    shuffle(&mut shuffled.events, 0x1234_5678);
    shuffle(&mut shuffled.results, 0x8765_4321);

    let snap_base = TraceSnapshot::from_trace(&base);
    let snap_shuf = TraceSnapshot::from_trace(&shuffled);
    assert_stream_ranges_valid(&base, &snap_base);
    assert_stream_ranges_valid(&shuffled, &snap_shuf);

    assert_eq!(
        first_divergence(&snap_base, TEST0, "run-0", "run-copy"),
        first_divergence(&snap_shuf, TEST0, "run-0", "run-copy")
    );
    assert_eq!(
        first_divergence(&snap_base, TEST0, "run-0", "run-1"),
        first_divergence(&snap_shuf, TEST0, "run-0", "run-1")
    );
    assert_eq!(
        first_divergence(&snap_base, TEST1, "run-0", "run-copy"),
        first_divergence(&snap_shuf, TEST1, "run-0", "run-copy")
    );
    assert_eq!(flake_stats(&snap_base), flake_stats(&snap_shuf));
    assert_div_exact(&shuffled, TEST0, "run-0", "run-copy");
    assert_flake_exact(&shuffled);
}

// ---------------------------------------------------------------------------
// 2. First-divergence localization across mutated schedules
// ---------------------------------------------------------------------------

#[test]
fn first_divergence_detects_every_field_at_start_mid_and_end() {
    let stream_len = 12usize;
    type EventMutation = (&'static str, fn(&mut Event));
    let mutations: [EventMutation; 9] = [
        ("thread_id", |e| e.thread_id ^= 1),
        ("event_kind_existing", |e| {
            e.event_kind = KINDS
                .iter()
                .copied()
                .find(|&k| k != e.event_kind)
                .unwrap()
                .to_string();
        }),
        ("event_kind_new_dict_entry", |e| {
            e.event_kind = "THREAD_PARK".to_string();
        }),
        ("object_id", |e| e.object_id = e.object_id.wrapping_add(17)),
        ("field_id", |e| e.field_id = e.field_id.wrapping_add(3)),
        ("location_id_new", |e| {
            e.location_id = "Mutated.java:999".to_string();
        }),
        ("vc_hash_msb_flip", |e| e.vc_hash ^= 1u64 << 63),
        ("payload_i64", |e| {
            e.payload_i64 = e.payload_i64.wrapping_sub(1)
        }),
        ("logical_seq_gap", |e| e.logical_seq += 100),
    ];

    for (name, mutate) in mutations {
        for pos in [0usize, stream_len / 2, stream_len - 1] {
            let mut trace = synthetic_trace(2, 2, stream_len, 31415);
            clone_run_stream(&mut trace, "run-0", "run-mut");

            let mut idxs: Vec<usize> = trace
                .events
                .iter()
                .enumerate()
                .filter(|(_, e)| e.run_id == "run-mut" && e.test_id == TEST0)
                .map(|(i, _)| i)
                .collect();
            idxs.sort_by_key(|&i| trace.events[i].logical_seq);
            let target_idx = idxs[pos];
            mutate(&mut trace.events[target_idx]);

            // For logical_seq_gap, bumping seq moves the event to the end,
            // so the divergence is still reported at `pos` (where the next
            // event or missing tail diverges).
            let d = assert_div_exact(&trace, TEST0, "run-0", "run-mut");
            assert_eq!(
                d.kind,
                DivergenceKind::EventMismatch,
                "mutation={name} pos={pos}"
            );
            assert_eq!(d.position, pos, "mutation={name} pos={pos}");
            assert!(d.a.is_some() && d.b.is_some(), "mutation={name} pos={pos}");

            // Symmetry: swapping run-0 and run-mut swaps a/b without moving position.
            let d_rev = assert_div_exact(&trace, TEST0, "run-mut", "run-0");
            assert_eq!(d_rev.kind, d.kind, "symmetry kind for {name}@{pos}");
            assert_eq!(d_rev.position, d.position, "symmetry pos for {name}@{pos}");
            assert_eq!(d_rev.a, d.b, "symmetry a==rev.b for {name}@{pos}");
            assert_eq!(d_rev.b, d.a, "symmetry b==rev.a for {name}@{pos}");

            // Unrelated test TEST1 remains identical.
            let d_other = assert_div_exact(&trace, TEST1, "run-0", "run-mut");
            assert_eq!(d_other.kind, DivergenceKind::Identical);
            assert_eq!(d_other.position, stream_len);
        }
    }
}

#[test]
fn multiple_mutations_report_earliest_position_and_self_diff_is_identical() {
    let mut trace = synthetic_trace(2, 2, 30, 55);
    clone_run_stream(&mut trace, "run-0", "run-b");
    for pos in [22usize, 14, 5, 29] {
        plant_divergence(&mut trace, "run-b", TEST0, pos);
    }
    let d = assert_div_exact(&trace, TEST0, "run-0", "run-b");
    assert_eq!(d.kind, DivergenceKind::EventMismatch);
    assert_eq!(d.position, 5);

    let self_diff = assert_div_exact(&trace, TEST0, "run-0", "run-0");
    assert_eq!(self_diff.kind, DivergenceKind::Identical);
    assert_eq!(self_diff.position, 30);
    assert!(self_diff.a.is_none() && self_diff.b.is_none());
}

#[test]
fn prefix_suffix_and_middle_deletion_divergence() {
    let mut base = synthetic_trace(2, 2, 10, 88);
    clone_run_stream(&mut base, "run-0", "run-short");
    // Drop last 3 events from run-short on TEST0 -> LengthMismatch at 7.
    for _ in 0..3 {
        let last = base
            .events
            .iter()
            .rposition(|e| e.run_id == "run-short" && e.test_id == TEST0)
            .unwrap();
        base.events.remove(last);
    }
    let d = assert_div_exact(&base, TEST0, "run-0", "run-short");
    assert_eq!(d.kind, DivergenceKind::LengthMismatch);
    assert_eq!(d.position, 7);
    assert!(d.a.is_some() && d.b.is_none());
    assert_eq!(d.a.as_ref().unwrap().seq, 7);

    // Reverse argument order: a is None, b is Some at 7.
    let d_rev = assert_div_exact(&base, TEST0, "run-short", "run-0");
    assert_eq!(d_rev.kind, DivergenceKind::LengthMismatch);
    assert_eq!(d_rev.position, 7);
    assert!(d_rev.a.is_none() && d_rev.b.is_some());
    assert_eq!(d_rev.b, d.a);

    // Drop a middle event (seq 4) -> EventMismatch at 4 (seq 4 vs seq 5).
    let mut mid_drop = synthetic_trace(2, 2, 10, 88);
    clone_run_stream(&mut mid_drop, "run-0", "run-hole");
    let hole = mid_drop
        .events
        .iter()
        .position(|e| e.run_id == "run-hole" && e.test_id == TEST0 && e.logical_seq == 4)
        .unwrap();
    mid_drop.events.remove(hole);
    let dm = assert_div_exact(&mid_drop, TEST0, "run-0", "run-hole");
    assert_eq!(dm.kind, DivergenceKind::EventMismatch);
    assert_eq!(dm.position, 4);
    assert_eq!(dm.a.unwrap().seq, 4);
    assert_eq!(dm.b.unwrap().seq, 5);
}

#[test]
fn clone_run_stream_overwrites_target_and_plant_divergence_uses_seq_order() {
    let mut trace = synthetic_trace(3, 2, 8, 9);
    // Reverse events so vector index != logical_seq order.
    trace.events.reverse();
    let copied = clone_run_stream(&mut trace, "run-0", "run-1");
    assert_eq!(copied, 2 * 8);
    // run-0 and run-1 are now identical on both tests.
    assert_eq!(
        assert_div_exact(&trace, TEST0, "run-0", "run-1").kind,
        DivergenceKind::Identical
    );
    assert_eq!(
        assert_div_exact(&trace, TEST1, "run-0", "run-1").kind,
        DivergenceKind::Identical
    );
    // run-2 must still differ from run-0.
    assert_eq!(
        assert_div_exact(&trace, TEST0, "run-0", "run-2").kind,
        DivergenceKind::EventMismatch
    );
    // plant_divergence on reversed vector still hits logical_seq == 3.
    plant_divergence(&mut trace, "run-1", TEST0, 3);
    let d = assert_div_exact(&trace, TEST0, "run-0", "run-1");
    assert_eq!(d.kind, DivergenceKind::EventMismatch);
    assert_eq!(d.position, 3);
    assert_eq!(d.a.unwrap().seq, 3);
    assert_eq!(d.b.unwrap().seq, 3);
}

// ---------------------------------------------------------------------------
// 3. Empty, single-thread, and degenerate traces
// ---------------------------------------------------------------------------

#[test]
fn empty_and_whitespace_only_jsonl_produce_empty_snapshot() {
    for raw in ["", "   \n\t\n  \r\n"] {
        let trace = parse_jsonl(raw).expect("empty/blank JSONL is valid");
        assert!(trace.events.is_empty());
        assert!(trace.results.is_empty());
        let snap = TraceSnapshot::from_trace(&trace);
        assert_eq!(snap.rows, 0);
        assert!(snap.order.is_empty());
        assert!(snap.stream_ranges.is_empty());
        assert_eq!(snap.run_code_of("run-0"), None);
        assert_eq!(snap.test_code_of(TEST0), None);
        assert_eq!(snap.stream_range(0, 0), None);
        assert!(snap.run_rows(0, 0).is_empty());
        assert_eq!(
            assert_div_exact(&trace, TEST0, "run-0", "run-1"),
            Divergence {
                kind: DivergenceKind::Identical,
                position: 0,
                a: None,
                b: None,
            }
        );
        assert!(assert_flake_exact(&trace).is_empty());
    }
}

#[test]
fn results_only_and_events_only_degenerate_traces() {
    // Results-only: all-fail, all-pass, single-run, 50/50, skewed, sorted order.
    let mut results_only = Trace::default();
    let specs: [(&str, &[bool]); 5] = [
        ("z.all_fail", &[false, false, false]),
        ("a.all_pass", &[true, true]),
        ("m.half", &[true, false, true, false]),
        ("b.single_fail", &[false]),
        ("c.skew", &[true, true, true, true, false]),
    ];
    for (test_id, outcomes) in specs {
        for (r, &passed) in outcomes.iter().enumerate() {
            results_only.results.push(TestResult {
                run_id: format!("r{r}"),
                test_id: test_id.to_string(),
                passed,
            });
        }
    }
    let stats = assert_flake_exact(&results_only);
    let order: Vec<&str> = stats.iter().map(|s| s.test_id.as_str()).collect();
    assert_eq!(
        order,
        vec![
            "a.all_pass",
            "b.single_fail",
            "c.skew",
            "m.half",
            "z.all_fail"
        ]
    );
    assert!(!stats[0].flaky && stats[0].flip_rate.to_bits() == 0.0f64.to_bits());
    assert!(!stats[1].flaky && stats[1].flip_rate.to_bits() == 0.0f64.to_bits());
    assert!(stats[2].flaky && stats[2].flip_rate.to_bits() == (2.0f64 / 5.0).to_bits());
    assert!(stats[3].flaky && stats[3].flip_rate.to_bits() == 1.0f64.to_bits());
    assert!(!stats[4].flaky && stats[4].flip_rate.to_bits() == 0.0f64.to_bits());

    // Results-only run has empty stream range.
    let snap = TraceSnapshot::from_trace(&results_only);
    assert!(snap.stream_ranges.is_empty());
    let rc = snap.run_code_of("r0").unwrap();
    let tc = snap.test_code_of("a.all_pass").unwrap();
    assert_eq!(snap.stream_range(rc, tc), None);
    assert!(snap.run_rows(rc, tc).is_empty());

    // Events-only: flake_stats must be empty even though test_dict is non-empty.
    let mut events_only = Trace::default();
    events_only.events.push(Event {
        thread_id: 1,
        event_kind: String::new(),
        object_id: 0,
        field_id: 0,
        location_id: String::new(),
        ..base_ev("r0", "t0", 0)
    });
    assert!(assert_flake_exact(&events_only).is_empty());
    // Compare run with events vs run present only in results.
    events_only.results.push(TestResult {
        run_id: "r_res_only".to_string(),
        test_id: "t0".to_string(),
        passed: true,
    });
    let d = assert_div_exact(&events_only, "t0", "r0", "r_res_only");
    assert_eq!(d.kind, DivergenceKind::LengthMismatch);
    assert_eq!(d.position, 0);
    assert!(d.a.is_some() && d.b.is_none());
}

#[test]
fn single_thread_duplicate_seqs_and_duplicate_result_rows() {
    let mut trace = Trace::default();
    // Same (run, test, logical_seq=0) repeated with distinct payloads.
    trace.events.push(Event {
        event_kind: "FIELD_READ".into(),
        vc_hash: 10,
        payload_i64: 100,
        ..base_ev("r1", "t", 0)
    });
    trace.events.push(Event {
        event_kind: "FIELD_READ".into(),
        vc_hash: 10,
        payload_i64: 200,
        ..base_ev("r1", "t", 0)
    });
    // Reversed order in r2: both snapshot and reference use stable sort.
    trace.events.push(Event {
        event_kind: "FIELD_READ".into(),
        vc_hash: 10,
        payload_i64: 200,
        ..base_ev("r2", "t", 0)
    });
    trace.events.push(Event {
        event_kind: "FIELD_READ".into(),
        vc_hash: 10,
        payload_i64: 100,
        ..base_ev("r2", "t", 0)
    });
    // Duplicate result lines for same (run, test).
    trace.results.push(TestResult {
        run_id: "r1".into(),
        test_id: "t".into(),
        passed: true,
    });
    trace.results.push(TestResult {
        run_id: "r1".into(),
        test_id: "t".into(),
        passed: false,
    });

    let d = assert_div_exact(&trace, "t", "r1", "r2");
    assert_eq!(d.kind, DivergenceKind::EventMismatch);
    assert_eq!(d.position, 0);
    assert_eq!(d.a.unwrap().payload_i64, 100);
    assert_eq!(d.b.unwrap().payload_i64, 200);

    let fs = assert_flake_exact(&trace);
    assert_eq!(fs.len(), 1);
    assert_eq!((fs[0].runs, fs[0].passes, fs[0].fails), (2, 1, 1));
    assert_eq!(fs[0].flip_rate.to_bits(), 1.0f64.to_bits());
}

// ---------------------------------------------------------------------------
// 4. Malformed trace handling & JSON escape decoding
// ---------------------------------------------------------------------------

#[test]
fn parse_jsonl_rejects_malformed_lines_with_exact_line_numbers() {
    let cases: [(&str, usize, &str); 11] = [
        ("not json", 1, "not a flat JSON object"),
        ("\n\n[1,2,3]\n", 3, "not a flat JSON object"),
        ("{\"run\":\"r\",\"test\":\"t\"", 1, "not a flat JSON object"),
        ("\"run\":\"r\",\"test\":\"t\"}", 1, "not a flat JSON object"),
        ("{\"test\":\"t\"}\n", 1, "missing \"run\""),
        (
            "{\"run\":\"r\",\"test\":\"t\"}\n\n{\"run\":\"r\"}\n",
            3,
            "missing \"test\"",
        ),
        (
            "{\"type\":\"result\",\"test\":\"t\",\"outcome\":\"pass\"}",
            1,
            "missing \"run\"",
        ),
        (
            "{\"type\":\"result\",\"run\":\"r\",\"outcome\":\"pass\"}",
            1,
            "missing \"test\"",
        ),
        (
            "{\"type\":\"result\",\"run\":\"r\",\"test\":\"t\"}",
            1,
            "missing \"outcome\"",
        ),
        (
            "{\"type\":\"result\",\"run\":\"r\",\"test\":\"t\",\"outcome\":\"PASS\"}",
            1,
            "unknown outcome",
        ),
        ("{\"run\":123,\"test\":\"t\"}", 1, "missing \"run\""),
    ];

    for (input, expected_line, expected_substr) in cases {
        let err = parse_jsonl(input).expect_err(&format!("should reject: {input:?}"));
        assert_eq!(err.line, expected_line, "line for {input:?}");
        assert!(
            err.message.contains(expected_substr),
            "expected {expected_substr:?} in {:?} for {input:?}",
            err.message
        );
        let disp = format!("{err}");
        assert!(disp.contains(&format!("JSONL line {expected_line}:")));
    }

    // Unterminated string or invalid escape on required field rejects.
    assert!(parse_jsonl("{\"run\":\"unclosed}").is_err());
    assert!(parse_jsonl("{\"run\":\"bad\\xescape\",\"test\":\"t\"}").is_err());
    assert!(parse_jsonl("{\"run\":\"bad\\u12\",\"test\":\"t\"}").is_err());
    assert!(parse_jsonl("{\"run\":\"bad\\uD800\",\"test\":\"t\"}").is_err());
}

#[test]
fn parse_jsonl_decodes_standard_escapes_and_handles_whitespace() {
    let line = "{ \"run\" : \"r\\\"\\\\\\/\\n\\t\\r\\u0041\\u00e9\" , \"test\" : \"com.x.T#m\" , \"thread\" : 7 , \"seq\" : 3 , \"kind\" : \"WAIT\" , \"object\" : 11 , \"field\" : 2 , \"loc\" : \"Foo.java:42\" , \"vc\" : 99 , \"payload\" : -123 }";
    let trace = parse_jsonl(line).expect("escaped valid JSONL");
    assert_eq!(trace.events.len(), 1);
    let e = &trace.events[0];
    assert_eq!(e.run_id, "r\"\\/\n\t\rAé");
    assert_eq!(e.test_id, "com.x.T#m");
    assert_eq!(e.thread_id, 7);
    assert_eq!(e.logical_seq, 3);
    assert_eq!(e.event_kind, "WAIT");
    assert_eq!(e.object_id, 11);
    assert_eq!(e.field_id, 2);
    assert_eq!(e.location_id, "Foo.java:42");
    assert_eq!(e.vc_hash, 99);
    assert_eq!(e.payload_i64, -123);
}

#[test]
#[ignore = "known gap: parse_jsonl uses get_i64 for \"seq\" so logical_seq > i64::MAX (e.g. u64::MAX=18446744073709551615) silently becomes 9223372036854775807 instead of round-tripping as u64"]
fn known_gap_parse_jsonl_logical_seq_above_i64_max() {
    let mut trace = Trace::default();
    trace.events.push(Event {
        vc_hash: u64::MAX,
        ..base_ev("r1", "t1", u64::MAX)
    });
    let parsed = parse_jsonl(&to_jsonl(&trace)).expect("parse u64::MAX seq");
    assert_eq!(
        parsed.events[0].logical_seq,
        u64::MAX,
        "logical_seq must preserve full u64 range like vc_hash does"
    );
}

#[test]
#[ignore = "known gap: parse_jsonl accepts negative \"seq\":-5 and wraps via `as u64` to 18446744073709551611 instead of returning LoadError"]
fn known_gap_parse_jsonl_rejects_negative_logical_seq() {
    let res = parse_jsonl("{\"run\":\"r1\",\"test\":\"t1\",\"seq\":-5}");
    assert!(
        res.is_err(),
        "negative logical_seq must be rejected, got {res:?}"
    );
}

#[test]
fn parse_jsonl_escaped_key_inside_string_value_does_not_hijack_field() {
    let line = "{\"loc\":\"\\\"seq\\\":99\",\"run\":\"r1\",\"test\":\"t1\",\"seq\":1}";
    let parsed = parse_jsonl(line).expect("valid JSONL line");
    assert_eq!(parsed.events[0].location_id, "\"seq\":99");
    assert_eq!(
        parsed.events[0].logical_seq, 1,
        "escaped key pattern inside loc string must not override the real seq field"
    );
}

#[test]
#[ignore = "known gap: parse_jsonl silently defaults malformed non-required numeric fields (e.g. vc:-1, vc:u64::MAX+1, seq:\"oops\") to 0 instead of returning LoadError"]
fn known_gap_parse_jsonl_rejects_malformed_optional_numeric_fields() {
    for line in [
        "{\"run\":\"r1\",\"test\":\"t1\",\"vc\":-1}",
        "{\"run\":\"r1\",\"test\":\"t1\",\"vc\":18446744073709551616}",
        "{\"run\":\"r1\",\"test\":\"t1\",\"seq\":\"oops\"}",
    ] {
        let res = parse_jsonl(line);
        assert!(
            res.is_err(),
            "malformed numeric field must return LoadError for {line}, got {res:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// 5. Large-ID / timestamp / high-cardinality boundary cases
// ---------------------------------------------------------------------------

#[test]
fn extreme_integer_and_vc_hash_boundaries_stay_exact() {
    let two_53_plus_1 = (1u64 << 53) + 1;
    let i64_max_plus_1 = i64::MAX as u64 + 1;
    let boundary_events = vec![
        Event {
            thread_id: i64::MIN,
            event_kind: "TIME_READ".into(),
            object_id: i64::MIN,
            field_id: i64::MIN,
            location_id: "Clock.java:1".into(),
            vc_hash: 0,
            payload_i64: i64::MIN,
            ..base_ev("r1", "t_boundary", 0)
        },
        Event {
            thread_id: -1,
            event_kind: "RANDOM_DRAW".into(),
            object_id: -1,
            field_id: -1,
            location_id: "Rng.java:2".into(),
            vc_hash: two_53_plus_1,
            payload_i64: -1,
            ..base_ev("r1", "t_boundary", 1)
        },
        Event {
            thread_id: 0,
            event_kind: "FIELD_WRITE".into(),
            object_id: 0,
            field_id: 0,
            location_id: "Obj.java:3".into(),
            vc_hash: i64::MAX as u64,
            payload_i64: (1i64 << 53) + 1,
            ..base_ev("r1", "t_boundary", two_53_plus_1)
        },
        Event {
            thread_id: i64::MAX,
            event_kind: "MONITOR_ENTER".into(),
            object_id: i64::MAX,
            field_id: i64::MAX,
            location_id: "Lock.java:4".into(),
            vc_hash: i64_max_plus_1,
            payload_i64: i64::MAX,
            ..base_ev("r1", "t_boundary", i64::MAX as u64 - 1)
        },
        Event {
            thread_id: i64::MAX,
            event_kind: "MONITOR_EXIT".into(),
            object_id: i64::MAX,
            field_id: i64::MAX,
            location_id: "Lock.java:5".into(),
            vc_hash: u64::MAX - 1,
            payload_i64: i64::MAX - 1,
            ..base_ev("r1", "t_boundary", i64::MAX as u64)
        },
    ];

    let mut trace = Trace {
        events: boundary_events.clone(),
        results: vec![],
    };
    // JSONL round-trip must preserve every bit up to logical_seq == i64::MAX and vc_hash == u64::MAX - 1.
    let parsed = parse_jsonl(&to_jsonl(&trace)).expect("boundary JSONL round-trip");
    assert_eq!(parsed, trace);

    // Clone to r2 and flip vc_hash by 1 ULP near u64::MAX (indistinguishable in f64!).
    clone_run_stream(&mut trace, "r1", "r2");
    let last_r2 = trace
        .events
        .iter_mut()
        .find(|e| e.run_id == "r2" && e.logical_seq == i64::MAX as u64)
        .unwrap();
    last_r2.vc_hash = u64::MAX;

    let d = assert_div_exact(&trace, "t_boundary", "r1", "r2");
    assert_eq!(d.kind, DivergenceKind::EventMismatch);
    assert_eq!(d.position, 4);
    assert_eq!(d.a.as_ref().unwrap().vc_hash, u64::MAX - 1);
    assert_eq!(d.b.as_ref().unwrap().vc_hash, u64::MAX);
    assert_summary_eq_event(d.a.as_ref().unwrap(), &boundary_events[4]);

    // Also confirm TraceSnapshot handles logical_seq == u64::MAX directly (bypassing parse_jsonl).
    let mut direct = Trace::default();
    direct.events.push(Event {
        event_kind: "WAIT".into(),
        location_id: "A:1".into(),
        vc_hash: 1,
        payload_i64: 1,
        ..base_ev("r1", "t", u64::MAX - 1)
    });
    direct.events.push(Event {
        event_kind: "NOTIFY".into(),
        location_id: "A:2".into(),
        vc_hash: 2,
        payload_i64: 2,
        ..base_ev("r1", "t", u64::MAX)
    });
    direct.events.push(Event {
        event_kind: "WAIT".into(),
        location_id: "A:1".into(),
        vc_hash: 1,
        payload_i64: 1,
        ..base_ev("r2", "t", u64::MAX - 1)
    });
    direct.events.push(Event {
        event_kind: "NOTIFY".into(),
        location_id: "A:2".into(),
        vc_hash: 2,
        payload_i64: 3,
        ..base_ev("r2", "t", u64::MAX)
    });
    let snap = TraceSnapshot::from_trace(&direct);
    assert_stream_ranges_valid(&direct, &snap);
    let dd = assert_div_exact(&direct, "t", "r1", "r2");
    assert_eq!(dd.kind, DivergenceKind::EventMismatch);
    assert_eq!(dd.position, 1);
    assert_eq!(dd.a.unwrap().seq, u64::MAX);
    assert_eq!(dd.b.unwrap().seq, u64::MAX);
}

#[test]
fn high_cardinality_streams_binary_search_and_out_of_range_codes() {
    let trace = synthetic_trace(25, 20, 4, 2026);
    let snap = TraceSnapshot::from_trace(&trace);
    assert_stream_ranges_valid(&trace, &snap);
    assert_eq!(snap.stream_ranges.len(), 25 * 20);

    for r in 0..25 {
        let run_id = format!("run-{r}");
        let rc = snap.run_code_of(&run_id).unwrap();
        for t in 0..20 {
            let test_id = format!("com.xray.Fixture{t}#test_{t}");
            let tc = snap.test_code_of(&test_id).unwrap();
            let (s, e) = snap.stream_range(rc, tc).unwrap();
            assert_eq!(e - s, 4);
            assert_eq!(snap.run_rows(rc, tc), snap.order[s..e]);
        }
    }
    assert_eq!(snap.stream_range(u32::MAX, u32::MAX), None);
    assert!(snap.run_rows(u32::MAX, u32::MAX).is_empty());
    assert_flake_exact(&trace);
}

// ---------------------------------------------------------------------------
// 6. Schedule-mutation kill-matrix invariants (Slice 1 APIs)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ScheduleMutant {
    NoOpClone,
    SwapThreadOrder,
    ShiftVirtualClock,
    PerturbRandomDraw,
    InsertDelayWait,
    DropFinalEvent,
}

fn apply_schedule_mutant(
    base: &[Event],
    mutant_run: &str,
    test_id: &str,
    mutant: ScheduleMutant,
) -> (Vec<Event>, DivergenceKind, usize) {
    let mut out: Vec<Event> = base
        .iter()
        .filter(|e| e.test_id == test_id)
        .cloned()
        .map(|mut e| {
            e.run_id = mutant_run.to_string();
            e
        })
        .collect();
    out.sort_by_key(|e| e.logical_seq);

    match mutant {
        ScheduleMutant::NoOpClone => {
            let n = out.len();
            (out, DivergenceKind::Identical, n)
        }
        ScheduleMutant::SwapThreadOrder => {
            let pos = 2;
            out.swap(pos, pos + 1);
            // Re-number logical_seq to reflect the new interleaving order.
            out[pos].logical_seq = pos as u64;
            out[pos + 1].logical_seq = (pos + 1) as u64;
            (out, DivergenceKind::EventMismatch, pos)
        }
        ScheduleMutant::ShiftVirtualClock => {
            let pos = 4;
            out[pos].event_kind = "TIME_READ".to_string();
            out[pos].payload_i64 = out[pos].payload_i64.wrapping_add(1_000_000);
            (out, DivergenceKind::EventMismatch, pos)
        }
        ScheduleMutant::PerturbRandomDraw => {
            let pos = 6;
            out[pos].event_kind = "RANDOM_DRAW".to_string();
            out[pos].payload_i64 ^= 0x55AA;
            (out, DivergenceKind::EventMismatch, pos)
        }
        ScheduleMutant::InsertDelayWait => {
            let pos = 1;
            let inserted = Event {
                thread_id: 0,
                event_kind: "WAIT".into(),
                object_id: 99,
                field_id: 0,
                location_id: "Scheduler.java:1".into(),
                vc_hash: 0xCAFE,
                payload_i64: 50,
                ..base_ev(mutant_run, test_id, pos as u64)
            };
            for e in out.iter_mut().skip(pos) {
                e.logical_seq += 1;
            }
            out.insert(pos, inserted);
            (out, DivergenceKind::EventMismatch, pos)
        }
        ScheduleMutant::DropFinalEvent => {
            out.pop();
            let n = out.len();
            (out, DivergenceKind::LengthMismatch, n)
        }
    }
}

fn evaluate_kill_matrix(
    trace: &Trace,
    tests: &[String],
    mutants: &[(String, ScheduleMutant)],
) -> Vec<(String, String, DivergenceKind, usize)> {
    let snap = TraceSnapshot::from_trace(trace);
    let mut matrix = Vec::with_capacity(tests.len() * mutants.len());
    for t in tests {
        for (m_run, _) in mutants {
            let frame = first_divergence(&snap, t, "baseline", m_run);
            let oracle = reference_first_divergence(trace, t, "baseline", m_run);
            assert_eq!(frame, oracle, "kill-matrix oracle parity for {t}/{m_run}");
            matrix.push((m_run.clone(), t.clone(), frame.kind, frame.position));
        }
    }
    matrix
}

#[test]
fn schedule_mutation_kill_matrix_is_exact_and_stable_across_replays() {
    let build = |seed: u64| {
        let base_src = synthetic_trace(1, 3, 12, seed);
        let tests: Vec<String> = (0..3)
            .map(|t| format!("com.xray.Fixture{t}#test_{t}"))
            .collect();
        let mut trace = Trace::default();
        for mut e in base_src.events {
            e.run_id = "baseline".to_string();
            trace.events.push(e);
        }
        let mutants = vec![
            ("m_noop".to_string(), ScheduleMutant::NoOpClone),
            ("m_swap".to_string(), ScheduleMutant::SwapThreadOrder),
            ("m_clock".to_string(), ScheduleMutant::ShiftVirtualClock),
            ("m_rng".to_string(), ScheduleMutant::PerturbRandomDraw),
            ("m_delay".to_string(), ScheduleMutant::InsertDelayWait),
            ("m_drop".to_string(), ScheduleMutant::DropFinalEvent),
        ];
        // Ensure baseline has distinct events at positions 2 and 3 for every test.
        for t in &tests {
            let mut idxs: Vec<usize> = trace
                .events
                .iter()
                .enumerate()
                .filter(|(_, e)| e.run_id == "baseline" && &e.test_id == t)
                .map(|(i, _)| i)
                .collect();
            idxs.sort_by_key(|&i| trace.events[i].logical_seq);
            trace.events[idxs[2]].thread_id = 0;
            trace.events[idxs[3]].thread_id = 1;
        }
        let base_snapshot = trace.events.clone();
        let mut expected = Vec::new();
        for t in &tests {
            for (m_run, kind) in &mutants {
                let (mutated, exp_kind, exp_pos) =
                    apply_schedule_mutant(&base_snapshot, m_run, t, *kind);
                trace.events.extend(mutated);
                trace.results.push(TestResult {
                    run_id: m_run.clone(),
                    test_id: t.clone(),
                    passed: exp_kind == DivergenceKind::Identical,
                });
                expected.push((m_run.clone(), t.clone(), exp_kind, exp_pos));
            }
            trace.results.push(TestResult {
                run_id: "baseline".to_string(),
                test_id: t.clone(),
                passed: true,
            });
        }
        (trace, tests, mutants, expected)
    };

    let (t1, tests, mutants, expected) = build(20261221);
    let (t2, _, _, _) = build(20261221);
    assert_eq!(to_jsonl(&t1), to_jsonl(&t2));

    let km1 = evaluate_kill_matrix(&t1, &tests, &mutants);
    let km2 = evaluate_kill_matrix(&t2, &tests, &mutants);
    let t_rt = parse_jsonl(&to_jsonl(&t1)).expect("kill matrix JSONL round-trip");
    let km_rt = evaluate_kill_matrix(&t_rt, &tests, &mutants);

    assert_eq!(km1, expected);
    assert_eq!(km1, km2);
    assert_eq!(km1, km_rt);

    // Every test has 2 passes (baseline + m_noop) and 5 kills -> flip_rate = 4/7.
    let stats = assert_flake_exact(&t1);
    assert_eq!(stats.len(), 3);
    for s in stats {
        assert_eq!((s.runs, s.passes, s.fails), (7, 2, 5));
        assert!(s.flaky);
        assert_eq!(s.flip_rate.to_bits(), (4.0f64 / 7.0).to_bits());
    }
}
