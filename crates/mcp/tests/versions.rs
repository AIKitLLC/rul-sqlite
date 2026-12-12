//! Wire-level assertions complement SDKs that fill in missing defaults.
use rulite_mcp::{
    json::{self, Value},
    McpServer,
};

fn request(s: &McpServer, method: &str, version: &str) -> Value {
    let req =r#"{"id":1,"jsonrpc":"2.0","method":"METHOD","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"VERSION","io.modelcontextprotocol/clientInfo":{"name":"probe","version":"1"},"io.modelcontextprotocol/clientCapabilities":{}}}}"#.replace("METHOD",method).replace("VERSION",version);
    json::parse(&s.handle(&req).unwrap()).unwrap()
}

#[test]
fn each_line_negotiates_independently() {
    let s = McpServer::new(8);
    for method in ["tools/list", "server/discover"] {
        let resp = request(&s, method, "2026-07-28");
        let result = resp.get("result").unwrap();
        assert_eq!(result.get("resultType").unwrap().as_str(), Some("complete"));
        assert_eq!(result.get("cacheScope").unwrap().as_str(), Some("private"));
        assert_eq!(result.get("ttlMs").unwrap().as_f64(), Some(0.));
        assert!(result
            .get("_meta")
            .unwrap()
            .get("io.modelcontextprotocol/serverInfo")
            .is_some());
    }
    let unknown = request(&s, "tools/list", "1900-01-01");
    let error = unknown.get("error").unwrap();
    assert_eq!(error.get("code").unwrap().as_f64(), Some(-32022.));
    assert_eq!(
        error
            .get("data")
            .unwrap()
            .get("requested")
            .unwrap()
            .as_str(),
        Some("1900-01-01")
    );
    assert_eq!(
        request(&s, "ping", "2026-07-28")
            .get("error")
            .unwrap()
            .get("code")
            .unwrap()
            .as_f64(),
        Some(-32601.)
    );
    let malformed =s.handle(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28"}}}"#).unwrap();
    assert_eq!(
        json::parse(&malformed)
            .unwrap()
            .get("error")
            .unwrap()
            .get("code")
            .unwrap()
            .as_f64(),
        Some(-32602.)
    );
    let old = s
        .handle(r#"{"jsonrpc":"2.0","id":3,"method":"tools/list"}"#)
        .unwrap();
    assert!(json::parse(&old)
        .unwrap()
        .get("result")
        .unwrap()
        .get("resultType")
        .is_none());
}
