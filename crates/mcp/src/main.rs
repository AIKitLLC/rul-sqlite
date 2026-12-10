//! rulite-mcp server binary: line-delimited JSON-RPC 2.0 over
//! stdio (the MCP stdio transport). One request per line in, one
//! response per line out; notifications get no response.
//!
//! Usage: `rulite-mcp [--rows N]` — the snapshot is a generated
//! demo dataset of N rows (default 1,000,000, the bench size).

use std::io::{BufRead, Write};

use rulite_mcp::McpServer;

fn main() {
    let mut rows: usize = 1_000_000;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--rows" => {
                if let Some(v) = args.next() {
                    rows = v.parse().unwrap_or_else(|_| {
                        eprintln!("rulite-mcp: invalid --rows value {v:?}");
                        std::process::exit(2);
                    });
                }
            }
            other => {
                eprintln!("rulite-mcp: unknown argument {other:?} (only --rows N)");
                std::process::exit(2);
            }
        }
    }
    let server = McpServer::new(rows);
    let stdin = std::io::stdin();
    let mut out = std::io::stdout().lock();
    for line in stdin.lock().lines() {
        let line = match line {
            Ok(l) => l,
            Err(_) => break,
        };
        if line.trim().is_empty() {
            continue;
        }
        if let Some(resp) = server.handle(&line) {
            let _ = writeln!(out, "{resp}");
            let _ = out.flush();
        }
    }
}
