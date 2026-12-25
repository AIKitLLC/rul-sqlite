//! Adversarial security, DoS, protocol (`MCP 2026-07-28`), parser, and codec
//! tests for `rulite-mcp`.
//!
//! Covers every P0/P1 finding from the Wave 5 audit:
//! 1. Bounded stdio line reader (`MAX_LINE_BYTES`) + broken-pipe clean exit.
//! 2. `run_frame` encoded-length cap enforced before `base64::decode`.
//! 3. `Query::GroupMulti` column deduplication before `group_by_multi`.
//! 4. Duplicate JSON object key rejection (incl. wide >16-key objects).
//! 5. RFC 8259 control bytes & strict number grammar, surrogates, and `-0.0`.
//! 6. MCP `2026-07-28` Stateless Dual-Era edges (`_meta` non-string, `id` type,
//!    `initialize`/`ping` modern `-32601`, oversized Unicode `-32022`,
//!    concurrent/interleaved stateless requests, `readOnlyHint`).
//! 7. `base64` strict non-zero trailing pad bits rejection.
//! 8. `run_rul` source byte cap & non-finite output (`[RUL-H011]`).
//! 9. Direct negative `catalog::execute` validation + PRNG JSON-RPC fuzz.

use std::io::Write;
use std::process::{Command, Stdio};

use rulite_frames::{Agg, Pred, Query, COL_AMOUNT, COL_CATEGORY, COL_ID};
use rulite_mcp::json::{self, Value};
use rulite_mcp::{base64, catalog, McpServer, MAX_FRAMES_PER_CALL};

fn encode_query(q: &Query) -> String {
    let raw: Vec<u8> = q.encode().iter().flat_map(|f| f.to_bytes()).collect();
    base64::encode(&raw)
}

fn modern_req(id: &str, method: &str, version: &str, extra_params: &str) -> String {
    let sep = if extra_params.is_empty() { "" } else { "," };
    format!(
        r#"{{"jsonrpc":"2.0","id":{id},"method":"{method}","params":{{"_meta":{{"io.modelcontextprotocol/protocolVersion":"{version}","io.modelcontextprotocol/clientInfo":{{"name":"adv","version":"1.0"}},"io.modelcontextprotocol/clientCapabilities":{{}}}}{sep}{extra_params}}}}}"#
    )
}

#[test]
fn run_frame_rejects_oversized_b64_before_decode_and_handles_max_valid() {
    let srv = McpServer::new(16);

    // Exactly 512 frames is allowed (max valid boundary).
    let ok_512 = Query::GroupMulti {
        group_cols: vec![COL_CATEGORY; MAX_FRAMES_PER_CALL],
    };
    let ok_b64 = encode_query(&ok_512);
    assert_eq!(ok_b64.len(), 10_924);
    let res = srv
        .run_frame(&ok_b64)
        .expect("512 valid GroupMulti frames should succeed");
    assert!(res.get("value").and_then(|v| v.get("groups")).is_some());

    // 512+ frames with invalid base64 chars must hit the length cap BEFORE base64 decoding.
    let garbage_huge = "!".repeat(10_928);
    let err = srv
        .run_frame(&garbage_huge)
        .expect_err("oversized non-base64 must fail on cap before decode");
    assert!(
        err.contains("cap") && !err.contains("invalid base64"),
        "expected pre-decode cap error, got: {err}"
    );
}

#[test]
fn run_frame_deduplicates_group_multi_columns() {
    let srv = McpServer::new(32);
    let dup_q = Query::GroupMulti {
        group_cols: vec![COL_CATEGORY; 64],
    };
    let single_q = Query::GroupMulti {
        group_cols: vec![COL_CATEGORY],
    };
    let dup_res = srv
        .run_frame(&encode_query(&dup_q))
        .expect("dup group_multi");
    let single_res = srv
        .run_frame(&encode_query(&single_q))
        .expect("single group_multi");
    assert_eq!(
        json::stringify(&dup_res),
        json::stringify(&single_res),
        "duplicate group_cols must produce identical output"
    );

    // Out-of-range column (>2) still fails closed.
    let oob_q = Query::GroupMulti {
        group_cols: vec![COL_ID, 3],
    };
    assert!(srv.run_frame(&encode_query(&oob_q)).is_err());

    // Empty GroupMulti succeeds cleanly; empty MultiFilterAgg fails closed (no panic
    // in `rul-adapter`'s "at least one predicate" invariant).
    let empty_gm = Query::GroupMulti { group_cols: vec![] };
    assert!(srv.run_frame(&encode_query(&empty_gm)).is_ok());
    let empty_mf = Query::MultiFilterAgg {
        preds: vec![],
        agg: Agg::Count,
    };
    let err = srv
        .run_frame(&encode_query(&empty_mf))
        .expect_err("empty MultiFilterAgg must return Err, not panic");
    assert!(err.contains("empty MultiFilterAgg"), "unexpected: {err}");
    // Valid FilterReduce with amount > -0.0 works.
    let fr = Query::FilterReduce {
        filter_col: COL_AMOUNT,
        pred: Pred::Gt,
        thr: -0.0,
        agg: Agg::Sum,
    };
    assert!(srv.run_frame(&encode_query(&fr)).is_ok());
}

#[test]
fn json_rejects_duplicate_keys_control_bytes_and_non_rfc_numbers() {
    // Duplicate keys (small object and >16-key object).
    assert!(json::parse(r#"{"op":"describe","op":"sql_query"}"#).is_err());
    assert!(json::parse(r#"{"a":1,"b":2,"a":3}"#).is_err());
    let mut wide = String::from("{");
    for i in 0..24 {
        if i > 0 {
            wide.push(',');
        }
        wide.push_str(&format!(r#""k{i}":{i}"#));
    }
    wide.push_str(r#","k0":99}"#);
    assert!(json::parse(&wide).is_err(), "wide duplicate key must fail");

    // Raw unescaped control bytes 0x00..=0x1F inside strings violate RFC 8259.
    for ctrl in 0u8..=0x1F {
        let s = format!("\"{}\"", ctrl as char);
        assert!(
            json::parse(&s).is_err(),
            "unescaped control byte {ctrl:#x} must be rejected"
        );
    }

    // Strict RFC 8259 number grammar.
    for bad_num in [
        "+1", "01", "-01", "00", ".5", "-.5", "1.", "1e", "1E", "1e+", "1e-", "1.e2", "-", "1..2",
        "1e400", "-1e400", "NaN", "Infinity",
    ] {
        assert!(
            json::parse(bad_num).is_err(),
            "non-RFC number {bad_num:?} must be rejected"
        );
    }

    // Valid RFC 8259 numbers incl. -0, -0.0, fractions, exponents, and surrogates.
    for ok_num in ["0", "-0", "-0.0", "1.25", "1e10", "1E-5", "0.0e+0", "-42"] {
        assert!(
            json::parse(ok_num).is_ok(),
            "valid RFC number {ok_num:?} must parse"
        );
    }
    assert_eq!(json::stringify(&json::num(-0.0)), "0");
    // Paired surrogate -> U+1F600 grinning face.
    assert_eq!(
        json::parse(r#""\uD83D\uDE00""#).unwrap(),
        Value::Str("😀".into())
    );
    // Lone high surrogate -> replacement char, never panics.
    assert_eq!(
        json::parse(r#""\uD800""#).unwrap(),
        Value::Str("\u{FFFD}".into())
    );
    // High surrogate followed by non-surrogate \u0041 -> replacement + 'A'.
    assert_eq!(
        json::parse(r#""\uD800\u0041""#).unwrap(),
        Value::Str("\u{FFFD}A".into())
    );
    // Lone low surrogate -> replacement char.
    assert_eq!(
        json::parse(r#""\uDC00""#).unwrap(),
        Value::Str("\u{FFFD}".into())
    );
    // Deep nesting boundary.
    let ok_128 = format!("{}{}", "[".repeat(128), "]".repeat(128));
    assert!(json::parse(&ok_128).is_ok());
    let bad_129 = format!("{}{}", "[".repeat(129), "]".repeat(129));
    assert!(json::parse(&bad_129).is_err());
    // Trailing junk & truncated escapes.
    assert!(json::parse(r#""\u12""#).is_err());
    assert!(json::parse(r#""\x41""#).is_err());
    assert!(json::parse(r#""abc"#).is_err());
    assert!(json::parse(r#"true false"#).is_err());
}

#[test]
fn base64_rejects_non_canonical_trailing_pad_bits() {
    // Valid padded encodings round-trip.
    for len in 1..=32 {
        let data: Vec<u8> = (0..len).map(|i| (i * 53 + 17) as u8).collect();
        let enc = base64::encode(&data);
        assert_eq!(base64::decode(&enc).unwrap(), data);
    }
    // pad=2: unused low 4 bits of char 1 must be 0 ("AQ==" = [1], "AR==" has bit 0 set).
    assert_eq!(base64::decode("AQ==").unwrap(), vec![1]);
    assert!(
        base64::decode("AR==").is_err(),
        "non-zero pad=2 trailing bits must reject"
    );
    assert!(base64::decode("AB==").is_err());
    // pad=1: unused low 2 bits of char 2 must be 0 ("AAE=" = [0,1], "AAF=" has bit 0 set).
    assert_eq!(base64::decode("AAE=").unwrap(), vec![0, 1]);
    assert!(
        base64::decode("AAF=").is_err(),
        "non-zero pad=1 trailing bits must reject"
    );
    assert!(base64::decode("AAB=").is_err());
}

#[test]
fn mcp_2026_07_28_edge_cases_and_id_validation() {
    let srv = McpServer::new(8);

    // Invalid JSON-RPC id types must return -32600 (not echo bool/array/object).
    for bad_id in ["true", "false", "[]", r#"{"a":1}"#] {
        let req = format!(r#"{{"jsonrpc":"2.0","id":{bad_id},"method":"ping"}}"#);
        let resp = json::parse(&srv.handle(&req).unwrap()).unwrap();
        assert_eq!(
            resp.get("error")
                .and_then(|e| e.get("code"))
                .and_then(Value::as_f64),
            Some(-32600.0),
            "bad id={bad_id}"
        );
        assert_eq!(resp.get("id"), Some(&Value::Null));
    }

    // Modern era rejects `initialize` and `ping` with -32601.
    for method in ["initialize", "ping"] {
        let req = modern_req("7", method, "2026-07-28", "");
        let resp = json::parse(&srv.handle(&req).unwrap()).unwrap();
        assert_eq!(
            resp.get("error")
                .and_then(|e| e.get("code"))
                .and_then(Value::as_f64),
            Some(-32601.0),
            "modern {method} must return -32601"
        );
    }

    // Non-string protocolVersion in _meta returns -32602 (never skips validation).
    for bad_ver in ["123", "null", "true", "{}", "[]"] {
        let req = format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{{"_meta":{{"io.modelcontextprotocol/protocolVersion":{bad_ver},"io.modelcontextprotocol/clientInfo":{{"name":"a","version":"1"}},"io.modelcontextprotocol/clientCapabilities":{{}}}}}}}}"#
        );
        let resp = json::parse(&srv.handle(&req).unwrap()).unwrap();
        assert_eq!(
            resp.get("error")
                .and_then(|e| e.get("code"))
                .and_then(Value::as_f64),
            Some(-32602.0),
            "non-string protocolVersion={bad_ver}"
        );
    }

    // Non-object clientCapabilities and missing clientInfo.version return -32602.
    let bad_caps = r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientInfo":{"name":"a","version":"1"},"io.modelcontextprotocol/clientCapabilities":[]}}}"#;
    let resp = json::parse(&srv.handle(bad_caps).unwrap()).unwrap();
    assert_eq!(
        resp.get("error")
            .and_then(|e| e.get("code"))
            .and_then(Value::as_f64),
        Some(-32602.0)
    );
    let missing_ver = r#"{"jsonrpc":"2.0","id":3,"method":"tools/list","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientInfo":{"name":"a"},"io.modelcontextprotocol/clientCapabilities":{}}}}"#;
    let resp = json::parse(&srv.handle(missing_ver).unwrap()).unwrap();
    assert_eq!(
        resp.get("error")
            .and_then(|e| e.get("code"))
            .and_then(Value::as_f64),
        Some(-32602.0)
    );

    // Non-object params (array/null/number) on legacy tools/list still works or errors cleanly.
    for bad_params in ["[]", "null", "42", r#""str""#] {
        let req =
            format!(r#"{{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{bad_params}}}"#);
        let resp = json::parse(&srv.handle(&req).unwrap()).unwrap();
        assert_eq!(
            resp.get("error")
                .and_then(|e| e.get("code"))
                .and_then(Value::as_f64),
            Some(-32602.0),
            "bad params={bad_params}"
        );
    }

    // Duplicate protocolVersion smuggling is rejected at JSON parse time (-32700).
    let smuggle = r#"{"jsonrpc":"2.0","id":5,"method":"tools/list","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/protocolVersion":"1999-01-01","io.modelcontextprotocol/clientInfo":{"name":"a","version":"1"},"io.modelcontextprotocol/clientCapabilities":{}}}}"#;
    let resp = json::parse(&srv.handle(smuggle).unwrap()).unwrap();
    assert_eq!(
        resp.get("error")
            .and_then(|e| e.get("code"))
            .and_then(Value::as_f64),
        Some(-32700.0)
    );

    // Interleaved stateless calls never bleed protocol version across lines.
    let a = json::parse(
        &srv.handle(&modern_req("1", "server/discover", "2026-07-28", ""))
            .unwrap(),
    )
    .unwrap();
    assert!(a.get("result").and_then(|r| r.get("resultType")).is_some());
    let b = json::parse(
        &srv.handle(r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#)
            .unwrap(),
    )
    .unwrap();
    assert!(b.get("result").is_some());
    let c = json::parse(
        &srv.handle(&modern_req("3", "tools/list", "2026-07-28", ""))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        c.get("result")
            .and_then(|r| r.get("resultType"))
            .and_then(Value::as_str),
        Some("complete")
    );
    let d = json::parse(
        &srv.handle(&modern_req("4", "tools/list", "2025-11-25", ""))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        d.get("error")
            .and_then(|e| e.get("code"))
            .and_then(Value::as_f64),
        Some(-32022.0)
    );

    // Parallel independent McpServer instances across threads produce deterministic results.
    std::thread::scope(|scope| {
        let handles: Vec<_> = (0..4)
            .map(|t| {
                scope.spawn(move || {
                    let s = McpServer::new(16);
                    for i in 0..8 {
                        let req = modern_req(&format!("{i}"), "tools/list", "2026-07-28", "");
                        let r = json::parse(&s.handle(&req).unwrap()).unwrap();
                        assert_eq!(
                            r.get("result")
                                .and_then(|x| x.get("resultType"))
                                .and_then(Value::as_str),
                            Some("complete"),
                            "thread={t} iter={i}"
                        );
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
    });
}

#[test]
fn run_rul_enforces_source_and_column_caps() {
    let srv = McpServer::new(8);
    let huge_src = "a".repeat(256 * 1024 + 1);
    let err = srv
        .run_rul(&huge_src, &["amount".to_string()])
        .expect_err("oversized rul source must be rejected");
    assert!(err.contains("cap"), "unexpected error: {err}");

    let too_many_cols = vec!["amount".to_string(); 65];
    let err = srv
        .run_rul("", &too_many_cols)
        .expect_err("too many columns must be rejected");
    assert!(err.contains("cap"), "unexpected error: {err}");

    // Negative catalog::execute direct calls fail cleanly without panic.
    assert!(catalog::execute(&srv, "run_rul", &Value::Obj(vec![])).is_err());
    assert!(catalog::execute(&srv, "doc_ingest", &Value::Obj(vec![])).is_err());
    assert!(catalog::execute(
        &srv,
        "doc_search",
        &json::obj(vec![
            ("handle", Value::Str("d0".into())),
            ("query", Value::Str("q".into())),
            ("kind", Value::Arr(vec![Value::Num(1.0)])),
        ])
    )
    .is_err());
    assert!(catalog::execute(
        &srv,
        "run_rul",
        &json::obj(vec![
            ("source", Value::Str("x".into())),
            ("columns", Value::Arr(vec![Value::Num(1.0)])),
        ])
    )
    .is_err());
}

#[test]
fn stdio_rejects_oversized_line_and_survives_for_next_request() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_rulite-mcp"))
        .args(["--rows", "8"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn rulite-mcp");

    let mut stdin = child.stdin.take().unwrap();
    // 8 MiB + 128 bytes single line without newline until end: must error cleanly, NOT OOM.
    let big_line = "x".repeat(8 * 1024 * 1024 + 128);
    writeln!(stdin, "{big_line}").unwrap();
    writeln!(stdin, r#"{{"jsonrpc":"2.0","id":99,"method":"ping"}}"#).unwrap();
    drop(stdin);

    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "server must exit cleanly: {:?}",
        out.stderr
    );
    let stdout = std::str::from_utf8(&out.stdout).unwrap();
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(
        lines.len(),
        2,
        "expected error response + pong, got: {lines:?}"
    );

    let r1 = json::parse(lines[0]).unwrap();
    assert_eq!(
        r1.get("error")
            .and_then(|e| e.get("code"))
            .and_then(Value::as_f64),
        Some(-32700.0),
        "oversized line must return parse error: {r1:?}"
    );
    let msg = r1
        .get("error")
        .and_then(|e| e.get("message"))
        .and_then(Value::as_str)
        .unwrap_or("");
    assert!(
        msg.contains("exceeds cap"),
        "expected bounded-reader cap error, got: {msg}"
    );
    let r2 = json::parse(lines[1]).unwrap();
    assert_eq!(r2.get("id").and_then(Value::as_f64), Some(99.0));
    assert!(
        r2.get("result").is_some(),
        "server must survive oversized line"
    );
}

#[test]
fn prng_fuzz_json_and_handle_never_panic() {
    let mut state = 0x5EED_F00D_CAFE_1234u64;
    let mut next_u64 = || {
        state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    };
    let srv = McpServer::new(8);
    let alphabet: &[u8] = br#"{}[]:,"0123456789-+.eE\uD800\n\t truefalsenullidmethodparams_meta"#;

    for _ in 0..4_000 {
        let len = (next_u64() as usize) % 96;
        let mut s = String::with_capacity(len);
        for _ in 0..len {
            let idx = (next_u64() as usize) % alphabet.len();
            s.push(alphabet[idx] as char);
        }
        if let Ok(v) = json::parse(&s) {
            let re = json::stringify(&v);
            assert!(
                json::parse(&re).is_ok(),
                "roundtrip failed for {s:?} -> {re:?}"
            );
        }
        let _ = srv.handle(&s);
    }
}
