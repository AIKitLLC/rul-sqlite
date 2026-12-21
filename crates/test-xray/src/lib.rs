//! rulite-test-xray — Slice 1 of the rul-test X-Ray spec (issue #100).
//!
//! A test execution is a structured event stream. This crate defines
//! the trace event model, loads JSONL traces (the source of truth)
//! into a rullite columnar snapshot (derived, disposable, rebuildable
//! at any time), and provides the first two exact frame analyses —
//! first-divergence diff and flake statistics — each paired with a
//! naive, independently written reference implementation in
//! [`reference`] that acts as the correctness oracle.
//!
//! What is NOT here yet, by design of the slice plan in #100:
//! no JVM agent or deterministic scheduler (Slice 2), no vector-clock
//! race detector (Slice 3), no PIT bridge or schedule mutants
//! (Slice 4). The event schema already carries the fields those
//! slices need (`vc_hash`, synchronisation event kinds) so they will
//! not require a schema break.
//!
//! Dependencies: `rulite-columns` only (its `Dictionary` / SoA f64
//! column layout is the storage this snapshot reuses). The JSONL
//! parser is hand-written — the trace format is a flat object per
//! line with a fixed key set, so no JSON dependency is warranted.

pub mod analyze;
pub mod gen;
pub mod reference;

use rulite_columns::Dictionary;

// ---------------------------------------------------------------------------
// Event model (issue #100, Layer 3 schema)
// ---------------------------------------------------------------------------

/// One trace event, row form — the shape JSONL lines parse into and
/// the shape the reference implementations consume. The snapshot
/// stores the same data column-wise; see [`TraceSnapshot`].
#[derive(Clone, Debug, PartialEq)]
pub struct Event {
    /// Run identifier (dictionary-encoded in the snapshot).
    pub run_id: String,
    /// Fully-qualified test name (dictionary-encoded).
    pub test_id: String,
    /// Thread that produced the event, as reported by the monitor.
    pub thread_id: i64,
    /// Per-run logical sequence number. Events of one run are
    /// compared in ascending `logical_seq` order; the pair
    /// (run, logical_seq) must be unique in a well-formed trace.
    pub logical_seq: u64,
    /// Event kind, e.g. `FIELD_READ`, `FIELD_WRITE`, `MONITOR_ENTER`,
    /// `WAIT`, `NOTIFY`, `THREAD_START`, `THREAD_JOIN`, `TIME_READ`,
    /// `RANDOM_DRAW` (dictionary-encoded).
    pub event_kind: String,
    /// Object identity the event acts on; 0 = none.
    pub object_id: i64,
    /// Field identity within the object; 0 = none.
    pub field_id: i64,
    /// Source location `File.java:line` (dictionary-encoded).
    pub location_id: String,
    /// Hash of the event's vector clock (full clocks are too wide to
    /// store per event — see the open question in #100; Slice 3
    /// decides whether synchronisation-point side tables are needed).
    pub vc_hash: u64,
    /// Kind-specific integer payload (value written, time read,
    /// random draw, lock count, ...).
    pub payload_i64: i64,
}

/// The comparison signature of an event: every field that decides
/// whether two traces "did the same thing" at the same position.
/// `run_id` is excluded (the two runs being diffed differ by
/// definition) and `test_id` is excluded (a divergence query is
/// scoped to one test's two runs).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EventSig {
    pub thread_id: i64,
    pub event_kind: u32,
    pub object_id: i64,
    pub field_id: i64,
    pub location_id: u32,
    pub vc_hash: u64,
    pub payload_i64: i64,
}

/// One test outcome record: the result of `test_id` in `run_id`.
/// Outcomes arrive as their own JSONL lines (`"type":"result"`) —
/// a run's events say what happened, its result lines say how the
/// tests ended.
#[derive(Clone, Debug, PartialEq)]
pub struct TestResult {
    pub run_id: String,
    pub test_id: String,
    /// true = passed, false = failed.
    pub passed: bool,
}

/// A parsed JSONL trace: events and results, in file order.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Trace {
    pub events: Vec<Event>,
    pub results: Vec<TestResult>,
}

/// The row range of one (run, test) event stream inside the
/// snapshot's `order` index: `order[start..end]` is exactly that
/// stream's rows, in ascending `logical_seq` order. Ranges are
/// built once at load (the `order` sort key includes `test_code`,
/// so every stream is contiguous) and are sorted by
/// (run_code, test_code), disjoint, and together cover all rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamRange {
    pub run_code: u32,
    pub test_code: u32,
    /// Inclusive start position in `order`.
    pub start: u32,
    /// Exclusive end position in `order`.
    pub end: u32,
}

// ---------------------------------------------------------------------------
// Snapshot — the columnar form. One row per event; string fields are
// dictionary codes stored as f64 SoA columns (the rulite-columns
// layout), integer fields are exact i64/u64 columns (vc_hash does
// not fit in f64 beyond 2^53, so it is NOT squeezed into an f64
// column — exactness beats layout uniformity, see design doc).
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
pub struct TraceSnapshot {
    pub rows: usize,
    pub run_dict: Dictionary,
    pub test_dict: Dictionary,
    pub kind_dict: Dictionary,
    pub loc_dict: Dictionary,
    // f64 code columns (dictionary codes, exact — cardinalities << 2^53)
    pub run_code: Vec<f64>,
    pub test_code: Vec<f64>,
    pub kind_code: Vec<f64>,
    pub loc_code: Vec<f64>,
    // exact integer columns
    pub thread_id: Vec<i64>,
    pub logical_seq: Vec<u64>,
    pub object_id: Vec<i64>,
    pub field_id: Vec<i64>,
    pub vc_hash: Vec<u64>,
    pub payload_i64: Vec<i64>,
    // results table (same dictionaries as the events table)
    pub res_run_code: Vec<f64>,
    pub res_test_code: Vec<f64>,
    pub res_passed: Vec<bool>,
    /// Row indices of the events table sorted by
    /// (run_code, test_code, logical_seq). Built once at load; every
    /// analysis walks runs through this order instead of re-sorting
    /// per query. The `test_code` component of the sort key is what
    /// makes each (run, test) stream contiguous — see
    /// [`TraceSnapshot::stream_ranges`].
    pub order: Vec<u32>,
    /// Per-(run, test) row ranges into `order`, sorted by
    /// (run_code, test_code). Built in the same load pass as
    /// `order`; stream extraction is a binary search + slice copy
    /// instead of a filter over the whole `order` index, so a
    /// divergence query touches O(stream length) rows, not
    /// O(total events).
    pub stream_ranges: Vec<StreamRange>,
}

impl TraceSnapshot {
    /// Build the snapshot from a parsed trace. This is the ONLY way
    /// snapshots are made, so the derived form can always be rebuilt
    /// from the JSONL source of truth by re-running it.
    pub fn from_trace(trace: &Trace) -> TraceSnapshot {
        let mut snap = TraceSnapshot {
            rows: trace.events.len(),
            ..Default::default()
        };
        for e in &trace.events {
            snap.run_code.push(snap.run_dict.intern(&e.run_id) as f64);
            snap.test_code
                .push(snap.test_dict.intern(&e.test_id) as f64);
            snap.kind_code
                .push(snap.kind_dict.intern(&e.event_kind) as f64);
            snap.loc_code
                .push(snap.loc_dict.intern(&e.location_id) as f64);
            snap.thread_id.push(e.thread_id);
            snap.logical_seq.push(e.logical_seq);
            snap.object_id.push(e.object_id);
            snap.field_id.push(e.field_id);
            snap.vc_hash.push(e.vc_hash);
            snap.payload_i64.push(e.payload_i64);
        }
        for r in &trace.results {
            snap.res_run_code
                .push(snap.run_dict.intern(&r.run_id) as f64);
            snap.res_test_code
                .push(snap.test_dict.intern(&r.test_id) as f64);
            snap.res_passed.push(r.passed);
        }
        let mut order: Vec<u32> = (0..snap.rows as u32).collect();
        order.sort_by_key(|&i| {
            let i = i as usize;
            (
                snap.run_code[i] as u32,
                snap.test_code[i] as u32,
                snap.logical_seq[i],
            )
        });
        // One walk over the sorted index cuts it into per-stream
        // ranges: consecutive rows with the same (run, test) key are
        // one stream, already in ascending logical_seq order.
        let mut ranges: Vec<StreamRange> = Vec::new();
        for (pos, &row) in order.iter().enumerate() {
            let row = row as usize;
            let (rc, tc) = (snap.run_code[row] as u32, snap.test_code[row] as u32);
            match ranges.last_mut() {
                Some(last) if last.run_code == rc && last.test_code == tc => {
                    last.end = pos as u32 + 1;
                }
                _ => ranges.push(StreamRange {
                    run_code: rc,
                    test_code: tc,
                    start: pos as u32,
                    end: pos as u32 + 1,
                }),
            }
        }
        snap.order = order;
        snap.stream_ranges = ranges;
        snap
    }

    /// The comparison signature of snapshot row `i`.
    pub fn sig(&self, i: usize) -> EventSig {
        EventSig {
            thread_id: self.thread_id[i],
            event_kind: self.kind_code[i] as u32,
            object_id: self.object_id[i],
            field_id: self.field_id[i],
            location_id: self.loc_code[i] as u32,
            vc_hash: self.vc_hash[i],
            payload_i64: self.payload_i64[i],
        }
    }

    /// Positions `[start, end)` of one (run, test) stream inside
    /// `order`, or None if the snapshot holds no events for that
    /// pair. Binary search over `stream_ranges` — O(log streams).
    pub fn stream_range(&self, run_code: u32, test_code: u32) -> Option<(usize, usize)> {
        self.stream_ranges
            .binary_search_by_key(&(run_code, test_code), |r| (r.run_code, r.test_code))
            .ok()
            .map(|idx| {
                let r = &self.stream_ranges[idx];
                (r.start as usize, r.end as usize)
            })
    }

    /// Row indices of one (run, test) event stream, in ascending
    /// logical_seq order — a slice copy of the stream's prebuilt
    /// row range in `order`, NOT a scan of the whole index. A run
    /// executes many tests and `logical_seq` restarts per test, so
    /// streams are always scoped to a (run, test) pair — that pair
    /// is the unit every divergence query compares.
    pub fn run_rows(&self, run_code: u32, test_code: u32) -> Vec<u32> {
        match self.stream_range(run_code, test_code) {
            Some((start, end)) => self.order[start..end].to_vec(),
            None => Vec::new(),
        }
    }

    pub fn run_code_of(&self, run_id: &str) -> Option<u32> {
        self.run_dict.code(run_id)
    }

    pub fn test_code_of(&self, test_id: &str) -> Option<u32> {
        self.test_dict.code(test_id)
    }
}

// ---------------------------------------------------------------------------
// JSONL loader. Format (one flat JSON object per line):
//
//   event:  {"run":"r1","test":"com.x.Foo#bar","thread":1,"seq":0,
//            "kind":"FIELD_WRITE","object":42,"field":7,
//            "loc":"Foo.java:10","vc":123,"payload":-1}
//   result: {"type":"result","run":"r1","test":"com.x.Foo#bar",
//            "outcome":"pass"}        ("fail" = failed)
//
// Missing numeric fields default to 0, missing strings to "" — a
// monitor that cannot fill a field omits it rather than inventing a
// value. Malformed lines and present-but-invalid numeric fields
// (negative values for unsigned `seq`/`vc`, overflow, non-integer or
// non-numeric tokens) are hard errors with the line number: a
// silently dropped or coerced event would corrupt downstream gates.
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct LoadError {
    pub line: usize,
    pub message: String,
}

impl std::fmt::Display for LoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "JSONL line {}: {}", self.line, self.message)
    }
}
impl std::error::Error for LoadError {}

pub fn parse_jsonl(input: &str) -> Result<Trace, LoadError> {
    let mut trace = Trace::default();
    for (idx, raw) in input.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        let lineno = idx + 1;
        let err = |m: &str| LoadError {
            line: lineno,
            message: m.to_string(),
        };
        if !line.starts_with('{') || !line.ends_with('}') {
            return Err(err("not a flat JSON object"));
        }
        if get_string(line, "type").as_deref() == Some("result") {
            let run_id =
                get_string(line, "run").ok_or_else(|| err("result line missing \"run\""))?;
            let test_id =
                get_string(line, "test").ok_or_else(|| err("result line missing \"test\""))?;
            let outcome = get_string(line, "outcome")
                .ok_or_else(|| err("result line missing \"outcome\""))?;
            let passed = match outcome.as_str() {
                "pass" => true,
                "fail" => false,
                other => return Err(err(&format!("unknown outcome {other:?}"))),
            };
            trace.results.push(TestResult {
                run_id,
                test_id,
                passed,
            });
        } else {
            trace.events.push(Event {
                run_id: get_string(line, "run").ok_or_else(|| err("event line missing \"run\""))?,
                test_id: get_string(line, "test")
                    .ok_or_else(|| err("event line missing \"test\""))?,
                thread_id: parse_i64_field(line, "thread", lineno)?,
                logical_seq: parse_u64_field(line, "seq", lineno)?,
                event_kind: get_string(line, "kind").unwrap_or_default(),
                object_id: parse_i64_field(line, "object", lineno)?,
                field_id: parse_i64_field(line, "field", lineno)?,
                location_id: get_string(line, "loc").unwrap_or_default(),
                vc_hash: parse_u64_field(line, "vc", lineno)?,
                payload_i64: parse_i64_field(line, "payload", lineno)?,
            });
        }
    }
    Ok(trace)
}

/// Find `"key"` in a flat JSON object and return its string value
/// (with the standard escapes decoded), or None if absent/not a
/// string. Deliberately minimal: the trace writer is ours, the
/// object is flat, keys are unique.
fn get_string(line: &str, key: &str) -> Option<String> {
    let pat = format!("\"{key}\"");
    let at = line.find(&pat)? + pat.len();
    let rest = line[at..].trim_start();
    let rest = rest.strip_prefix(':')?.trim_start();
    if !rest.starts_with('"') {
        return None;
    }
    let mut out = String::new();
    let mut chars = rest[1..].chars();
    loop {
        match chars.next()? {
            '"' => return Some(out),
            '\\' => match chars.next()? {
                '"' => out.push('"'),
                '\\' => out.push('\\'),
                '/' => out.push('/'),
                'n' => out.push('\n'),
                't' => out.push('\t'),
                'r' => out.push('\r'),
                'u' => {
                    let hex: String = chars.by_ref().take(4).collect();
                    let cp = u32::from_str_radix(&hex, 16).ok()?;
                    out.push(char::from_u32(cp)?);
                }
                _ => return None,
            },
            c => out.push(c),
        }
    }
}

/// Locate `"key":` in a flat JSON object and return the trimmed slice
/// starting at its value, or `None` if the key is absent.
fn find_field_value<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let pat = format!("\"{key}\"");
    let at = line.find(&pat)? + pat.len();
    let rest = line[at..].trim_start();
    Some(rest.strip_prefix(':')?.trim_start())
}

/// Extract a raw scalar token immediately after `"key":`, verifying it
/// ends cleanly at `,` or `}` (after optional whitespace).
fn extract_number_token<'a>(rest: &'a str, key: &str, line: usize) -> Result<&'a str, LoadError> {
    let err = |message: String| LoadError { line, message };
    let end = rest
        .find(|c: char| c == ',' || c == '}' || c.is_ascii_whitespace())
        .unwrap_or(rest.len());
    let token = &rest[..end];
    if token.is_empty() {
        return Err(err(format!("empty numeric value for \"{key}\"")));
    }
    let after = rest[end..].trim_start();
    if !after.starts_with(',') && !after.starts_with('}') {
        return Err(err(format!(
            "malformed trailing characters after \"{key}\" value {token:?}"
        )));
    }
    Ok(token)
}

/// Find `"key"` and parse its value strictly as `u64`. Missing keys
/// default to `0`; present-but-invalid values (negative, overflow,
/// float, string, non-numeric) return [`LoadError`]. `vc_hash` and
/// `logical_seq` are full 64-bit unsigned integers: routing either
/// through `i64`/`f64` clamps values above `i64::MAX` or wraps
/// negatives silently.
fn parse_u64_field(line: &str, key: &str, lineno: usize) -> Result<u64, LoadError> {
    let Some(rest) = find_field_value(line, key) else {
        return Ok(0);
    };
    let token = extract_number_token(rest, key, lineno)?;
    if !token.bytes().all(|b| b.is_ascii_digit()) {
        return Err(LoadError {
            line: lineno,
            message: format!("invalid u64 value {token:?} for \"{key}\""),
        });
    }
    token.parse::<u64>().map_err(|_| LoadError {
        line: lineno,
        message: format!("u64 overflow {token:?} for \"{key}\""),
    })
}

/// Find `"key"` and parse its value strictly as `i64`. Missing keys
/// default to `0`; present-but-invalid values (overflow, float,
/// exponent, leading `+`, string, non-numeric) return [`LoadError`].
fn parse_i64_field(line: &str, key: &str, lineno: usize) -> Result<i64, LoadError> {
    let Some(rest) = find_field_value(line, key) else {
        return Ok(0);
    };
    let token = extract_number_token(rest, key, lineno)?;
    let digits = token.strip_prefix('-').unwrap_or(token);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(LoadError {
            line: lineno,
            message: format!("invalid i64 value {token:?} for \"{key}\""),
        });
    }
    token.parse::<i64>().map_err(|_| LoadError {
        line: lineno,
        message: format!("i64 overflow {token:?} for \"{key}\""),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gen::to_jsonl;

    fn sample_event(seq: u64, vc_hash: u64) -> Event {
        Event {
            run_id: "r1".into(),
            test_id: "com.x.Foo#bar".into(),
            thread_id: 1,
            logical_seq: seq,
            event_kind: "FIELD_WRITE".into(),
            object_id: 42,
            field_id: 7,
            location_id: "Foo.java:10".into(),
            vc_hash,
            payload_i64: -9,
        }
    }

    #[test]
    fn parse_jsonl_preserves_full_u64_seq_and_vc() {
        for seq in [0u64, 1, i64::MAX as u64, i64::MAX as u64 + 1, u64::MAX] {
            let trace = Trace {
                events: vec![sample_event(seq, u64::MAX)],
                results: vec![],
            };
            let parsed = parse_jsonl(&to_jsonl(&trace)).expect("valid u64 trace");
            assert_eq!(parsed.events[0].logical_seq, seq);
            assert_eq!(parsed.events[0].vc_hash, u64::MAX);
        }
    }

    #[test]
    fn parse_jsonl_preserves_i64_extremes_and_missing_defaults() {
        let line = format!(
            "{{\"run\":\"r1\",\"test\":\"t1\",\"thread\":{},\"object\":{},\"field\":{},\"payload\":{}}}",
            i64::MIN,
            i64::MAX,
            -1,
            i64::MIN
        );
        let parsed = parse_jsonl(&line).expect("valid i64 extremes");
        let e = &parsed.events[0];
        assert_eq!(e.thread_id, i64::MIN);
        assert_eq!(e.logical_seq, 0);
        assert_eq!(e.object_id, i64::MAX);
        assert_eq!(e.field_id, -1);
        assert_eq!(e.vc_hash, 0);
        assert_eq!(e.payload_i64, i64::MIN);
    }

    #[test]
    fn parse_jsonl_rejects_negative_seq_and_malformed_numeric_fields() {
        let bad_lines = [
            "{\"run\":\"r1\",\"test\":\"t1\",\"seq\":-5}",
            "{\"run\":\"r1\",\"test\":\"t1\",\"seq\":-1}",
            "{\"run\":\"r1\",\"test\":\"t1\",\"seq\":18446744073709551616}",
            "{\"run\":\"r1\",\"test\":\"t1\",\"seq\":\"oops\"}",
            "{\"run\":\"r1\",\"test\":\"t1\",\"seq\":1.5}",
            "{\"run\":\"r1\",\"test\":\"t1\",\"seq\":+1}",
            "{\"run\":\"r1\",\"test\":\"t1\",\"seq\":null}",
            "{\"run\":\"r1\",\"test\":\"t1\",\"seq\":true}",
            "{\"run\":\"r1\",\"test\":\"t1\",\"seq\":}",
            "{\"run\":\"r1\",\"test\":\"t1\",\"seq\":12abc}",
            "{\"run\":\"r1\",\"test\":\"t1\",\"seq\":1 \"vc\":2}",
            "{\"run\":\"r1\",\"test\":\"t1\",\"vc\":-1}",
            "{\"run\":\"r1\",\"test\":\"t1\",\"vc\":18446744073709551616}",
            "{\"run\":\"r1\",\"test\":\"t1\",\"vc\":\"bad\"}",
            "{\"run\":\"r1\",\"test\":\"t1\",\"thread\":1.5}",
            "{\"run\":\"r1\",\"test\":\"t1\",\"thread\":\"bad\"}",
            "{\"run\":\"r1\",\"test\":\"t1\",\"thread\":9223372036854775808}",
            "{\"run\":\"r1\",\"test\":\"t1\",\"object\":-9223372036854775809}",
            "{\"run\":\"r1\",\"test\":\"t1\",\"field\":+1}",
            "{\"run\":\"r1\",\"test\":\"t1\",\"payload\":1e2}",
            "{\"run\":\"r1\",\"test\":\"t1\",\"payload\":NaN}",
            "{\"run\":\"r1\",\"test\":\"t1\",\"payload\":null}",
        ];
        for bad in bad_lines {
            let input = format!("{{\"run\":\"ok\",\"test\":\"t0\"}}\n{bad}\n");
            let err = parse_jsonl(&input).expect_err(&format!("must reject {bad}"));
            assert_eq!(err.line, 2, "expected line 2 error for {bad}");
        }
    }
}
