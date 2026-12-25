//! Deterministic synthetic trace generation (tests + bench).
//!
//! SplitMix64, fixed seeds — the same generator discipline as
//! rulite-columns. A generated trace is byte-identical on every
//! machine and every run, so gate failures reproduce exactly.

use crate::{Event, TestResult, Trace};

pub struct SplitMix64(pub u64);

impl SplitMix64 {
    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
}

pub const KINDS: [&str; 8] = [
    "FIELD_READ",
    "FIELD_WRITE",
    "MONITOR_ENTER",
    "MONITOR_EXIT",
    "WAIT",
    "NOTIFY",
    "TIME_READ",
    "RANDOM_DRAW",
];

/// A synthetic trace: `n_runs` runs, each executing `n_tests` tests
/// with `events_per_test` events per test. Test outcomes follow a
/// fixed pattern — test `t` fails in run `r` iff `(r + t) % 7 == 3`
/// — so with >= 7 runs some tests are flaky, some always pass, none
/// always fails. Event payloads are drawn per (run, test, seq) from
/// the seeded RNG, so two runs of the same test have *different*
/// payloads by default: callers wanting identical run pairs copy
/// one run's events onto another run id (see tests) or plant a
/// single divergence with [`plant_divergence`].
pub fn synthetic_trace(n_runs: usize, n_tests: usize, events_per_test: usize, seed: u64) -> Trace {
    let mut rng = SplitMix64(seed);
    let mut trace = Trace::default();
    for r in 0..n_runs {
        let run_id = format!("run-{r}");
        for t in 0..n_tests {
            let test_id = format!("com.xray.Fixture{t}#test_{t}");
            for s in 0..events_per_test {
                trace.events.push(Event {
                    run_id: run_id.clone(),
                    test_id: test_id.clone(),
                    thread_id: (rng.next_u64() % 4) as i64,
                    logical_seq: s as u64,
                    event_kind: KINDS[(rng.next_u64() % KINDS.len() as u64) as usize].to_string(),
                    object_id: (rng.next_u64() % 64) as i64,
                    field_id: (rng.next_u64() % 16) as i64,
                    location_id: format!("Fixture{t}.java:{}", 10 + (rng.next_u64() % 90)),
                    vc_hash: rng.next_u64(),
                    payload_i64: (rng.next_u64() % 1000) as i64,
                });
            }
            trace.results.push(TestResult {
                run_id: run_id.clone(),
                test_id,
                passed: (r + t) % 7 != 3,
            });
        }
    }
    trace
}

/// Rewrite the event stream of `target_run` as an exact copy of
/// `source_run`'s stream (same seq/kind/object/... — only the run
/// id differs). Returns the stream length.
pub fn clone_run_stream(trace: &mut Trace, source_run: &str, target_run: &str) -> usize {
    let src: Vec<Event> = trace
        .events
        .iter()
        .filter(|e| e.run_id == source_run)
        .cloned()
        .collect();
    trace.events.retain(|e| e.run_id != target_run);
    let n = src.len();
    for mut e in src {
        e.run_id = target_run.to_string();
        trace.events.push(e);
    }
    n
}

/// Plant exactly one divergence: change the payload of the event at
/// stream position `position` (logical_seq order) of the
/// (run, test) stream.
pub fn plant_divergence(trace: &mut Trace, run: &str, test: &str, position: usize) {
    let mut idxs: Vec<usize> = trace
        .events
        .iter()
        .enumerate()
        .filter(|(_, e)| e.run_id == run && e.test_id == test)
        .map(|(i, _)| i)
        .collect();
    idxs.sort_by_key(|&i| trace.events[i].logical_seq);
    let at = idxs[position];
    trace.events[at].payload_i64 = trace.events[at].payload_i64.wrapping_add(1);
}

/// Serialise a trace to the JSONL format [`crate::parse_jsonl`]
/// reads. Test names/locations used by the generator need no JSON
/// escaping (plain ASCII identifiers), so the writer is a plain
/// formatter — documented limitation, not a general JSON writer.
pub fn to_jsonl(trace: &Trace) -> String {
    let mut out = String::new();
    for e in &trace.events {
        out.push_str(&format!(
            "{{\"run\":\"{}\",\"test\":\"{}\",\"thread\":{},\"seq\":{},\"kind\":\"{}\",\"object\":{},\"field\":{},\"loc\":\"{}\",\"vc\":{},\"payload\":{}}}\n",
            e.run_id, e.test_id, e.thread_id, e.logical_seq, e.event_kind, e.object_id, e.field_id, e.location_id, e.vc_hash, e.payload_i64
        ));
    }
    for r in &trace.results {
        out.push_str(&format!(
            "{{\"type\":\"result\",\"run\":\"{}\",\"test\":\"{}\",\"outcome\":\"{}\"}}\n",
            r.run_id,
            r.test_id,
            if r.passed { "pass" } else { "fail" }
        ));
    }
    out
}
