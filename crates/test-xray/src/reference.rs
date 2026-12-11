//! Naive reference implementations — the correctness oracles.
//!
//! Written independently of the frame path in [`crate::analyze`]:
//! row structs, `HashMap` grouping, iterator zips, no columns, no
//! dictionaries, no shared helper code. They are deliberately the
//! obvious, slow, obviously-correct versions. Every exact-equality
//! gate in this crate compares the frame path against these; if the
//! two ever disagree, the frame path is presumed wrong until proven
//! otherwise.

use crate::analyze::{Divergence, DivergenceKind, EventSummary, FlakeStat};
use crate::{Event, Trace};
use std::collections::HashMap;

fn events_of<'a>(trace: &'a Trace, run_id: &str, test_id: &str) -> Vec<&'a Event> {
    let mut evs: Vec<&Event> = trace
        .events
        .iter()
        .filter(|e| e.run_id == run_id && e.test_id == test_id)
        .collect();
    evs.sort_by_key(|e| e.logical_seq);
    evs
}

fn summary(e: &Event) -> EventSummary {
    EventSummary {
        seq: e.logical_seq,
        thread_id: e.thread_id,
        kind: e.event_kind.clone(),
        object_id: e.object_id,
        field_id: e.field_id,
        loc: e.location_id.clone(),
        vc_hash: e.vc_hash,
        payload_i64: e.payload_i64,
    }
}

fn same_event(a: &Event, b: &Event) -> bool {
    a.logical_seq == b.logical_seq
        && a.thread_id == b.thread_id
        && a.event_kind == b.event_kind
        && a.object_id == b.object_id
        && a.field_id == b.field_id
        && a.location_id == b.location_id
        && a.vc_hash == b.vc_hash
        && a.payload_i64 == b.payload_i64
}

/// Naive first-divergence: collect both runs' events into vectors,
/// sort, zip, compare field by field.
pub fn reference_first_divergence(
    trace: &Trace,
    test_id: &str,
    run_a: &str,
    run_b: &str,
) -> Divergence {
    let a = events_of(trace, run_a, test_id);
    let b = events_of(trace, run_b, test_id);
    let n = a.len().min(b.len());
    for pos in 0..n {
        if !same_event(a[pos], b[pos]) {
            return Divergence {
                kind: DivergenceKind::EventMismatch,
                position: pos,
                a: Some(summary(a[pos])),
                b: Some(summary(b[pos])),
            };
        }
    }
    if a.len() == b.len() {
        Divergence {
            kind: DivergenceKind::Identical,
            position: n,
            a: None,
            b: None,
        }
    } else if a.len() > b.len() {
        Divergence {
            kind: DivergenceKind::LengthMismatch,
            position: n,
            a: Some(summary(a[n])),
            b: None,
        }
    } else {
        Divergence {
            kind: DivergenceKind::LengthMismatch,
            position: n,
            a: None,
            b: Some(summary(b[n])),
        }
    }
}

/// Naive flake statistics: HashMap keyed by test name string.
pub fn reference_flake_stats(trace: &Trace) -> Vec<FlakeStat> {
    let mut map: HashMap<&str, (u64, u64)> = HashMap::new();
    for r in &trace.results {
        let entry = map.entry(r.test_id.as_str()).or_insert((0, 0));
        if r.passed {
            entry.0 += 1;
        } else {
            entry.1 += 1;
        }
    }
    let mut out: Vec<FlakeStat> = map
        .into_iter()
        .map(|(test_id, (passes, fails))| {
            let runs = passes + fails;
            let flaky = passes > 0 && fails > 0;
            let flip_rate = if flaky {
                2.0 * passes.min(fails) as f64 / runs as f64
            } else {
                0.0
            };
            FlakeStat {
                test_id: test_id.to_string(),
                runs,
                passes,
                fails,
                flaky,
                flip_rate,
            }
        })
        .collect();
    out.sort_by(|a, b| a.test_id.cmp(&b.test_id));
    out
}
