---
id: SPEC-10
title: Verbal Skills, Specialized Agents & Plugin Descriptors
status: verified
phase: mvp
depends_on:
  - SPEC-00
  - SPEC-04
  - SPEC-05
  - SPEC-06
crates:
  - mimir-skills
  - mimir-connectors
acceptance_criteria:
  - AC-027
  - AC-028
  - AC-029
  - AC-030
---

# SPEC-10: Verbal Skills, Specialized Agents & Plugin Descriptors

## 1. Purpose

Make Mimir extensible without recompiling core logic by combining two complementary primitives inspired by Claude / Agent Skills and the Model Context Protocol (MCP):

1. **Verbal & Contextual Skills (`SKILL.md`)** — Modular, progressive-disclosure capability definitions (matching the standard `SKILL.md` Markdown + YAML frontmatter pattern) that Mimir can match from spoken attention commands (e.g., *"Mimir, show me..."*) or recommend during ambient conversation analysis, optionally delegating execution to a scoped **specialized sub-agent**.
2. **Declarative Plugin & Tool Descriptors (`plugin.toml`)** — A uniform descriptor schema allowing external capabilities (**Granola**, **Obsidian**, **`slmrs`**, and future tools) to plug into Mimir as **MCP servers** (`rmcp`), **structured JSON CLI tools** (argv-safe, non-shell `tokio::process::Command`), or **in-process Rust crates** (`google-workspace`).

---

## 2. Requirements

- `REQ-SKL-01`: Mimir MUST support loading skills from standard `SKILL.md` directories (built-in `skills/` bundle + user `~/.config/mimir/skills/` + optional read-only discovery of compatible `~/.agents/skills/`), keeping only compact metadata (`name`, `description`, `voice_triggers`) in the always-on sliding-window prompt (**Progressive Disclosure**).
- `REQ-SKL-02`: In the initial MVP, verbal skill execution MUST focus on **high-level, deterministic recognized skill invocations** — specifically including `"Mimir, show me <topic>"` (and `"search for / google <topic>"`), which constructs a safe URL-encoded Google Search URL and opens it in the local browser via `mimir-actions`, while surfacing a clear **Skill Invocation Card** in the Popover HUD.
- `REQ-SKL-03`: During ambient sliding-window passes, `mimir-brain` MUST consult the Skill Catalog to identify relevant retrieval/summarization skills for the current conversation and either run Tier-0 read-only context lookups or surface a 1-click **Suggested Skill Chip** in the UI for higher-tier skills.
- `REQ-SKL-04`: External tools MUST be configurable via declarative **Plugin Descriptors** supporting four execution transports: `native_crate`, `mcp` (`streamable-http` and `stdio`), `cli_json` (direct `execve` argv execution with JSON stdout parsing — **never** `sh -c` shell interpolation), and `builtin_action`.
- `REQ-SKL-05`: Every skill and plugin descriptor MUST declare an explicit `permission_tier` (`Tier0Read`, `Tier1LocalOpen`, `Tier2Interactive`, `Tier3MutatingBlockedInMvp`) enforced by `PolicyGate` (`SPEC-06`).
- `REQ-SKL-06`: The `meeting-context-scout` specialized sub-agent MUST execute its read-only retrieval as a **parallel fan-out** across ALL configured `ContextConnector`s — one `tokio` task per connector, each bounded by its own `tokio::time::timeout` (2.5 s default, tunable via `SkillRunner::set_connector_timeout_ms`) — then deduplicate the merged hits by URL (or normalized title when no open target exists) keeping the highest `relevance_score` representative, rank by `relevance_score` descending (item id as deterministic tiebreaker), and surface the top cards directly from `mimir-skills` as `BrainEvent::ContextItemsSurfaced`. A slow, hung, or erroring connector degrades to an empty result and MUST never stall the sub-agent.
- `REQ-SKL-07`: A bundled `remember-note` skill MUST capture phrases like `"Mimir, remember {query}"`, `"Mimir, save a note that {query}"`, and `"remember that {query}"`, MUST NEVER execute on redacted or quarantined secret material (`SPEC-11` — hard `DeniedByPolicy` refusal with no `slmrs` invocation), and MUST invoke `slmrs` ONLY when the binary is found on `PATH` using the fixed argv vector `["remember", <guarded note text>, "--tags", "source:mimir,type:voice-note"]` (discrete `execve` arguments, zero shell, 3-second kill-on-timeout budget). A missing or failing `slmrs` binary is a soft degradation that MUST NOT fail the skill; successful saves emit `BrainEvent::InterpretationNote` confirming the persisted memory.

---

## 3. Architecture: Skills, Sub-Agents & Plugin Transports

```mermaid
flowchart TD
    UTT["Spoken Utterance /<br/>Sliding-Window Batch"] --> MATCH["Skill Matcher & Router<br/>(mimir-skills)"]

    subgraph Catalog["Progressive Disclosure Skill Registry"]
        META["Compact Skill Index<br/>(name + description + voice_triggers)"]
        BODY["Full SKILL.md Instructions<br/>+ Scoped Sub-Agent Prompt<br/>(loaded ONLY on match)"]
        META -. "hydrate on match" .-> BODY
    end

    MATCH <--> META

    MATCH -->|"MVP Fast-Path Verbal Skill<br/>e.g. 'Mimir, show me X'"| FAST["Deterministic Skill Runner<br/>(0 LLM latency when regex/intent clear)"]
    MATCH -->|"Contextual / Multi-Tool Skill<br/>(ambient or complex ask)"| SUB["Specialized Skill Sub-Agent<br/>(scoped prompt + allowed_tools only)"]

    FAST --> GATE["PolicyGate (SPEC-06)"]
    SUB --> GATE

    GATE --> T1["native_crate<br/>(e.g., google-workspace crate)"]
    GATE --> T2["mcp (rmcp)<br/>(e.g., Granola HTTP, slmrs MCP)"]
    GATE --> T3["cli_json (no shell)<br/>(e.g., obsidian-cli, slmrs --json)"]
    GATE --> T4["builtin_action<br/>(OpenUrl / Google Search, OpenFile, AskUser)"]
```

---

## 4. `SKILL.md` Format (Claude-Skill Compatible + Mimir Frontmatter)

Mimir reads standard `SKILL.md` files so skills you author or already maintain in `~/.agents/skills/` share a familiar mental model, with an optional `mimir:` block in YAML frontmatter for voice triggers, tool bindings, and safety tiers:

```markdown
---
name: show-me-web-search
description: Opens the user's local browser to Google Search results when asked to "show me", "look up", or "google" a topic, product, error, or concept during a conversation or meeting.
mimir:
  phase: mvp
  execution_mode: fast_action        # fast_action | specialized_agent | suggest_only
  permission_tier: tier1_local_open
  voice_triggers:
    - "show me {query}"
    - "look up {query} on google"
    - "google {query}"
    - "pull up search results for {query}"
  allowed_tools:
    - "builtin:open_url"
---

# Show Me (Web Search)

When the user asks Mimir to show or look up a general topic on the web:
1. Extract the concise search query `{query}`, resolving pronouns from the Hot Sliding Window if needed (e.g., "Mimir, show me their pricing page" while discussing Arize AX -> query `Arize AX pricing`).
2. Construct `https://www.google.com/search?q=<url_encoded_query>`.
3. Invoke `builtin:open_url` and emit a concise confirmation pill in the Popover HUD.
```

### MVP Built-In Starter Skills

| Skill Name | Mode in MVP | Voice / Context Trigger | Behavior |
|---|---|---|---|
| **`show-me-web-search`** | `fast_action` (Active) | *"Mimir, show me..."*, *"Mimir, google..."* | Resolves pronoun context if needed, opens local browser tab to `https://www.google.com/search?q=...`, logs to Popover HUD. |
| **`open-workspace-or-note`** | `fast_action` (Active) | *"Mimir, open the..."*, *"pull up that sheet/doc/note"* | Searches `google-workspace` crate + Obsidian + Granola; opens unambiguous match or triggers `AskUser` picker. |
| **`meeting-context-scout`** | `specialized_agent` (Read-Only Active) | Ambient topic shift or *"Mimir, what context do we have on..."* | **Parallel** scoped retrieval sub-agent: fans out concurrently across `google-workspace`, Granola MCP, Obsidian, and `slmrs` (per-connector timeout), deduplicates by URL/title, ranks by `relevance_score`, and surfaces the top 1–3 cards as `BrainEvent::ContextItemsSurfaced` plus a 2–3 bullet synthesis. |
| **`remember-note`** | `fast_action` (Active) | *"Mimir, remember..."*, *"save a note that..."*, *"remember that..."* | Persists the guarded note text to `slmrs` persistent memory via the fixed-argv call `slmrs remember <note> --tags source:mimir,type:voice-note` (only when `slmrs` is on `PATH`, 3 s kill-on-timeout, zero shell). Refuses redacted/quarantined secrets (`SPEC-11`); emits `BrainEvent::InterpretationNote` + HUD pill; never hard-fails when `slmrs` is absent. |
| **`external-claude-skills`** (`~/.agents/skills/*`) | `suggest_only` in MVP (Read-Only Discovery) | Conversation matches an installed skill's `description` | Surfaces a non-intrusive chip in Popover (*"Matched skill: `gws-workflow-meeting-prep` — [Preview / Pin]"*) without executing unvetted shell instructions in MVP. |

---

## 5. Declarative Plugin & Tool Descriptor Schema (`plugin.toml`)

To support MCP services, structured JSON CLIs, and embedded crates cleanly without ad-hoc glue code, `mimir-connectors` and `mimir-skills` load declarative **Plugin Descriptors**:

### 5.1 Embedded Crate Descriptor (`native_crate` — Google Workspace)
```toml
[plugin]
id = "google-workspace"
name = "Google Workspace (Embedded Rust Crate)"
transport = "native_crate"
crate_binding = "mimir_connectors::gws_embedded::GoogleWorkspaceCrateAdapter"
permission_tier = "tier0_read" # Write methods gated out in MVP

[config]
# Reuses existing gws multi-account directories directly in-process (no CLI subprocess!)
default_config_dir = "~/.config/gws"
profiles = { work = "~/.config/gws", personal = "~/.config/gws-personal" }
services = ["calendar", "gmail", "drive", "docs", "sheets"]
```

### 5.2 MCP Plugin Descriptor (`mcp` — Granola & `slmrs`)
```toml
[plugin]
id = "granola"
name = "Granola Meeting Notes"
transport = "mcp"
permission_tier = "tier0_read"

[mcp]
protocol = "streamable-http"          # or "stdio" for `slmrs mcp`
endpoint = "https://mcp.granola.ai/mcp"
auth = "oauth2_keychain"
allowed_tools = ["search_meetings", "search_transcripts", "get_meetings", "get_meeting_transcript"]
timeout_ms = 4000
```

```toml
[plugin]
id = "slmrs"
name = "slmrs Persistent Memory"
transport = "mcp"                     # Also supports fallback transport = "cli_json"
permission_tier = "tier0_read"

[mcp]
protocol = "stdio"
command = "slmrs"
args = ["mcp"]
allowed_tools = ["recall", "search", "list_recent", "fetch"]
timeout_ms = 3000
```

### 5.3 Structured CLI Descriptor (`cli_json` — Obsidian CLI / JSON Tools)
> **Security Rule**: `cli_json` descriptors ALWAYS execute via `tokio::process::Command::new(program).args(...)` with typed template variables passed as discrete OS `argv` elements — **never** through `sh -c`, bash, or string concatenation — eliminating shell injection by construction.

```toml
[plugin]
id = "obsidian-cli"
name = "Obsidian Vault CLI + Local Reader"
transport = "cli_json"                # Paired with native notify+FTS5 index for <50ms ambient search
permission_tier = "tier0_read"
# Note: Explicitly uses obsidian-cli / direct vault FS; never obsidian-mcp.

[[commands]]
name = "search_notes"
program = "obsidian-cli"
args = ["search-content", "{query}", "--vault", "{vault}"]
output_format = "lines"               # "json" | "ndjson" | "lines" | "text"
stderr_policy = "ignore"              # Prevents CLI banners on stderr from corrupting stdout parsers
timeout_ms = 2000
```

---

## 6. Specialized Sub-Agent Execution Model (Forward-Compatible Harness)

When a matched skill has `execution_mode = "specialized_agent"` (e.g., `meeting-context-scout` in MVP, and richer multi-step skills Post-MVP):
1. **Scoped Context Isolation**: Instead of dumping raw tool schemas for every plugin into the main sliding-window prompt, `mimir-skills` spawns a lightweight async `SkillRun` task with:
   - Only that skill's `SKILL.md` instructions
   - The current `AdhdContextReel` + relevant Hot Window slice
   - **Only** the `allowed_tools` declared in that skill's frontmatter
   - A strict step/time budget (`max_tool_turns = 3`, `timeout = 8s` in MVP)
2. **Structured Result Return**: The sub-agent returns typed `SkillOutput` (`summary_markdown`, `citations[]`, `proposed_actions[]`) back to the main event bus — keeping the core sliding window clean and small!

### 6.1 Parallel Read-Only Fan-Out (`meeting-context-scout`, `REQ-SKL-06`)

The MVP `meeting-context-scout` sub-agent is implemented in `mimir-skills::SkillRunner` as a
**concurrent fan-out** rather than a sequential connector loop:

1. **Concurrent dispatch**: every configured `ContextConnector` allowed by the skill's
   `allowed_tools` is queried in its own `tokio` task (`JoinSet`), so a slow source never
   delays the others.
2. **Per-connector timeout**: each task wraps `conn.search(&ContextQuery)` in
   `tokio::time::timeout` (2.5 s default; `SkillRunner::set_connector_timeout_ms` overrides).
   Because the fan-out is concurrent, the whole scout stays well inside the 8 s sub-agent
   ceiling of §6. Timeout, transport error, or non-zero connector failure all degrade to an
   empty hit list — the sub-agent never stalls or hard-fails on one bad source.
3. **Deduplication by URL/title**: merged hits are deduplicated by open target
   (URL / `obsidian://` deep link / local file path) when present, otherwise by normalized
   title, keeping the highest-`relevance_score` representative of each duplicate group.
4. **Deterministic ranking**: survivors are sorted by `relevance_score` descending with the
   item id as a tiebreaker (so concurrent completion order can never reshuffle results) and
   truncated to the top 1–3 cards.
5. **Result surfacing**: the sub-agent itself publishes
   `BrainEvent::ContextItemsSurfaced { topic, items }` onto the event bus (the Popover HUD
   deduplicates cards by item id), and returns the same items to the caller for the
   2–3 bullet synthesis.

### 6.2 Guarded `remember-note` Execution Contract (`REQ-SKL-07`)

The bundled `remember-note` skill (`skills/remember-note/SKILL.md`, `fast_action`,
`tier1_local_open`) persists durable voice-note memories through `slmrs` under strict
guard rails:

1. **Trigger extraction**: wake-prefix and polite-filler stripping, then the ordered
   trigger list `"remember that {query}"`, `"remember {query}"`,
   `"save a note that {query}"`, `"save a note {query}"`,
   `"make a note that {query}"` (more specific prefixes first so *"remember that X"*
   yields exactly `X`).
2. **Secret refusal (`SPEC-11`)**: if the guarded utterance carries any redaction
   (`GuardedText::has_redactions()`) or a `[REDACTED:*]` marker appears in the extracted
   note, the handler returns `ActionOutcome::DeniedByPolicy` and NEVER invokes `slmrs`.
3. **GuardedText-only boundary**: the extracted note is re-screened through
   `mimir-guard` (`SpeechGuard::sanitize_outbound`) before leaving the skill boundary.
4. **Fixed-argv invocation (zero shell)**: only when a `slmrs` executable is found on
   `PATH` (explicit override supported for embedding hosts/tests), Mimir executes
   `slmrs remember <note> --tags source:mimir,type:voice-note` as discrete `execve`
   arguments via `tokio::process::Command` with null stdio and `kill_on_drop`, bounded by
   `tokio::time::timeout` at **3 seconds** (`AC-029` argv-safety, `ADR-006` zero-shell).
5. **Soft degradation**: a missing `slmrs` binary (or a spawn failure / non-zero exit /
   timeout) never fails the skill — the HUD pill and `BrainEvent::InterpretationNote`
   honestly report that the note was not persisted.
6. **Confirmation**: a successful save emits
   `BrainEvent::InterpretationNote { summary: "Saved to slmrs memory: <note>" }` plus a
   `SkillCompleted` pill; no `ActionRequest` is executed, so the skill is fully
   side-effect-bounded to the local `slmrs` memory store.

The bundled `fixtures/scenarios/05_scout_and_remember.yaml` replay drives this contract
end-to-end through `mimir-audio` → `mimir-stt` → `mimir-guard` → `mimir-context` →
`mimir-brain` → `mimir-skills` in the `mimir-harness` Gate 3 suite (`SPEC-09`).

---

## 7. Trait Contracts (`mimir-core` / `mimir-skills`)

```rust
// Conceptual interface contracts (specification only)

pub enum PluginTransport {
    NativeCrate { binding_id: String },
    McpStreamableHttp { endpoint: String },
    McpStdio { program: String, args: Vec<String> },
    CliStructured { program: String, args_template: Vec<String>, format: OutputFormat },
    BuiltinAction,
}

pub struct SkillSummary {
    pub id: String,
    pub name: String,
    pub description: String,
    pub voice_triggers: Vec<String>,
    pub execution_mode: SkillExecutionMode,
    pub permission_tier: PermissionTier,
}

pub enum SkillEvent {
    SkillMatched {
        utterance_id: Option<UtteranceId>,
        skill_id: String,
        trigger_kind: TriggerKind, // VoiceExplicit | AmbientSuggested | UiClicked
        extracted_args: serde_json::Value,
    },
    SkillCompleted {
        skill_id: String,
        summary: String,
        action_triggered: Option<ActionOutcome>,
    },
    SkillSuggested {
        skill_id: String,
        reason: String,
    },
}
```

---

## 8. Non-Goals (MVP)

- Executing arbitrary bash scripts embedded inside third-party `SKILL.md` files automatically without a registered safe `plugin.toml` descriptor.
- Unbounded multi-minute autonomous sub-agent loops (MVP sub-agents are strictly bounded to fast, read-only retrieval/summarization + Tier-1 browser/file open actions).
