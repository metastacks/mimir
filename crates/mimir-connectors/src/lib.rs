//! `mimir-connectors`: Read-only knowledge connectors (`SPEC-05`, `SPEC-10`, `ADR-006`):
//! 1. In-process `google-workspace` (`0.22.5`) Rust crate adapter (Calendar, Gmail, Docs, Sheets, Drive — zero shell commands, `AC-027`) with in-process OAuth2 refresh-token exchange (`https://oauth2.googleapis.com/token`) over cached access tokens
//! 2. Local Obsidian vault `notify` watcher + SQLite FTS5 indexer (`< 50 ms` offline, `AC-016`)
//! 3. Declarative `plugin.toml` descriptors (`mcp` Streamable HTTP for Granola, argv-safe `cli_json` for `slmrs` & `obsidian-cli`, `AC-029`); the MCP client performs the full JSON-RPC 2.0 `initialize` handshake (capturing `mcp-session-id`) and decodes `tools/call` responses from both `application/json` and `text/event-stream` SSE frames

pub mod gws_embedded;
pub mod obsidian;
pub mod plugin_descriptors;

pub use gws_embedded::{
    epoch_ms_to_rfc3339, parse_calendar_events, parse_drive_files, parse_gmail_message,
    CalendarEventRecord, DriveFileRecord, GmailMessageRecord, GoogleWorkspaceCrateConnector,
    GwsTransportBackend, LiveGwsHttpTransport, DEFAULT_OAUTH_TOKEN_URL,
};
pub use obsidian::ObsidianVaultConnector;
pub use plugin_descriptors::{
    extract_jsonrpc_response_from_sse, load_plugin_descriptors_dir, CliCommandSpec,
    CliStructuredConnector, McpSection, McpStreamableHttpConnector, MCP_PROTOCOL_VERSION,
    PluginDescriptor, PluginMeta,
};
