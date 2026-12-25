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
        let mut cursor = JsonCursor::new(line, lineno);
        match cursor.parse_record()? {
            ParsedRecord::Event(ev) => trace.events.push(ev),
            ParsedRecord::Result(res) => trace.results.push(res),
        }
    }
    Ok(trace)
}

enum ParsedRecord {
    Event(Event),
    Result(TestResult),
}

const KEY_TYPE: u16 = 1 << 0;
const KEY_RUN: u16 = 1 << 1;
const KEY_TEST: u16 = 1 << 2;
const KEY_OUTCOME: u16 = 1 << 3;
const KEY_THREAD: u16 = 1 << 4;
const KEY_SEQ: u16 = 1 << 5;
const KEY_KIND: u16 = 1 << 6;
const KEY_OBJECT: u16 = 1 << 7;
const KEY_FIELD: u16 = 1 << 8;
const KEY_LOC: u16 = 1 << 9;
const KEY_VC: u16 = 1 << 10;
const KEY_PAYLOAD: u16 = 1 << 11;

struct JsonCursor<'a> {
    bytes: &'a [u8],
    pos: usize,
    line: usize,
}

impl<'a> JsonCursor<'a> {
    fn new(src: &'a str, line: usize) -> Self {
        Self {
            bytes: src.as_bytes(),
            pos: 0,
            line,
        }
    }

    fn err(&self, message: impl Into<String>) -> LoadError {
        LoadError {
            line: self.line,
            message: message.into(),
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn skip_ws(&mut self) {
        while let Some(b) = self.peek() {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn parse_record(&mut self) -> Result<ParsedRecord, LoadError> {
        if self.bytes.first() != Some(&b'{') || self.bytes.last() != Some(&b'}') {
            return Err(self.err("not a flat JSON object"));
        }
        self.pos += 1;
        self.skip_ws();

        let mut seen_known: u16 = 0;
        let mut seen_extra: Option<std::collections::HashSet<String>> = None;

        let mut rec_type: Option<String> = None;
        let mut run_id: Option<String> = None;
        let mut test_id: Option<String> = None;
        let mut outcome: Option<String> = None;
        let mut thread_id: i64 = 0;
        let mut logical_seq: u64 = 0;
        let mut event_kind = String::new();
        let mut object_id: i64 = 0;
        let mut field_id: i64 = 0;
        let mut location_id = String::new();
        let mut vc_hash: u64 = 0;
        let mut payload_i64: i64 = 0;

        if self.peek() == Some(b'}') {
            self.pos += 1;
            self.skip_ws();
            if self.pos != self.bytes.len() {
                return Err(self.err("not a flat JSON object"));
            }
            return Err(self.err("event line missing \"run\""));
        }

        loop {
            if self.peek() != Some(b'"') {
                return Err(self.err("expected string key in JSON object"));
            }
            let key = self.read_string("key")?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err(self.err(format!("expected ':' after key {key:?}")));
            }
            self.pos += 1;
            self.skip_ws();

            let bit = match key.as_str() {
                "type" => KEY_TYPE,
                "run" => KEY_RUN,
                "test" => KEY_TEST,
                "outcome" => KEY_OUTCOME,
                "thread" => KEY_THREAD,
                "seq" => KEY_SEQ,
                "kind" => KEY_KIND,
                "object" => KEY_OBJECT,
                "field" => KEY_FIELD,
                "loc" => KEY_LOC,
                "vc" => KEY_VC,
                "payload" => KEY_PAYLOAD,
                _ => 0,
            };

            if bit != 0 {
                if seen_known & bit != 0 {
                    return Err(self.err(format!("duplicate key \"{key}\"")));
                }
                seen_known |= bit;
            } else {
                let extra = seen_extra.get_or_insert_with(std::collections::HashSet::new);
                if !extra.insert(key.clone()) {
                    return Err(self.err(format!("duplicate key \"{key}\"")));
                }
            }

            if matches!(self.peek(), Some(b'{' | b'[')) {
                return Err(self.err("not a flat JSON object"));
            }

            match key.as_str() {
                "type" => rec_type = Some(self.read_string("type")?),
                "run" => {
                    if self.peek() != Some(b'"') {
                        return Err(self.err("missing \"run\" (expected string)"));
                    }
                    run_id = Some(self.read_string("run")?);
                }
                "test" => {
                    if self.peek() != Some(b'"') {
                        return Err(self.err("missing \"test\" (expected string)"));
                    }
                    test_id = Some(self.read_string("test")?);
                }
                "outcome" => {
                    if self.peek() != Some(b'"') {
                        return Err(self.err("missing \"outcome\" (expected string)"));
                    }
                    outcome = Some(self.read_string("outcome")?);
                }
                "kind" => event_kind = self.read_string("kind")?,
                "loc" => location_id = self.read_string("loc")?,
                "thread" => thread_id = self.read_i64_field("thread")?,
                "seq" => logical_seq = self.read_u64_field("seq")?,
                "object" => object_id = self.read_i64_field("object")?,
                "field" => field_id = self.read_i64_field("field")?,
                "vc" => vc_hash = self.read_u64_field("vc")?,
                "payload" => payload_i64 = self.read_i64_field("payload")?,
                _ => self.skip_flat_value(&key)?,
            }

            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                    self.skip_ws();
                    if self.peek() == Some(b'}') {
                        return Err(self.err("trailing comma in JSON object"));
                    }
                }
                Some(b'}') => {
                    self.pos += 1;
                    self.skip_ws();
                    if self.pos != self.bytes.len() {
                        return Err(self.err("not a flat JSON object"));
                    }
                    break;
                }
                _ => return Err(self.err("expected ',' or '}' in JSON object")),
            }
        }

        match rec_type.as_deref() {
            Some("result") => {
                let run_id = run_id.ok_or_else(|| self.err("result line missing \"run\""))?;
                let test_id = test_id.ok_or_else(|| self.err("result line missing \"test\""))?;
                let outcome = outcome.ok_or_else(|| self.err("result line missing \"outcome\""))?;
                let passed = match outcome.as_str() {
                    "pass" => true,
                    "fail" => false,
                    other => return Err(self.err(format!("unknown outcome {other:?}"))),
                };
                Ok(ParsedRecord::Result(TestResult {
                    run_id,
                    test_id,
                    passed,
                }))
            }
            Some(other) => Err(self.err(format!("unknown record type {other:?}"))),
            None => {
                let run_id = run_id.ok_or_else(|| self.err("event line missing \"run\""))?;
                let test_id = test_id.ok_or_else(|| self.err("event line missing \"test\""))?;
                Ok(ParsedRecord::Event(Event {
                    run_id,
                    test_id,
                    thread_id,
                    logical_seq,
                    event_kind,
                    object_id,
                    field_id,
                    location_id,
                    vc_hash,
                    payload_i64,
                }))
            }
        }
    }

    /// Decode a strict RFC-8259 JSON string (no unescaped control chars,
    /// strict 4-hex-digit `\uXXXX`, proper UTF-16 surrogate-pair decoding,
    /// and `\b`/`\f` support).
    fn read_string(&mut self, field: &str) -> Result<String, LoadError> {
        if self.peek() != Some(b'"') {
            return Err(self.err(format!("expected string for \"{field}\"")));
        }
        self.pos += 1;
        let mut out = String::new();
        let mut chunk_start = self.pos;

        while let Some(b) = self.peek() {
            if b == b'"' {
                self.push_utf8_chunk(&mut out, chunk_start)?;
                self.pos += 1;
                return Ok(out);
            }
            if b < 0x20 {
                return Err(self.err(format!(
                    "unescaped control character in string for \"{field}\""
                )));
            }
            if b == b'\\' {
                self.push_utf8_chunk(&mut out, chunk_start)?;
                self.pos += 1;
                let esc = self
                    .peek()
                    .ok_or_else(|| self.err(format!("unterminated escape for \"{field}\"")))?;
                self.pos += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\u{0008}'),
                    b'f' => out.push('\u{000C}'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        let code = self.read_hex4(field)?;
                        if (0xD800..=0xDBFF).contains(&code) {
                            if self.bytes.get(self.pos..self.pos + 2) != Some(b"\\u") {
                                return Err(
                                    self.err(format!("unpaired UTF-16 surrogate in \"{field}\""))
                                );
                            }
                            self.pos += 2;
                            let low = self.read_hex4(field)?;
                            if !(0xDC00..=0xDFFF).contains(&low) {
                                return Err(
                                    self.err(format!("unpaired UTF-16 surrogate in \"{field}\""))
                                );
                            }
                            let combined = 0x10000
                                + (((code as u32) - 0xD800) << 10)
                                + ((low as u32) - 0xDC00);
                            let ch = char::from_u32(combined).ok_or_else(|| {
                                self.err(format!("invalid unicode scalar in \"{field}\""))
                            })?;
                            out.push(ch);
                        } else if (0xDC00..=0xDFFF).contains(&code) {
                            return Err(
                                self.err(format!("unpaired UTF-16 surrogate in \"{field}\""))
                            );
                        } else {
                            let ch = char::from_u32(code as u32).ok_or_else(|| {
                                self.err(format!("invalid unicode scalar in \"{field}\""))
                            })?;
                            out.push(ch);
                        }
                    }
                    _ => return Err(self.err(format!("invalid escape sequence in \"{field}\""))),
                }
                chunk_start = self.pos;
            } else {
                self.pos += 1;
            }
        }
        Err(self.err(format!("unterminated string for \"{field}\"")))
    }

    fn push_utf8_chunk(&self, out: &mut String, start: usize) -> Result<(), LoadError> {
        if start < self.pos {
            let slice = self
                .bytes
                .get(start..self.pos)
                .and_then(|b| std::str::from_utf8(b).ok())
                .ok_or_else(|| self.err("invalid UTF-8 boundary in string"))?;
            out.push_str(slice);
        }
        Ok(())
    }

    fn read_hex4(&mut self, field: &str) -> Result<u16, LoadError> {
        let end = self.pos.saturating_add(4);
        let bytes = self
            .bytes
            .get(self.pos..end)
            .ok_or_else(|| self.err(format!("truncated \\u escape in \"{field}\"")))?;
        let mut val: u16 = 0;
        for &b in bytes {
            let digit = match b {
                b'0'..=b'9' => (b - b'0') as u16,
                b'a'..=b'f' => (b - b'a' + 10) as u16,
                b'A'..=b'F' => (b - b'A' + 10) as u16,
                _ => {
                    return Err(self.err(format!("invalid \\u hex digit in \"{field}\"")));
                }
            };
            val = (val << 4) | digit;
        }
        self.pos = end;
        Ok(val)
    }

    /// Extract a raw scalar token immediately after `:`, verifying it
    /// ends cleanly at `,`, `}`, or RFC-8259 whitespace followed by `,`/`}`.
    fn read_scalar_token(&mut self, key: &str) -> Result<&'a str, LoadError> {
        let start = self.pos;
        while let Some(b) = self.peek() {
            if b == b',' || b == b'}' || matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                break;
            }
            self.pos += 1;
        }
        let token = self
            .bytes
            .get(start..self.pos)
            .and_then(|b| std::str::from_utf8(b).ok())
            .ok_or_else(|| self.err(format!("invalid UTF-8 in value for \"{key}\"")))?;
        if token.is_empty() {
            return Err(self.err(format!("empty numeric value for \"{key}\"")));
        }
        let saved = self.pos;
        self.skip_ws();
        if !matches!(self.peek(), Some(b',' | b'}')) {
            return Err(self.err(format!(
                "malformed trailing characters after \"{key}\" value {token:?}"
            )));
        }
        self.pos = saved;
        Ok(token)
    }

    /// Parse a strict RFC-8259 unsigned integer (`0` or `[1-9][0-9]*`) as `u64`.
    fn read_u64_field(&mut self, key: &str) -> Result<u64, LoadError> {
        let token = self.read_scalar_token(key)?;
        if !is_valid_unsigned_json_int(token) {
            return Err(self.err(format!("invalid u64 value {token:?} for \"{key}\"")));
        }
        token
            .parse::<u64>()
            .map_err(|_| self.err(format!("u64 overflow {token:?} for \"{key}\"")))
    }

    /// Parse a strict RFC-8259 signed integer (`-?(0|[1-9][0-9]*)`) as `i64`.
    fn read_i64_field(&mut self, key: &str) -> Result<i64, LoadError> {
        let token = self.read_scalar_token(key)?;
        let digits = token.strip_prefix('-').unwrap_or(token);
        if !is_valid_unsigned_json_int(digits) {
            return Err(self.err(format!("invalid i64 value {token:?} for \"{key}\"")));
        }
        token
            .parse::<i64>()
            .map_err(|_| self.err(format!("i64 overflow {token:?} for \"{key}\"")))
    }

    /// Validate and skip an unknown flat JSON scalar value (rejecting nested
    /// `{...}` objects and `[...]` arrays).
    fn skip_flat_value(&mut self, key: &str) -> Result<(), LoadError> {
        match self.peek() {
            Some(b'"') => {
                let _ = self.read_string(key)?;
                Ok(())
            }
            Some(b'{' | b'[') => Err(self.err("not a flat JSON object")),
            Some(b't') => self.expect_literal(b"true", key),
            Some(b'f') => self.expect_literal(b"false", key),
            Some(b'n') => self.expect_literal(b"null", key),
            Some(b'-' | b'0'..=b'9') => {
                let token = self.read_scalar_token(key)?;
                if !is_valid_json_number(token) {
                    return Err(self.err(format!("invalid JSON number {token:?} for \"{key}\"")));
                }
                Ok(())
            }
            _ => Err(self.err(format!("invalid JSON value for \"{key}\""))),
        }
    }

    fn expect_literal(&mut self, lit: &[u8], key: &str) -> Result<(), LoadError> {
        let end = self.pos.saturating_add(lit.len());
        if self.bytes.get(self.pos..end) != Some(lit) {
            return Err(self.err(format!("invalid JSON literal for \"{key}\"")));
        }
        self.pos = end;
        Ok(())
    }
}

fn is_valid_unsigned_json_int(s: &str) -> bool {
    let bytes = s.as_bytes();
    match bytes {
        [b'0'] => true,
        [b'1'..=b'9', rest @ ..] => rest.iter().all(|b| b.is_ascii_digit()),
        _ => false,
    }
}

fn is_valid_json_number(s: &str) -> bool {
    let bytes = s.as_bytes();
    let mut i = usize::from(bytes.first() == Some(&b'-'));
    match bytes.get(i) {
        Some(b'0') => i += 1,
        Some(b'1'..=b'9') => {
            i += 1;
            while bytes.get(i).is_some_and(u8::is_ascii_digit) {
                i += 1;
            }
        }
        _ => return false,
    }
    if bytes.get(i) == Some(&b'.') {
        i += 1;
        let frac_start = i;
        while bytes.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
        if i == frac_start {
            return false;
        }
    }
    if matches!(bytes.get(i), Some(b'e' | b'E')) {
        i += 1;
        if matches!(bytes.get(i), Some(b'+' | b'-')) {
            i += 1;
        }
        let exp_start = i;
        while bytes.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
        if i == exp_start {
            return false;
        }
    }
    i == bytes.len()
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
