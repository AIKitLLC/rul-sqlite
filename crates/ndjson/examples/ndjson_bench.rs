//! Benchmark harness for `rulite-ndjson`: BEFORE (naive line-split + allocating
//! JSON DOM `HashMap<String, String>` mirror) vs AFTER (zero-copy streaming
//! `rulite-ndjson` cursor).
//!
//! `CountingAlloc` is confined strictly to this example; `crates/ndjson/src/`
//! and `crates/ndjson/tests/fuzz_and_redteam.rs` enforce `#![forbid(unsafe_code)]`.

use rulite_ndjson::{
    safe_i64, unescape_into, FieldValue, Limits, NdjsonReader, Rfc7464Reader, RFC7464_RS,
};
use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::HashMap;
use std::env;
use std::fmt::Write as _;
use std::hint::black_box;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

struct CountingAlloc;

static ALLOC_COUNT: AtomicU64 = AtomicU64::new(0);
static ALLOC_BYTES: AtomicU64 = AtomicU64::new(0);

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
        ALLOC_BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
        ALLOC_BYTES.fetch_add(new_size as u64, Ordering::Relaxed);
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

fn reset_alloc() {
    ALLOC_COUNT.store(0, Ordering::Relaxed);
    ALLOC_BYTES.store(0, Ordering::Relaxed);
}

fn alloc_snapshot() -> (u64, u64) {
    (
        ALLOC_COUNT.load(Ordering::Relaxed),
        ALLOC_BYTES.load(Ordering::Relaxed),
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Naive,
    Rulite,
}

#[derive(Clone, Copy)]
enum Framing {
    Ndjson,
    Rfc7464,
}

struct Workload {
    name: &'static str,
    framing: Framing,
    data: Vec<u8>,
}

/// Naive BEFORE baseline: line-split / RS-split + allocating flat JSON DOM
/// `HashMap<String, String>` (validates UTF-8, quotes, escapes, numbers via
/// `String` copies into a heap-allocated map per record).
fn naive_parse_object_dom(line: &str) -> Result<HashMap<String, String>, &'static str> {
    let s = line.trim();
    if s.is_empty() {
        return Err("empty");
    }
    let bytes = s.as_bytes();
    if bytes[0] != b'{' || bytes[bytes.len() - 1] != b'}' {
        return Err("not object");
    }
    let mut map = HashMap::new();
    let mut i = 1;
    let end = bytes.len() - 1;
    while i < end {
        while i < end && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= end {
            break;
        }
        if bytes[i] != b'"' {
            return Err("expected key");
        }
        let (key, next) = naive_read_string(s, i)?;
        i = next;
        while i < end && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= end || bytes[i] != b':' {
            return Err("expected colon");
        }
        i += 1;
        while i < end && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= end {
            return Err("eof");
        }
        let (val, next) = match bytes[i] {
            b'"' => naive_read_string(s, i)?,
            b'{' | b'[' => return Err("nested unsupported in naive flat mirror"),
            _ => {
                let start = i;
                while i < end && bytes[i] != b',' && !bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                let tok = &s[start..i];
                if tok.is_empty() {
                    return Err("empty token");
                }
                if tok == "true" || tok == "false" || tok == "null" {
                    (tok.to_owned(), i)
                } else {
                    if tok.len() > 1 && tok.starts_with('0') && tok.as_bytes()[1].is_ascii_digit() {
                        return Err("leading zero");
                    }
                    // Intentional baseline mirror: checks digits/float syntax lazily via parse.
                    let _ = tok.parse::<f64>().map_err(|_| "bad number")?;
                    (tok.to_owned(), i)
                }
            }
        };
        map.insert(key, val);
        i = next;
        while i < end && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i < end {
            if bytes[i] != b',' {
                return Err("expected comma");
            }
            i += 1;
            if i >= end || bytes[i..end].trim_ascii().is_empty() {
                return Err("trailing comma");
            }
        }
    }
    Ok(map)
}

fn naive_read_string(s: &str, start: usize) -> Result<(String, usize), &'static str> {
    let bytes = s.as_bytes();
    let mut i = start + 1;
    let mut out = String::new();
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'"' {
            return Ok((out, i + 1));
        }
        if b == b'\\' {
            if i + 1 >= bytes.len() {
                return Err("eof escape");
            }
            match bytes[i + 1] {
                b'"' => {
                    out.push('"');
                    i += 2;
                }
                b'\\' => {
                    out.push('\\');
                    i += 2;
                }
                b'/' => {
                    out.push('/');
                    i += 2;
                }
                b'b' => {
                    out.push('\x08');
                    i += 2;
                }
                b'f' => {
                    out.push('\x0c');
                    i += 2;
                }
                b'n' => {
                    out.push('\n');
                    i += 2;
                }
                b'r' => {
                    out.push('\r');
                    i += 2;
                }
                b't' => {
                    out.push('\t');
                    i += 2;
                }
                b'u' => {
                    if i + 6 > bytes.len() {
                        return Err("bad unicode");
                    }
                    let hex = &s[i + 2..i + 6];
                    let code = u16::from_str_radix(hex, 16).map_err(|_| "bad hex")?;
                    if (0xD800..=0xDFFF).contains(&code) {
                        return Err("surrogate");
                    }
                    out.push(char::from_u32(u32::from(code)).ok_or("bad scalar")?);
                    i += 6;
                }
                _ => return Err("bad escape"),
            }
            continue;
        }
        if b < 0x20 {
            return Err("ctrl");
        }
        let ch = s[i..].chars().next().ok_or("utf8")?;
        out.push(ch);
        i += ch.len_utf8();
    }
    Err("unclosed string")
}

fn run_naive(w: &Workload) -> (u64, u64) {
    let mut records = 0_u64;
    let mut checksum = 0_u64;
    match w.framing {
        Framing::Ndjson => {
            let Ok(text) = std::str::from_utf8(&w.data) else {
                return (0, 0xBAD);
            };
            for line in text.split('\n') {
                let line = line.strip_suffix('\r').unwrap_or(line);
                if line.is_empty() {
                    continue;
                }
                match naive_parse_object_dom(line) {
                    Ok(map) => {
                        records += 1;
                        checksum = checksum.wrapping_add(map.len() as u64);
                        for (k, v) in &map {
                            checksum = checksum.wrapping_add((k.len() + v.len()) as u64);
                        }
                    }
                    Err(_) => {
                        checksum = checksum.wrapping_add(0xDEAD);
                        break;
                    }
                }
            }
        }
        Framing::Rfc7464 => {
            if !w.data.is_empty() && w.data[0] != RFC7464_RS {
                return (0, 0xDEAD);
            }
            for frame in w.data.split(|&b| b == RFC7464_RS).skip(1) {
                let Some(body) = frame.strip_suffix(b"\n") else {
                    checksum = checksum.wrapping_add(0xDEAD);
                    break;
                };
                if body.is_empty() || body.ends_with(b"\n") {
                    checksum = checksum.wrapping_add(0xDEAD);
                    break;
                }
                let Ok(text) = std::str::from_utf8(body) else {
                    checksum = checksum.wrapping_add(0xDEAD);
                    break;
                };
                match naive_parse_object_dom(text) {
                    Ok(map) => {
                        records += 1;
                        checksum = checksum.wrapping_add(map.len() as u64);
                        for (k, v) in &map {
                            checksum = checksum.wrapping_add((k.len() + v.len()) as u64);
                        }
                    }
                    Err(_) => {
                        checksum = checksum.wrapping_add(0xDEAD);
                        break;
                    }
                }
            }
        }
    }
    (records, checksum)
}

fn run_rulite(w: &Workload, scratch: &mut String) -> (u64, u64) {
    let mut records = 0_u64;
    let mut checksum = 0_u64;
    let limits = Limits::DEFAULT;
    match w.framing {
        Framing::Ndjson => {
            let mut reader = NdjsonReader::with_limits(&w.data, limits);
            loop {
                let res = reader.visit_next_object(|k, v| {
                    checksum = checksum.wrapping_add(1);
                    checksum = checksum.wrapping_add(k.len() as u64);
                    match v {
                        FieldValue::StrRaw(s) => {
                            if s.as_bytes().contains(&b'\\') {
                                scratch.clear();
                                if unescape_into(s, scratch).is_ok() {
                                    checksum = checksum.wrapping_add(scratch.len() as u64);
                                }
                            } else {
                                checksum = checksum.wrapping_add(s.len() as u64);
                            }
                        }
                        FieldValue::IntRaw(s) => {
                            let _ = black_box(safe_i64(s));
                            checksum = checksum.wrapping_add(s.len() as u64);
                        }
                        FieldValue::NumRaw(s) | FieldValue::Nested(s) => {
                            checksum = checksum.wrapping_add(s.len() as u64);
                        }
                        FieldValue::Bool(b) => {
                            checksum = checksum.wrapping_add(if b { 4 } else { 5 });
                        }
                        FieldValue::Null => {
                            checksum = checksum.wrapping_add(4);
                        }
                    }
                });
                match res {
                    Ok(Some(_)) => records += 1,
                    Ok(None) => break,
                    Err(_) => {
                        checksum = checksum.wrapping_add(0xDEAD);
                        break;
                    }
                }
            }
        }
        Framing::Rfc7464 => {
            let mut reader = Rfc7464Reader::with_limits(&w.data, limits);
            loop {
                let res = reader.visit_next_object(|k, v| {
                    checksum = checksum.wrapping_add(1);
                    checksum = checksum.wrapping_add(k.len() as u64);
                    match v {
                        FieldValue::StrRaw(s) => {
                            checksum = checksum.wrapping_add(s.len() as u64);
                        }
                        FieldValue::IntRaw(s) => {
                            let _ = black_box(safe_i64(s));
                            checksum = checksum.wrapping_add(s.len() as u64);
                        }
                        FieldValue::NumRaw(s) | FieldValue::Nested(s) => {
                            checksum = checksum.wrapping_add(s.len() as u64);
                        }
                        FieldValue::Bool(b) => {
                            checksum = checksum.wrapping_add(if b { 4 } else { 5 });
                        }
                        FieldValue::Null => {
                            checksum = checksum.wrapping_add(4);
                        }
                    }
                });
                match res {
                    Ok(Some(_)) => records += 1,
                    Ok(None) => break,
                    Err(_) => {
                        checksum = checksum.wrapping_add(0xDEAD);
                        break;
                    }
                }
            }
        }
    }
    (records, checksum)
}

fn build_workload(name: &'static str) -> Workload {
    let mut data = Vec::new();
    match name {
        "flat_100k" => {
            data.reserve(8_500_000);
            let mut line = String::with_capacity(128);
            for i in 0..100_000_u64 {
                line.clear();
                let ok = if i & 1 == 0 { "true" } else { "false" };
                let _ = writeln!(
                    line,
                    r#"{{"id":{i},"ts":{},"ok":{ok},"tag":"evt","score":3.14159,"err":null}}"#,
                    1_735_555_200 + i
                );
                data.extend_from_slice(line.as_bytes());
            }
            Workload {
                name,
                framing: Framing::Ndjson,
                data,
            }
        }
        "string_heavy" => {
            data.reserve(8_000_000);
            let mut line = String::with_capacity(384);
            for i in 0..25_000_u64 {
                line.clear();
                let _ = writeln!(
                    line,
                    r#"{{"id":{i},"msg":"streaming ingest payload line with \"quoted\" fields, tabs\tand unicode café 日本語 #{i}","path":"/api/v2/ingest/events/shard-{}/batch-{i}","agent":"rulite-ndjson/0.6.0 zero-copy"}}"#,
                    i % 16
                );
                data.extend_from_slice(line.as_bytes());
            }
            Workload {
                name,
                framing: Framing::Ndjson,
                data,
            }
        }
        "numeric_gt2p53" => {
            data.reserve(11_000_000);
            let mut line = String::with_capacity(160);
            for i in 0..100_000_u64 {
                line.clear();
                let wei = 1_000_000_000_000_000_000_u64 + i * 7 + 3;
                let js_unsafe = 9_007_199_254_740_993_u64 + i;
                let fee = 21_000_000_000_000_000_u64 + (i % 97);
                let _ = writeln!(
                    line,
                    r#"{{"tx":{i},"wei":{wei},"nonce":{js_unsafe},"fee":{fee},"big":123456789012345678901234567890{i:04}}}"#
                );
                data.extend_from_slice(line.as_bytes());
            }
            Workload {
                name,
                framing: Framing::Ndjson,
                data,
            }
        }
        "rfc7464_100k" => {
            data.reserve(8_600_000);
            let mut line = String::with_capacity(128);
            for i in 0..100_000_u64 {
                line.clear();
                let ok = if i & 1 == 0 { "true" } else { "false" };
                let _ = writeln!(
                    line,
                    r#"{{"id":{i},"ts":{},"ok":{ok},"tag":"seq","score":2.71828,"err":null}}"#,
                    1_735_555_200 + i
                );
                data.push(RFC7464_RS);
                data.extend_from_slice(line.as_bytes());
            }
            Workload {
                name,
                framing: Framing::Rfc7464,
                data,
            }
        }
        "hostile_invalid" => {
            data.reserve(3_500_000);
            let mut line = String::with_capacity(128);
            for i in 0..49_999_u64 {
                line.clear();
                let _ = writeln!(line, r#"{{"id":{i},"tag":"ok","val":12345}}"#);
                data.extend_from_slice(line.as_bytes());
            }
            // Append hostile depth-1000 DoS + lone surrogate + trailing comma.
            data.extend(std::iter::repeat_n(b'[', 1000));
            data.extend(std::iter::repeat_n(b']', 1000));
            data.push(b'\n');
            data.extend_from_slice(br#"{"bad":"\uD83D","x":01,}"#);
            data.push(b'\n');
            Workload {
                name,
                framing: Framing::Ndjson,
                data,
            }
        }
        other => panic!("unknown workload: {other}"),
    }
}

fn summarize_ms(samples: &mut [f64]) -> (f64, f64, f64, f64) {
    samples.sort_by(|a, b| a.total_cmp(b));
    let n = samples.len();
    let min = samples[0];
    let max = samples[n - 1];
    let med = if n % 2 == 1 {
        samples[n / 2]
    } else {
        0.5 * (samples[n / 2 - 1] + samples[n / 2])
    };
    let p95_idx = ((n - 1) as f64 * 0.95).round() as usize;
    let p95 = samples[p95_idx.min(n - 1)];
    (med, min, p95, max)
}

fn main() {
    let mut mode = Mode::Rulite;
    let mut reps = 7_usize;
    let mut single_workload: Option<String> = None;
    let args: Vec<String> = env::args().collect();
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--mode" => {
                i += 1;
                mode = match args.get(i).map(String::as_str) {
                    Some("naive") => Mode::Naive,
                    Some("rulite") => Mode::Rulite,
                    other => panic!("invalid --mode: {other:?}"),
                };
            }
            "--reps" => {
                i += 1;
                reps = args[i].parse().expect("valid --reps");
            }
            "--workload" => {
                i += 1;
                single_workload = Some(args[i].clone());
            }
            other => panic!("unknown arg: {other}"),
        }
        i += 1;
    }

    let defaults = [
        "flat_100k",
        "string_heavy",
        "numeric_gt2p53",
        "rfc7464_100k",
        "hostile_invalid",
    ];
    let names: Vec<&'static str> = match single_workload.as_deref() {
        Some(w) => vec![*defaults
            .iter()
            .find(|&&d| d == w)
            .unwrap_or_else(|| panic!("unknown workload: {w}"))],
        None => defaults.to_vec(),
    };

    println!("mode,workload,records,bytes,med_ms,min_ms,p95_ms,max_ms,mib_s,alloc_count,alloc_bytes,checksum");
    for name in names {
        let w = build_workload(name);
        let mut scratch = String::with_capacity(256);
        let (warmup_recs, warmup_ck) = match mode {
            Mode::Naive => run_naive(black_box(&w)),
            Mode::Rulite => run_rulite(black_box(&w), &mut scratch),
        };
        black_box((warmup_recs, warmup_ck));

        let mut samples = Vec::with_capacity(reps);
        let mut alloc_c = 0_u64;
        let mut alloc_b = 0_u64;
        let mut last_recs = 0_u64;
        let mut last_ck = 0_u64;
        for _ in 0..reps {
            reset_alloc();
            let t0 = Instant::now();
            let (recs, ck) = match mode {
                Mode::Naive => run_naive(black_box(&w)),
                Mode::Rulite => run_rulite(black_box(&w), &mut scratch),
            };
            let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
            let (ac, ab) = alloc_snapshot();
            black_box((recs, ck));
            samples.push(elapsed_ms);
            alloc_c += ac;
            alloc_b += ab;
            last_recs = recs;
            last_ck = ck;
        }
        let (med, min, p95, max) = summarize_ms(&mut samples);
        let mib = w.data.len() as f64 / (1024.0 * 1024.0);
        let mib_s = if med > 0.0 { mib / (med / 1000.0) } else { 0.0 };
        let mode_s = match mode {
            Mode::Naive => "naive",
            Mode::Rulite => "rulite",
        };
        let avg_ac = alloc_c / reps as u64;
        let avg_ab = alloc_b / reps as u64;
        println!(
            "{mode_s},{},{last_recs},{},{med:.3},{min:.3},{p95:.3},{max:.3},{mib_s:.1},{avg_ac},{avg_ab},{last_ck}",
            w.name,
            w.data.len()
        );
    }
}
