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
// value. Malformed lines are hard errors with the line number: a
// silently dropped event would corrupt every downstream exact gate.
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
                thread_id: get_i64(line, "thread").unwrap_or(0),
                logical_seq: get_i64(line, "seq").unwrap_or(0) as u64,
                event_kind: get_string(line, "kind").unwrap_or_default(),
                object_id: get_i64(line, "object").unwrap_or(0),
                field_id: get_i64(line, "field").unwrap_or(0),
                location_id: get_string(line, "loc").unwrap_or_default(),
                vc_hash: get_u64(line, "vc").unwrap_or(0),
                payload_i64: get_i64(line, "payload").unwrap_or(0),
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

/// Find `"key"` and parse its value as u64. `vc_hash` is a full
/// 64-bit hash: routing it through i64/f64 (as an earlier version of
/// this loader did) clamps every hash above i64::MAX and silently
/// corrupts the trace — the round-trip gate caught exactly that.
fn get_u64(line: &str, key: &str) -> Option<u64> {
    let pat = format!("\"{key}\"");
    let at = line.find(&pat)? + pat.len();
    let rest = line[at..].trim_start();
    let rest = rest.strip_prefix(':')?.trim_start();
    let num: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if num.is_empty() {
        return None;
    }
    num.parse::<u64>().ok()
}

/// Find `"key"` and parse its integer value (JSON numbers in traces
/// are integers; a fractional value is truncated toward zero by the
/// `as` cast, which no well-formed trace should rely on).
fn get_i64(line: &str, key: &str) -> Option<i64> {
    let pat = format!("\"{key}\"");
    let at = line.find(&pat)? + pat.len();
    let rest = line[at..].trim_start();
    let rest = rest.strip_prefix(':')?.trim_start();
    let num: String = rest
        .chars()
        .take_while(|c| {
            c.is_ascii_digit() || *c == '-' || *c == '.' || *c == 'e' || *c == 'E' || *c == '+'
        })
        .collect();
    if num.is_empty() {
        return None;
    }
    num.parse::<i64>()
        .ok()
        .or_else(|| num.parse::<f64>().ok().map(|v| v as i64))
}
