#![forbid(unsafe_code)]

use rulite_ndjson::{
    for_each_flat_field, safe_i64, unescape_into, unescape_str, validate_ndjson,
    validate_ndjson_with_limits, validate_record, validate_rfc7464, validate_rfc7464_with_limits,
    write_json_escaped_str, write_record_ndjson, write_record_rfc7464, ErrorKind, FieldValue,
    Limits, NdjsonReader, Rfc7464Reader, DEFAULT_MAX_DEPTH, MAX_SAFE_F64_INT,
};
use std::borrow::Cow;
use std::fmt::Write as _;

#[derive(Clone, Copy)]
struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn range(&mut self, upper: usize) -> usize {
        (self.next_u64() as usize) % upper
    }
}

fn gen_valid_string(rng: &mut Rng, out: &mut Vec<u8>) {
    let choice = rng.range(10);
    match choice {
        0 => write_json_escaped_str(out, ""),
        1 => write_json_escaped_str(out, "alpha_beta_0123"),
        2 => write_json_escaped_str(out, "quote\"slash\\nl\ncr\rtab\t"),
        3 => write_json_escaped_str(out, "ctrl\x00\x01\x08\x0c\x1e\x1fend"),
        4 => write_json_escaped_str(out, "héllo 世界 🚀 𝄞"),
        5 => out.extend_from_slice(br#""\uD83D\uDE00\u0041\u00e9""#),
        6 => out.extend_from_slice(br#""\uD834\uDD1E\/ok""#),
        _ => {
            let n = rng.range(24);
            let mut s = String::with_capacity(n);
            for _ in 0..n {
                let c = match rng.range(16) {
                    0 => '"',
                    1 => '\\',
                    2 => '\n',
                    3 => '\r',
                    4 => '\t',
                    5 => '\x1e',
                    6 => '\x00',
                    7 => 'é',
                    _ => (b'a' + (rng.range(26) as u8)) as char,
                };
                s.push(c);
            }
            write_json_escaped_str(out, &s);
        }
    }
}

fn gen_valid_scalar(rng: &mut Rng, out: &mut String) {
    match rng.range(10) {
        0 => out.push_str("null"),
        1 => out.push_str("true"),
        2 => out.push_str("false"),
        3 => out.push('0'),
        4 => out.push_str("-0"),
        5 => {
            let v = rng.next_u64() as i64;
            let _ = write!(out, "{v}");
        }
        6 => {
            // >2^53 up to >u64::MAX decimal integers
            let hi = rng.next_u64();
            let lo = rng.next_u64();
            let _ = write!(out, "{hi}{lo:020}");
        }
        7 => {
            let a = rng.range(1000);
            let b = rng.range(10000);
            let _ = write!(out, "{a}.{b}");
        }
        8 => {
            let a = rng.range(100);
            let e = rng.range(40) as i32 - 20;
            let sign = if e >= 0 { "+" } else { "" };
            let _ = write!(out, "-{a}.5e{sign}{e}");
        }
        _ => {
            let mut buf = Vec::new();
            gen_valid_string(rng, &mut buf);
            out.push_str(std::str::from_utf8(&buf).unwrap());
        }
    }
}

fn gen_valid_value(rng: &mut Rng, depth: usize, out: &mut String) {
    if depth >= 5 || rng.range(4) < 3 {
        gen_valid_scalar(rng, out);
        return;
    }
    if rng.range(2) == 0 {
        out.push('[');
        let n = rng.range(4);
        for i in 0..n {
            if i > 0 {
                out.push(',');
            }
            gen_valid_value(rng, depth + 1, out);
        }
        out.push(']');
    } else {
        out.push('{');
        let n = rng.range(4);
        for i in 0..n {
            if i > 0 {
                out.push(',');
            }
            let _ = write!(out, "\"k{i}\":");
            gen_valid_value(rng, depth + 1, out);
        }
        out.push('}');
    }
}

fn gen_valid_object(rng: &mut Rng, out: &mut String) {
    out.clear();
    out.push('{');
    let n = rng.range(8);
    for i in 0..n {
        if i > 0 {
            out.push(',');
        }
        if rng.range(5) == 0 {
            out.push(' ');
        }
        let _ = write!(out, "\"f{i}\"");
        if rng.range(5) == 0 {
            out.push('\t');
        }
        out.push(':');
        gen_valid_value(rng, 1, out);
    }
    out.push('}');
}

#[test]
fn eth_wei_and_gt_2p53_lossless_round_trip() {
    assert_eq!(MAX_SAFE_F64_INT, 9_007_199_254_740_992);
    // Demonstrate why f64 corrupts >2^53 while IntRaw + safe_i64 stay exact.
    assert_eq!(
        9_007_199_254_740_993_i64 as f64,
        9_007_199_254_740_992.0_f64
    );

    let u256_max = "115792089237316195423570985008687907853269984665640564039457584007913129639935";
    let eth_100_wei = "100000000000000000000";
    let eth_1_wei = "1000000000000000000";
    let neg_beyond_js = "-9007199254740993";
    let pos_beyond_js = "9007199254740993";
    let i64_max_s = "9223372036854775807";
    let i64_min_s = "-9223372036854775808";
    let i64_max_plus1 = "9223372036854775808";
    let i64_min_minus1 = "-9223372036854775809";

    let rec = format!(
        r#"{{"js_p1":{pos_beyond_js},"js_n1":{neg_beyond_js},"wei1":{eth_1_wei},"wei100":{eth_100_wei},"imax":{i64_max_s},"imin":{i64_min_s},"imax1":{i64_max_plus1},"imin1":{i64_min_minus1},"u256":{u256_max},"flt":1.0,"exp":1e18,"neg_zero":-0}}"#
    );

    let mut ndjson_buf = Vec::new();
    let mut seq_buf = Vec::new();
    write_record_ndjson(&mut ndjson_buf, &rec, Limits::DEFAULT).unwrap();
    write_record_rfc7464(&mut seq_buf, &rec, Limits::DEFAULT).unwrap();

    for parsed in [
        NdjsonReader::new(&ndjson_buf)
            .next_record()
            .unwrap()
            .unwrap(),
        Rfc7464Reader::new(&seq_buf).next_record().unwrap().unwrap(),
    ] {
        let mut seen = Vec::new();
        let count = for_each_flat_field(parsed, Limits::DEFAULT, |k, v| seen.push((k, v))).unwrap();
        assert_eq!(count, 12);
        assert_eq!(seen[0], ("js_p1", FieldValue::IntRaw(pos_beyond_js)));
        assert_eq!(seen[0].1.as_safe_i64().unwrap(), 9_007_199_254_740_993_i64);
        assert_eq!(seen[1], ("js_n1", FieldValue::IntRaw(neg_beyond_js)));
        assert_eq!(seen[1].1.as_safe_i64().unwrap(), -9_007_199_254_740_993_i64);
        assert_eq!(seen[2], ("wei1", FieldValue::IntRaw(eth_1_wei)));
        assert_eq!(
            seen[2].1.as_safe_i64().unwrap(),
            1_000_000_000_000_000_000_i64
        );
        assert_eq!(seen[3], ("wei100", FieldValue::IntRaw(eth_100_wei)));
        assert_eq!(
            seen[3].1.as_safe_i64().unwrap_err().kind,
            ErrorKind::IntegerOverflow
        );
        assert_eq!(seen[4].1.as_safe_i64().unwrap(), i64::MAX);
        assert_eq!(seen[5].1.as_safe_i64().unwrap(), i64::MIN);
        assert_eq!(
            seen[6].1.as_safe_i64().unwrap_err().kind,
            ErrorKind::IntegerOverflow
        );
        assert_eq!(
            seen[7].1.as_safe_i64().unwrap_err().kind,
            ErrorKind::IntegerOverflow
        );
        assert_eq!(seen[8], ("u256", FieldValue::IntRaw(u256_max)));
        assert_eq!(
            seen[8].1.as_safe_i64().unwrap_err().kind,
            ErrorKind::IntegerOverflow
        );
        assert_eq!(seen[9], ("flt", FieldValue::NumRaw("1.0")));
        assert_eq!(seen[10], ("exp", FieldValue::NumRaw("1e18")));
        assert_eq!(seen[11], ("neg_zero", FieldValue::IntRaw("-0")));
        assert_eq!(seen[11].1.as_safe_i64().unwrap(), 0);
        assert_eq!(parsed, rec);
    }

    // safe_i64 strict rejection checks
    for bad in [
        "", "-", "+", "+1", "00", "01", "-00", "-01", "1.0", "1e2", " 1", "1 ", "1a", "-0.0",
    ] {
        assert!(safe_i64(bad).is_err(), "expected safe_i64({bad:?}) to fail");
    }
}

#[test]
fn lone_surrogates_escapes_and_invalid_utf8_fail_closed() {
    let bad_surrogates: &[&[u8]] = &[
        br#""\uD800""#,
        br#""\uDBFF""#,
        br#""\uDC00""#,
        br#""\uDFFF""#,
        br#""\uD83D\u0041""#,
        br#""\uD83D\uD83D""#,
        br#""\uD83Dx""#,
        br#""\uD83D\u12""#,
        br#""\uD83D\uZZZZ""#,
        br#"{"k\uD800":1}"#,
    ];
    for case in bad_surrogates {
        let err = validate_record(case, Limits::DEFAULT).unwrap_err();
        assert!(
            matches!(
                err.kind,
                ErrorKind::LoneSurrogate | ErrorKind::InvalidUnicodeEscape
            ),
            "unexpected error for {case:?}: {err:?}"
        );
    }

    // Valid surrogate pairs decode accurately; unescaped strings stay Cow::Borrowed.
    assert!(matches!(
        unescape_str("plain_utf8_é").unwrap(),
        Cow::Borrowed("plain_utf8_é")
    ));
    assert_eq!(unescape_str(r"\uD83D\uDE00").unwrap().as_ref(), "😀");
    assert_eq!(
        unescape_str(r#"\uD834\uDD1E\n\t\"\\\/\b\f\r"#)
            .unwrap()
            .as_ref(),
        "𝄞\n\t\"\\/\x08\x0c\r"
    );
    assert_eq!(
        unescape_str(r"\uD800").unwrap_err().kind,
        ErrorKind::LoneSurrogate
    );
    assert_eq!(
        unescape_str("a\x00b").unwrap_err().kind,
        ErrorKind::UnescapedControlChar(0)
    );
    assert_eq!(
        unescape_str("a\"b").unwrap_err().kind,
        ErrorKind::UnexpectedQuote
    );

    // Reusable unescape_into rolls back cleanly on error.
    let mut scratch = String::from("keep:");
    assert!(unescape_into(r"ok\uD800bad", &mut scratch).is_err());
    assert_eq!(scratch, "keep:");
    unescape_into(r"\uD83D\uDE80", &mut scratch).unwrap();
    assert_eq!(scratch, "keep:🚀");

    // Invalid UTF-8 sequences must fail closed.
    let bad_utf8: &[&[u8]] = &[
        b"\"abc\x80def\"\n",
        b"\"abc\xff\"\n",
        b"\"\xc0\xaf\"\n",
        b"\"\xed\xa0\x80\"\n",
        b"\"\xe2\x82\"\n",
        b"\"\xf5\x80\x80\x80\"\n",
        b"{\"a\":1}\n\x80\n",
    ];
    for case in bad_utf8 {
        assert_eq!(
            validate_ndjson(case).unwrap_err().kind,
            ErrorKind::InvalidUtf8,
            "expected InvalidUtf8 for {case:?}"
        );
    }

    // Invalid escapes and control bytes.
    for bad in [
        br#""\a""#.as_slice(),
        br#""\x41""#.as_slice(),
        br#""\u123""#.as_slice(),
        br#""\u123g""#.as_slice(),
        b"\"a\x00b\"",
        b"\"a\x08b\"",
        b"\"a\tb\"",
        b"\"a\x1eb\"",
        b"\"a\x1fb\"",
        b"\"a\nb\"",
        b"\"a\rb\"",
    ] {
        assert!(
            validate_record(bad, Limits::DEFAULT).is_err(),
            "expected err for {bad:?}"
        );
    }
}

#[test]
fn rfc7464_framing_and_writer_atomicity() {
    assert_eq!(validate_rfc7464(b"").unwrap(), 0);
    assert_eq!(validate_rfc7464(b"\x1e123\n").unwrap(), 1);
    assert_eq!(validate_rfc7464(b"\x1e{\n  \"a\": 1\n}\n").unwrap(), 1);
    assert_eq!(
        validate_rfc7464(b"\x1e{\"a\":1}\n\x1e[1,2,3]\n\x1e\"ok\"\n").unwrap(),
        3
    );

    let cases: &[(&[u8], ErrorKind)] = &[
        (b"{\"a\":1}\n", ErrorKind::MissingRecordSeparator),
        (b" \x1e{\"a\":1}\n", ErrorKind::MissingRecordSeparator),
        (b"\x1e{\"a\":1}", ErrorKind::MissingLineFeed),
        (b"\x1e123", ErrorKind::MissingLineFeed),
        (b"\x1e{\"a\":1}\n\n", ErrorKind::UnstrippedTrailingLf),
        (
            b"\x1e{\"a\":1}\n\n\x1e{\"b\":2}\n",
            ErrorKind::UnstrippedTrailingLf,
        ),
        (b"\x1e\n", ErrorKind::EmptyRecord),
        (b"\x1e   \n", ErrorKind::EmptyRecord),
        (b"\x1e\x1e{\"a\":1}\n", ErrorKind::MissingLineFeed),
        (
            b"\x1e{\"a\":1}\x1e{\"b\":2}\n",
            ErrorKind::EmbeddedRecordSeparator,
        ),
        (
            b"\x1e{\"a\":\"\x1e\"}\n",
            ErrorKind::EmbeddedRecordSeparator,
        ),
        (
            b"\x1e{\"a\":1}\njunk\x1e{\"b\":2}\n",
            ErrorKind::EmbeddedRecordSeparator,
        ),
        (
            b"\x1e{\"a\":1}\n   \x1e{\"b\":2}\n",
            ErrorKind::EmbeddedRecordSeparator,
        ),
        (b"\x1e\"a\nb\"\n", ErrorKind::UnescapedControlChar(b'\n')),
    ];
    for (input, expected) in cases {
        let err = validate_rfc7464(input).unwrap_err();
        assert_eq!(err.kind, *expected, "input={input:?} err={err:?}");
    }

    // Writer escapes \x1e -> \u001e and all other controls safely.
    let mut esc = Vec::new();
    write_json_escaped_str(&mut esc, "a\x1eb\x00c\x1fd\"\\/\x08\x0c\n\r\t");
    assert_eq!(
        std::str::from_utf8(&esc).unwrap(),
        r#""a\u001eb\u0000c\u001fd\"\\/\b\f\n\r\t""#
    );
    let mut seq = Vec::new();
    write_record_rfc7464(
        &mut seq,
        std::str::from_utf8(&esc).unwrap(),
        Limits::DEFAULT,
    )
    .unwrap();
    assert_eq!(validate_rfc7464(&seq).unwrap(), 1);

    // Writers are atomic on error (do not append partial bytes).
    let mut out = b"PREFIX".to_vec();
    assert!(write_record_ndjson(&mut out, "{\"a\":1,}", Limits::DEFAULT).is_err());
    assert!(write_record_ndjson(&mut out, "{\"a\":1}\n", Limits::DEFAULT).is_err());
    assert!(write_record_ndjson(&mut out, "{\n\"a\":1\n}", Limits::DEFAULT).is_err());
    assert!(write_record_ndjson(&mut out, "{\"a\":\"\x00\"}", Limits::DEFAULT).is_err());
    assert_eq!(out, b"PREFIX");

    assert_eq!(
        write_record_rfc7464(&mut out, "{\"a\":1}\n", Limits::DEFAULT)
            .unwrap_err()
            .kind,
        ErrorKind::UnstrippedTrailingLf
    );
    assert_eq!(
        write_record_rfc7464(&mut out, "{\"a\":\"\x1e\"}", Limits::DEFAULT)
            .unwrap_err()
            .kind,
        ErrorKind::EmbeddedRecordSeparator
    );
    assert_eq!(out, b"PREFIX");
}

#[test]
fn dos_depth_size_tokens_and_crlf_empty_lines() {
    assert_eq!(DEFAULT_MAX_DEPTH, 64);

    // Exact depth=64 accepted for both arrays and objects; depth=65 and depth=1000 rejected.
    for (open, close) in [('[', ']'), ('{', '}')] {
        let make = |d: usize| -> String {
            let mut s = String::new();
            for i in 0..d {
                if open == '{' {
                    if i + 1 == d {
                        s.push_str("{}");
                        break;
                    }
                    s.push_str("{\"a\":");
                } else {
                    s.push('[');
                }
            }
            let closers = if open == '{' { d - 1 } else { d };
            for _ in 0..closers {
                s.push(close);
            }
            s
        };
        assert!(validate_record(make(64).as_bytes(), Limits::DEFAULT).is_ok());
        assert_eq!(
            validate_record(make(65).as_bytes(), Limits::DEFAULT)
                .unwrap_err()
                .kind,
            ErrorKind::MaxDepthExceeded
        );
        assert_eq!(
            validate_record(make(1000).as_bytes(), Limits::DEFAULT)
                .unwrap_err()
                .kind,
            ErrorKind::MaxDepthExceeded
        );
    }

    // max_depth = 1 allows flat object, rejects nested container.
    let d1 = Limits {
        max_depth: 1,
        ..Limits::DEFAULT
    };
    assert_eq!(
        for_each_flat_field(r#"{"a":1,"b":"x"}"#, d1, |_, _| {}).unwrap(),
        2
    );
    assert_eq!(
        for_each_flat_field(r#"{"a":[]}"#, d1, |_, _| {})
            .unwrap_err()
            .kind,
        ErrorKind::MaxDepthExceeded
    );
    assert_eq!(
        for_each_flat_field(r#"{"a":{}}"#, d1, |_, _| {})
            .unwrap_err()
            .kind,
        ErrorKind::MaxDepthExceeded
    );

    // max_depth = 0 allows scalar, rejects container.
    let d0 = Limits {
        max_depth: 0,
        ..Limits::DEFAULT
    };
    assert!(validate_record(b"42", d0).is_ok());
    assert_eq!(
        validate_record(b"{}", d0).unwrap_err().kind,
        ErrorKind::MaxDepthExceeded
    );

    // max_record_bytes exact boundary.
    let lim_b = Limits {
        max_record_bytes: 7,
        ..Limits::DEFAULT
    };
    assert!(validate_ndjson_with_limits(b"{\"a\":1}\n", lim_b).is_ok());
    assert_eq!(
        validate_ndjson_with_limits(b"{\"a\":12}\n", lim_b)
            .unwrap_err()
            .kind,
        ErrorKind::MaxRecordBytesExceeded
    );
    assert_eq!(
        validate_rfc7464_with_limits(b"\x1e{\"a\":1}\n", lim_b).unwrap(),
        1
    );
    assert_eq!(
        validate_rfc7464_with_limits(b"\x1e{\"a\":12}\n", lim_b)
            .unwrap_err()
            .kind,
        ErrorKind::MaxRecordBytesExceeded
    );

    // max_tokens exact boundary (`[1,2]` = 4 tokens).
    let lim_t = Limits {
        max_tokens: 4,
        ..Limits::DEFAULT
    };
    assert!(validate_record(b"[1,2]", lim_t).is_ok());
    assert_eq!(
        validate_record(b"[1,2,3]", lim_t).unwrap_err().kind,
        ErrorKind::MaxTokensExceeded
    );

    // CRLF, LF, empty lines, no trailing newline, and forbidden whitespace/BOM.
    let stream = b"\n\r\n{\"a\":1}\r\n\r\n{\"b\":2}\n\n{\"c\":3}";
    let recs: Vec<_> = NdjsonReader::new(stream).map(Result::unwrap).collect();
    assert_eq!(recs, vec![r#"{"a":1}"#, r#"{"b":2}"#, r#"{"c":3}"#]);
    assert_eq!(validate_ndjson(b"").unwrap(), 0);
    assert_eq!(validate_ndjson(b"\n\r\n\n").unwrap(), 0);
    assert_eq!(
        validate_ndjson(b"   \n").unwrap_err().kind,
        ErrorKind::EmptyRecord
    );
    assert!(validate_ndjson(b"\xef\xbb\xbf{\"a\":1}\n").is_err());
    assert!(validate_ndjson(b"\x0b{\"a\":1}\n").is_err());
    assert!(validate_ndjson(b"\x0c{\"a\":1}\n").is_err());
    assert!(validate_ndjson("\u{00a0}{\"a\":1}\n".as_bytes()).is_err());

    // Strict RFC 8259 grammar rejections (trailing commas, leading zeros, bare literals).
    for bad in [
        r#"{"a":1,}"#,
        r#"[1,2,]"#,
        r#"[,]"#,
        r#"{,}"#,
        r#"{"a":01}"#,
        r#"{"a":-01}"#,
        r#"{"a":00}"#,
        r#"{"a":.5}"#,
        r#"{"a":1.}"#,
        r#"{"a":1e}"#,
        r#"{"a":1e+}"#,
        r#"{"a":+1}"#,
        r#"{"a":NaN}"#,
        r#"{"a":Infinity}"#,
        r#"{"a":undefined}"#,
        r#"{"a":True}"#,
        r#"{a:1}"#,
        r#"{'a':1}"#,
        r#"{"a":1} {"b":2}"#,
        r#"{"a":1"#,
        r#"[]]"#,
        r#"{}}"#,
    ] {
        assert!(
            validate_record(bad.as_bytes(), Limits::DEFAULT).is_err(),
            "accepted {bad}"
        );
    }

    // Halt-after-error guarantee on both iterators.
    let mut nr = NdjsonReader::new(b"{\"a\":1}\nBAD\n{\"c\":3}\n");
    assert_eq!(nr.next().unwrap().unwrap(), r#"{"a":1}"#);
    assert!(nr.next().unwrap().is_err());
    assert!(nr.next().is_none());

    let mut rr = Rfc7464Reader::new(b"\x1e{\"a\":1}\n\x1eBAD\x1e{\"c\":3}\n");
    assert_eq!(rr.next().unwrap().unwrap(), r#"{"a":1}"#);
    assert!(rr.next().unwrap().is_err());
    assert!(rr.next().is_none());
}

#[test]
fn fuzz_100k_plus_valid_and_corrupt_records() {
    let mut rng = Rng(0x2026_1230_0499_F001);
    let mut rec = String::with_capacity(256);
    let mut ndjson_out = Vec::with_capacity(512);
    let mut seq_out = Vec::with_capacity(512);
    let mut scratch = String::with_capacity(128);

    // 55,000 randomized valid objects round-tripped via both NDJSON & RFC 7464.
    let valid_count = 55_000_usize;
    let mut valid_fields = 0_usize;
    for i in 0..valid_count {
        gen_valid_object(&mut rng, &mut rec);
        ndjson_out.clear();
        seq_out.clear();
        write_record_ndjson(&mut ndjson_out, &rec, Limits::DEFAULT).unwrap();
        write_record_rfc7464(&mut seq_out, &rec, Limits::DEFAULT).unwrap();
        if i % 3 == 0 {
            ndjson_out.pop();
            ndjson_out.extend_from_slice(b"\r\n\n");
        }

        let got_n = NdjsonReader::new(&ndjson_out)
            .next_record()
            .unwrap()
            .unwrap();
        let got_r = Rfc7464Reader::new(&seq_out).next_record().unwrap().unwrap();
        assert_eq!(got_n, rec);
        assert_eq!(got_r, rec);

        let n_fields = for_each_flat_field(got_n, Limits::DEFAULT, |_k, v| match v {
            FieldValue::StrRaw(s) => {
                scratch.clear();
                unescape_into(s, &mut scratch).unwrap();
            }
            FieldValue::IntRaw(s) => {
                let _ = safe_i64(s);
            }
            _ => {}
        })
        .unwrap();
        valid_fields += n_fields;
    }
    assert!(valid_fields > valid_count);

    // 55,000 randomized corrupt payloads (total 110,000 records tested).
    let corrupt_count = 55_000_usize;
    let mut rejected = 0_usize;
    let mut buf = Vec::with_capacity(256);
    for i in 0..corrupt_count {
        gen_valid_object(&mut rng, &mut rec);
        buf.clear();
        buf.extend_from_slice(rec.as_bytes());
        let kind = i % 11;
        match kind {
            // Definitely invalid: trailing comma before closing brace
            0 => {
                let len = buf.len();
                buf.truncate(len - 1);
                buf.extend_from_slice(b",}");
            }
            // Definitely invalid: truncated prefix
            1 => {
                let cut = rng.range(buf.len()).max(1);
                buf.truncate(buf.len() - cut);
            }
            // Definitely invalid: leading zero number appended
            2 => {
                let len = buf.len();
                buf.truncate(len - 1);
                if len > 2 {
                    buf.push(b',');
                }
                buf.extend_from_slice(br#""lz":01}"#);
            }
            // Definitely invalid: lone surrogate
            3 => {
                let len = buf.len();
                buf.truncate(len - 1);
                if len > 2 {
                    buf.push(b',');
                }
                buf.extend_from_slice(br#""ls":"\uD83D"}"#);
            }
            // Definitely invalid: invalid UTF-8 byte
            4 => {
                let pos = rng.range(buf.len());
                buf.insert(pos, 0xFF);
            }
            // Definitely invalid: unescaped control byte
            5 => {
                let pos = rng.range(buf.len());
                let ctrl = (rng.range(0x20) as u8).min(0x1F);
                let ctrl = if matches!(ctrl, b' ' | b'\t' | b'\n' | b'\r') {
                    0x07
                } else {
                    ctrl
                };
                buf.insert(pos, ctrl);
            }
            // Definitely invalid: trailing garbage
            6 => {
                buf.extend_from_slice(b" garbage");
            }
            // Definitely invalid: invalid backslash escape
            7 => {
                let len = buf.len();
                buf.truncate(len - 1);
                if len > 2 {
                    buf.push(b',');
                }
                buf.extend_from_slice(br#""be":"\q"}"#);
            }
            // Definitely invalid RFC 7464: missing leading \x1e
            8 => {
                buf.push(b'\n');
                assert!(validate_rfc7464(&buf).is_err());
                rejected += 1;
                continue;
            }
            // Definitely invalid RFC 7464: embedded \x1e or missing LF
            9 => {
                buf.insert(0, 0x1E);
                if i % 2 == 0 {
                    buf.insert(buf.len() / 2 + 1, 0x1E);
                    buf.push(b'\n');
                }
                assert!(validate_rfc7464(&buf).is_err());
                rejected += 1;
                continue;
            }
            // Definitely invalid: nesting depth 65 DoS
            _ => {
                buf.clear();
                buf.extend(std::iter::repeat_n(b'[', 65));
                buf.extend(std::iter::repeat_n(b']', 65));
            }
        }
        assert!(
            validate_record(&buf, Limits::DEFAULT).is_err(),
            "corrupt kind={kind} iter={i} unexpectedly passed: {:?}",
            String::from_utf8_lossy(&buf)
        );
        rejected += 1;
    }
    assert_eq!(rejected, corrupt_count);
}
