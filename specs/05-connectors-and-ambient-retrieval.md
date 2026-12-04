---
id: SPEC-05
title: Context Connectors & Ambient Retrieval
status: verified
phase: mvp
depends_on:
  - SPEC-00
  - SPEC-04
crates:
  - mimir-connectors
acceptance_criteria:
  - AC-016
  - AC-017
  - AC-018
  - AC-019
---

# SPEC-05: Context Connectors & Ambient Retrieval

## 1. Purpose

Connect Mimir's live sliding-window understanding to your four core MVP knowledge systems — **Google Workspace** (Calendar, Gmail, Docs, Sheets, Drive), **Granola**, **Obsidian**, and **`slmrs`** — without brittle shell scripting. Google Workspace integrates **directly in-process as a Rust library crate** (`google-workspace` from [`googleworkspace/cli`](https://github.com/googleworkspace/cli)), while Granola, Obsidian, and `slmrs` plug in cleanly via declarative **MCP and Structured CLI/Local Descriptors** (`SPEC-10`).

---

## 2. Requirements

- `REQ-CON-01`: All knowledge sources MUST implement the unified async `ContextConnector` trait (or instantiate it dynamically from a `plugin.toml` descriptor per `SPEC-10`) returning standardized `ContextItem` provenance (title, source type, bounded excerpt, relevance score, timestamp, and clickable `OpenTarget`).
- `REQ-CON-02`: All MVP connectors MUST enforce **read-only** operations by default (`Tier0Read`).
- `REQ-CON-03`: **Google Workspace** MUST be integrated **in-process as a Rust crate** using `google-workspace` (from `googleworkspace/cli`) — **never by spawning `gws` shell commands** — sharing `~/.config/gws*` multi-account configuration and OS keyring credentials directly.
- `REQ-CON-04`: **Obsidian**, **Granola**, and **`slmrs`** MUST be wired through the plugin descriptor architecture (`SPEC-10`), supporting `rmcp` MCP transports and argv-safe structured CLI / local SQLite-FTS5 readers with strict timeouts (`<= 4 s` ambient prefetch, `<= 8 s` direct query) and request deduplication.
- `REQ-CON-05`: OAuth tokens and API secrets MUST remain in OS secure storage (macOS Keychain / `keyring` / encrypted `gws` store) — never copied in plaintext into `mimir.db`, `config.toml`, or logs.
- `REQ-CON-06`: The embedded Google Workspace connector MUST perform the OAuth2 **refresh-token exchange in-process** (`POST https://oauth2.googleapis.com/token` over reqwest/rustls — zero subprocesses), decrypting `~/.config/gws*/credentials.enc` (`client_id` / `client_secret` / `refresh_token`, optional `token_uri`) with AES-256-GCM + `zeroize` heap scrubbing, caching the access token with its expiry (60 s safety margin, per-profile), and exposing **read-only** Calendar (`events.list`), Drive (`files.list`), and Gmail (`messages.list` + `messages.get?format=metadata`) helpers — every call validated through `google_workspace::services::resolve_service` and `google_workspace::validate` before any HTTP traffic.
- `REQ-CON-07`: MCP Streamable HTTP connectors MUST implement the full JSON-RPC 2.0 handshake: `initialize` request (capturing the server-assigned `mcp-session-id` response header), `notifications/initialized` notification, and `tools/call` requests that decode responses from **both** `application/json` bodies and `text/event-stream` SSE `data:` frames (skipping comments and id-less notification frames). Expired sessions (HTTP `404`/`410`) MUST transparently re-handshake and retry once.

---

## 3. Core MVP Connector Architecture (`ADR-006`)

| # | MVP Source | Integration Mechanism | Why This Fits Best | Deep Link / Open Target |
|---|---|---|---|---|
| **1** | **Google Workspace** (`Calendar`, `Gmail`, `Docs`, `Sheets`, `Drive`) | **`native_crate`**: Direct Cargo dependency on **`google-workspace`** (core library crate of `googleworkspace/cli`) | Zero subprocess/shell overhead, zero stderr banner parsing hazards, dynamic Google Discovery API schemas, native multi-account support (`~/.config/gws` & `~/.config/gws-*`), compiles to macOS, Linux, and Android. | `https://docs.google.com/...`, `https://mail.google.com/...`, Meet URL |
| **2** | **Granola** | **`mcp` descriptor** (Streamable HTTP client -> `https://mcp.granola.ai/mcp`: JSON-RPC 2.0 `initialize` handshake capturing `mcp-session-id`, `notifications/initialized`, `tools/call` decoding `application/json` **and** `text/event-stream` SSE frames, `REQ-CON-07`) + optional Obsidian Granola folder awareness | Uses Granola's official supported MCP endpoint with OAuth2; immune to encrypted local cache format changes. | Granola note / Obsidian synced transcript link |
| **3** | **Obsidian Vaults** | **Hybrid `local_fts5` + `cli_json` descriptor** (`notify` watcher + SQLite FTS5 for `< 50 ms` ambient lookup + `obsidian-cli` argv descriptor for vault/note ops; **never** `obsidian-mcp`) | Instant offline ambient search across vaults (`~/Documents/Obsidian/...`) while supporting `obsidian-cli` workflows cleanly without unreliable `obsidian-mcp`. | `obsidian://open?vault=<enc_vault>&file=<enc_relpath>` + relative path |
| **4** | **`slmrs` Memory** | **`mcp` or `cli_json` descriptor** (`slmrs mcp` zero-overhead daemon relay via `rmcp`, or `slmrs recall "<q>" --json` argv fallback) | Taps directly into your 5-channel persistent memory graph (`~/.slmrs/memory.db`) for prior project decisions, people context, and history. | Memory fact citation card in Popover HUD |

---

## 4. Deep Dive: In-Process `google-workspace` Crate Integration

Because [`googleworkspace/cli`](https://github.com/googleworkspace/cli) separates its reusable engine into the **`google-workspace`** library crate (`discovery`, `services`, `client`, `validate`, `error`), `mimir-connectors` embeds it directly in Rust:

1. **Runtime Discovery Caching**: Uses `google_workspace::discovery` (`google-workspace = "0.22.5"`) to load and locally cache Google's Discovery Documents (`calendar:v3`, `gmail:v1`, `drive:v3`, `docs:v1`, `sheets:v4`), paired with `google_workspace::client::{shared_client, send_with_retry}` and `google_workspace::validate`.
2. **In-Process OAuth2 Refresh-Token Exchange (`REQ-CON-06`)**: `LiveGwsHttpTransport` decrypts `~/.config/gws/credentials.enc` (and `~/.config/gws-personal/credentials.enc`) directly in memory using `keyring::Entry::new("gws-cli", &username)` + `aes_gcm::Aes256Gcm` + `zeroize` heap scrubbing — sharing your existing `gws` logins with zero CLI subprocesses. The decrypted `authorized_user` payload (`client_id`, `client_secret`, `refresh_token`, optional gcloud-style `token_uri`) drives an in-process `POST https://oauth2.googleapis.com/token` refresh-token exchange over the shared reqwest/rustls client; the returned access token is cached per profile with its `expires_in` expiry (refreshed 60 s early), and every secret-bearing buffer (AES key, decrypted plaintext, credentials struct, token response) is `zeroize`d after use. OAuth error bodies surface as bounded, secret-free error details.
3. **Multi-Account Profile Routing**: Supports multiple named Google accounts (`work` -> `~/.config/gws`, `personal` -> `~/.config/gws-personal`) in memory without process-global env vars, each with an independent cached access token.
4. **High-Value Specialized Read Workflows Built In** (all read-only GETs, each validating its service alias via `resolve_service` and user input via `google_workspace::validate` before any HTTP traffic):
   - **Calendar Agenda & Meeting Correlation**: `list_upcoming_calendar_events` (`calendar` -> `events.list` with `singleEvents=true&orderBy=startTime&timeMin=<now>`) returning parsed event records (title, start/end epoch ms, attendees with declined filtered out, Meet `hangoutLink` / `conferenceData` / description-embedded Zoom links) that feed `mimir-context`'s `CalendarMeetingWindow` correlation (`SPEC-03` `REQ-CTX-06`). All-day (date-only) and cancelled events are skipped.
   - **Gmail Context Lookup**: `list_gmail_messages` (`gmail` -> `users.messages.list` + `users.messages.get?format=metadata`) scoped to active attendees or spoken topics.
   - **Drive File Discovery**: `list_drive_files` (`drive` -> `files.list`) with a safely-composed `q` filter (trashed=false, `name contains`, mimeType clauses; single quotes escaped, dangerous unicode rejected).
   - **Google Docs (Multi-Tab Aware)**: `documents.get` with `includeTabsContent: true` so Gemini Meeting Notes docs expose their full **Transcript** tab (following your Granola -> Gemini Transcript Tab fallback chain!).
   - **Google Sheets**: `drive.files.list` (`mimeType = 'application/vnd.google-apps.spreadsheet'`) + `spreadsheets.get` / `spreadsheets.values.get` for tab names and header/summary rows.

---

## 5. Retrieval Modes: Ambient Prefetch vs. Direct Skill Query

```mermaid
flowchart LR
    ENT["Brain Ambient Pass<br/>(entities, attendees, topics)"] --> DEDUP["Query Deduplicator<br/>& Cooldown Cache (5 min TTL)"]
    DEDUP --> FAN["Bounded Parallel Fan-Out<br/>(tokio::JoinSet, timeout 4s)"]

    DIRECT["Direct Query / Skill Sub-Agent<br/>(e.g., 'meeting-context-scout')"] --> FAN2["Targeted High-Priority Query<br/>(timeout 8s, deeper body/tab read)"]

    FAN & FAN2 --> GWS["google-workspace Crate<br/>(In-Process Rust)"]
    FAN & FAN2 --> GRN["Granola Plugin<br/>(MCP Streamable HTTP)"]
    FAN & FAN2 --> OBS["Obsidian Vault Index<br/>+ obsidian-cli Descriptor"]
    FAN & FAN2 --> SLM["slmrs Plugin<br/>(MCP Relay / --json CLI)"]

    GWS & GRN & OBS & SLM --> RANK["Rerank + Deduplicate<br/>(Recency + Attendee + Semantic)"]
    RANK --> CARDS["Surface Top 1–3 Context Cards<br/>in Popover + Feed Brain Window"]
```

### Meeting Notes Fallback Chain (Built into `meeting-context-scout`)
When looking up prior meeting context:
1. Query **Granola** MCP first (keyword, participant, date range).
2. If not in Granola, query **Google Drive / Docs** via `google-workspace` crate for `"Notes by Gemini"` with `includeTabsContent: true`, preferring the **Transcript** tab over lossy summary emails.
3. Cross-reference **`slmrs`** and **Obsidian** notes for related decisions and action items.

### Ambient Noise Prevention Rules
1. **Strict Relevance Floor**: Only surface an ambient context card in the UI if `relevance_score >= 0.70` (or exact attendee + project match).
2. **Maximum Visible Ambient Cards**: Cap auto-surfaced cards to **top 3 per active topic**, collapsing older topics into history.
3. **Cooldown**: Never re-query the same `(connector, normalized_query)` within a `5-minute` window unless explicitly requested.
4. **Meeting Start Pre-Warm**: At `T - 3 min` before a scheduled Calendar meeting, run one pre-warm query across `google-workspace`, Granola, Obsidian, and `slmrs` for the meeting title and attendees.

---

## 6. Trait & Data Contracts (`mimir-core`)

```rust
// Conceptual interface contracts (specification only)

pub enum ContextSource {
    Obsidian,
    Gmail,
    GoogleDocs,
    GoogleSheets,
    GoogleCalendar,
    Granola,
    Slmrs,
    Plugin(String), // Any descriptor-registered MCP or CLI-JSON plugin
}

pub enum OpenTarget {
    Url(String),
    LocalFile(PathBuf),
    AppDeepLink(String), // e.g., obsidian://open?vault=...&file=...
    None,
}

pub struct ContextQuery {
    pub query_text: String,
    pub entities: Vec<String>,
    pub attendees: Vec<String>,
    pub account_profile: Option<String>, // e.g., "work" vs "personal"
    pub max_results: usize,
    pub mode: RetrievalMode,             // AmbientPrefetch | DirectUserQuery
    pub recency_days: Option<u32>,
}

pub struct ContextItem {
    pub id: String,
    pub source: ContextSource,
    pub title: String,
    pub snippet: String,                 // Bounded <= 400 chars
    pub updated_at_ms: Option<i64>,
    pub relevance_score: f32,
    pub open_target: OpenTarget,
    pub metadata: serde_json::Value,
}

#[async_trait]
pub trait ContextConnector: Send + Sync {
    fn id(&self) -> &str;
    fn source(&self) -> ContextSource;
    fn is_configured(&self) -> bool;
    async fn health_check(&self) -> ConnectorHealth;
    async fn search(&self, query: &ContextQuery) -> Result<Vec<ContextItem>>;
    async fn fetch_detail(&self, item_id: &str, max_chars: usize) -> Result<GuardedText>; // SPEC-11 chokepoint
}
```

---

## 7. Multi-Account & Screen-Share Hygiene

- Named Google Workspace profiles (`work`, `personal`) map cleanly to their respective `~/.config/gws*` directories and scope searches by active calendar account so personal emails/docs never surface automatically during a work meeting.
- **Obsidian Non-Blocking Startup**: Initial vault indexing (`ObsidianVaultConnector::index_all_vaults`) and the `notify` watcher run on a dedicated background thread so `mimir` launches in `< 50 ms` regardless of vault size (measured `3.75 ms` FTS5 query latency across 1,000+ notes on Apple Silicon).
- **Screen-Share Safe Mode**: One-click toggle in the Popover HUD blurs/hides body snippets behind click-to-reveal titles while keeping the ADHD Context Reel active.

---

## 8. Non-Goals (MVP)

- Mutating writes to Google Workspace, Obsidian, Granola, or `slmrs` (all connectors run read-only in MVP; `slmrs remember` or Docs/Gmail drafts can be unlocked Post-MVP via Tier-3 `AskUser` approval).
- Spawning shell scripts (`sh -c`) to talk to Google APIs.
