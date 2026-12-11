//! Frame analyses — the X-Ray processor core (issue #100, Layer 3).
//!
//! Both analyses run as single passes over the snapshot's columns:
//! no row structs are materialised, string fields are compared as
//! dictionary codes, and grouping is group-by over dense codes (the
//! rulite-kernels single-pass pattern). Outputs are exact: counts
//! are integers, and `flip_rate` is a ratio of two integers computed
//! by one fixed formula (see [`FlakeStat`]) so the frame path and
//! the reference oracle produce bit-identical f64 values.

use crate::{EventSig, TraceSnapshot};

/// A decoded view of one event, used in divergence reports. Shared
/// as the OUTPUT type of both the frame path and the reference
/// oracle — the computations that produce it share no code.
#[derive(Clone, Debug, PartialEq)]
pub struct EventSummary {
    pub seq: u64,
    pub thread_id: i64,
    pub kind: String,
    pub object_id: i64,
    pub field_id: i64,
    pub loc: String,
    pub vc_hash: u64,
    pub payload_i64: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DivergenceKind {
    /// The two runs' event streams are identical.
    Identical,
    /// Both runs have an event at `position`, but they differ.
    EventMismatch,
    /// One run's stream is a strict prefix of the other's.
    LengthMismatch,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Divergence {
    pub kind: DivergenceKind,
    /// Index within the run's event stream (0-based, logical_seq
    /// order) of the first difference. For `Identical`, this is the
    /// stream length (one past the end) and both events are None.
    pub position: usize,
    pub a: Option<EventSummary>,
    pub b: Option<EventSummary>,
}

fn summarise(snap: &TraceSnapshot, row: usize, sig: EventSig) -> EventSummary {
    EventSummary {
        seq: snap.logical_seq[row],
        thread_id: sig.thread_id,
        kind: snap
            .kind_dict
            .value(sig.event_kind)
            .unwrap_or("")
            .to_string(),
        object_id: sig.object_id,
        field_id: sig.field_id,
        loc: snap
            .loc_dict
            .value(sig.location_id)
            .unwrap_or("")
            .to_string(),
        vc_hash: sig.vc_hash,
        payload_i64: sig.payload_i64,
    }
}

/// First-divergence diff between two runs of the same test. Walks
/// both (run, test) streams in logical_seq order through the
/// snapshot's prebuilt `order` index and compares signatures —
/// dictionary codes and exact integer columns only. An unknown
/// run/test simply has an empty stream.
pub fn first_divergence(
    snap: &TraceSnapshot,
    test_id: &str,
    run_a: &str,
    run_b: &str,
) -> Divergence {
    let rows_of = |run: &str| -> Vec<u32> {
        match (snap.run_code_of(run), snap.test_code_of(test_id)) {
            (Some(rc), Some(tc)) => snap.run_rows(rc, tc),
            _ => Vec::new(),
        }
    };
    let rows_a = rows_of(run_a);
    let rows_b = rows_of(run_b);
    let n = rows_a.len().min(rows_b.len());
    for pos in 0..n {
        let (ra, rb) = (rows_a[pos] as usize, rows_b[pos] as usize);
        let (sa, sb) = (snap.sig(ra), snap.sig(rb));
        if sa != sb || snap.logical_seq[ra] != snap.logical_seq[rb] {
            return Divergence {
                kind: DivergenceKind::EventMismatch,
                position: pos,
                a: Some(summarise(snap, ra, sa)),
                b: Some(summarise(snap, rb, sb)),
            };
        }
    }
    if rows_a.len() == rows_b.len() {
        Divergence {
            kind: DivergenceKind::Identical,
            position: n,
            a: None,
            b: None,
        }
    } else {
        let (a, b) = if rows_a.len() > n {
            let r = rows_a[n] as usize;
            (Some(summarise(snap, r, snap.sig(r))), None)
        } else {
            let r = rows_b[n] as usize;
            (None, Some(summarise(snap, r, snap.sig(r))))
        };
        Divergence {
            kind: DivergenceKind::LengthMismatch,
            position: n,
            a,
            b,
        }
    }
}

/// Per-test flake statistics over all recorded run outcomes.
///
/// `flip_rate` definition (fixed, both implementations): 0.0 when
/// the test has only one outcome kind; otherwise
/// `2 * min(passes, fails) / runs` — 1.0 means the outcomes are
/// perfectly balanced between pass and fail, i.e. maximally flaky
/// under this measure. It is a deterministic function of integer
/// counts, never a sampled estimate.
#[derive(Clone, Debug, PartialEq)]
pub struct FlakeStat {
    pub test_id: String,
    pub runs: u64,
    pub passes: u64,
    pub fails: u64,
    pub flaky: bool,
    pub flip_rate: f64,
}

pub fn flake_stats(snap: &TraceSnapshot) -> Vec<FlakeStat> {
    // Single pass over the results columns, accumulating into dense
    // per-test-code counters (codes are dense by construction).
    let mut counts = vec![[0u64; 2]; snap.test_dict.len()];
    for i in 0..snap.res_passed.len() {
        let c = snap.res_test_code[i] as usize;
        if snap.res_passed[i] {
            counts[c][0] += 1;
        } else {
            counts[c][1] += 1;
        }
    }
    let mut out: Vec<FlakeStat> = counts
        .iter()
        .enumerate()
        .filter(|(_, [p, f])| p + f > 0)
        .map(|(code, [passes, fails])| {
            let runs = passes + fails;
            let flaky = *passes > 0 && *fails > 0;
            let flip_rate = if flaky {
                2.0 * (*passes).min(*fails) as f64 / runs as f64
            } else {
                0.0
            };
            FlakeStat {
                test_id: snap.test_dict.value(code as u32).unwrap_or("").to_string(),
                runs,
                passes: *passes,
                fails: *fails,
                flaky,
                flip_rate,
            }
        })
        .collect();
    out.sort_by(|a, b| a.test_id.cmp(&b.test_id));
    out
}
