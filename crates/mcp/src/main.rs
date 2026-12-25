//! rulite-mcp server binary: line-delimited JSON-RPC 2.0 over
//! stdio (the MCP stdio transport). One request per line in, one
//! response per line out; notifications get no response.
//!
//! Usage:
//! - `rulite-mcp [--rows N]` — demo mode: the snapshot is a
//!   generated demo dataset of N rows (default 1,000,000, the
//!   bench size).
//! - `rulite-mcp --pack <pack.json> [--pack <pack.json> …]` —
//!   external snapshot mode (issue #141): each pack manifest is
//!   loaded and verified (sha256 + row counts) before serving;
//!   a pack that does not verify refuses the whole start. The
//!   `RULITE_MCP_PACKS` env var (comma-separated pack.json
//!   paths) is the config-file equivalent. When packs are
//!   given and `--rows` is not, the demo dataset is empty
//!   (pack-only serving); pass `--rows N` explicitly to serve
//!   the demo alongside the packs.

use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::time::Instant;

use rulite_mcp::McpServer;
use rulite_mcp::{
    json::{self, Value},
    packs,
};

fn fail(msg: String) -> ! {
    eprintln!("rulite-mcp: {msg}");
    std::process::exit(2);
}

const SKILL: &str = include_str!("../SKILL.md");

fn topics() -> impl Iterator<Item = (&'static str, &'static str)> {
    SKILL
        .split("\n## ")
        .skip(1)
        .map(|section| section.split_once('\n').expect("skill heading"))
}

/// Maximum JSON-RPC request line size read from stdin before rejecting and
/// draining to the next newline (prevents unbounded line allocation DoS).
const MAX_LINE_BYTES: usize = 8 * 1024 * 1024;

/// Reads one newline-delimited UTF-8 line bounded to `max_bytes`.
/// Returns `Ok(None)` at EOF, `Ok(Some(Ok(line)))` for a valid bounded line,
/// `Ok(Some(Err(msg)))` after draining an oversized line, and `Err(InvalidData)`
/// after draining an invalid UTF-8 line.
fn read_bounded_line(
    reader: &mut impl BufRead,
    max_bytes: usize,
) -> std::io::Result<Option<Result<String, String>>> {
    let mut buf = Vec::new();
    let mut oversized = false;
    loop {
        let avail = reader.fill_buf()?;
        if avail.is_empty() {
            if buf.is_empty() && !oversized {
                return Ok(None);
            }
            break;
        }
        if let Some(nl) = avail.iter().position(|&b| b == b'\n') {
            if !oversized {
                if buf.len().saturating_add(nl) > max_bytes {
                    oversized = true;
                    buf.clear();
                } else {
                    buf.extend_from_slice(&avail[..nl]);
                }
            }
            reader.consume(nl + 1);
            break;
        }
        let chunk_len = avail.len();
        if !oversized {
            if buf.len().saturating_add(chunk_len) > max_bytes {
                oversized = true;
                buf.clear();
            } else {
                buf.extend_from_slice(avail);
            }
        }
        reader.consume(chunk_len);
    }
    if oversized {
        return Ok(Some(Err(format!(
            "request line exceeds cap of {max_bytes} bytes"
        ))));
    }
    if buf.last() == Some(&b'\r') {
        buf.pop();
    }
    match String::from_utf8(buf) {
        Ok(s) => Ok(Some(Ok(s))),
        Err(_) => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "invalid utf-8",
        )),
    }
}

fn main() {
    let argv: Vec<_> = std::env::args().skip(1).collect();
    match argv.first().map(String::as_str) {
        Some("--version") | Some("-V") if argv.len() == 1 => {
            println!(
                "rulite-mcp {} (rul {})",
                rulite_mcp::server_version(),
                rulite_mcp::RUL_REV
            );
            return;
        }
        Some("explain") if argv.len() == 3 && argv[2] == "--json" => {
            let entry = rulite_mcp::explain(&argv[1])
                .unwrap_or_else(|| fail(format!("unknown diagnostic {}", argv[1])));
            println!("{}", rulite_mcp::json::stringify(&entry));
            return;
        }
        Some("skills") if argv.len() == 1 => {
            for (name, _) in topics() {
                println!("{name}");
            }
            return;
        }
        Some("skill") if argv.len() == 2 => {
            let topic = &argv[1];
            let text = if topic == "--full" {
                SKILL
            } else {
                topics()
                    .find(|(name, _)| name == topic)
                    .unwrap_or_else(|| fail(format!("unknown skill {topic}")))
                    .1
            };
            print!("{text}");
            return;
        }
        _ => {}
    }
    let mut rows: Option<usize> = None;
    let mut pack_paths: Vec<PathBuf> = Vec::new();
    let mut best_practices_path: Option<PathBuf> = std::env::var("RULITE_BEST_PRACTICES")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let mut direct_tools = match std::env::var("RULITE_MCP_DIRECT_TOOLS") {
        Ok(v) => rulite_mcp::catalog::DirectToolsMode::parse_flag(&v).unwrap_or_else(|e| fail(e)),
        Err(_) => rulite_mcp::catalog::DirectToolsMode::Off,
    };
    if let Ok(env) = std::env::var("RULITE_MCP_PACKS") {
        for p in env.split(',') {
            let p = p.trim();
            if !p.is_empty() {
                pack_paths.push(PathBuf::from(p));
            }
        }
    }
    let mut calls = vec![];
    let mut args = argv.into_iter();
    while let Some(a) = args.next() {
        match a.as_str() {
            "context" => {
                if args.next().as_deref() != Some("--budget") {
                    fail("expected context --budget N".into());
                }
                let n = args
                    .next()
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or_else(|| fail("invalid budget".into()));
                let mut fields = vec![("budget", json::num(n as f64))];
                if args.as_slice().first().is_some_and(|v| v == "--source") {
                    args.next();
                    let path = args
                        .next()
                        .unwrap_or_else(|| fail("missing source path".into()));
                    fields.push((
                        "source",
                        Value::Str(
                            std::fs::read_to_string(path).unwrap_or_else(|e| fail(e.to_string())),
                        ),
                    ));
                }
                calls.push((
                    "rulite.execute",
                    json::obj(vec![
                        ("op", Value::Str("context".into())),
                        ("arguments", json::obj(fields)),
                    ]),
                ));
            }
            "search" | "execute" => {
                let raw = args
                    .next()
                    .unwrap_or_else(|| fail(format!("{a} needs JSON arguments")));
                let args = json::parse(&raw).unwrap_or_else(|e| fail(e.to_string()));
                calls.push((
                    if a == "search" {
                        "rulite.search"
                    } else {
                        "rulite.execute"
                    },
                    args,
                ));
            }
            "--rows" => {
                let v = args
                    .next()
                    .unwrap_or_else(|| fail("--rows needs a value".to_string()));
                rows = Some(
                    v.parse()
                        .unwrap_or_else(|_| fail(format!("invalid --rows value {v:?}"))),
                );
            }
            "--pack" => {
                let v = args
                    .next()
                    .unwrap_or_else(|| fail("--pack needs a pack.json path".to_string()));
                pack_paths.push(PathBuf::from(v));
            }
            "--best-practices" => {
                let v = args
                    .next()
                    .unwrap_or_else(|| fail("--best-practices needs a JSON file path".to_string()));
                best_practices_path = Some(PathBuf::from(v));
            }
            "--expose-direct-tools" => {
                direct_tools = rulite_mcp::catalog::DirectToolsMode::Codegraph;
            }
            other if other.starts_with("--expose-direct-tools=") => {
                let v = &other["--expose-direct-tools=".len()..];
                direct_tools =
                    rulite_mcp::catalog::DirectToolsMode::parse_flag(v).unwrap_or_else(|e| fail(e));
            }
            other => {
                fail(format!(
                    "unknown argument {other:?} (usage: rulite-mcp [--version] [--rows N] [--pack <pack.json> …] [--best-practices <path>] [--expose-direct-tools[=codegraph|all|off]])"
                ));
            }
        }
    }

    let packs = if pack_paths.is_empty() {
        Vec::new()
    } else {
        let t0 = Instant::now();
        let loaded = packs::load_packs(&pack_paths)
            .unwrap_or_else(|e| fail(format!("external snapshot load refused: {e}")));
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        for p in &loaded {
            eprintln!(
                "rulite-mcp: loaded snapshot {:?} version {:?} ({} tables, {} rows, store epoch {})",
                p.name,
                p.version,
                p.tables.len(),
                p.total_rows(),
                p.epoch
            );
        }
        eprintln!(
            "rulite-mcp: {} external snapshot(s) verified + loaded in {ms:.1} ms",
            loaded.len()
        );
        loaded
    };
    // Pack-only by default when packs are configured; the demo
    // dataset is served alongside only on explicit --rows.
    let rows = rows.unwrap_or(if packs.is_empty() { 1_000_000 } else { 0 });
    let mut server = McpServer::new_with_packs(rows, packs).with_direct_tools(direct_tools);
    if let Some(bp_path) = best_practices_path {
        server = server.with_best_practices_path(bp_path);
    }
    if !calls.is_empty() {
        let mut failed = false;
        for (name, args) in calls {
            let params = json::obj(vec![("name", Value::Str(name.into())), ("arguments", args)]);
            let response = server
                .tools_call(Some(&params))
                .unwrap_or_else(|(_, e)| fail(e));
            failed |= response.get("isError") == Some(&Value::Bool(true));
            println!("{}", json::stringify(&response));
        }
        if failed {
            std::process::exit(1);
        }
        return;
    }
    let stdin = std::io::stdin();
    let mut reader = stdin.lock();
    let mut out = std::io::stdout().lock();
    loop {
        let line = match read_bounded_line(&mut reader, MAX_LINE_BYTES) {
            Ok(None) => break,
            Ok(Some(Ok(l))) => l,
            Ok(Some(Err(msg))) => {
                let err_resp = rulite_mcp::json::stringify(&rulite_mcp::json::obj(vec![
                    ("jsonrpc", Value::Str("2.0".into())),
                    ("id", Value::Null),
                    (
                        "error",
                        rulite_mcp::json::obj(vec![
                            ("code", rulite_mcp::json::num(-32700.0)),
                            ("message", Value::Str(format!("parse error: {msg}"))),
                        ]),
                    ),
                ]));
                if writeln!(out, "{err_resp}").is_err() || out.flush().is_err() {
                    break;
                }
                continue;
            }
            // The bad line is already consumed. It cannot be JSON, so let
            // `handle` answer with its parse error and keep serving.
            Err(e) if e.kind() == std::io::ErrorKind::InvalidData => "\u{FFFD}".to_string(),
            Err(_) => break,
        };
        if line.trim().is_empty() {
            continue;
        }
        if let Some(resp) = server.handle(&line) {
            if writeln!(out, "{resp}").is_err() || out.flush().is_err() {
                break;
            }
        }
    }
}
