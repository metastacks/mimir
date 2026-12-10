---
id: SPEC-04
title: Sliding-Window Brain & Event Batching
status: verified
phase: mvp
depends_on:
  - SPEC-02
  - SPEC-03
crates:
  - mimir-brain
acceptance_criteria:
  - AC-012
  - AC-013
  - AC-014
  - AC-015
---

# SPEC-04: Sliding-Window Brain & Event Batching

## 1. Purpose

Turn a continuous stream of raw transcriptions and situational signals into a coherent, evolving understanding of **what is happening right now** — without burning CPU, battery, or LLM tokens on every spoken word. `mimir-brain` implements an **event-driven batching engine**, a **dual-horizon sliding window** with **rolling cold-horizon episode compaction** into SQLite, a **tiered provider-agnostic LLM router** with structured-JSON provider modes and local fallback, and the structured **ADHD Context Reel** synthesizer.

---

## 2. Requirements

- `REQ-BRN-01`: `mimir-brain` MUST maintain a bounded dual-horizon sliding window (**Hot Verbatim Window** + **Warm Compressed State**) so prompt sizes remain constant and predictable even across multi-hour conversations. Window depth (`hot_window_max_utterances`, `hot_window_max_age_secs`, `max_context_tokens`), older episode carry-over (`recent_episode_summaries_max`), batching thresholds (`batch_quiet_window_ms`, `batch_word_threshold`, `batch_max_staleness_ms`), timeline block merge gap (`block_coalesce_window_ms`), ADHD reel hysteresis (`adhd_reel_min_update_interval_ms`), and prefetch cooldown (`prefetch_cooldown_secs`) are runtime-adjustable via `RuntimeBrainTuning` / `UiCommand::UpdateBrainTuning` (plus on-demand `UiCommand::ClearContextWindow`), with prompt truncation retaining the **most recent** hot-window suffix first.
- `REQ-BRN-02`: Background interpretation MUST be strictly **event-driven and batched** — zero LLM calls during silence, coalescing bursty speech into semantic batches, while allowing `DirectToMimir` utterances to bypass batching with zero artificial delay.
- `REQ-BRN-03`: All LLM interactions MUST route through a provider-agnostic `LlmProvider` trait supporting tiered routing (**Fast/Ambient Tier** vs. **Deep/Action Tier**) across cloud APIs (Gemini, Anthropic, OpenAI-compatible) and local models (Ollama / MLX).
- `REQ-BRN-04`: `mimir-brain` MUST synthesize and maintain both the **ADHD Context Reel** (*Right Now*, *Where We Came From*, *Open Loop / Next*) and dual-horizon **`ConversationState`** (`BrainEvent::ConversationStateUpdated`) resolving **Short-Term Topic** (immediate tactical focus + recent topic pivots) separately from **Long-Term Theme** (overarching conversation arc + decaying entity salience anchors + prior themes), plus `conversation_intent`, `key_insight`, `active_provider`, and `theme_similarity_pct`. Long-term stability is governed by runtime-adjustable dwell time (`long_term_theme_min_dwell_secs`), shift-confirmation hysteresis (`long_term_theme_confirmations`), and optional System-1 semantic embedding drift gating (`embedding_drift_threshold_pct` via `EmbeddingProvider` / `OllamaEmbeddingProvider` dual-EMA `theme_centroid` cosine similarity) so brief tangents update short-term focus without hijacking the overarching theme.
- `REQ-BRN-05`: Background analysis MUST extract candidate entities, topics, and document references to trigger asynchronous ambient prefetching from `mimir-connectors` (`SPEC-05`) with strict deduplication and cooldowns.
- `REQ-BRN-06`: Utterances evicted from the Hot Window MUST be compacted into bounded **episodes** (`started_at_ms`, `ended_at_ms`, guarded `summary`, `entities`) and persisted through `MimirStore::record_episode` into the SQLite `episodes` table (`id`, `started_at_ms`, `ended_at_ms`, `summary`, `entities_json`) whenever a `MimirStore` is attached; the most recent compacted episode summaries (bounded to `5`) MUST be re-injected into subsequent ambient prompt windows under an `[EPISODES]` prefix so long conversations retain cold-horizon context at constant prompt cost.
- `REQ-BRN-07`: All structured ambient passes set `LlmRequest.expect_json = true`; the Gemini provider MUST then set `generationConfig.responseMimeType = "application/json"`, the Ollama provider MUST call `POST {endpoint}/api/chat` with `"stream": false` and `"format": "json"` (or an explicit JSON Schema object when configured via `OllamaLlmProvider::with_json_schema`, constraining `short_term_topic`, `long_term_theme`, `intent`, `key_insight`, `entities`, `open_loops`, `running_summary`), and `LlmRouter::with_fallbacks` MUST support 3-tier failover (primary cloud/configured provider → local Ollama SLM → deterministic `LocalHeuristicLlmProvider`) without surfacing errors to the user. `mimird --set-gemini-key` provides an explicit OS Keychain helper for macOS LaunchServices app bundles.
- `REQ-BRN-08` *(v1.1 — Progressive Running Statement Summary & Block Anchoring)*: `mimir-brain` MUST emit `BrainEvent::BlockRefined { block_id, utterance_ids, running_summary: GuardedText, state: BlockRefinementState, revision }` as statements form, self-correct, and settle—powering the top **Tinted Inset** running summary in Zone 2 (`SPEC-07`, `ADR-010`) via Tier-1 fast LLM with deterministic `LocalHeuristicLlmProvider` fallback—and MUST include originating `utterance_ids` on `BrainEvent::InterpretationNote` and `BrainEvent::ContextItemsSurfaced` so the HUD anchors insights and context chips chronologically inside the exact timeline entry they interpret.

---

## 3. Event-Driven Batching State Machine

Instead of polling on a fixed timer or calling an LLM per sentence, `mimir-brain` runs an event-driven coalescer with two priority lanes:

```mermaid
flowchart TD
    IN["Incoming Events:<br/>TranscriptEvent::Final<br/>SituationalContextChanged<br/>GranolaSnippetUpdated<br/>ConnectorResultsArrived"] --> ROUTE{"Priority Router"}

    ROUTE -->|"DirectToMimir /<br/>Verbal Skill Trigger /<br/>User Typed Prompt"| FASTLANE["High-Priority Skill & Action Lane<br/>(0 ms debounce -> Skill Matcher / Tier-2 LLM)"]
    ROUTE -->|"MeetingSpeech /<br/>AmbientThought /<br/>ContextShift"| BATCH["Ambient Batch Accumulator"]

    BATCH --> CHECK{"Flush Trigger Met?<br/>1. 4s silence after new speech<br/>2. >= 50 new words accumulated<br/>3. >= 15s since first buffered word<br/>4. Meeting start/end shift"}
    CHECK -- "No" --> WAIT["Sleep (0% CPU, 0 tokens)"]
    CHECK -- "Yes" --> AMBIENT["Ambient Interpretation Pass<br/>(Fast/Local Tier LLM + Skill Index)"]

    AMBIENT --> OUT1["Update Warm Window + Topic Graph"]
    AMBIENT --> OUT2["Update ADHD Context Reel<br/>(only if materially changed)"]
    AMBIENT --> OUT3["Emit Entity/Query Hints -> Connectors<br/>+ Surface Suggested Skill Chips"]

    FASTLANE --> OUT4["Run Fast Skill (e.g. 'show-me' Google Search)<br/>or Scoped Skill Sub-Agent -> Popover + Actions"]
```

### Token & Cost Guardrails
- **Silence = Zero Spend**: Once buffered speech flushes, no further ambient LLM call executes until a new utterance or major context change arrives.
- **Per-Hour Token Budget**: Configurable soft cap (e.g., `max_ambient_calls_per_hour = 120`, average ~2/min during active speaking, 0/min during silence) with graceful degradation to longer batch intervals if approached.
- **Prompt Caching**: System instructions, meeting metadata, and warm state are placed in a stable prefix order to maximize provider prompt caching (Gemini / Anthropic).

---

## 4. Dual-Horizon Sliding Window Memory

| Horizon | Capacity / Span | Contents | Purpose |
|---|---|---|---|
| **Hot Window** (Verbatim Ring) | Last `120 s` OR `25` utterances (whichever is smaller, capped at `~1,500` tokens) | Exact timestamped utterances (tagged `You [Muted]`, `You [Meeting]`, `Mimir`, plus synced Granola recent snippets if available) | Resolves pronouns (*"open that doc"*, *"what did he just say about budget?"*) and immediate conversational nuance. |
| **Warm Window** (Structured Rolling State) | Current session / last `30 min` (capped at `~600` tokens JSON) | `current_topic`, `topic_history[]` (ordered breadcrumb of last 5 topics), `active_entities[]` (people, projects, docs), `decisions[]`, `open_questions[]`, `surfaced_docs[]` | Preserves "where we came from" across topic jumps without growing context linearly with meeting length. |
| **Long-Term / Episodic Store** | SQLite `mimir.db` (FTS5) + optional `slmrs` | Persisted finalized transcripts, **rolling compacted episodes** (`episodes` table), session summaries, action audit trail, retrieved document links | Enables *"what were we talking about earlier today?"* and cross-day retrieval. |

### Rolling Cold-Horizon Compaction (`REQ-BRN-06`)

When the dual-horizon window evicts cold utterances (capacity cap, `120 s` age, or token budget), the evicted span is folded into an episode instead of being dropped:

| Episode field | Source |
|---|---|
| `started_at_ms` / `ended_at_ms` | First / last evicted utterance timestamps |
| `summary` | Warm-window topic breadcrumb (fallback: reel `right_now`, then a word-capped verbatim digest), always re-sanitized through `mimir-guard` into `GuardedText` before persistence |
| `entities_json` | Case-insensitive union of warm-window active entities and deterministically extracted entities from the evicted span (capped at `8`) |

- Persistence uses `MimirStore::record_episode` (accepting only guarded summaries, `REQ-GRD-01`) and retrieval uses `MimirStore::recent_episodes(limit)`, newest first. `SlidingWindowBrain::with_store(store)` attaches the store; without one, compaction still runs fully in memory.
- The brain keeps a bounded in-memory deque of the `5` most recent episode summaries and prefixes them into every ambient prompt (`[EPISODES] "…"; "…"`) so evicted context stays reachable for continuity resolution without growing the prompt.

---

## 5. Tiered LLM Router (`ADR-004`)

| Tier | Workload | Recommended Providers (Configurable) | Latency Target |
|---|---|---|---|
| **Tier 1: Fast / Ambient** | Sliding-window summarization, topic shift detection, entity extraction for prefetching, pragmatic direct-address scoring, **ADHD Context Reel** updates | Gemini Flash (e.g., `gemini-2.5-flash` / `gemini-3-flash`), Claude Haiku, or local Apple Silicon **Ollama / MLX** (e.g., Qwen/Gemma 4B–8B quantized) | `< 1.2 s` |
| **Tier 2: Deep / Action** | Answering direct voice/text queries, synthesizing retrieved Obsidian + Gmail + Docs + Sheets evidence, proposing structured actions or pop-up clarification questions | Frontier cloud model (Gemini Pro / Claude Sonnet) or user-selected model via OpenAI-compatible/native API | `< 2.5 s` first token (streaming) |

### Offline Resilience
- If network connectivity drops or cloud API keys are absent, `mimir-brain` gracefully degrades:
  - Audio capture, disk archiving, local STT, and local Obsidian FTS5 search continue uninterrupted.
  - If a local Tier 1 model (Ollama/MLX) is configured, the ADHD Reel and ambient triage continue offline; otherwise, the UI clearly shows *"Offline — Live Transcript Active (Cloud Brain Paused)"*.

### Structured-JSON Provider Contract (`REQ-BRN-07`)

| Provider | Transport | Structured JSON mode (`expect_json = true`) |
|---|---|---|
| `GeminiLlmProvider` | `POST {endpoint}/v1beta/models/{model}:generateContent` with `x-goog-api-key` header (key from OS Keychain via `mimird --set-gemini-key` / `GEMINI_API_KEY`) | `generationConfig.responseMimeType = "application/json"` |
| `OllamaLlmProvider` | `POST {endpoint}/api/chat` with `"stream": false` (default `llama3.2:3b`, `1.5 s` connect / `15 s` request timeout) | `"format": "json"` or explicit JSON Schema (`OllamaLlmProvider::ambient_state_json_schema()`) |
| `OllamaEmbeddingProvider` | `POST {endpoint}/api/embed` (default `qwen3-embedding:0.6b`, `800 ms` connect / `2.5 s` timeout) | System-1 dense semantic vector for dual-EMA `theme_centroid` cosine drift gating (`embedding_drift_threshold_pct`) |
| `LocalHeuristicLlmProvider` | In-process deterministic synthesis | Always emits valid ambient JSON |

- `LlmRouter::new(fast, deep)` installs the deterministic `LocalHeuristicLlmProvider` as the universal fallback; `LlmRouter::with_fallback(fast, deep, fallback)` accepts an explicit fallback; `LlmRouter::with_fallbacks(fast, deep, secondary_fallback, fallback)` chains a local Ollama SLM ahead of the heuristic fallback so GUI app launches without a cloud key still synthesize rich anti-verbatim dual-horizon insights whenever local Ollama is reachable. Unavailable or failing (HTTP / network / parse) primary providers degrade transparently (`AC-012`), `fallback_calls` counts degradations, and `ConversationState.active_provider` surfaces the active tier in the HUD.

---

## 6. The "ADHD Context Reel" Synthesis Contract

The **ADHD Context Reel** is a signature Mimir feature designed to eliminate meeting drift and context-switching whiplash in **under 2 seconds of visual glance time**.

### Strict Output Schema (`AdhdContextReel`)

```rust
// Conceptual interface contract (specification only)

pub struct AdhdContextReel {
    /// Short, concrete statement of what is happening RIGHT NOW (<= 14 words).
    /// Example: "Reviewing Q3 Intel Panther Lake Quickstart priorities with Kelly."
    pub right_now: String,

    /// Compact breadcrumb of where the conversation just came from (<= 14 words).
    /// Example: "Wrapped up ROSCon report handoff and Berlin demo screen logistics."
    pub where_we_came_from: String,

    /// 1 to 2 crisp bullets of active open loops, questions, or your next cue (<= 12 words each).
    /// Example: ["Open: Confirm Oct 5 dry-run date", "Linked: Panther Lake QBR Notes (Obsidian)"]
    pub active_threads: Vec<String>, // len 0..=2

    /// High-level mode label shown as a compact pill (e.g., "Meeting · Muted", "Deep Work").
    pub context_badge: String,

    /// Topic epoch counter; incremented only on meaningful topic shift (anti-flicker).
    pub revision: u64,
    pub updated_at_ms: i64,
}
```

### Anti-Flicker & Quality Invariants
1. **Strict Brevity**: The LLM prompt and Rust post-validator enforce word limits (`right_now <= 16 words`, `where_we_came_from <= 16 words`, max `2` items in `active_threads`). No paragraphs!
2. **Hysteresis (No Jitter)**: The ambient pass receives the *previous* `AdhdContextReel` and MUST return `unchanged: true` unless the topic, decision state, or active open loop has materially changed. Minimum visual update interval: `8 seconds` (unless a direct query or meeting transition happens).
3. **Transition Continuity**: When `right_now` changes to a new topic, the previous `right_now` summarizes cleanly into `where_we_came_from` so you always see the thread connecting where you were to where you are now.
4. **Normalized Similarity Dedup**: Topic and reel comparisons are normalized (case-insensitive, whitespace-collapsed, punctuation-trimmed) before the `right_now` equality check, so minor casing/whitespace deltas from the LLM never spam reel updates; the same normalization dedupes warm-window `active_entities` case-insensitively.

---

## 7. Interpretation Stream Events (for the Live Popover)

As `mimir-brain` processes batches, it emits transparent, human-readable **Interpretation Events** to the UI so you can watch Mimir organize and understand what's happening in real time:

```rust
pub enum BlockRefinementState {
    Forming,
    Refining,
    Settled,
}

pub enum BrainEvent {
    BatchStarted { utterance_ids: Vec<UtteranceId> },
    /// v1.1 (`REQ-BRN-08`, `ADR-010`): Progressive running summary displayed in the top
    /// Tinted Inset above a timeline block's transcription; updates cleanly on self-correction.
    BlockRefined {
        block_id: String,
        utterance_ids: Vec<UtteranceId>,
        running_summary: GuardedText, // Re-sanitized through SpeechGuard (`REQ-GRD-01`)
        state: BlockRefinementState,
        revision: u64,
    },
    InterpretationNote {
        id: EventId,
        timestamp_ms: i64,
        utterance_ids: Vec<UtteranceId>, // v1.1: chronological block anchor
        summary: String,                 // e.g., "Topic shifted -> Q3 Budget Spreadsheet"
        extracted_entities: Vec<String>,
        triggered_searches: Vec<String>,
    },
    AdhdReelUpdated(AdhdContextReel),
    ContextItemsSurfaced {
        topic: String,
        utterance_ids: Vec<UtteranceId>, // v1.1: chronological block anchor
        items: Vec<ContextItem>,
    },
    AssistantStreamDelta { interaction_id: InteractionId, delta_text: String },
    AssistantResponseComplete {
        interaction_id: InteractionId,
        markdown: String,
        citations: Vec<ContextCitation>,
        proposed_actions: Vec<ProposedAction>,
    },
    ClarificationRequested(UserPromptRequest), // Triggers pop-up question box (SPEC-06/07)
}
```

---

## 8. Non-Goals (MVP)

- Autonomous long-running multi-step background agent workflows (e.g., rewriting codebases or multi-hour research jobs) — MVP brain focuses on fast ambient comprehension, single-hop/two-hop context lookup, and responsive interactive assistance.
- Fine-tuning custom LLMs on user audio/transcripts.
