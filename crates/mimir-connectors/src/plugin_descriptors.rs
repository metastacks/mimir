use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use mimir_core::{
    ConnectorHealth, ContextConnector, ContextItem, ContextQuery, ContextSource, GuardedText,
    OpenTarget,
};
use mimir_guard::SpeechGuard;
use reqwest::header::{ACCEPT, CONTENT_TYPE, HeaderValue};
use reqwest::StatusCode;
use serde::Deserialize;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::process::Command;
use tokio::sync::RwLock;

#[derive(Clone, Debug, Deserialize)]
pub struct PluginDescriptor {
    pub plugin: PluginMeta,
    pub mcp: Option<McpSection>,
    #[serde(default)]
    pub commands: Vec<CliCommandSpec>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct PluginMeta {
    pub id: String,
    pub name: String,
    pub transport: String, // "native_crate" | "mcp" | "cli_json" | "builtin_action"
    pub permission_tier: String,
    pub crate_binding: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct McpSection {
    pub protocol: String, // "streamable-http" | "stdio"
    pub endpoint: Option<String>,
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub allowed_tools: Vec<String>,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
}

#[derive(Clone, Debug, Deserialize)]
pub struct CliCommandSpec {
    pub name: String,
    pub program: String,
    pub args: Vec<String>,
    #[serde(default = "default_json_format")]
    pub output_format: String, // "json" | "lines" | "text"
    #[serde(default)]
    pub stderr_policy: String, // "ignore"
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
}

fn default_timeout_ms() -> u64 {
    3_500
}
fn default_json_format() -> String {
    "json".to_string()
}

const DISALLOWED_SHELLS: &[&str] = &["sh", "bash", "zsh", "fish", "cmd", "powershell"];

pub fn load_plugin_descriptors_dir(dir: &Path) -> Result<Vec<PluginDescriptor>> {
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let p = entry.path();
        if p.extension().and_then(|e| e.to_str()) != Some("toml") {
            continue;
        }
        let raw = std::fs::read_to_string(&p)
            .with_context(|| format!("reading plugin descriptor {}", p.display()))?;
        let desc: PluginDescriptor = toml::from_str(&raw)
            .with_context(|| format!("parsing plugin descriptor {}", p.display()))?;
        validate_descriptor_safety(&desc)?;
        out.push(desc);
    }
    out.sort_by(|a, b| a.plugin.id.cmp(&b.plugin.id));
    Ok(out)
}

pub fn validate_descriptor_safety(desc: &PluginDescriptor) -> Result<()> {
    // Reject `obsidian-mcp` explicitly (`ADR-006`).
    if desc.plugin.id.contains("obsidian-mcp") {
        bail!("obsidian-mcp is disallowed by Mimir policy; use obsidian FTS5 / obsidian-cli");
    }
    // Reject shell interpreters in `cli_json` descriptors (`REQ-SKL-04`, `AC-029`).
    for cmd in &desc.commands {
        let prog_name = Path::new(&cmd.program)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&cmd.program);
        if DISALLOWED_SHELLS.contains(&prog_name) {
            bail!(
                "Shell interpreter '{}' is forbidden in cli_json descriptor '{}'",
                cmd.program,
                desc.plugin.id
            );
        }
        if prog_name == "gws" {
            bail!("Spawning gws CLI is forbidden; use embedded google-workspace crate (ADR-006)");
        }
    }
    Ok(())
}

/// MCP Streamable HTTP connector (e.g., Granola `https://mcp.granola.ai/mcp`, `SPEC-10`).
pub type MockMcpSearchFn = Arc<dyn Fn(&str) -> Vec<ContextItem> + Send + Sync>;

/// MCP protocol version negotiated during the `initialize` handshake
/// (`SPEC-05` `REQ-CON-07`).
pub const MCP_PROTOCOL_VERSION: &str = "2025-03-26";

/// Streamable-HTTP session header: the server assigns its value on the
/// `initialize` response and the client echoes it on every subsequent request.
const MCP_SESSION_ID_HEADER: &str = "mcp-session-id";

/// Live handshake state for one MCP Streamable HTTP endpoint.
#[derive(Default)]
struct McpHandshakeState {
    /// `true` once the `initialize` + `notifications/initialized` round completed.
    initialized: bool,
    /// Server-assigned session id echoed on every subsequent request (may stay `None`
    /// for stateless servers, which then re-handshake per logical session).
    session_id: Option<String>,
}

pub struct McpStreamableHttpConnector {
    id: String,
    source: ContextSource,
    endpoint: String,
    timeout: Duration,
    client: reqwest::Client,
    guard: Arc<SpeechGuard>,
    mock_handler: Option<MockMcpSearchFn>,
    /// Explicit token override (tests / config-injected credentials); falls back to keyring.
    static_token: Option<String>,
    /// First entry of the descriptor's `allowed_tools` (e.g., Granola `search_meetings`).
    search_tool: String,
    handshake: RwLock<McpHandshakeState>,
    handshake_lock: tokio::sync::Mutex<()>,
    next_rpc_id: AtomicU64,
}

impl McpStreamableHttpConnector {
    pub fn from_descriptor(desc: &PluginDescriptor, guard: Arc<SpeechGuard>) -> Result<Self> {
        validate_descriptor_safety(desc)?;
        let mcp = desc
            .mcp
            .as_ref()
            .context("missing [mcp] section in MCP plugin descriptor")?;
        let endpoint = mcp
            .endpoint
            .clone()
            .unwrap_or_else(|| "https://mcp.granola.ai/mcp".to_string());
        let source = if desc.plugin.id == "granola" {
            ContextSource::Granola
        } else if desc.plugin.id == "slmrs" {
            ContextSource::Slmrs
        } else {
            ContextSource::Plugin(desc.plugin.id.clone())
        };
        let search_tool = mcp
            .allowed_tools
            .first()
            .cloned()
            .unwrap_or_else(|| "search_meetings".to_string());
        Ok(Self {
            id: desc.plugin.id.clone(),
            source,
            endpoint,
            timeout: Duration::from_millis(mcp.timeout_ms),
            client: reqwest::Client::new(),
            guard,
            mock_handler: None,
            static_token: None,
            search_tool,
            handshake: RwLock::new(McpHandshakeState::default()),
            handshake_lock: tokio::sync::Mutex::new(()),
            next_rpc_id: AtomicU64::new(1),
        })
    }

    pub fn with_mock_handler(mut self, handler: MockMcpSearchFn) -> Self {
        self.mock_handler = Some(handler);
        self
    }

    /// Injects an explicit bearer token (integration tests / configured credentials).
    /// `None` restores the default OS-keyring lookup.
    pub fn with_static_token(mut self, token: Option<String>) -> Self {
        self.static_token = token;
        self
    }

    fn bearer_token(&self) -> Option<String> {
        if let Some(tok) = self
            .static_token
            .as_ref()
            .filter(|t| !t.trim().is_empty())
        {
            return Some(tok.clone());
        }
        let user = std::env::var("USER").unwrap_or_else(|_| "default".to_string());
        keyring::Entry::new("mimir", &format!("mcp_token:{}:{user}", self.id))
            .ok()
            .and_then(|e| e.get_password().ok())
            .filter(|t| !t.trim().is_empty())
    }

    fn next_rpc_id(&self) -> u64 {
        self.next_rpc_id.fetch_add(1, Ordering::Relaxed)
    }

    /// Builds the `tools/call` JSON-RPC 2.0 request for this connector's search tool.
    fn build_tools_call_rpc(&self, rpc_id: u64, query: &ContextQuery) -> serde_json::Value {
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": rpc_id,
            "method": "tools/call",
            "params": {
                "name": self.search_tool,
                "arguments": {
                    "query": query.query_text.as_str(),
                    "limit": query.max_results,
                }
            }
        })
    }

    /// POSTs one JSON-RPC 2.0 message (request or notification) with the Streamable
    /// HTTP headers: `Accept: application/json, text/event-stream`, bearer auth, and
    /// the captured `mcp-session-id` once the handshake completed.
    async fn post_jsonrpc(
        &self,
        body: &serde_json::Value,
        token: &str,
    ) -> Result<reqwest::Response> {
        let session_header = self.handshake.read().await.session_id.clone();
        let mut req = self
            .client
            .post(&self.endpoint)
            .bearer_auth(token)
            .header(ACCEPT, "application/json, text/event-stream")
            .timeout(self.timeout)
            .json(body);
        if let Some(session) = session_header {
            req = req.header(MCP_SESSION_ID_HEADER, HeaderValue::from_str(&session)?);
        }
        Ok(req.send().await?)
    }

    /// Runs the full MCP Streamable HTTP handshake: `initialize` request (capturing
    /// the server's `mcp-session-id` response header) followed by the
    /// `notifications/initialized` notification (`REQ-CON-07`).
    async fn ensure_initialized(&self, token: &str) -> Result<()> {
        if self.handshake.read().await.initialized {
            return Ok(());
        }
        // Serialize concurrent handshakes, then re-check under the lock.
        let _serial = self.handshake_lock.lock().await;
        if self.handshake.read().await.initialized {
            return Ok(());
        }

        let rpc_id = self.next_rpc_id();
        let init = serde_json::json!({
            "jsonrpc": "2.0",
            "id": rpc_id,
            "method": "initialize",
            "params": {
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": {
                    "name": "mimir",
                    "version": env!("CARGO_PKG_VERSION"),
                }
            }
        });
        let resp = self.post_jsonrpc(&init, token).await?;
        let val = self.decode_rpc_response(resp, rpc_id).await?;
        let result = val
            .get("result")
            .cloned()
            .context("MCP initialize response missing result object")?;
        if result.get("protocolVersion").and_then(|v| v.as_str()).is_none() {
            bail!("MCP initialize response missing protocolVersion string");
        }

        // Notify the server the client is ready (202 Accepted, empty body expected).
        let notification = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        });
        let resp = self.post_jsonrpc(&notification, token).await?;
        let status = resp.status();
        if !status.is_success() {
            bail!("MCP notifications/initialized rejected with HTTP {status}");
        }

        // decode_rpc_response captured the session header (if any); flip to initialized.
        self.handshake.write().await.initialized = true;
        Ok(())
    }

    /// Decodes one JSON-RPC response, transparently handling both Streamable HTTP
    /// content types: `application/json` (single response object) and
    /// `text/event-stream` (SSE `data:` frames, filtering out notifications and
    /// server-initiated requests that do not match `expected_id`).
    async fn decode_rpc_response(
        &self,
        resp: reqwest::Response,
        expected_id: u64,
    ) -> Result<serde_json::Value> {
        let status = resp.status();
        let content_type = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_ascii_lowercase();

        // Servers may re-assert the session id on any response; capture it.
        if let Some(session) = resp
            .headers()
            .get(MCP_SESSION_ID_HEADER)
            .and_then(|v| v.to_str().ok())
            .filter(|s| !s.is_empty())
        {
            self.handshake.write().await.session_id = Some(session.to_string());
        }

        if !status.is_success() {
            bail!("MCP endpoint {} returned HTTP {status}", self.endpoint);
        }

        let body = resp.text().await?;
        let val = if content_type.starts_with("text/event-stream") {
            extract_jsonrpc_response_from_sse(&body, expected_id)?
        } else {
            serde_json::from_str(&body).context("parsing MCP application/json response")?
        };

        if let Some(err) = val.get("error").filter(|e| !e.is_null()) {
            let code = err["code"].as_i64().unwrap_or(0);
            let message = err["message"].as_str().unwrap_or("unknown error");
            bail!("MCP JSON-RPC error {code}: {message}");
        }
        Ok(val)
    }

    /// Sends the `tools/call` search request, re-handshaking exactly once if the
    /// server reports the session expired (HTTP 404/410 per the Streamable HTTP spec).
    async fn call_search_tool(
        &self,
        token: &str,
        query: &ContextQuery,
    ) -> Result<serde_json::Value> {
        let mut rpc_id = self.next_rpc_id();
        let mut resp = self
            .post_jsonrpc(&self.build_tools_call_rpc(rpc_id, query), token)
            .await?;

        let session_was_initialized = self.handshake.read().await.initialized;
        if session_was_initialized
            && matches!(resp.status(), StatusCode::NOT_FOUND | StatusCode::GONE)
        {
            // Expired session: reset handshake state and retry once with a fresh id.
            *self.handshake.write().await = McpHandshakeState::default();
            self.ensure_initialized(token).await?;
            rpc_id = self.next_rpc_id();
            resp = self
                .post_jsonrpc(&self.build_tools_call_rpc(rpc_id, query), token)
                .await?;
        }

        self.decode_rpc_response(resp, rpc_id).await
    }
}

/// Extracts the JSON-RPC 2.0 response for `expected_id` from an SSE
/// (`text/event-stream`) body. Follows the Server-Sent Events framing rules:
/// `data:` lines accumulate until a blank line dispatches the event, `:`-prefixed
/// comment lines and `event:`/`id:` fields are ignored, and a single optional space
/// after the field colon is stripped. Frames that are notifications or
/// server-initiated requests (no matching `id`) are skipped. Any buffered event at
/// EOF is flushed so servers omitting the trailing blank line still decode.
pub fn extract_jsonrpc_response_from_sse(
    body: &str,
    expected_id: u64,
) -> Result<serde_json::Value> {
    let mut data_buffer: Vec<String> = Vec::new();

    let flush = |buffer: &mut Vec<String>| -> Option<Result<serde_json::Value>> {
        if buffer.is_empty() {
            return None;
        }
        let joined = buffer.join("\n");
        buffer.clear();
        let Ok(val) = serde_json::from_str::<serde_json::Value>(&joined) else {
            return None; // Non-JSON keep-alive/comment payload: skip.
        };
        let is_expected_response = jsonrpc_id_matches(&val, expected_id)
            && (val.get("result").is_some() || val.get("error").is_some());
        is_expected_response.then(|| Ok(val))
    };

    for line in body.lines() {
        if line.is_empty() {
            if let Some(found) = flush(&mut data_buffer) {
                return found;
            }
            continue;
        }
        if let Some(field_value) = line.strip_prefix("data:") {
            let value = field_value.strip_prefix(' ').unwrap_or(field_value);
            data_buffer.push(value.to_string());
        }
        // `event:`, `id:`, and `:`-comment lines carry no JSON-RPC payload.
    }
    if let Some(found) = flush(&mut data_buffer) {
        return found;
    }
    bail!("no SSE data frame carried a JSON-RPC response with id {expected_id}")
}

/// Matches a JSON-RPC response `id` against the expected numeric request id.
/// The MCP spec allows string or number ids, and well-behaved servers echo the
/// client's id verbatim — accept both numeric and numeric-as-string forms.
fn jsonrpc_id_matches(val: &serde_json::Value, expected_id: u64) -> bool {
    match &val["id"] {
        serde_json::Value::Number(n) => n.as_u64() == Some(expected_id),
        serde_json::Value::String(s) => s.parse::<u64>() == Ok(expected_id),
        _ => false,
    }
}

#[async_trait]
impl ContextConnector for McpStreamableHttpConnector {
    fn id(&self) -> &str {
        &self.id
    }

    fn source(&self) -> ContextSource {
        self.source.clone()
    }

    fn is_configured(&self) -> bool {
        self.mock_handler.is_some() || self.bearer_token().is_some()
    }

    async fn health_check(&self) -> ConnectorHealth {
        if self.is_configured() {
            ConnectorHealth::Healthy
        } else {
            ConnectorHealth::Unconfigured
        }
    }

    async fn search(&self, query: &ContextQuery) -> Result<Vec<ContextItem>> {
        if let Some(mock) = &self.mock_handler {
            return Ok(mock(query.query_text.as_str()));
        }
        let Some(token) = self.bearer_token() else {
            return Ok(Vec::new());
        };

        // Full Streamable HTTP flow: initialize handshake -> tools/call (JSON or SSE).
        self.ensure_initialized(&token).await?;
        let val = self.call_search_tool(&token, query).await?;

        let mut out = Vec::new();
        if let Some(content) = val["result"]["content"].as_array() {
            for entry in content.iter().take(query.max_results) {
                let txt = entry["text"].as_str().unwrap_or_default();
                let bounded: String = txt.chars().take(360).collect();
                out.push(ContextItem {
                    id: format!("{}:{}", self.id, out.len()),
                    source: self.source.clone(),
                    title: format!("Granola · {}", query.query_text.as_str()),
                    snippet: self.guard.sanitize_outbound(&bounded),
                    updated_at_ms: None,
                    relevance_score: 0.85,
                    open_target: OpenTarget::None,
                    metadata: serde_json::json!({}),
                });
            }
        }
        Ok(out)
    }

    async fn fetch_detail(&self, _item_id: &str, _max_chars: usize) -> Result<GuardedText> {
        Ok(self.guard.sanitize_outbound(""))
    }
}

/// Argv-safe (`execve`, zero shell!) structured CLI connector (`slmrs --json`, `obsidian-cli`, `AC-029`).
pub struct CliStructuredConnector {
    desc: PluginDescriptor,
    source: ContextSource,
    guard: Arc<SpeechGuard>,
}

impl CliStructuredConnector {
    pub fn from_descriptor(desc: PluginDescriptor, guard: Arc<SpeechGuard>) -> Result<Self> {
        validate_descriptor_safety(&desc)?;
        let source = match desc.plugin.id.as_str() {
            "slmrs" => ContextSource::Slmrs,
            "obsidian" | "obsidian-cli" => ContextSource::Obsidian,
            other => ContextSource::Plugin(other.to_string()),
        };
        Ok(Self {
            desc,
            source,
            guard,
        })
    }

    /// Resolves discrete OS `argv` arguments without touching a shell (`AC-029`).
    pub fn build_argv(cmd: &CliCommandSpec, query: &str, limit: usize) -> Vec<String> {
        cmd.args
            .iter()
            .map(|arg| {
                arg.replace("{query}", query)
                    .replace("{limit}", &limit.to_string())
            })
            .collect()
    }
}

#[async_trait]
impl ContextConnector for CliStructuredConnector {
    fn id(&self) -> &str {
        &self.desc.plugin.id
    }

    fn source(&self) -> ContextSource {
        self.source.clone()
    }

    fn is_configured(&self) -> bool {
        !self.desc.commands.is_empty()
    }

    async fn health_check(&self) -> ConnectorHealth {
        ConnectorHealth::Healthy
    }

    async fn search(&self, query: &ContextQuery) -> Result<Vec<ContextItem>> {
        let Some(cmd_spec) = self.desc.commands.first() else {
            return Ok(Vec::new());
        };
        let argv = Self::build_argv(cmd_spec, query.query_text.as_str(), query.max_results);

        let mut command = Command::new(&cmd_spec.program);
        command.args(&argv).stdout(Stdio::piped());
        if cmd_spec.stderr_policy == "ignore" {
            command.stderr(Stdio::null());
        } else {
            command.stderr(Stdio::piped());
        }

        let output = tokio::time::timeout(
            Duration::from_millis(cmd_spec.timeout_ms),
            command.output(),
        )
        .await
        .context("cli_json plugin timed out")??;

        if !output.status.success() {
            return Ok(Vec::new());
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        let mut items = Vec::new();
        if cmd_spec.output_format == "json" {
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&stdout) {
                // Support `slmrs recall --json` format (`data.results[]`) or top-level `results[]`.
                let arr = val["data"]["results"]
                    .as_array()
                    .or_else(|| val["results"].as_array());
                if let Some(results) = arr {
                    for r in results.iter().take(query.max_results) {
                        let fact_id = r["fact_id"]
                            .as_str()
                            .or_else(|| r["id"].as_str())
                            .unwrap_or("mem")
                            .to_string();
                        let content = r["content"].as_str().unwrap_or_default();
                        let bounded: String = content.chars().take(320).collect();
                        items.push(ContextItem {
                            id: fact_id.clone(),
                            source: self.source.clone(),
                            title: format!("{} · {fact_id}", self.desc.plugin.name),
                            snippet: self.guard.sanitize_outbound(&bounded),
                            updated_at_ms: None,
                            relevance_score: 0.80,
                            open_target: OpenTarget::None,
                            metadata: serde_json::json!({}),
                        });
                    }
                }
            }
        } else {
            for (idx, line) in stdout.lines().filter(|l| !l.trim().is_empty()).take(query.max_results).enumerate() {
                let bounded: String = line.chars().take(300).collect();
                items.push(ContextItem {
                    id: format!("{}:{idx}", self.desc.plugin.id),
                    source: self.source.clone(),
                    title: bounded.chars().take(64).collect(),
                    snippet: self.guard.sanitize_outbound(&bounded),
                    updated_at_ms: None,
                    relevance_score: 0.78,
                    open_target: OpenTarget::None,
                    metadata: serde_json::json!({}),
                });
            }
        }
        Ok(items)
    }

    async fn fetch_detail(&self, _item_id: &str, _max_chars: usize) -> Result<GuardedText> {
        Ok(self.guard.sanitize_outbound(""))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gws_embedded::{GoogleWorkspaceCrateConnector, GwsTransportBackend};
    use crate::obsidian::ObsidianVaultConnector;
    use mimir_core::{MimirStore, RetrievalMode};
    use std::collections::BTreeMap;
    use std::time::Instant;
    use tempfile::tempdir;

    #[test]
    fn sse_parser_skips_comments_notifications_and_matches_response_id() {
        let body = ": keep-alive\n\n\
             event: message\n\
             data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/message\",\"params\":{}}\n\n\
             event: message\n\
             data: {\"jsonrpc\":\"2.0\",\"id\":7,\"result\":{\"content\":[]}}\n\n\
             event: message\n\
             data: {\"jsonrpc\":\"2.0\",\"id\":8,\"result\":{\"content\":[]}}\n\n";
        let val = extract_jsonrpc_response_from_sse(body, 7).expect("id 7 response present");
        assert_eq!(val["id"], 7);
        assert!(val["result"].is_object());

        // A different expected id finds the other frame.
        let val8 = extract_jsonrpc_response_from_sse(body, 8).expect("id 8 response present");
        assert_eq!(val8["id"], 8);
    }

    #[test]
    fn sse_parser_joins_multiline_data_and_tolerates_missing_space_and_final_newline() {
        // JSON split across two `data:` lines (joined with \n per SSE), `data:`without
        // the optional space, no trailing blank line at EOF.
        let body = "event: message\n\
             data:{\"jsonrpc\": \"2.0\",\n\
             data: \"id\": 12, \"result\": {\"ok\": true}}";
        let val = extract_jsonrpc_response_from_sse(body, 12).expect("flushed at EOF");
        assert_eq!(val["id"], 12);
        assert_eq!(val["result"]["ok"], true);
    }

    #[test]
    fn sse_parser_errors_when_no_matching_response_frame() {
        let body = "data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\"}\n\n";
        assert!(extract_jsonrpc_response_from_sse(body, 3).is_err());
        assert!(extract_jsonrpc_response_from_sse("", 3).is_err());
        // A JSON-RPC error object still matches and is returned for error reporting.
        let err_body = "data: {\"jsonrpc\":\"2.0\",\"id\":4,\"error\":{\"code\":-1}}\n\n";
        let val =
            extract_jsonrpc_response_from_sse(err_body, 4).expect("error frame still matches");
        assert_eq!(val["error"]["code"], -1);
    }

    struct MockGwsBackend;

    #[async_trait]
    impl GwsTransportBackend for MockGwsBackend {
        fn is_authenticated(&self, _config_dir: &Path) -> bool {
            true
        }

        async fn get_json(
            &self,
            _config_dir: &Path,
            service_alias: &str,
            url: &str,
            _query_params: &[(&str, String)],
        ) -> Result<serde_json::Value> {
            // Verify `google-workspace` crate resolves every service alias in-process!
            let _ = google_workspace::services::resolve_service(service_alias)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            if url.contains("/drive/v3/files") {
                Ok(serde_json::json!({
                    "files": [{
                        "id": "sheet_enablement_1",
                        "name": "H1/Q3 Enablement Matrix",
                        "mimeType": "application/vnd.google-apps.spreadsheet",
                        "webViewLink": "https://docs.google.com/spreadsheets/d/sheet_enablement_1"
                    }]
                }))
            } else if url.ends_with("/messages") {
                Ok(serde_json::json!({ "messages": [{ "id": "msg_42" }] }))
            } else if url.contains("/messages/msg_42") {
                Ok(serde_json::json!({
                    "snippet": "Preston confirmed Panther Lake server arrives Friday.",
                    "payload": { "headers": [{ "name": "Subject", "value": "Re: Panther Lake Server Rack" }] }
                }))
            } else if url.contains("/documents/") {
                Ok(serde_json::json!({
                    "tabs": [
                        {
                            "tabProperties": { "title": "Quick notes" },
                            "documentTab": { "body": { "content": [{ "paragraph": { "elements": [{ "textRun": { "content": "Lossy summary" } }] } }] } }
                        },
                        {
                            "tabProperties": { "title": "Transcript" },
                            "documentTab": { "body": { "content": [{ "paragraph": { "elements": [{ "textRun": { "content": "Exact speaker-attributed transcript from Gemini Notes" } }] } }] } }
                        }
                    ]
                }))
            } else {
                Ok(serde_json::json!({}))
            }
        }
    }

    #[tokio::test]
    async fn obsidian_fts5_sub50ms_gws_crate_inproc_and_plugin_descriptors_ac016_ac018_ac027_ac029() {
        let dir = tempdir().unwrap();
        let vault = dir.path().join("Chris HQ");
        std::fs::create_dir_all(vault.join(".obsidian")).unwrap();
        let store = MimirStore::open_in_memory().unwrap();
        let guard = Arc::new(SpeechGuard::default());

        // AC-016: Populate 1,000+ Markdown notes & verify edit + < 50 ms offline query!
        for i in 0..1_005 {
            std::fs::write(
                vault.join(format!("Note_{i}.md")),
                format!("# Note {i}\nRoutine engineering log entry {i}."),
            )
            .unwrap();
        }
        let target_note = vault.join("Panther Lake QBR.md");
        std::fs::write(&target_note, "# Panther Lake QBR\nInitial draft.").unwrap();

        let obs = ObsidianVaultConnector::new(vec![vault.clone()], store, guard.clone());
        obs.index_all_vaults().unwrap();

        // Edit note -> incremental re-index -> < 50 ms FTS5 lookup with obsidian:// deep link!
        std::fs::write(
            &target_note,
            "# Panther Lake QBR\nUpdated H1 Quickstart priorities with Kelly.",
        )
        .unwrap();
        obs.index_single_file(&vault, &target_note).unwrap();

        let t0 = Instant::now();
        let cq = ContextQuery {
            query_text: guard.sanitize_outbound("Panther Lake Quickstart"),
            entities: Vec::new(),
            attendees: Vec::new(),
            account_profile: None,
            max_results: 3,
            mode: RetrievalMode::AmbientPrefetch,
            recency_days: None,
        };
        let obs_hits = obs.search(&cq).await.unwrap();
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1_000.0;
        assert!(elapsed_ms < 50.0, "Expected < 50 ms, got {elapsed_ms:.2} ms");
        assert_eq!(obs_hits[0].title, "Panther Lake QBR");
        assert!(obs_hits[0].snippet.as_str().contains("Quickstart"));
        assert!(matches!(&obs_hits[0].open_target, OpenTarget::AppDeepLink(u) if u.starts_with("obsidian://open?vault=Chris%20HQ")));

        // AC-018 & AC-027: In-process `google-workspace` crate search + multi-tab Transcript extraction!
        let gws = GoogleWorkspaceCrateConnector::new(
            dir.path().to_path_buf(),
            BTreeMap::new(),
            None,
            Arc::new(MockGwsBackend),
            guard.clone(),
        );
        let gws_hits = gws.search(&cq).await.unwrap();
        assert_eq!(gws_hits.len(), 2); // 1 Sheet + 1 Gmail thread
        let transcript_tab = gws
            .fetch_doc_preferring_transcript_tab("doc_gemini_1", None)
            .await
            .unwrap();
        assert!(transcript_tab.as_str().contains("Exact speaker-attributed transcript"));

        // AC-029: Load `plugins/*.toml` descriptors & verify shell-interpreter / obsidian-mcp rejection!
        let repo_plugins = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("plugins");
        let descs = load_plugin_descriptors_dir(&repo_plugins).unwrap();
        assert_eq!(descs.len(), 4);

        let evil_shell = PluginDescriptor {
            plugin: PluginMeta {
                id: "bad".to_string(),
                name: "Bad".to_string(),
                transport: "cli_json".to_string(),
                permission_tier: "tier0_read".to_string(),
                crate_binding: None,
            },
            mcp: None,
            commands: vec![CliCommandSpec {
                name: "run".to_string(),
                program: "/bin/sh".to_string(),
                args: vec!["-c".to_string(), "echo {query}".to_string()],
                output_format: "lines".to_string(),
                stderr_policy: "ignore".to_string(),
                timeout_ms: 1000,
            }],
        };
        assert!(validate_descriptor_safety(&evil_shell).is_err());
    }
}
