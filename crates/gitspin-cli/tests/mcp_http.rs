//! Independent loopback client for the merged gitspin HTTP surface.
//!
//! Modeled on hydra `examples/notes/tests/mcp_http.rs`: the fake provider
//! keeps every request offline, and one listener must serve both the
//! generated REST routes and the generated MCP tools at `/mcp`.

use std::{fmt::Write as _, net::SocketAddr, sync::Arc, time::Duration};

use gitspin_cli::{http_router, AppState, GENERATED_MCP_JSON};
use gitspin_core::{
    CommitSummary, ContributionProvider, ContributorSummary, LinesChanged, PageLimit,
    ProviderError, RepoRef, ReviewSummary, TimeWindow,
};
use serde_json::{json, Value};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::oneshot,
};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;

/// In-memory provider; no network and no credentials.
struct FixtureProvider;

#[async_trait::async_trait]
impl ContributionProvider for FixtureProvider {
    fn name(&self) -> &'static str {
        "github"
    }

    async fn contributors(
        &self,
        _repos: &[RepoRef],
        _window: &TimeWindow,
        _pages: PageLimit,
    ) -> Result<Vec<ContributorSummary>, ProviderError> {
        Ok(vec![ContributorSummary {
            login: "shiv".into(),
            commit_count: 7,
        }])
    }

    async fn commits(
        &self,
        _repos: &[RepoRef],
        _window: &TimeWindow,
        _pages: PageLimit,
    ) -> Result<Vec<CommitSummary>, ProviderError> {
        Ok(vec![CommitSummary {
            id: "abc".into(),
            author: Some("shiv".into()),
            message: "feat: bootstrap".into(),
            additions: 10,
            deletions: 2,
        }])
    }

    async fn lines_changed(
        &self,
        _repos: &[RepoRef],
        _window: &TimeWindow,
        _pages: PageLimit,
    ) -> Result<LinesChanged, ProviderError> {
        Ok(LinesChanged {
            added: 10,
            removed: 2,
        })
    }

    async fn reviews(
        &self,
        _repos: &[RepoRef],
        _window: &TimeWindow,
        _pages: PageLimit,
    ) -> Result<Vec<ReviewSummary>, ProviderError> {
        Ok(vec![ReviewSummary {
            pr_number: 1,
            reviewer: "alice".into(),
            state: "approved".into(),
            submitted_at: None,
        }])
    }
}

fn metadata() -> Value {
    json!({
        "_meta": {
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientCapabilities": {}
        }
    })
}

async fn post_json_with_origin(
    address: SocketAddr,
    method: &str,
    name: Option<&str>,
    params: Value,
    id: u64,
    origin: Option<&str>,
) -> (u16, String, Value) {
    let body = json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params
    })
    .to_string();
    let mut request = format!(
        "POST /mcp HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\nContent-Type: application/json\r\nAccept: application/json, text/event-stream\r\nMCP-Protocol-Version: 2026-07-28\r\nMcp-Method: {method}\r\nContent-Length: {}\r\n",
        body.len()
    );
    if let Some(name) = name {
        let _ = write!(request, "Mcp-Name: {name}\r\n");
    }
    if let Some(origin) = origin {
        let _ = write!(request, "Origin: {origin}\r\n");
    }
    request.push_str("\r\n");

    let response = http_roundtrip(address, request.as_bytes(), body.as_bytes()).await;
    parse_response(&response)
}

async fn post_json(
    address: SocketAddr,
    method: &str,
    name: Option<&str>,
    params: Value,
    id: u64,
) -> (u16, String, Value) {
    post_json_with_origin(address, method, name, params, id, None).await
}

async fn http_get(address: SocketAddr, path: &str) -> (u16, String, String) {
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\nAccept: application/json\r\n\r\n"
    );
    let response = http_roundtrip(address, request.as_bytes(), b"").await;
    let separator = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("HTTP response headers");
    let header_text = String::from_utf8(response[..separator].to_vec()).unwrap();
    let body = String::from_utf8(response[separator + 4..].to_vec()).unwrap();
    let status = header_text
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    (status, header_text, body)
}

async fn http_roundtrip(address: SocketAddr, head: &[u8], body: &[u8]) -> Vec<u8> {
    tokio::time::timeout(REQUEST_TIMEOUT, async {
        let mut stream = TcpStream::connect(address).await.unwrap();
        stream.write_all(head).await.unwrap();
        stream.write_all(body).await.unwrap();
        let mut response = Vec::new();
        stream
            .take((MAX_RESPONSE_BYTES + 1) as u64)
            .read_to_end(&mut response)
            .await
            .unwrap();
        response
    })
    .await
    .expect("HTTP request exceeded its per-request timeout")
}

fn parse_response(response: &[u8]) -> (u16, String, Value) {
    assert!(
        response.len() <= MAX_RESPONSE_BYTES,
        "HTTP response exceeded the configured size limit"
    );
    let separator = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("HTTP response headers");
    let header_bytes = &response[..separator];
    let body_bytes = &response[separator + 4..];
    let header_text = String::from_utf8(header_bytes.to_vec()).unwrap();
    let status = header_text
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let value = serde_json::from_slice(body_bytes).unwrap();
    (status, header_text, value)
}

#[tokio::test]
async fn merged_listener_serves_generated_mcp_tools_and_rest() {
    let app = http_router(AppState::with_provider(Arc::new(FixtureProvider))).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (shutdown, shutdown_signal) = oneshot::channel();
    let server = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async {
                let _ = shutdown_signal.await;
            })
            .await
            .unwrap();
    });

    // The 2026-07-28 runtime's discovery handshake is `server/discover` (the
    // successor to the legacy `initialize` request); it must report the
    // gitspin server identity and the single supported protocol.
    let (discover_status, _, discover) =
        post_json(address, "server/discover", None, metadata(), 1).await;
    assert_eq!(discover_status, 200);
    assert_eq!(discover["result"]["resultType"], "complete");
    assert_eq!(
        discover["result"]["supportedVersions"],
        json!(["2026-07-28"])
    );
    assert_eq!(
        discover["result"]["_meta"]["io.modelcontextprotocol/serverInfo"]["name"],
        "gitspin"
    );
    println!("POST server/discover => HTTP {discover_status}; {discover}");

    let (list_status, _, list) = post_json(address, "tools/list", None, metadata(), 2).await;
    assert_eq!(list_status, 200);
    let generated: Value = serde_json::from_str(GENERATED_MCP_JSON).unwrap();
    let tools = list["result"]["tools"].as_array().expect("tools array");
    assert_eq!(tools.len(), 6);
    assert_eq!(list["result"]["tools"], generated["tools"]);
    let mut names: Vec<&str> = tools
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    names.sort_unstable();
    assert_eq!(
        names,
        [
            "aggregate_contributors",
            "lines_changed",
            "list_commits",
            "list_contributors",
            "list_reviews",
            "provider_info"
        ]
    );
    println!("POST tools/list => HTTP {list_status}; {list}");

    let mut call_params = metadata();
    call_params["name"] = json!("list_contributors");
    call_params["arguments"] =
        json!({"provider": "github", "owner": "TechGodHQ", "repo": "gitspin"});
    let (call_status, _, call) = post_json(
        address,
        "tools/call",
        Some("list_contributors"),
        call_params,
        3,
    )
    .await;
    assert_eq!(call_status, 200);
    assert_eq!(call["result"]["resultType"], "complete");
    assert_eq!(call["result"]["structuredContent"][0]["login"], "shiv");
    assert_eq!(call["result"]["structuredContent"][0]["commit_count"], 7);
    println!("POST tools/call list_contributors => HTTP {call_status}; {call}");

    let mut origin_params = metadata();
    origin_params["name"] = json!("list_contributors");
    origin_params["arguments"] =
        json!({"provider": "github", "owner": "TechGodHQ", "repo": "gitspin"});
    let (origin_status, origin_headers, origin_error) = post_json_with_origin(
        address,
        "tools/call",
        Some("list_contributors"),
        origin_params,
        4,
        Some("https://untrusted.example"),
    )
    .await;
    assert_eq!(origin_status, 403);
    assert_eq!(origin_error["error"]["code"], -32600);
    assert_eq!(origin_error["error"]["message"], "Origin rejected");
    assert!(!origin_headers
        .to_ascii_lowercase()
        .contains("access-control-"));
    println!("POST tools/call list_contributors (rejected Origin) => HTTP {origin_status} {origin_error}");

    let mut unknown_params = metadata();
    unknown_params["name"] = json!("undeclared_fixture_tool");
    unknown_params["arguments"] = json!({});
    let (unknown_status, _, unknown_error) = post_json(
        address,
        "tools/call",
        Some("undeclared_fixture_tool"),
        unknown_params,
        5,
    )
    .await;
    assert_eq!(unknown_status, 400);
    assert_eq!(unknown_error["error"]["code"], -32602);
    assert_eq!(
        unknown_error["error"]["message"],
        "tools/call names an undeclared tool"
    );
    println!("POST tools/call undeclared_fixture_tool => HTTP {unknown_status} {unknown_error}");

    // The generated REST surface answers on the same listener.
    let (rest_status, _, rest_body) = http_get(address, "/provider").await;
    assert_eq!(rest_status, 200);
    let rest: Value = serde_json::from_str(&rest_body).unwrap();
    assert_eq!(rest["provider"], "github");
    println!("GET /provider => HTTP {rest_status}; {rest}");

    shutdown.send(()).unwrap();
    server.await.unwrap();
}
