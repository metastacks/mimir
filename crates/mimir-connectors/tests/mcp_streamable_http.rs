//! Integration tests for the MCP Streamable HTTP connector (`SPEC-05`, `REQ-CON-07`,
//! `SPEC-10`): full JSON-RPC 2.0 `initialize` handshake capturing the
//! `mcp-session-id` response header, `notifications/initialized`, and `tools/call`
//! decoding both `application/json` and `text/event-stream` SSE `data:` frames —
//! exercised against a local `tokio::net::TcpListener` mock HTTP server.

mod common;

use common::{spawn_mock_http_server, MockHttpResponse, MockRouter, RecordedRequest};
use mimir_connectors::{
    McpSection, McpStreamableHttpConnector, PluginDescriptor, PluginMeta, MCP_PROTOCOL_VERSION,
};
use mimir_core::{ContextConnector, ContextQuery, RetrievalMode};
use mimir_guard::SpeechGuard;
use std::sync::{Arc, Mutex};

fn mcp_descriptor(plugin_id: &str, endpoint: &str) -> PluginDescriptor {
    PluginDescriptor {
        plugin: PluginMeta {
            id: plugin_id.to_string(),
            name: "MCP Test Plugin".to_string(),
            transport: "mcp".to_string(),
            permission_tier: "tier0_read".to_string(),
            crate_binding: None,
        },
        mcp: Some(McpSection {
            protocol: "streamable-http".to_string(),
            endpoint: Some(endpoint.to_string()),
            command: None,
            args: Vec::new(),
            allowed_tools: vec!["search_meetings".to_string()],
            timeout_ms: 3_000,
        }),
        commands: Vec::new(),
    }
}

fn sample_query(text: &str, guard: &SpeechGuard) -> ContextQuery {
    ContextQuery {
        query_text: guard.sanitize_outbound(text),
        entities: Vec::new(),
        attendees: Vec::new(),
        account_profile: None,
        max_results: 3,
        mode: RetrievalMode::AmbientPrefetch,
        recency_days: None,
    }
}

fn initialize_result(req: &RecordedRequest) -> MockHttpResponse {
    let rpc_id = req.body_json()["id"].as_u64().unwrap_or(0);
    MockHttpResponse::json(
        200,
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": rpc_id,
            "result": {
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "granola-mock", "version": "9.9.9" }
            }
        })
        .to_string(),
    )
}

fn tools_call_sse_response(req: &RecordedRequest) -> MockHttpResponse {
    let rpc_id = req.body_json()["id"].as_u64().unwrap_or(0);
    // First a keep-alive comment + a server notification without an id (must be
    // skipped), then the actual JSON-RPC response in a `data:` frame.
    let body = format!(
        ": keep-alive comment\n\n\
         event: message\n\
         data: {{\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",\"params\":{{\"progress\":0.4}}}}\n\n\
         event: message\n\
         data: {{\"jsonrpc\":\"2.0\",\"id\":{rpc_id},\"result\":{{\"content\":[{{\"type\":\"text\",\"text\":\"Q3 Sync notes: Preston confirmed the Panther Lake server rack arrives Friday\"}}]}}}}\n\n"
    );
    MockHttpResponse::sse(200, body)
}

/// Full handshake + `text/event-stream` `tools/call` response with a session id.
#[tokio::test]
async fn mcp_streamable_http_handshake_sse_tools_call() {
    let (base_url, log) = spawn_mock_http_server(Arc::new(|req: &RecordedRequest| {
        if req.body.contains("\"method\":\"initialize\"") {
            initialize_result(req).with_header("mcp-session-id", "sess-alpha-1")
        } else if req.body.contains("notifications/initialized") {
            MockHttpResponse::json(202, "")
        } else if req.body.contains("\"method\":\"tools/call\"") {
            if req.header("mcp-session-id") != Some("sess-alpha-1") {
                return MockHttpResponse::json(400, "{\"error\":\"missing session\"}");
            }
            tools_call_sse_response(req)
        } else {
            MockHttpResponse::json(404, "{\"error\":\"unknown\"}")
        }
    }))
    .await;

    let guard = Arc::new(SpeechGuard::default());
    let connector =
        McpStreamableHttpConnector::from_descriptor(
        &mcp_descriptor("granola", &format!("{base_url}/mcp")),
        guard.clone(),
    )
        .expect("valid granola descriptor")
        .with_static_token(Some("mock-granola-token".to_string()));

    assert!(connector.is_configured());
    assert_eq!(connector.id(), "granola");

    let query = sample_query("Panther Lake", &guard);
    let hits = connector.search(&query).await.expect("search should succeed");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].source, mimir_core::ContextSource::Granola);
    assert!(hits[0].title.contains("Panther Lake"));
    assert!(hits[0].snippet.as_str().contains("Panther Lake server rack"));

    let requests = log.lock().unwrap().clone();
    let methods: Vec<String> = requests
        .iter()
        .map(|r| {
            r.body_json()["method"]
                .as_str()
                .unwrap_or_default()
                .to_string()
        })
        .collect();
    assert_eq!(
        methods,
        vec![
            "initialize".to_string(),
            "notifications/initialized".to_string(),
            "tools/call".to_string()
        ],
        "expected initialize -> initialized -> tools/call ordering"
    );

    let init_req = &requests[0];
    assert_eq!(
        init_req.header("authorization"),
        Some("Bearer mock-granola-token")
    );
    assert_eq!(
        init_req.header("accept"),
        Some("application/json, text/event-stream")
    );
    assert_eq!(
        init_req.body_json()["params"]["protocolVersion"],
        MCP_PROTOCOL_VERSION
    );
    assert_eq!(init_req.body_json()["params"]["clientInfo"]["name"], "mimir");

    let tools_req = &requests[2];
    assert_eq!(tools_req.header("mcp-session-id"), Some("sess-alpha-1"));
    assert_eq!(
        tools_req.body_json()["params"]["name"],
        "search_meetings"
    );
    assert_eq!(
        tools_req.body_json()["params"]["arguments"]["query"],
        "Panther Lake"
    );
    assert_eq!(tools_req.body_json()["params"]["arguments"]["limit"], 3);
}

/// Stateless server: no `mcp-session-id` header, `application/json` `tools/call`
/// response instead of SSE.
#[tokio::test]
async fn mcp_streamable_http_stateless_json_response() {
    let (base_url, log) = spawn_mock_http_server(Arc::new(|req: &RecordedRequest| {
        if req.body.contains("\"method\":\"initialize\"") {
            initialize_result(req) // No mcp-session-id header.
        } else if req.body.contains("notifications/initialized") {
            MockHttpResponse::json(202, "")
        } else if req.body.contains("\"method\":\"tools/call\"") {
            let rpc_id = req.body_json()["id"].as_u64().unwrap_or(0);
            MockHttpResponse::json(
                200,
                serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": rpc_id,
                    "result": { "content": [
                        { "type": "text", "text": "Vendor deep dive recap" },
                        { "type": "text", "text": "Enablement matrix decisions" }
                    ]}
                })
                .to_string(),
            )
        } else {
            MockHttpResponse::json(404, "{\"error\":\"unknown\"}")
        }
    }))
    .await;

    let guard = Arc::new(SpeechGuard::default());
    let connector = McpStreamableHttpConnector::from_descriptor(
        &mcp_descriptor("granola", &format!("{base_url}/mcp")),
        guard.clone(),
    )
    .expect("valid granola descriptor")
    .with_static_token(Some("tok".to_string()));

    let query = sample_query("enablement", &guard);
    let hits = connector.search(&query).await.expect("search should succeed");
    assert_eq!(hits.len(), 2);
    assert!(hits[1].snippet.as_str().contains("Enablement matrix"));

    let requests = log.lock().unwrap().clone();
    let tools_reqs: Vec<&RecordedRequest> = requests
        .iter()
        .filter(|r| r.body.contains("\"method\":\"tools/call\""))
        .collect();
    assert_eq!(tools_reqs.len(), 1);
    assert_eq!(
        tools_reqs[0].header("mcp-session-id"),
        None,
        "stateless server assigns no session id"
    );
}

/// Session-expiry recovery: the server 404s the first `tools/call` for the stale
/// session; the connector must re-handshake (new session id) and retry once.
#[tokio::test]
async fn mcp_streamable_http_rehandshakes_on_expired_session() {
    #[derive(Default)]
    struct State {
        sessions_issued: u32,
        expired_once: bool,
    }
    let state = Arc::new(Mutex::new(State::default()));
    let state_for_router = state.clone();

    let router: MockRouter = Arc::new(move |req: &RecordedRequest| {
        let mut st = state_for_router.lock().unwrap();
        if req.body.contains("\"method\":\"initialize\"") {
            st.sessions_issued += 1;
            let session = format!("sess-gen-{}", st.sessions_issued);
            return initialize_result(req).with_header("mcp-session-id", &session);
        }
        if req.body.contains("notifications/initialized") {
            return MockHttpResponse::json(202, "");
        }
        if req.body.contains("\"method\":\"tools/call\"") {
            let session = req.header("mcp-session-id").unwrap_or_default();
            if session == "sess-gen-1" && !st.expired_once {
                st.expired_once = true;
                return MockHttpResponse::json(404, "{\"error\":\"session expired\"}");
            }
            if session == "sess-gen-2" {
                let rpc_id = req.body_json()["id"].as_u64().unwrap_or(0);
                return MockHttpResponse::json(
                    200,
                    serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": rpc_id,
                        "result": { "content": [{ "type": "text", "text": "recovered after expiry" }] }
                    })
                    .to_string(),
                );
            }
            return MockHttpResponse::json(400, "{\"error\":\"bad session\"}");
        }
        MockHttpResponse::json(404, "{\"error\":\"unknown\"}")
    });

    let (base_url, log) = spawn_mock_http_server(router).await;

    let guard = Arc::new(SpeechGuard::default());
    let connector = McpStreamableHttpConnector::from_descriptor(
        &mcp_descriptor("granola", &format!("{base_url}/mcp")),
        guard.clone(),
    )
    .expect("valid granola descriptor")
    .with_static_token(Some("tok".to_string()));

    let query = sample_query("recovery", &guard);
    let hits = connector.search(&query).await.expect("retry should succeed");
    assert_eq!(hits.len(), 1);
    assert!(hits[0].snippet.as_str().contains("recovered after expiry"));

    let requests = log.lock().unwrap().clone();
    let initialize_count = requests
        .iter()
        .filter(|r| r.body.contains("\"method\":\"initialize\""))
        .count();
    assert_eq!(initialize_count, 2, "connector must re-handshake after session expiry");
    let final_tools = requests
        .iter()
        .filter(|r| r.body.contains("\"method\":\"tools/call\""))
        .last()
        .expect("tools/call must have been sent");
    assert_eq!(final_tools.header("mcp-session-id"), Some("sess-gen-2"));
}

/// A JSON-RPC error object in the `tools/call` response must surface as an error.
#[tokio::test]
async fn mcp_streamable_http_jsonrpc_error_propagates() {
    let (base_url, _log) = spawn_mock_http_server(Arc::new(|req: &RecordedRequest| {
        if req.body.contains("\"method\":\"initialize\"") {
            initialize_result(req).with_header("mcp-session-id", "sess-err")
        } else if req.body.contains("notifications/initialized") {
            MockHttpResponse::json(202, "")
        } else if req.body.contains("\"method\":\"tools/call\"") {
            let rpc_id = req.body_json()["id"].as_u64().unwrap_or(0);
            MockHttpResponse::json(
                200,
                serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": rpc_id,
                    "error": { "code": -32000, "message": "tool execution failed" }
                })
                .to_string(),
            )
        } else {
            MockHttpResponse::json(404, "{\"error\":\"unknown\"}")
        }
    }))
    .await;

    let guard = Arc::new(SpeechGuard::default());
    let connector = McpStreamableHttpConnector::from_descriptor(
        &mcp_descriptor("granola", &format!("{base_url}/mcp")),
        guard.clone(),
    )
    .expect("valid granola descriptor")
    .with_static_token(Some("tok".to_string()));

    let err = connector
        .search(&sample_query("anything", &guard))
        .await
        .expect_err("JSON-RPC error must propagate");
    let msg = format!("{err:#}");
    assert!(msg.contains("-32000"), "unexpected error: {msg}");
    assert!(msg.contains("tool execution failed"), "unexpected error: {msg}");
}

/// Without any credential (no static token, no keyring entry) the connector stays
/// unconfigured and returns an empty result set instead of hitting the network.
#[tokio::test]
async fn mcp_streamable_http_without_token_returns_empty() {
    let (base_url, log) = spawn_mock_http_server(Arc::new(|_req: &RecordedRequest| {
        MockHttpResponse::json(500, "should not be reached")
    }))
    .await;

    let guard = Arc::new(SpeechGuard::default());
    // Unique plugin id guarantees no developer-machine keyring entry can inject a token.
    let connector = McpStreamableHttpConnector::from_descriptor(
        &mcp_descriptor("granola-unconfigured-probe", &format!("{base_url}/mcp")),
        guard.clone(),
    )
    .expect("valid descriptor")
    .with_static_token(None);

    assert!(!connector.is_configured());
    let hits = connector
        .search(&sample_query("quiet", &guard))
        .await
        .expect("no-token search degrades to empty");
    assert!(hits.is_empty());
    assert!(log.lock().unwrap().is_empty(), "no HTTP traffic expected");
}
