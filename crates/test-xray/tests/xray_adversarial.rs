//! Aggressive adversarial tests for `rulite-test-xray`.
//!
//! Complements `tests/gates.rs` and `tests/xray_adversarial_tests.rs` without
//! duplicating them, focusing on:
//! 1. Strict flat-JSONL parsing & corruption/hijack resistance (nested objects
//!    and arrays, duplicate keys, multiple objects per line, trailing/missing
//!    commas, control characters, `\u+041`, UTF-16 surrogate pairs, `\b`/`\f`,
//!    leading zeros, non-string optional/type fields, deep-nesting DoS, bit-flip
//!    and truncation fuzzing, escaped keys).
//! 2. Deterministic replay across seeds `0`, `u64::MAX`, and extreme shapes
//!    plus multi-threaded parallel snapshot/query determinism.
//! 3. Adversarial interleaving schedules: 0/1/many threads, empty/large streams,
//!    panic/poison-truncated mid-critical-section runs, deadlock/livelock
//!    cycles, and deeply nested re-entrant monitor critical sections.
//! 4. `plant_divergence` overflow safety (`i64::MAX`) and multi-seed PRNG
//!    schedule mutation fuzzing with bit-exact differential parity against
//!    `reference::reference_first_divergence` and `reference_flake_stats`.
//! 5. Flaky-test classifier precision/recall on synthetic deterministic vs
//!    truly-flaky workloads (0-run, 1-run, balanced, skewed, all-pass,
//!    all-fail, duplicate results).

use rulite_test_xray::analyze::{first_divergence, flake_stats, DivergenceKind, FlakeStat};
use rulite_test_xray::gen::{
    clone_run_stream, plant_divergence, synthetic_trace, to_jsonl, SplitMix64, KINDS,
};
use rulite_test_xray::reference::{reference_first_divergence, reference_flake_stats};
use rulite_test_xray::{parse_jsonl, Event, TestResult, Trace, TraceSnapshot};
use std::collections::HashSet;

#[allow(clippy::too_many_arguments)]
fn ev(
    run_id: &str,
    test_id: &str,
    thread_id: i64,
    seq: u64,
    kind: &str,
    obj: i64,
    field: i64,
    loc: &str,
    vc: u64,
    payload: i64,
) -> Event {
    Event {
        run_id: run_id.to_string(),
        test_id: test_id.to_string(),
        thread_id,
        logical_seq: seq,
        event_kind: kind.to_string(),
        object_id: obj,
        field_id: field,
        location_id: loc.to_string(),
        vc_hash: vc,
        payload_i64: payload,
    }
}

fn assert_flake_bit_exact(trace: &Trace) -> Vec<FlakeStat> {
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
            "flip_rate bits mismatch for {}",
            f.test_id
        );
    }
    frame
}

fn assert_div_parity(trace: &Trace, test: &str, a: &str, b: &str) {
    let snap = TraceSnapshot::from_trace(trace);
    let frame = first_divergence(&snap, test, a, b);
    let oracle = reference_first_divergence(trace, test, a, b);
    assert_eq!(frame, oracle, "parity mismatch on {test} ({a} vs {b})");
    // Reverse symmetry invariant.
    let frame_rev = first_divergence(&snap, test, b, a);
    let oracle_rev = reference_first_divergence(trace, test, b, a);
    assert_eq!(frame_rev, oracle_rev);
    assert_eq!(frame_rev.kind, frame.kind);
    assert_eq!(frame_rev.position, frame.position);
    assert_eq!(frame_rev.a, frame.b);
    assert_eq!(frame_rev.b, frame.a);
}

// ---------------------------------------------------------------------------
// 1. Strict JSONL parser adversarial & corruption-resistance suite
// ---------------------------------------------------------------------------

#[test]
fn parse_jsonl_rejects_nested_objects_and_arrays_that_hijack_fields() {
    let cases = [
        // Nested object carrying hijacking seq/payload before real top-level fields.
        r#"{"run":"r1","test":"t1","meta":{"seq":999,"payload":42},"seq":1,"payload":7}"#,
        // Nested object spoofing a failing result line to drop a real event.
        r#"{"run":"r1","test":"t1","meta":{"type":"result","outcome":"fail"},"seq":1}"#,
        // Nested array containing an object with conflicting fields.
        r#"{"run":"r1","test":"t1","extra":[{"seq":99}],"seq":1}"#,
        // Empty nested object / array must still be rejected as non-flat.
        r#"{"run":"r1","test":"t1","meta":{}}"#,
        r#"{"run":"r1","test":"t1","tags":[]}"#,
        // Nested run/test overrides before real values.
        r#"{"meta":{"run":"fake","test":"fake"},"run":"real","test":"real"}"#,
    ];
    for (i, line) in cases.iter().enumerate() {
        let input = format!("{{\"run\":\"ok\",\"test\":\"t0\"}}\n{line}\n");
        let err =
            parse_jsonl(&input).expect_err(&format!("case {i} must reject non-flat JSONL: {line}"));
        assert_eq!(err.line, 2, "case {i} wrong line number");
    }
}

#[test]
fn parse_jsonl_rejects_structural_corruption_and_duplicate_keys() {
    let cases = [
        // Two objects concatenated on one line.
        r#"{"run":"r1","test":"t1"}{"run":"r2","test":"t2"}"#,
        // Missing comma between fields.
        r#"{"run":"r1""test":"t1"}"#,
        // Trailing comma before closing brace.
        r#"{"run":"r1","test":"t1",}"#,
        // Leading comma after opening brace.
        r#"{,"run":"r1","test":"t1"}"#,
        // Double comma.
        r#"{"run":"r1",,"test":"t1"}"#,
        // Trailing garbage inside outer braces.
        r#"{"run":"r1","test":"t1" garbage}"#,
        // Duplicate required and optional keys.
        r#"{"run":"r1","test":"t1","seq":1,"seq":2}"#,
        r#"{"run":"r1","run":"r2","test":"t1"}"#,
        r#"{"run":"r1","test":"t1","type":"result","type":"event","outcome":"pass"}"#,
        r#"{"run":"r1","test":"t1","extra":1,"extra":2}"#,
        // Bare identifier key.
        r#"{run:"r1","test":"t1"}"#,
        // Single-quoted string.
        r#"{'run':'r1',"test":"t1"}"#,
        // Empty line with lone brace or malformed extra scalar.
        r#"{"run":"r1","test":"t1","extra":tru}"#,
        r#"{"run":"r1","test":"t1","extra":1.}"#,
        r#"{"run":"r1","test":"t1","extra":1e}"#,
        r#"{"run":"r1","test":"t1","extra":01}"#,
    ];
    for (i, line) in cases.iter().enumerate() {
        let res = parse_jsonl(line);
        assert!(
            res.is_err(),
            "case {i} must reject malformed JSONL: {line}, got {res:?}"
        );
    }
}

#[test]
fn parse_jsonl_rejects_bad_optional_types_unknown_type_and_bad_escapes() {
    let bad_lines = [
        // Non-string optional fields must error, never coerce to "".
        r#"{"run":"r1","test":"t1","kind":123}"#,
        r#"{"run":"r1","test":"t1","loc":true}"#,
        r#"{"run":"r1","test":"t1","kind":null}"#,
        r#"{"run":"r1","test":"t1","loc":"bad\xescape"}"#,
        // Unknown or non-string record type must error, never masquerade as event.
        r#"{"run":"r1","test":"t1","type":123}"#,
        r#"{"run":"r1","test":"t1","type":"event"}"#,
        r#"{"run":"r1","test":"t1","type":null}"#,
        // Leading '+' accepted by u32::from_str_radix("+041", 16).
        r#"{"run":"r1","test":"t1","kind":"\u+041"}"#,
        r#"{"run":"r1","test":"t1","loc":"\u-041"}"#,
        // Leading zeros disallowed by RFC 8259.
        r#"{"run":"r1","test":"t1","seq":01}"#,
        r#"{"run":"r1","test":"t1","vc":00}"#,
        r#"{"run":"r1","test":"t1","payload":-01}"#,
        r#"{"run":"r1","test":"t1","thread":00}"#,
        // Negative zero rejected for unsigned fields.
        r#"{"run":"r1","test":"t1","seq":-0}"#,
        r#"{"run":"r1","test":"t1","vc":-0}"#,
        // Unpaired UTF-16 surrogates.
        r#"{"run":"r1","test":"t1","loc":"\uD83D"}"#,
        r#"{"run":"r1","test":"t1","loc":"\uD83D\u0041"}"#,
        r#"{"run":"r1","test":"t1","loc":"\uDE00"}"#,
        // Unescaped ASCII control characters (< 0x20).
        "{\"run\":\"r1\",\"test\":\"t1\",\"loc\":\"a\tb\"}",
        "{\"run\":\"r1\",\"test\":\"t1\",\"loc\":\"a\0b\"}",
        "{\"run\":\"r1\",\"test\":\"t1\",\"loc\":\"a\rb\"}",
        "{\"run\":\"r1\",\"test\":\"t1\",\"loc\":\"a\x1fb\"}",
        // UTF-8 BOM at line start is not a flat JSON object.
        "\u{FEFF}{\"run\":\"r1\",\"test\":\"t1\"}",
        // Non-ASCII whitespace inside object is rejected.
        "{\"run\"\u{00A0}:\"r1\",\"test\":\"t1\"}",
    ];
    for (i, line) in bad_lines.iter().enumerate() {
        let res = parse_jsonl(line);
        assert!(
            res.is_err(),
            "case {i} must reject invalid JSONL: {line:?}, got {res:?}"
        );
    }
}

#[test]
fn parse_jsonl_supports_valid_rfc8259_escapes_surrogates_unicode_and_extra_scalars() {
    let line = concat!(
        r#"{"r\u0075n":"r-\uD83D\uDE00","test":"t-\b\f\n\r\t\"\\\/","kind":"Tiếng Việt","#,
        r#""loc":"日本語.java:10","thread":0,"seq":0,"object":-0,"field":1,"vc":0,"payload":-0,"#,
        r#""extra_str":"ok","extra_num":-12.5e+2,"extra_bool":true,"extra_false":false,"extra_null":null}"#
    );
    let trace = parse_jsonl(line).expect("valid RFC 8259 flat JSONL");
    assert_eq!(trace.events.len(), 1);
    let e = &trace.events[0];
    assert_eq!(e.run_id, "r-😀");
    assert_eq!(e.test_id, "t-\u{0008}\u{000C}\n\r\t\"\\/");
    assert_eq!(e.event_kind, "Tiếng Việt");
    assert_eq!(e.location_id, "日本語.java:10");
    assert_eq!(e.object_id, 0);
    assert_eq!(e.payload_i64, 0);

    // Extra valid flat scalars are also accepted on result lines.
    let res_line = r#"{"type":"result","run":"r1","test":"t1","outcome":"pass","duration_ms":4.2}"#;
    let t2 = parse_jsonl(res_line).expect("valid result line with extra scalar");
    assert_eq!(t2.results.len(), 1);
    assert!(t2.results[0].passed);

    // Escaped key name matching a known field must still trigger duplicate detection.
    let dup_escaped = r#"{"run":"r1","r\u0075n":"r2","test":"t1"}"#;
    assert!(parse_jsonl(dup_escaped).is_err());

    // Valid empty strings for run/test/kind/loc round-trip cleanly through snapshot.
    let empty_ids = r#"{"run":"","test":"","kind":"","loc":"","seq":0}"#;
    let t3 = parse_jsonl(empty_ids).expect("empty string ids are valid JSON strings");
    let snap = TraceSnapshot::from_trace(&t3);
    assert_eq!(snap.run_code_of(""), Some(0));
    assert_eq!(snap.test_code_of(""), Some(0));
    assert_eq!(snap.run_rows(0, 0), vec![0]);
}

#[test]
fn parse_jsonl_rejects_deep_nesting_dos_and_handles_large_line() {
    // 50,000 nested braces must fail immediately without stack overflow.
    let depth = 50_000;
    let nested = format!(
        "{{\"run\":\"r1\",\"test\":\"t1\",\"x\":{}{}}}",
        "{".repeat(depth),
        "}".repeat(depth)
    );
    assert!(parse_jsonl(&nested).is_err());

    let deep_arr = format!(
        "{{\"run\":\"r1\",\"test\":\"t1\",\"x\":{}{}}}",
        "[".repeat(depth),
        "]".repeat(depth)
    );
    assert!(parse_jsonl(&deep_arr).is_err());

    // 1 MiB flat string value parses cleanly without quadratic blowup.
    let big_loc = "L".repeat(1_000_000);
    let line = format!("{{\"run\":\"r1\",\"test\":\"t1\",\"loc\":\"{big_loc}\",\"seq\":7}}");
    let parsed = parse_jsonl(&line).expect("1 MiB flat JSONL line");
    assert_eq!(parsed.events[0].location_id.len(), 1_000_000);
    assert_eq!(parsed.events[0].logical_seq, 7);
}

#[test]
fn parse_jsonl_corrupted_trace_fuzz_never_panics() {
    let base = to_jsonl(&synthetic_trace(2, 2, 5, 0xCAFE_BABE));
    let base_bytes = base.as_bytes();
    let mut rng = SplitMix64(0xBAD_5EED_0000_0001);

    // Truncated prefixes at various offsets.
    for step in 0..100 {
        let len = (rng.next_u64() as usize) % (base_bytes.len() + 1);
        if let Ok(s) = std::str::from_utf8(&base_bytes[..len]) {
            let _ = parse_jsonl(s);
        }
        // Single-byte corruptions across UTF-8 valid mutations.
        let mut buf = base_bytes.to_vec();
        if !buf.is_empty() {
            let idx = (rng.next_u64() as usize) % buf.len();
            let repl = *b"{}[]\"\\:,\09-\n";
            let repl = repl[(step + (rng.next_u64() as usize)) % repl.len()];
            buf[idx] = repl;
            if let Ok(s) = std::str::from_utf8(&buf) {
                let _ = parse_jsonl(s);
            }
        }
    }

    // Random ASCII-ish fuzz lines.
    let alphabet = br#"{}[]:,"'\0123456789-+.eEtfnrualsbxyz \t\r\n"#;
    for _ in 0..500 {
        let len = (rng.next_u64() as usize) % 96;
        let mut line = String::with_capacity(len);
        for _ in 0..len {
            let b = alphabet[(rng.next_u64() as usize) % alphabet.len()];
            line.push(b as char);
        }
        let _ = parse_jsonl(&line);
    }
}

// ---------------------------------------------------------------------------
// 2. Deterministic replay across extreme seeds & multi-threaded read safety
// ---------------------------------------------------------------------------

#[test]
fn extreme_seeds_and_multithreaded_snapshot_queries_are_deterministic() {
    for seed in [0u64, 1, u64::MAX - 1, u64::MAX] {
        let t1 = synthetic_trace(6, 5, 16, seed);
        let t2 = synthetic_trace(6, 5, 16, seed);
        assert_eq!(to_jsonl(&t1), to_jsonl(&t2));
        let snap = TraceSnapshot::from_trace(&t1);
        let expected_flake = assert_flake_bit_exact(&t1);
        let expected_div = first_divergence(&snap, "com.xray.Fixture0#test_0", "run-0", "run-1");
        assert_eq!(
            expected_div,
            reference_first_divergence(&t1, "com.xray.Fixture0#test_0", "run-0", "run-1")
        );

        // Concurrent read-only queries across 8 threads must produce bit-identical outputs.
        std::thread::scope(|s| {
            let handles: Vec<_> = (0..8)
                .map(|_| {
                    s.spawn(|| {
                        let d =
                            first_divergence(&snap, "com.xray.Fixture0#test_0", "run-0", "run-1");
                        let f = flake_stats(&snap);
                        (d, f)
                    })
                })
                .collect();
            for h in handles {
                let (d, f) = h.join().expect("thread must not panic");
                assert_eq!(d, expected_div);
                assert_eq!(f.len(), expected_flake.len());
                for (a, b) in f.iter().zip(expected_flake.iter()) {
                    assert_eq!(a.test_id, b.test_id);
                    assert_eq!(a.flip_rate.to_bits(), b.flip_rate.to_bits());
                }
            }
        });
    }
}

// ---------------------------------------------------------------------------
// 3. Adversarial interleavings: 0/1/many threads, deadlock/livelock, nested
//    critical sections, and poison/panic mid-schedule truncation
// ---------------------------------------------------------------------------

#[test]
fn adversarial_interleaving_schedules_match_oracle() {
    let mut trace = Trace::default();

    // (a) 0-thread-style empty stream (results only) vs 1-thread vs 32-thread burst.
    trace.results.push(TestResult {
        run_id: "empty_run".into(),
        test_id: "t_empty".into(),
        passed: true,
    });
    assert_div_parity(&trace, "t_empty", "empty_run", "other_empty");

    // (b) 32-thread deeply nested re-entrant critical sections (depth 8 per thread).
    let mut seq = 0u64;
    for tid in 0..32i64 {
        for depth in 0..8i64 {
            trace.events.push(ev(
                "nested_ok",
                "t_nested",
                tid,
                seq,
                "MONITOR_ENTER",
                100 + depth,
                0,
                "Lock.java:10",
                seq.wrapping_mul(0x9E37_79B9_7F4A_7C15),
                depth + 1,
            ));
            seq += 1;
        }
        for depth in (0..8i64).rev() {
            trace.events.push(ev(
                "nested_ok",
                "t_nested",
                tid,
                seq,
                "MONITOR_EXIT",
                100 + depth,
                0,
                "Lock.java:20",
                seq.wrapping_mul(0x9E37_79B9_7F4A_7C15),
                depth,
            ));
            seq += 1;
        }
    }
    clone_run_stream(&mut trace, "nested_ok", "nested_poisoned");
    // Simulate mid-critical-section panic/poison: truncate inside thread 17's nested locks.
    let cutoff = 17 * 16 + 5;
    trace
        .events
        .retain(|e| !(e.run_id == "nested_poisoned" && e.logical_seq >= cutoff));
    trace.results.push(TestResult {
        run_id: "nested_ok".into(),
        test_id: "t_nested".into(),
        passed: true,
    });
    trace.results.push(TestResult {
        run_id: "nested_poisoned".into(),
        test_id: "t_nested".into(),
        passed: false,
    });

    assert_div_parity(&trace, "t_nested", "nested_ok", "nested_poisoned");
    let d_poison = first_divergence(
        &TraceSnapshot::from_trace(&trace),
        "t_nested",
        "nested_ok",
        "nested_poisoned",
    );
    assert_eq!(d_poison.kind, DivergenceKind::LengthMismatch);
    assert_eq!(d_poison.position, cutoff as usize);
    assert!(d_poison.a.is_some() && d_poison.b.is_none());

    // (c) Deadlock cycle: T1 holds lock 1 waits on lock 2; T2 holds lock 2 waits on lock 1.
    let cycle_base = vec![
        ev(
            "dl_a",
            "t_deadlock",
            1,
            0,
            "MONITOR_ENTER",
            1,
            0,
            "A:1",
            11,
            1,
        ),
        ev(
            "dl_a",
            "t_deadlock",
            2,
            1,
            "MONITOR_ENTER",
            2,
            0,
            "B:1",
            12,
            1,
        ),
        ev("dl_a", "t_deadlock", 1, 2, "WAIT", 2, 0, "A:2", 13, 0),
        ev("dl_a", "t_deadlock", 2, 3, "WAIT", 1, 0, "B:2", 14, 0),
    ];
    let cycle_flipped = vec![
        ev(
            "dl_b",
            "t_deadlock",
            1,
            0,
            "MONITOR_ENTER",
            1,
            0,
            "A:1",
            11,
            1,
        ),
        ev(
            "dl_b",
            "t_deadlock",
            2,
            1,
            "MONITOR_ENTER",
            2,
            0,
            "B:1",
            12,
            1,
        ),
        ev("dl_b", "t_deadlock", 2, 2, "WAIT", 1, 0, "B:2", 15, 0),
        ev("dl_b", "t_deadlock", 1, 3, "WAIT", 2, 0, "A:2", 16, 0),
    ];
    trace.events.extend(cycle_base);
    trace.events.extend(cycle_flipped);
    assert_div_parity(&trace, "t_deadlock", "dl_a", "dl_b");
    let d_dl = first_divergence(
        &TraceSnapshot::from_trace(&trace),
        "t_deadlock",
        "dl_a",
        "dl_b",
    );
    assert_eq!(d_dl.kind, DivergenceKind::EventMismatch);
    assert_eq!(d_dl.position, 2);

    // (d) Livelock spin: 2,000 alternating WAIT/NOTIFY events, diverging at step 1,999.
    for s in 0..2000u64 {
        let tid = (s % 2) as i64;
        let kind = if s % 2 == 0 { "WAIT" } else { "NOTIFY" };
        trace
            .events
            .push(ev("ll_a", "t_live", tid, s, kind, 7, 0, "Spin:1", s, 0));
        trace.events.push(ev(
            "ll_b",
            "t_live",
            tid,
            s,
            kind,
            7,
            0,
            "Spin:1",
            s,
            if s == 1999 { 1 } else { 0 },
        ));
    }
    assert_div_parity(&trace, "t_live", "ll_a", "ll_b");
    let d_ll = first_divergence(&TraceSnapshot::from_trace(&trace), "t_live", "ll_a", "ll_b");
    assert_eq!(d_ll.kind, DivergenceKind::EventMismatch);
    assert_eq!(d_ll.position, 1999);

    assert_flake_bit_exact(&trace);
}

// ---------------------------------------------------------------------------
// 4. plant_divergence overflow safety & multi-seed schedule mutation fuzzing
// ---------------------------------------------------------------------------

#[test]
fn plant_divergence_wraps_cleanly_at_i64_max() {
    let mut trace = Trace::default();
    trace.events.push(ev(
        "r0",
        "t0",
        0,
        0,
        "FIELD_WRITE",
        1,
        1,
        "A:1",
        1,
        i64::MAX,
    ));
    clone_run_stream(&mut trace, "r0", "r1");
    // Previously panicked in debug mode with `attempt to add with overflow`.
    plant_divergence(&mut trace, "r1", "t0", 0);
    assert_div_parity(&trace, "t0", "r0", "r1");
    let d = first_divergence(&TraceSnapshot::from_trace(&trace), "t0", "r0", "r1");
    assert_eq!(d.kind, DivergenceKind::EventMismatch);
    assert_eq!(d.position, 0);
    assert_eq!(d.a.unwrap().payload_i64, i64::MAX);
    assert_eq!(d.b.unwrap().payload_i64, i64::MIN);
}

#[test]
fn multiseed_schedule_mutation_fuzz_matches_reference_oracle() {
    for seed in [0u64, 1, 7, 42, 0x1337_C0DE, u64::MAX] {
        let mut rng = SplitMix64(seed);
        let n_runs = 2 + (rng.next_u64() as usize % 5);
        let n_tests = 2 + (rng.next_u64() as usize % 5);
        let ept = 4 + (rng.next_u64() as usize % 12);
        let mut trace = synthetic_trace(n_runs, n_tests, ept, seed);
        clone_run_stream(&mut trace, "run-0", "run-fuzz");

        // Apply 1..=8 random mutations to run-fuzz.
        let mut_count = 1 + (rng.next_u64() as usize % 8);
        for _ in 0..mut_count {
            let fuzz_idxs: Vec<usize> = trace
                .events
                .iter()
                .enumerate()
                .filter(|(_, e)| e.run_id == "run-fuzz")
                .map(|(i, _)| i)
                .collect();
            if fuzz_idxs.is_empty() {
                break;
            }
            let pick = fuzz_idxs[(rng.next_u64() as usize) % fuzz_idxs.len()];
            match rng.next_u64() % 7 {
                0 => trace.events[pick].thread_id = rng.next_u64() as i64,
                1 => {
                    trace.events[pick].event_kind =
                        KINDS[(rng.next_u64() as usize) % KINDS.len()].to_string();
                }
                2 => trace.events[pick].object_id = rng.next_u64() as i64,
                3 => trace.events[pick].field_id = rng.next_u64() as i64,
                4 => trace.events[pick].vc_hash ^= 1u64 << (rng.next_u64() % 64),
                5 => trace.events[pick].payload_i64 = rng.next_u64() as i64,
                _ => {
                    trace.events.swap_remove(pick);
                }
            }
        }

        // Global Fisher-Yates shuffle of events and results.
        for i in (1..trace.events.len()).rev() {
            let j = (rng.next_u64() as usize) % (i + 1);
            trace.events.swap(i, j);
        }
        for i in (1..trace.results.len()).rev() {
            let j = (rng.next_u64() as usize) % (i + 1);
            trace.results.swap(i, j);
        }

        let snap = TraceSnapshot::from_trace(&trace);
        for t in 0..n_tests {
            let test_id = format!("com.xray.Fixture{t}#test_{t}");
            let d = first_divergence(&snap, &test_id, "run-0", "run-fuzz");
            assert_eq!(
                d,
                reference_first_divergence(&trace, &test_id, "run-0", "run-fuzz")
            );
            let d_self = first_divergence(&snap, &test_id, "run-0", "run-0");
            assert_eq!(d_self.kind, DivergenceKind::Identical);
        }
        assert_flake_bit_exact(&trace);
    }
}

// ---------------------------------------------------------------------------
// 5. Flaky-test classifier precision/recall on synthetic ground truth
// ---------------------------------------------------------------------------

#[test]
fn flaky_classifier_achieves_perfect_precision_and_recall_on_synthetic_suite() {
    let mut trace = Trace::default();
    let mut truth_flaky = HashSet::new();

    // 20 always-pass tests, 20 always-fail tests, 10 single-run tests (deterministic ground truth).
    for i in 0..20 {
        let p_id = format!("det.pass.{i}");
        let f_id = format!("det.fail.{i}");
        for r in 0..50 {
            trace.results.push(TestResult {
                run_id: format!("r{r}"),
                test_id: p_id.clone(),
                passed: true,
            });
            trace.results.push(TestResult {
                run_id: format!("r{r}"),
                test_id: f_id.clone(),
                passed: false,
            });
        }
    }
    for i in 0..10 {
        trace.results.push(TestResult {
            run_id: "r0".into(),
            test_id: format!("det.single.{i}"),
            passed: i % 2 == 0,
        });
    }

    // 30 truly flaky tests: low-rate (1/50), rare (2/50), skewed (10/50), balanced (25/50).
    let fail_counts = [1usize, 2, 10, 25, 48, 49];
    for i in 0..30 {
        let id = format!("flaky.{i}");
        let fails = fail_counts[i % fail_counts.len()];
        truth_flaky.insert(id.clone());
        for r in 0..50 {
            trace.results.push(TestResult {
                run_id: format!("r{r}"),
                test_id: id.clone(),
                passed: r >= fails,
            });
        }
    }

    let stats = assert_flake_bit_exact(&trace);
    assert_eq!(stats.len(), 80);

    let (mut tp, mut fp, mut fn_count, mut tn) = (0usize, 0usize, 0usize, 0usize);
    for s in &stats {
        let expected = truth_flaky.contains(&s.test_id);
        match (s.flaky, expected) {
            (true, true) => {
                tp += 1;
                assert!(s.flip_rate > 0.0 && s.flip_rate <= 1.0);
            }
            (true, false) => fp += 1,
            (false, true) => fn_count += 1,
            (false, false) => {
                tn += 1;
                assert_eq!(s.flip_rate.to_bits(), 0.0f64.to_bits());
            }
        }
    }
    assert_eq!((tp, fp, fn_count, tn), (30, 0, 0, 50));
    // Verify exact flip_rate formulas on 1/50 (rare) and 25/50 (balanced).
    let rare = stats.iter().find(|s| s.test_id == "flaky.0").unwrap();
    assert_eq!(rare.flip_rate.to_bits(), (2.0f64 / 50.0).to_bits());
    let balanced = stats.iter().find(|s| s.test_id == "flaky.3").unwrap();
    assert_eq!(balanced.flip_rate.to_bits(), 1.0f64.to_bits());
}
