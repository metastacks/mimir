//! `mimir-connectors`: Read-only knowledge connectors (`SPEC-05`, `SPEC-10`, `ADR-006`):
//! 1. In-process `google-workspace` (`0.22.5`) Rust crate adapter (Calendar, Gmail, Docs, Sheets, Drive — zero shell commands, `AC-027`)
//! 2. Local Obsidian vault `notify` watcher + SQLite FTS5 indexer (`< 50 ms` offline, `AC-016`)
//! 3. Declarative `plugin.toml` descriptors (`mcp` Streamable HTTP for Granola, argv-safe `cli_json` for `slmrs` & `obsidian-cli`, `AC-029`)

pub mod gws_embedded;
pub mod obsidian;
pub mod plugin_descriptors;

pub use gws_embedded::{GoogleWorkspaceCrateConnector, GwsTransportBackend, LiveGwsHttpTransport};
pub use obsidian::ObsidianVaultConnector;
pub use plugin_descriptors::{
    load_plugin_descriptors_dir, CliStructuredConnector, McpStreamableHttpConnector,
    PluginDescriptor,
};
