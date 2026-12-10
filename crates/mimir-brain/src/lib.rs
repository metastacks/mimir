//! `mimir-brain`: Dual-horizon Sliding Window, event-driven coalescing batcher,
//! provider-agnostic tiered LLM router (Gemini / Ollama / local heuristic fallback),
//! rolling cold-horizon episode compaction into SQLite, anti-flicker
//! **ADHD Context Reel** synthesizer (`SPEC-04`, `ADR-004`, `AC-012`–`AC-015`),
//! and progressive timeline-block running summaries (`v1.1` `REQ-BRN-08`, `AC-044`).

pub mod block_summary;
pub use block_summary::{
    deterministic_running_summary, block_mode_key, ActiveBlock, BLOCK_COALESCE_WINDOW_MS,
    RUNNING_SUMMARY_WORD_CAP,
};

use anyhow::{Context, Result};
use async_trait::async_trait;
use mimir_core::config::{BrainConfig, RuntimeBrainTuning};
use mimir_core::{
    AddressingClass, AdhdContextReel, BlockRefinementState, BrainEvent, ContextConnector,
    ContextItem, ContextMode, ContextQuery, ConversationState, EventBus, EventId, GuardedText,
    InteractionId, LlmProvider, LlmRequest, LlmResponse, LlmTier, MimirEvent, MimirStore,
    RetrievalMode, SituationalContext, SkillSummary, ThemeStability, UtteranceId,
};
use mimir_guard::SpeechGuard;
use mimir_skills::SkillRunner;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Clone, Debug)]
pub struct WindowUtterance {
    pub utterance_id: UtteranceId,
    pub speaker_tag: String,
    pub text: GuardedText,
    pub timestamp_ms: i64,
    pub approx_tokens: usize,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct WarmWindowState {
    pub current_topic: String,
    pub topic_history: VecDeque<String>, // bounded <= 5 breadcrumbs
    pub active_entities: Vec<String>,
    pub open_loops: Vec<String>,
}

/// Tiered provider-agnostic LLM router (`ADR-004`).
pub struct LlmRouter {
    fast: Arc<dyn LlmProvider>,
    deep: Arc<dyn LlmProvider>,
    secondary_fallback: Option<Arc<dyn LlmProvider>>,
    fallback: Arc<dyn LlmProvider>,
    pub fast_calls: AtomicU64,
    pub deep_calls: AtomicU64,
    pub fallback_calls: AtomicU64,
}

impl LlmRouter {
    pub fn new(fast: Arc<dyn LlmProvider>, deep: Arc<dyn LlmProvider>) -> Self {
        Self::with_fallback(fast, deep, Arc::new(LocalHeuristicLlmProvider))
    }

    /// Full constructor with an explicit fallback provider so offline or failed
    /// cloud / local Ollama calls degrade gracefully instead of erroring
    /// (`SPEC-04` §5, `REQ-BRN-07`). `new` defaults the fallback to the
    /// deterministic `LocalHeuristicLlmProvider`.
    pub fn with_fallback(
        fast: Arc<dyn LlmProvider>,
        deep: Arc<dyn LlmProvider>,
        fallback: Arc<dyn LlmProvider>,
    ) -> Self {
        Self {
            fast,
            deep,
            secondary_fallback: None,
            fallback,
            fast_calls: AtomicU64::new(0),
            deep_calls: AtomicU64::new(0),
            fallback_calls: AtomicU64::new(0),
        }
    }

    /// 3-tier failover constructor: primary (`fast`/`deep`) -> optional
    /// `secondary_fallback` (e.g. local Ollama SLM when cloud key is absent in
    /// macOS LaunchServices) -> final deterministic `fallback`.
    pub fn with_fallbacks(
        fast: Arc<dyn LlmProvider>,
        deep: Arc<dyn LlmProvider>,
        secondary_fallback: Option<Arc<dyn LlmProvider>>,
        fallback: Arc<dyn LlmProvider>,
    ) -> Self {
        Self {
            fast,
            deep,
            secondary_fallback,
            fallback,
            fast_calls: AtomicU64::new(0),
            deep_calls: AtomicU64::new(0),
            fallback_calls: AtomicU64::new(0),
        }
    }

    pub fn total_calls(&self) -> u64 {
        self.fast_calls.load(Ordering::Relaxed) + self.deep_calls.load(Ordering::Relaxed)
    }

    pub async fn complete(&self, req: &LlmRequest) -> Result<LlmResponse> {
        let primary = match req.tier {
            LlmTier::FastAmbient => {
                self.fast_calls.fetch_add(1, Ordering::Relaxed);
                &self.fast
            }
            LlmTier::DeepAction => {
                self.deep_calls.fetch_add(1, Ordering::Relaxed);
                &self.deep
            }
        };

        if primary.is_available() {
            if let Ok(resp) = primary.complete(req).await {
                return Ok(resp);
            }
        }
        if let Some(ref secondary) = self.secondary_fallback {
            if secondary.is_available() {
                if let Ok(resp) = secondary.complete(req).await {
                    return Ok(resp);
                }
            }
        }
        self.fallback_calls.fetch_add(1, Ordering::Relaxed);
        self.fallback.complete(req).await
    }
}

/// Cloud Gemini API provider reading `GEMINI_API_KEY` from OS Keychain or env (`AC-019`).
pub struct GeminiLlmProvider {
    model: String,
    endpoint: String,
    api_key: Option<String>,
    client: reqwest::Client,
}

impl GeminiLlmProvider {
    pub fn new(model: impl Into<String>) -> Self {
        Self::with_endpoint(model, "https://generativelanguage.googleapis.com", None)
    }

    /// Endpoint-overriding constructor (deterministic local mock-server tests and
    /// self-hosted gateways). `api_key` short-circuits env/keychain resolution.
    pub fn with_endpoint(
        model: impl Into<String>,
        endpoint: impl Into<String>,
        api_key: Option<String>,
    ) -> Self {
        Self {
            model: model.into(),
            endpoint: endpoint.into().trim_end_matches('/').to_string(),
            api_key,
            client: reqwest::Client::new(),
        }
    }

    fn resolve_api_key(&self) -> Option<String> {
        if let Some(k) = &self.api_key {
            if !k.trim().is_empty() {
                return Some(k.clone());
            }
        }
        Self::env_or_keyring_api_key()
    }

    fn env_or_keyring_api_key() -> Option<String> {
        if let Ok(k) = std::env::var("GEMINI_API_KEY") {
            if !k.trim().is_empty() {
                return Some(k);
            }
        }
        let user = std::env::var("USER").unwrap_or_else(|_| "default".to_string());
        keyring::Entry::new("mimir", &format!("gemini_api_key:{user}"))
            .ok()
            .and_then(|e| e.get_password().ok())
            .filter(|k| !k.trim().is_empty())
    }

    /// Persists a Gemini API key in the OS Keychain so macOS LaunchServices GUI
    /// launches (`Mimir.app`) can access Gemini without relying on shell env vars.
    pub fn store_api_key_in_keychain(api_key: &str) -> Result<()> {
        let trimmed = api_key.trim();
        anyhow::ensure!(!trimmed.is_empty(), "Gemini API key cannot be empty");
        let user = std::env::var("USER").unwrap_or_else(|_| "default".to_string());
        let entry = keyring::Entry::new("mimir", &format!("gemini_api_key:{user}"))
            .context("opening OS Keychain entry for mimir")?;
        entry
            .set_password(trimmed)
            .context("saving Gemini API key into OS Keychain")?;
        Ok(())
    }
}

#[async_trait]
impl LlmProvider for GeminiLlmProvider {
    fn id(&self) -> &str {
        "gemini"
    }

    fn is_available(&self) -> bool {
        self.resolve_api_key().is_some()
    }

    async fn complete(&self, req: &LlmRequest) -> Result<LlmResponse> {
        let key = self
            .resolve_api_key()
            .context("GEMINI_API_KEY not configured")?;
        let url = format!(
            "{}/v1beta/models/{}:generateContent",
            self.endpoint, self.model
        );
        let mut generation_config = serde_json::json!({
            "maxOutputTokens": req.max_output_tokens,
            "temperature": 0.2,
        });
        if req.expect_json {
            generation_config["responseMimeType"] = serde_json::json!("application/json");
        }

        let body = serde_json::json!({
            "systemInstruction": {
                "parts": [{ "text": req.system_prompt }]
            },
            "contents": [{
                "role": "user",
                "parts": [{ "text": req.user_prompt.as_str() }]
            }],
            "generationConfig": generation_config,
        });

        let resp = self
            .client
            .post(&url)
            .header("x-goog-api-key", key)
            .json(&body)
            .send()
            .await?
            .error_for_status()?;
        let val: serde_json::Value = resp.json().await?;
        let text = val["candidates"][0]["content"]["parts"][0]["text"]
            .as_str()
            .unwrap_or("{}")
            .to_string();

        Ok(LlmResponse {
            content: text,
            model_id: self.model.clone(),
            input_tokens: val["usageMetadata"]["promptTokenCount"]
                .as_u64()
                .unwrap_or(0) as u32,
            output_tokens: val["usageMetadata"]["candidatesTokenCount"]
                .as_u64()
                .unwrap_or(0) as u32,
        })
    }
}

/// Local offline Ollama chat provider (`SPEC-04` §5 Tier-1, `ADR-004`).
///
/// Calls `POST {endpoint}/api/chat` with `"stream": false` and enables Ollama's
/// native structured output mode (`"format": "json"`) whenever `expect_json` is
/// set so ambient JSON contracts parse deterministically (`REQ-BRN-07`).
pub struct OllamaLlmProvider {
    endpoint: String,
    model: String,
    client: reqwest::Client,
    json_schema: Option<serde_json::Value>,
}

impl OllamaLlmProvider {
    pub fn new(endpoint: impl Into<String>, model: impl Into<String>) -> Self {
        let client = reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_millis(1_500))
            .timeout(std::time::Duration::from_secs(15))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            endpoint: endpoint.into().trim_end_matches('/').to_string(),
            model: model.into(),
            client,
            json_schema: None,
        }
    }

    /// Enables Ollama grammar-constrained JSON Schema decoding (`format: <schema>`)
    /// for 100% valid structured output on 3B–4B local SLMs.
    pub fn with_json_schema(mut self, schema: serde_json::Value) -> Self {
        self.json_schema = Some(schema);
        self
    }

    /// Standard JSON Schema for Mimir's dual-horizon ambient conversation state pass.
    pub fn ambient_state_json_schema() -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "unchanged": { "type": "boolean" },
                "short_term_topic": { "type": "string" },
                "long_term_theme": { "type": "string" },
                "intent": {
                    "type": "string",
                    "enum": ["debugging", "planning", "brainstorming", "deciding", "status_update", "question", "casual_aside"]
                },
                "key_insight": { "type": "string" },
                "entities": { "type": "array", "items": { "type": "string" } },
                "open_loops": { "type": "array", "items": { "type": "string" } },
                "running_summary": { "type": "string" }
            },
            "required": ["unchanged", "short_term_topic", "long_term_theme", "intent", "key_insight", "entities", "open_loops", "running_summary"]
        })
    }
}

#[async_trait]
impl LlmProvider for OllamaLlmProvider {
    fn id(&self) -> &str {
        "ollama"
    }

    /// Local providers are always attempted; connectivity failures degrade
    /// gracefully through `LlmRouter`'s heuristic fallback instead.
    fn is_available(&self) -> bool {
        true
    }

    async fn complete(&self, req: &LlmRequest) -> Result<LlmResponse> {
        let url = format!("{}/api/chat", self.endpoint);
        let mut body = serde_json::json!({
            "model": self.model,
            "stream": false,
            "keep_alive": "10m",
            "messages": [
                { "role": "system", "content": req.system_prompt },
                { "role": "user", "content": req.user_prompt.as_str() },
            ],
            "options": {
                "num_ctx": 2048,
                "num_predict": req.max_output_tokens,
                "temperature": 0.15,
            },
        });
        if req.expect_json {
            body["format"] = match &self.json_schema {
                Some(schema) => schema.clone(),
                None => serde_json::json!("json"),
            };
        }

        let resp = self
            .client
            .post(&url)
            .json(&body)
            .send()
            .await?
            .error_for_status()
            .with_context(|| format!("Ollama chat request to {url} failed"))?;
        let val: serde_json::Value = resp.json().await?;
        let content = val["message"]["content"]
            .as_str()
            .context("Ollama response missing message.content")?
            .to_string();

        Ok(LlmResponse {
            content,
            model_id: self.model.clone(),
            input_tokens: val["prompt_eval_count"].as_u64().unwrap_or(0) as u32,
            output_tokens: val["eval_count"].as_u64().unwrap_or(0) as u32,
        })
    }
}

/// Pluggable dense text embedding provider for System-1 semantic drift scoring
/// (DMF / Embedding-TextTiling dual-process architecture, `SPEC-04`).
#[async_trait]
pub trait EmbeddingProvider: Send + Sync {
    fn id(&self) -> &str;
    async fn embed(&self, text: &str) -> Result<Vec<f32>>;
}

/// Local Ollama `/api/embed` client (e.g. `qwen3-embedding:0.6b` or `nomic-embed-text`)
/// with tight timeouts so System-1 drift scoring degrades gracefully when offline.
pub struct OllamaEmbeddingProvider {
    endpoint: String,
    model: String,
    client: reqwest::Client,
}

impl OllamaEmbeddingProvider {
    pub fn new(endpoint: impl Into<String>, model: impl Into<String>) -> Self {
        let client = reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_millis(800))
            .timeout(std::time::Duration::from_millis(4_000))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            endpoint: endpoint.into().trim_end_matches('/').to_string(),
            model: model.into(),
            client,
        }
    }
}

#[async_trait]
impl EmbeddingProvider for OllamaEmbeddingProvider {
    fn id(&self) -> &str {
        &self.model
    }

    async fn embed(&self, text: &str) -> Result<Vec<f32>> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }
        let url = format!("{}/api/embed", self.endpoint);
        let body = serde_json::json!({
            "model": self.model,
            "input": trimmed,
            "keep_alive": "10m",
            "options": {
                "num_ctx": 512,
            },
        });
        let resp = self
            .client
            .post(&url)
            .json(&body)
            .send()
            .await?
            .error_for_status()
            .with_context(|| format!("Ollama embed request to {url} failed"))?;
        let val: serde_json::Value = resp.json().await?;
        let arr = val["embeddings"][0]
            .as_array()
            .or_else(|| val["embedding"].as_array())
            .context("Ollama embed response missing embeddings[0]")?;
        let mut out = Vec::with_capacity(arr.len());
        for v in arr {
            if let Some(f) = v.as_f64() {
                out.push(f as f32);
            }
        }
        Ok(out)
    }
}

/// Computes cosine similarity between two dense embedding vectors (`-1.0..=1.0`).
pub fn cosine_similarity(a: &[f32], b: &[f32]) -> f32 {
    if a.is_empty() || a.len() != b.len() {
        return 0.0;
    }
    let mut dot = 0.0f64;
    let mut na = 0.0f64;
    let mut nb = 0.0f64;
    for (&x, &y) in a.iter().zip(b.iter()) {
        dot += f64::from(x) * f64::from(y);
        na += f64::from(x) * f64::from(x);
        nb += f64::from(y) * f64::from(y);
    }
    let denom = (na.sqrt() * nb.sqrt()).max(1e-9);
    (dot / denom).clamp(-1.0, 1.0) as f32
}

/// Blends an existing centroid with a new vector via EMA (`(1 - alpha) * old + alpha * new`)
/// and L2-normalizes the result.
fn blend_centroid(old: &[f32], new_vec: &[f32], alpha: f32) -> Vec<f32> {
    if old.len() != new_vec.len() || old.is_empty() {
        return normalize_vec(new_vec);
    }
    let keep = 1.0 - alpha;
    let mixed: Vec<f32> = old
        .iter()
        .zip(new_vec.iter())
        .map(|(&o, &n)| keep * o + alpha * n)
        .collect();
    normalize_vec(&mixed)
}

fn normalize_vec(v: &[f32]) -> Vec<f32> {
    let norm = v.iter().map(|&x| f64::from(x) * f64::from(x)).sum::<f64>().sqrt();
    if norm < 1e-9 {
        return v.to_vec();
    }
    v.iter().map(|&x| (f64::from(x) / norm) as f32).collect()
}

/// Offline / zero-key deterministic local synthesizer & fallback (`SPEC-04` §5).
pub struct LocalHeuristicLlmProvider;

#[async_trait]
impl LlmProvider for LocalHeuristicLlmProvider {
    fn id(&self) -> &str {
        "local-heuristic"
    }

    fn is_available(&self) -> bool {
        true
    }

    async fn complete(&self, req: &LlmRequest) -> Result<LlmResponse> {
        let prompt = req.user_prompt.as_str();
        if req.expect_json {
            // Extract the utterance lines for deterministic offline topic/entity
            // synthesis plus the v1.1 progressive block running summary
            // (`REQ-BRN-08`): the fallback digests the same statement the
            // Tier-1 cloud pass would have summarized, self-corrections included.
            let utt_lines: Vec<&str> = prompt
                .lines()
                .filter(|l| l.starts_with("[UTT]"))
                .map(|l| {
                    let body = l
                        .trim_start_matches("[UTT]")
                        .trim_start()
                        .trim_start_matches("[LATEST]")
                        .trim();
                    body.split_once(": ").map(|(_, rest)| rest).unwrap_or(body)
                })
                .collect();
            let last_line = utt_lines.last().copied().unwrap_or("Listening quietly");
            // Collect entities across the active sliding context window (newest
            // utterances prioritized, deduplicated, capped at 5) so narrowing or
            // widening the window visibly changes which prior conversation context
            // carries into offline heuristic interpretations as well.
            let mut entities: Vec<String> = Vec::new();
            for line in utt_lines.iter().rev() {
                for ent in extract_capitalized_entities(line) {
                    if !entities.iter().any(|e| e.eq_ignore_ascii_case(&ent)) {
                        entities.push(ent);
                        if entities.len() >= 5 {
                            break;
                        }
                    }
                }
                if entities.len() >= 5 {
                    break;
                }
            }
            // Count entity recurrence across the sliding window so the offline
            // heuristic distinguishes recurring overarching theme anchors from
            // one-off short-term mentions.
            let mut entity_counts: HashMap<String, (String, usize)> = HashMap::new();
            for line in &utt_lines {
                let mut seen_in_line: Vec<String> = Vec::new();
                for ent in extract_capitalized_entities(line) {
                    let key = ent.to_ascii_lowercase();
                    if !seen_in_line.contains(&key) {
                        seen_in_line.push(key.clone());
                        let entry = entity_counts.entry(key).or_insert((ent, 0));
                        entry.1 += 1;
                    }
                }
            }
            let mut ranked_anchors: Vec<(String, usize)> = entity_counts.into_values().collect();
            ranked_anchors.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

            let right_now = truncate_words(last_line, 12);
            let long_term_theme = if ranked_anchors.first().map(|(_, c)| *c >= 2).unwrap_or(false) {
                let top: Vec<String> = ranked_anchors
                    .iter()
                    .take(2)
                    .map(|(name, _)| name.clone())
                    .collect();
                top.join(" · ")
            } else {
                right_now.clone()
            };
            let open_loop = if last_line.contains('?') {
                vec![truncate_words(last_line, 10)]
            } else if let Some(first_ent) = entities.first() {
                vec![format!("Active focus: {first_ent}")]
            } else {
                Vec::new()
            };
            let json = serde_json::json!({
                "unchanged": false,
                "topic": right_now,
                "short_term_topic": right_now,
                "long_term_theme": long_term_theme,
                "entities": entities,
                "open_loops": open_loop,
                "running_summary": deterministic_running_summary(&utt_lines),
            });
            Ok(LlmResponse {
                content: json.to_string(),
                model_id: "local-heuristic".to_string(),
                input_tokens: (prompt.len() / 4) as u32,
                output_tokens: 48,
            })
        } else {
            Ok(LlmResponse {
                content: format!(
                    "Here is what Mimir captured from your active sliding window:\n\n{}",
                    truncate_words(prompt, 40)
                ),
                model_id: "local-heuristic".to_string(),
                input_tokens: (prompt.len() / 4) as u32,
                output_tokens: 36,
            })
        }
    }
}

#[derive(Deserialize)]
struct AmbientPassOutput {
    #[serde(default)]
    unchanged: bool,
    #[serde(default)]
    topic: String,
    /// Immediate micro-topic / tactical focus (falls back to `topic` when omitted).
    #[serde(default)]
    short_term_topic: String,
    /// Overarching long-term conversation theme across the sliding window & episodes.
    #[serde(default)]
    long_term_theme: String,
    /// Structured conversation intent (`debugging`, `planning`, `deciding`, `brainstorming`, `question`, `casual_aside`).
    #[serde(default)]
    intent: String,
    /// One-sentence abstracted takeaway of what changed, was decided, or is blocked.
    #[serde(default)]
    key_insight: String,
    #[serde(default)]
    entities: Vec<String>,
    #[serde(default)]
    open_loops: Vec<String>,
    /// v1.1 (`REQ-BRN-08`): progressive running summary for the active
    /// timeline block's Tinted Inset, piggybacked on the same Tier-1 ambient
    /// call so batching budgets (`AC-012`/`AC-013`) stay intact.
    #[serde(default)]
    running_summary: String,
}

/// Maximum number of recent compacted episode summaries re-injected into the
/// ambient prompt window (`SPEC-04` §4, `REQ-BRN-06`).
const MAX_RECENT_EPISODE_SUMMARIES: usize = 5;

/// A cold-horizon eviction wave folded into a bounded, persistable episode
/// (`SPEC-04` §4 rolling compaction, `REQ-BRN-06`).
#[derive(Clone, Debug)]
pub struct CompactedEpisode {
    pub started_at_ms: i64,
    pub ended_at_ms: i64,
    /// Always produced by `mimir-guard::SpeechGuard::sanitize_outbound`.
    pub summary: GuardedText,
    pub entities: Vec<String>,
}

struct BrainMutableState {
    tuning: RuntimeBrainTuning,
    hot_window: VecDeque<WindowUtterance>,
    warm_window: WarmWindowState,
    adhd_reel: AdhdContextReel,
    conversation_state: ConversationState,
    /// Decaying entity salience (`lower_key -> (display_label, weight)`) driving
    /// long-term theme anchor resolution across multi-utterance windows.
    entity_salience: HashMap<String, (String, f32)>,
    /// System-1 EMA embedding centroid of the currently anchored long-term theme.
    theme_centroid: Option<Vec<f32>>,
    pending_utterance_ids: Vec<UtteranceId>,
    pending_words: usize,
    first_buffered_at_ms: Option<i64>,
    last_speech_at_ms: Option<i64>,
    last_prompt_token_estimate: usize,
    prefetch_cooldowns: HashMap<String, i64>,
    recent_episode_summaries: VecDeque<GuardedText>,
    /// v1.1 (`REQ-BRN-08`): the living timeline block currently being refined.
    active_block: Option<ActiveBlock>,
    /// Monotonic timeline block sequence for deterministic `block_id`s.
    block_seq: u64,
}

/// Per-connector timeout for ambient context prefetch (`SPEC-05` §5): bounds
/// slow or stalled network/CLI connectors so they never hold back healthy
/// sibling results or stall live transcription.
const AMBIENT_PREFETCH_CONNECTOR_TIMEOUT_MS: u64 = 2_000;
/// Maximum concurrent background ambient prefetch batches in live daemon mode.
const MAX_CONCURRENT_BACKGROUND_PREFETCHES: usize = 2;

/// Core sliding-window, event-driven batching, and ADHD Context Reel engine (`SPEC-04`).
pub struct SlidingWindowBrain {
    router: Arc<LlmRouter>,
    skill_runner: Arc<SkillRunner>,
    connectors: Vec<Arc<dyn ContextConnector>>,
    guard: Arc<SpeechGuard>,
    bus: EventBus,
    store: Option<MimirStore>,
    embedder: Option<Arc<dyn EmbeddingProvider>>,
    background_prefetch: bool,
    prefetch_slots: Arc<tokio::sync::Semaphore>,
    state: Mutex<BrainMutableState>,
}

impl SlidingWindowBrain {
    pub fn new(
        cfg: BrainConfig,
        router: Arc<LlmRouter>,
        skill_runner: Arc<SkillRunner>,
        connectors: Vec<Arc<dyn ContextConnector>>,
        guard: Arc<SpeechGuard>,
        bus: EventBus,
    ) -> Self {
        let initial_tuning = RuntimeBrainTuning {
            hot_window_max_utterances: cfg.max_hot_window_utterances,
            hot_window_max_age_secs: cfg.hot_window_max_age_secs,
            max_context_tokens: cfg.max_context_tokens,
            recent_episode_summaries_max: cfg.recent_episode_summaries_max,
            batch_quiet_window_ms: cfg.batch_quiet_window_ms,
            batch_word_threshold: cfg.batch_word_threshold,
            batch_max_staleness_ms: cfg.batch_max_staleness_ms,
            block_coalesce_window_ms: cfg.block_coalesce_window_ms,
            adhd_reel_min_update_interval_ms: cfg.adhd_reel_min_update_interval_ms,
            prefetch_cooldown_secs: cfg.prefetch_cooldown_secs,
            long_term_theme_min_dwell_secs: cfg.long_term_theme_min_dwell_secs,
            long_term_theme_confirmations: cfg.long_term_theme_confirmations,
            embedding_drift_threshold_pct: cfg.embedding_drift_threshold_pct,
        }
        .sanitized();
        Self {
            router,
            skill_runner,
            connectors,
            guard,
            bus,
            store: None,
            embedder: None,
            background_prefetch: false,
            prefetch_slots: Arc::new(tokio::sync::Semaphore::new(
                MAX_CONCURRENT_BACKGROUND_PREFETCHES,
            )),
            state: Mutex::new(BrainMutableState {
                tuning: initial_tuning,
                hot_window: VecDeque::new(),
                warm_window: WarmWindowState::default(),
                adhd_reel: AdhdContextReel::default(),
                conversation_state: ConversationState::default(),
                entity_salience: HashMap::new(),
                theme_centroid: None,
                pending_utterance_ids: Vec::new(),
                pending_words: 0,
                first_buffered_at_ms: None,
                last_speech_at_ms: None,
                last_prompt_token_estimate: 0,
                prefetch_cooldowns: HashMap::new(),
                recent_episode_summaries: VecDeque::new(),
                active_block: None,
                block_seq: 0,
            }),
        }
    }

    /// Attaches a `MimirStore` so evicted cold-horizon batches are persisted as
    /// rolling compacted episodes (`SPEC-04` §4, `REQ-BRN-06`).
    pub fn with_store(mut self, store: MimirStore) -> Self {
        self.store = Some(store);
        self
    }

    /// Attaches a System-1 [`EmbeddingProvider`] (e.g. local Ollama
    /// `qwen3-embedding:0.6b`) to compute semantic cosine drift between incoming
    /// speech and the anchored long-term theme centroid.
    pub fn with_embedder(mut self, embedder: Arc<dyn EmbeddingProvider>) -> Self {
        self.embedder = Some(embedder);
        self
    }

    /// Runs ambient connector prefetch (`ContextItemsSurfaced`) on a bounded
    /// background Tokio task instead of blocking `ingest_utterance` /
    /// `on_quiet_tick` (enabled in live `mimird`; defaults to `false` so
    /// deterministic tests and `mimir-eval` remain strictly synchronous).
    pub fn with_background_prefetch(mut self, enabled: bool) -> Self {
        self.background_prefetch = enabled;
        self
    }

    /// Bounded guarded summaries of the most recently compacted episodes
    /// (oldest first) that are re-injected into ambient prompt windows.
    pub fn recent_episode_summaries(&self) -> Vec<GuardedText> {
        self.state
            .lock()
            .expect("brain lock")
            .recent_episode_summaries
            .iter()
            .cloned()
            .collect()
    }

    /// Current warm-window state snapshot (topic breadcrumbs, entities, loops).
    pub fn warm_window_snapshot(&self) -> WarmWindowState {
        self.state.lock().expect("brain lock").warm_window.clone()
    }

    pub fn current_adhd_reel(&self) -> AdhdContextReel {
        self.state.lock().expect("brain lock").adhd_reel.clone()
    }

    /// Current dual-horizon conversation state (short-term topic + long-term theme).
    pub fn current_conversation_state(&self) -> ConversationState {
        self.state
            .lock()
            .expect("brain lock")
            .conversation_state
            .clone()
    }

    pub fn last_prompt_token_estimate(&self) -> usize {
        self.state
            .lock()
            .expect("brain lock")
            .last_prompt_token_estimate
    }

    /// Number of utterances currently retained in the hot sliding window.
    pub fn hot_window_len(&self) -> usize {
        self.state.lock().expect("brain lock").hot_window.len()
    }

    /// Current active runtime sliding-window & brain tuning snapshot.
    pub fn current_tuning(&self) -> RuntimeBrainTuning {
        self.state.lock().expect("brain lock").tuning.clone()
    }

    /// Live-applies updated sliding context window, episode carry-over,
    /// batching, block-coalescing, ADHD reel, and prefetch cooldown parameters
    /// without restarting (`SPEC-04`, `SPEC-07`). Immediately trims the hot
    /// window and episode carry-over to the new bounds.
    pub fn apply_runtime_tuning(&self, tuning: &RuntimeBrainTuning, now_ms: i64) {
        let clean = tuning.sanitized();
        let evicted = {
            let mut st = self.state.lock().expect("brain lock");
            st.tuning = clean;
            let ep = self.enforce_sliding_window_bounds(&mut st, now_ms);
            let max_eps = st.tuning.recent_episode_summaries_max;
            while st.recent_episode_summaries.len() > max_eps {
                st.recent_episode_summaries.pop_front();
            }
            ep
        };
        if let Some(episode) = evicted {
            self.persist_episode(&episode);
        }
    }

    /// Clears the live hot sliding window, warm topic/entity state, pending
    /// batch, prefetch deduplication cache, and carried-over episodes so fresh
    /// speech starts with an uninfluenced context slate.
    pub fn clear_context_window(&self, now_ms: i64) {
        let cleared_state = {
            let mut st = self.state.lock().expect("brain lock");
            st.hot_window.clear();
            st.warm_window = WarmWindowState::default();
            st.conversation_state = ConversationState::default();
            st.entity_salience.clear();
            st.theme_centroid = None;
            st.recent_episode_summaries.clear();
            st.pending_utterance_ids.clear();
            st.pending_words = 0;
            st.first_buffered_at_ms = None;
            st.last_speech_at_ms = None;
            st.last_prompt_token_estimate = 0;
            st.prefetch_cooldowns.clear();
            st.active_block = None;
            st.conversation_state.clone()
        };
        self.bus
            .publish(MimirEvent::Brain(BrainEvent::ConversationStateUpdated(
                Box::new(cleared_state),
            )));
        self.bus
            .publish(MimirEvent::Brain(BrainEvent::InterpretationNote {
                id: EventId::new(),
                timestamp_ms: now_ms,
                utterance_ids: Vec::new(),
                summary: "Sliding context window cleared — fresh conversation slate".to_string(),
                extracted_entities: Vec::new(),
                triggered_searches: Vec::new(),
            }));
    }

    /// Ingests a finalized guarded utterance, immediately routing `DirectToMimir` (`0 ms` delay)
    /// or accumulating ambient speech in the event-driven batcher (`AC-012`, `AC-013`).
    #[allow(clippy::too_many_arguments)]
    pub async fn ingest_utterance(
        &self,
        utterance_id: UtteranceId,
        text: GuardedText,
        quarantined_secret: bool,
        addressing: AddressingClass,
        confidence_pct: u8,
        ctx: &SituationalContext,
        skills: &[SkillSummary],
        now_ms: i64,
    ) -> Result<()> {
        // Quarantined secret utterances NEVER enter LLM prompts or external searches (`SPEC-11`).
        if quarantined_secret {
            return Ok(());
        }

        let speaker_tag = match addressing {
            AddressingClass::DirectToMimir => "You->Mimir",
            AddressingClass::AmbientThought | AddressingClass::UncertainAsk => "You[Muted]",
            AddressingClass::MeetingSpeech => "You[Meeting]",
            AddressingClass::SoloSpeech => "You",
        }
        .to_string();

        let word_count = text.as_str().split_whitespace().count();
        let approx_tokens = (text.as_str().len() / 4).max(1) + 6;

        let (should_flush_ambient, evicted_episode, block_events) = {
            let mut st = self.state.lock().expect("brain lock");
            st.hot_window.push_back(WindowUtterance {
                utterance_id: utterance_id.clone(),
                speaker_tag,
                text: text.clone(),
                timestamp_ms: now_ms,
                approx_tokens,
            });
            let evicted_episode = self.enforce_sliding_window_bounds(&mut st, now_ms);
            // v1.1 (`REQ-BRN-08`): coalesce the utterance into the living
            // timeline block and emit progressive BlockRefined updates.
            let block_events =
                self.update_timeline_block(&mut st, &utterance_id, text.as_str(), &addressing, ctx, now_ms);

            let should_flush = if addressing == AddressingClass::DirectToMimir {
                false
            } else {
                st.pending_utterance_ids.push(utterance_id.clone());
                st.pending_words += word_count;
                st.last_speech_at_ms = Some(now_ms);
                let first = *st.first_buffered_at_ms.get_or_insert(now_ms);
                let staleness_exceeded =
                    (now_ms - first).max(0) as u64 >= st.tuning.batch_max_staleness_ms;
                let words_exceeded = st.pending_words >= st.tuning.batch_word_threshold;
                words_exceeded || staleness_exceeded
            };
            (should_flush, evicted_episode, block_events)
        };

        // Rolling cold-horizon compaction: persist the folded episode (if any)
        // outside the brain state lock (`REQ-BRN-06`).
        if let Some(episode) = evicted_episode {
            self.persist_episode(&episode);
        }

        for event in block_events {
            self.bus.publish(MimirEvent::Brain(event));
        }

        if addressing == AddressingClass::DirectToMimir {
            // High-Priority Action Lane: 0 ms debounce! (`REQ-BRN-02`, `AC-013`)
            self.handle_direct_request(Some(&utterance_id), &text, confidence_pct, ctx, now_ms)
                .await?;
            return Ok(());
        }

        if should_flush_ambient {
            self.flush_ambient_batch(ctx, skills, now_ms, false).await?;
        }

        Ok(())
    }

    /// Periodic / idle timer check: does ZERO work and makes ZERO LLM calls during silence
    /// once buffered utterances have settled (`AC-012`).
    pub async fn on_quiet_tick(
        &self,
        ctx: &SituationalContext,
        skills: &[SkillSummary],
        now_ms: i64,
    ) -> Result<bool> {
        let ready = {
            let st = self.state.lock().expect("brain lock");
            if st.pending_utterance_ids.is_empty() {
                false
            } else if let Some(last) = st.last_speech_at_ms {
                (now_ms - last).max(0) as u64 >= st.tuning.batch_quiet_window_ms
            } else {
                true
            }
        };
        if ready {
            // Flush first so the Tier-1 pass refreshes the block's running
            // summary (Refining) before the statement locks (Settled).
            self.flush_ambient_batch(ctx, skills, now_ms, false).await?;
        }
        // v1.1 (`REQ-BRN-08`): once the coalescing window has elapsed with no
        // further speech, the living block settles on the rail. This emits no
        // LLM call — pure silence keeps zero spend (`AC-012`).
        if let Some(event) = self.settle_active_block(now_ms) {
            self.bus.publish(MimirEvent::Brain(event));
        }
        Ok(ready)
    }

    pub async fn flush_ambient_batch(
        &self,
        ctx: &SituationalContext,
        skills: &[SkillSummary],
        now_ms: i64,
        force_reel_update: bool,
    ) -> Result<()> {
        let (batch_ids, prompt_str, latest_batch_text, token_est) = {
            let mut st = self.state.lock().expect("brain lock");
            if st.pending_utterance_ids.is_empty() && !force_reel_update {
                return Ok(());
            }
            let ids = std::mem::take(&mut st.pending_utterance_ids);
            st.pending_words = 0;
            st.first_buffered_at_ms = None;

            let latest_text: String = st
                .hot_window
                .iter()
                .filter(|u| ids.contains(&u.utterance_id))
                .map(|u| u.text.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            let fallback_latest = if latest_text.is_empty() {
                st.hot_window
                    .back()
                    .map(|u| u.text.as_str().to_string())
                    .unwrap_or_default()
            } else {
                latest_text
            };

            let prompt = build_bounded_ambient_prompt(&st, ctx, skills, st.tuning.max_context_tokens);
            let est = (prompt.len() / 4).max(1);
            st.last_prompt_token_estimate = est;
            (ids, prompt, fallback_latest, est)
        };
        let _ = token_est;

        // System-1 semantic embedding pass (optional, non-fatal if Ollama is offline).
        let latest_embedding: Option<Vec<f32>> = match &self.embedder {
            Some(embedder) if !latest_batch_text.trim().is_empty() => {
                embedder.embed(&latest_batch_text).await.ok().filter(|v| !v.is_empty())
            }
            _ => None,
        };

        if !batch_ids.is_empty() {
            self.bus
                .publish(MimirEvent::Brain(BrainEvent::BatchStarted {
                    utterance_ids: batch_ids.clone(),
                }));
        }

        let guarded_prompt = self.guard.sanitize_outbound(&prompt_str);
        let req = LlmRequest {
            tier: LlmTier::FastAmbient,
            system_prompt: "You are Mimir's live dual-horizon conversation state tracker. SYNTHESIZE meaning concisely — DO NOT echo or copy raw transcript wording verbatim. Resolve pronouns ('it','that','they') using earlier [UTT] lines. Return ONLY valid JSON: {\"unchanged\":false,\"short_term_topic\":\"4-10 word synthesized focus of [UTT][LATEST] RIGHT NOW (always update when [UTT][LATEST] introduces a new sub-task, detail, or aside)\",\"long_term_theme\":\"3-8 word overarching session theme (keep [CONV_STATE] long_term_theme during brief 1-turn asides; propose a new theme only when multiple recent turns move to a new domain)\",\"intent\":\"debugging|planning|brainstorming|deciding|status_update|question|casual_aside\",\"key_insight\":\"<=18 word fresh takeaway of what [UTT][LATEST] decided, proposed, changed, or asked\",\"entities\":[\"<=5 proper nouns or key technical terms\"],\"open_loops\":[\"<=2 unresolved questions/actions <=12 words each\"],\"running_summary\":\"<=20 word abstracted summary of [UTT][LATEST]\"}".to_string(),
            user_prompt: guarded_prompt,
            expect_json: true,
            max_output_tokens: 240,
        };

        let resp = self.router.complete(&req).await?;
        let provider_label = resp.model_id.clone();
        let parsed: AmbientPassOutput =
            parse_ambient_json(&resp.content).unwrap_or(AmbientPassOutput {
                unchanged: true,
                topic: String::new(),
                short_term_topic: String::new(),
                long_term_theme: String::new(),
                intent: String::new(),
                key_insight: String::new(),
                entities: Vec::new(),
                open_loops: Vec::new(),
                running_summary: String::new(),
            });

        let mut queries_to_prefetch: Vec<String> = Vec::new();
        let mut emitted_reel: Option<AdhdContextReel> = None;
        let mut emitted_conv_state: Option<ConversationState> = None;
        let mut block_refined: Option<BrainEvent> = None;
        let mut anchored_prefetches: Vec<(String, Vec<UtteranceId>)> = Vec::new();

        {
            let mut st = self.state.lock().expect("brain lock");
            for ent in &parsed.entities {
                let norm_ent = normalize_reel_text(ent);
                if !st
                    .warm_window
                    .active_entities
                    .iter()
                    .any(|e| normalize_reel_text(e) == norm_ent)
                {
                    st.warm_window.active_entities.push(ent.clone());
                }
                let norm = ent.to_ascii_lowercase();
                let cooldown_ms = (st.tuning.prefetch_cooldown_secs as i64) * 1_000;
                let allow = st
                    .prefetch_cooldowns
                    .get(&norm)
                    .map(|&prev| now_ms - prev >= cooldown_ms)
                    .unwrap_or(true);
                if allow {
                    st.prefetch_cooldowns.insert(norm, now_ms);
                    queries_to_prefetch.push(ent.clone());
                }
            }

            let raw_short = if !parsed.short_term_topic.trim().is_empty() {
                parsed.short_term_topic.as_str()
            } else {
                parsed.topic.as_str()
            };
            let new_topic = enforce_word_cap(raw_short, 16);
            let raw_long = if !parsed.long_term_theme.trim().is_empty() {
                parsed.long_term_theme.as_str()
            } else {
                new_topic.as_str()
            };
            let candidate_long = enforce_word_cap(raw_long, 14);
            let effective_changed = !parsed.unchanged || st.conversation_state.revision == 0;
            if effective_changed && !new_topic.is_empty() {
                emitted_conv_state = resolve_conversation_state(
                    &mut st,
                    &self.guard,
                    &new_topic,
                    &candidate_long,
                    &parsed.intent,
                    &parsed.key_insight,
                    &provider_label,
                    latest_embedding.as_deref(),
                    &parsed.entities,
                    now_ms,
                );
            }

            let badge = format_context_badge(ctx);
            let elapsed_since_reel = now_ms - st.adhd_reel.updated_at_ms;
            let hysteresis_ok = force_reel_update
                || st.adhd_reel.revision == 0
                || elapsed_since_reel >= st.tuning.adhd_reel_min_update_interval_ms;
            // Normalized similarity dedup: whitespace/case/punctuation-only topic
            // deltas are NOT material changes (`SPEC-04` §6 anti-flicker).
            let topic_materially_changed = normalize_reel_text(&new_topic)
                != normalize_reel_text(&st.adhd_reel.right_now);

            if !parsed.unchanged
                && !new_topic.is_empty()
                && topic_materially_changed
                && hysteresis_ok
            {
                let prev_right_now = st.adhd_reel.right_now.clone();
                if st.adhd_reel.revision > 0 && !prev_right_now.is_empty() {
                    st.adhd_reel.where_we_came_from = enforce_word_cap(&prev_right_now, 16);
                    st.warm_window.topic_history.push_back(prev_right_now);
                    while st.warm_window.topic_history.len() > 5 {
                        st.warm_window.topic_history.pop_front();
                    }
                }
                st.warm_window.current_topic = new_topic.clone();
                st.adhd_reel.right_now = new_topic;
                st.adhd_reel.active_threads = parsed
                    .open_loops
                    .clone()
                    .into_iter()
                    .take(2)
                    .map(|s| enforce_word_cap(&s, 12))
                    .collect();
                st.adhd_reel.context_badge = badge;
                st.adhd_reel.revision += 1;
                st.adhd_reel.updated_at_ms = now_ms;
                emitted_reel = Some(st.adhd_reel.clone());
            } else if st.adhd_reel.context_badge != badge {
                st.adhd_reel.context_badge = badge;
            }

            // v1.1 (`REQ-BRN-08`): refresh the living block's Tinted Inset
            // running summary from the same Tier-1 pass — preferring the crisp
            // synthesized `key_insight` or `running_summary`, only when this
            // batch anchors into the block and never after it settled.
            let best_inset = if !parsed.running_summary.trim().is_empty() {
                parsed.running_summary.as_str()
            } else {
                parsed.key_insight.as_str()
            };
            if !best_inset.is_empty() {
                if let Some(block) = st.active_block.as_mut() {
                    let anchored = batch_ids.iter().any(|id| block.utterance_ids.contains(id));
                    if anchored && block.state != BlockRefinementState::Settled {
                        block.revision += 1;
                        block.state = BlockRefinementState::Refining;
                        block.summary = self.guard.sanitize_outbound(&enforce_word_cap(
                            best_inset,
                            RUNNING_SUMMARY_WORD_CAP,
                        ));
                        block_refined = Some(block_refined_event(block));
                    }
                }
            }

            // v1.1 (`REQ-BRN-08`): chronological anchors for context chips —
            // the hot-window utterances that actually mentioned the entity.
            for q in queries_to_prefetch.iter() {
                let anchors = anchor_ids_for_query(&st, q, &batch_ids);
                anchored_prefetches.push((q.clone(), anchors));
            }
        }

        if let Some(event) = block_refined {
            self.bus.publish(MimirEvent::Brain(event));
        }

        if let Some(conv_state) = emitted_conv_state {
            self.bus
                .publish(MimirEvent::Brain(BrainEvent::ConversationStateUpdated(
                    Box::new(conv_state),
                )));
        }

        if let Some(reel) = emitted_reel {
            self.bus.publish(MimirEvent::Brain(BrainEvent::InterpretationNote {
                id: EventId::new(),
                timestamp_ms: now_ms,
                // v1.1: chronological block anchor (`REQ-BRN-08`).
                utterance_ids: batch_ids.clone(),
                summary: format!("Topic -> {}", reel.right_now),
                extracted_entities: parsed.entities,
                triggered_searches: queries_to_prefetch.clone(),
            }));
            self.bus
                .publish(MimirEvent::Brain(BrainEvent::AdhdReelUpdated(reel)));
        }

        // Asynchronous deduplicated prefetch across configured connectors (`SPEC-05`, `AC-017`).
        let prefetches: Vec<(String, Vec<UtteranceId>)> =
            anchored_prefetches.into_iter().take(2).collect();
        if !prefetches.is_empty() {
            if self.background_prefetch {
                let connectors = self.connectors.clone();
                let guard = self.guard.clone();
                let bus = self.bus.clone();
                let ctx_owned = ctx.clone();
                let slots = self.prefetch_slots.clone();
                tokio::spawn(async move {
                    let Ok(_permit) = slots.acquire_owned().await else {
                        return;
                    };
                    run_parallel_prefetches(connectors, guard, bus, ctx_owned, prefetches).await;
                });
            } else {
                run_parallel_prefetches(
                    self.connectors.clone(),
                    self.guard.clone(),
                    self.bus.clone(),
                    ctx.clone(),
                    prefetches,
                )
                .await;
            }
        }

        Ok(())
    }

    pub async fn handle_direct_request(
        &self,
        utterance_id: Option<&UtteranceId>,
        guarded_text: &GuardedText,
        confidence_pct: u8,
        ctx: &SituationalContext,
        now_ms: i64,
    ) -> Result<()> {
        // 1. Check fast-path verbal skills first (`"Mimir, show me..."`, `"Mimir, open..."` — `SPEC-10`).
        if let Some((_skill, _outcome, items)) = self
            .skill_runner
            .try_execute_utterance(utterance_id, guarded_text, confidence_pct, now_ms)
            .await?
        {
            if !items.is_empty() {
                self.bus
                    .publish(MimirEvent::Brain(BrainEvent::ContextItemsSurfaced {
                        topic: guarded_text.as_str().to_string(),
                        // v1.1: chronological block anchor (`REQ-BRN-08`).
                        utterance_ids: utterance_id.map(|u| vec![u.clone()]).unwrap_or_default(),
                        items,
                    }));
            }
            return Ok(());
        }

        // 2. Otherwise dispatch immediately to Tier-2 Deep LLM (`AC-013`).
        let interaction_id = InteractionId::new();
        let prompt = {
            let mut st = self.state.lock().expect("brain lock");
            let p = build_bounded_ambient_prompt(&st, ctx, &[], st.tuning.max_context_tokens);
            st.last_prompt_token_estimate = (p.len() / 4).max(1);
            format!("{p}\n\n[DIRECT_REQUEST] {}", guarded_text.as_str())
        };

        let req = LlmRequest {
            tier: LlmTier::DeepAction,
            system_prompt: "You are Mimir, a concise ambient meeting & desktop assistant. Answer in <= 3 crisp bullets.".to_string(),
            user_prompt: self.guard.sanitize_outbound(&prompt),
            expect_json: false,
            max_output_tokens: 350,
        };
        let resp = self.router.complete(&req).await?;
        // v1.1 (`REQ-UI-11`, `AC-043`): stream the reply progressively in-place
        // inside the originating timeline block before the completed markdown.
        for delta_text in chunk_stream_deltas(&resp.content) {
            self.bus
                .publish(MimirEvent::Brain(BrainEvent::AssistantStreamDelta {
                    interaction_id: interaction_id.clone(),
                    delta_text,
                }));
        }
        self.bus
            .publish(MimirEvent::Brain(BrainEvent::AssistantResponseComplete {
                interaction_id,
                markdown: resp.content,
                citations: Vec::new(),
                proposed_actions: Vec::new(),
            }));
        Ok(())
    }

    /// v1.1 (`REQ-BRN-08`): coalesces a newly ingested guarded utterance into
    /// the living timeline block (same mode + `< 4.0 s` gap, `REQ-UI-09`),
    /// returning the `BlockRefined` events to publish: a `Settled` event for
    /// the closed block (if any) followed by the open/coalesce update.
    fn update_timeline_block(
        &self,
        st: &mut BrainMutableState,
        utterance_id: &UtteranceId,
        text: &str,
        addressing: &AddressingClass,
        ctx: &SituationalContext,
        now_ms: i64,
    ) -> Vec<BrainEvent> {
        let mode_key = block_mode_key(addressing, ctx);
        let mut events = Vec::new();
        let coalesce_window_ms = st.tuning.block_coalesce_window_ms;
        let coalesces = st
            .active_block
            .as_ref()
            .map(|b| b.should_coalesce_with_window(&mode_key, now_ms, coalesce_window_ms))
            .unwrap_or(false);

        if coalesces {
            let block = st.active_block.as_mut().expect("coalesce checked above");
            block.push_utterance(utterance_id.clone(), text, now_ms);
            block.summary = self.guarded_block_summary(block);
            events.push(block_refined_event(block));
            return events;
        }

        // A new statement begins (mode change, topic shift, or pause >= 4.0 s):
        // the settled entry remains on the rail and the timeline advances.
        if let Some(mut closed) = st.active_block.take() {
            if closed.settle() {
                events.push(block_refined_event(&closed));
            }
        }
        st.block_seq += 1;
        let block_id = format!("blk-{:06}", st.block_seq);
        let mut block = ActiveBlock::new(block_id, mode_key, utterance_id.clone(), text, now_ms);
        block.summary = self.guarded_block_summary(&block);
        events.push(block_refined_event(&block));
        st.active_block = Some(block);
        events
    }

    /// v1.1 (`REQ-BRN-08`): locks the living block once the coalescing window
    /// elapsed with no further speech. Emits no LLM call (`AC-012`).
    fn settle_active_block(&self, now_ms: i64) -> Option<BrainEvent> {
        let mut st = self.state.lock().expect("brain lock");
        let coalesce_window_ms = st.tuning.block_coalesce_window_ms;
        let block = st.active_block.as_mut()?;
        if now_ms - block.last_ended_ms < coalesce_window_ms {
            return None;
        }
        if block.settle() {
            Some(block_refined_event(block))
        } else {
            None
        }
    }

    /// Deterministic guarded running-summary digest for a block's recent
    /// utterances (self-correction aware).
    fn guarded_block_summary(&self, block: &ActiveBlock) -> GuardedText {
        let texts: Vec<&str> = block
            .recent_texts
            .iter()
            .map(|s| s.as_str())
            .collect();
        self.guard
            .sanitize_outbound(&deterministic_running_summary(&texts))
    }

    /// Enforces the dual-horizon bounds and folds every evicted cold-horizon
    /// utterance into a compacted episode instead of dropping it (`REQ-BRN-06`).
    fn enforce_sliding_window_bounds(
        &self,
        st: &mut BrainMutableState,
        now_ms: i64,
    ) -> Option<CompactedEpisode> {
        let max_utts = st.tuning.hot_window_max_utterances.clamp(1, 60);
        let max_age_ms = (st.tuning.hot_window_max_age_secs as i64) * 1_000;
        let min_keep_by_age = max_utts.min(3);
        let mut evicted: Vec<WindowUtterance> = Vec::new();
        while st.hot_window.len() > max_utts {
            if let Some(u) = st.hot_window.pop_front() {
                evicted.push(u);
            }
        }
        // Evict utterances older than the configured age horizon (`SPEC-04` §4).
        while st.hot_window.len() > min_keep_by_age {
            let front_ts = st
                .hot_window
                .front()
                .map(|u| u.timestamp_ms)
                .unwrap_or(now_ms);
            if now_ms - front_ts > max_age_ms {
                if let Some(u) = st.hot_window.pop_front() {
                    evicted.push(u);
                }
                continue;
            }
            break;
        }
        // Enforce strict token ceiling (`AC-014`).
        let hot_budget = st.tuning.max_context_tokens.saturating_sub(700).max(200);
        while st
            .hot_window
            .iter()
            .map(|u| u.approx_tokens)
            .sum::<usize>()
            > hot_budget
            && st.hot_window.len() > 1
        {
            if let Some(u) = st.hot_window.pop_front() {
                evicted.push(u);
            }
        }

        self.compact_evicted(st, evicted)
    }

    /// Folds an evicted cold-horizon span into a bounded `CompactedEpisode`
    /// (`SPEC-04` §4, `REQ-BRN-06`): the summary prefers the warm-window topic
    /// breadcrumb, falls back to the reel's `right_now`, and finally to a
    /// word-capped verbatim digest. The guarded summary also enters the bounded
    /// in-memory deque that feeds subsequent ambient prompt windows.
    fn compact_evicted(
        &self,
        st: &mut BrainMutableState,
        evicted: Vec<WindowUtterance>,
    ) -> Option<CompactedEpisode> {
        if evicted.is_empty() {
            return None;
        }
        let started_at_ms = evicted.first().map(|u| u.timestamp_ms).unwrap_or(0);
        let ended_at_ms = evicted
            .last()
            .map(|u| u.timestamp_ms)
            .unwrap_or(started_at_ms);
        let joined = evicted
            .iter()
            .map(|u| u.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        let summary_text = if !st.warm_window.current_topic.is_empty() {
            st.warm_window.current_topic.clone()
        } else if st.adhd_reel.revision > 0 && !st.adhd_reel.right_now.is_empty() {
            // Only trust the reel once it carries a real interpreted topic; the
            // default placeholder ("Listening quietly...") is not a summary.
            st.adhd_reel.right_now.clone()
        } else {
            enforce_word_cap(&joined, 20)
        };

        // Case-insensitive union of known warm entities and deterministically
        // extracted entities from the evicted span (capped at 8).
        let mut entities: Vec<String> = Vec::new();
        for ent in st
            .warm_window
            .active_entities
            .iter()
            .chain(extract_capitalized_entities(&joined).iter())
        {
            if !entities.iter().any(|e| e.eq_ignore_ascii_case(ent)) {
                entities.push(ent.clone());
            }
        }
        entities.truncate(8);

        let summary = self.guard.sanitize_outbound(&summary_text);
        let max_eps = st
            .tuning
            .recent_episode_summaries_max
            .min(MAX_RECENT_EPISODE_SUMMARIES.max(8));
        if max_eps > 0 {
            st.recent_episode_summaries.push_back(summary.clone());
            while st.recent_episode_summaries.len() > max_eps {
                st.recent_episode_summaries.pop_front();
            }
        } else {
            st.recent_episode_summaries.clear();
        }

        Some(CompactedEpisode {
            started_at_ms,
            ended_at_ms,
            summary,
            entities,
        })
    }

    /// Persists a compacted episode into the attached `MimirStore` (if any).
    /// Persistence failures never break live ingestion; the summary stays in the
    /// in-memory rolling window either way.
    fn persist_episode(&self, episode: &CompactedEpisode) {
        if let Some(store) = &self.store {
            let _ = store.record_episode(
                episode.started_at_ms,
                episode.ended_at_ms,
                &episode.summary,
                &episode.entities,
            );
        }
    }
}

/// Formats an [`ActiveBlock`] into its wire [`BrainEvent::BlockRefined`]
/// (`REQ-BRN-08`).
fn block_refined_event(block: &ActiveBlock) -> BrainEvent {
    BrainEvent::BlockRefined {
        block_id: block.block_id.clone(),
        utterance_ids: block.utterance_ids.clone(),
        running_summary: block.summary.clone(),
        state: block.state,
        revision: block.revision,
    }
}

/// v1.1 (`REQ-BRN-08`): chronological anchors for a prefetch query — the
/// hot-window utterances that actually mentioned the entity (case-insensitive
/// substring), falling back to the living block's anchors, then the batch.
fn anchor_ids_for_query(
    st: &BrainMutableState,
    query: &str,
    batch_ids: &[UtteranceId],
) -> Vec<UtteranceId> {
    let needle = query.trim().to_ascii_lowercase();
    let mut ids: Vec<UtteranceId> = st
        .hot_window
        .iter()
        .filter(|u| !needle.is_empty() && u.text.as_str().to_ascii_lowercase().contains(&needle))
        .map(|u| u.utterance_id.clone())
        .collect();
    if ids.is_empty() {
        if let Some(block) = &st.active_block {
            ids = block.utterance_ids.clone();
        } else {
            ids = batch_ids.to_vec();
        }
    }
    ids
}

/// v1.1 (`REQ-UI-11`, `AC-043`): deterministically chunks a completed Tier-2
/// reply into progressive word-group deltas so the HUD streams the answer
/// in-place inside its originating timeline block. Deltas concatenate back to
/// the original word sequence (including paragraph breaks).
fn chunk_stream_deltas(markdown: &str) -> Vec<String> {
    const WORDS_PER_DELTA: usize = 6;
    let mut deltas = Vec::new();
    let mut current = String::new();
    let mut words = 0usize;
    for line in markdown.lines() {
        for word in line.split_whitespace() {
            if words >= WORDS_PER_DELTA {
                current.push(' ');
                deltas.push(std::mem::take(&mut current));
                words = 0;
            }
            if !current.is_empty() && !current.ends_with('\n') {
                current.push(' ');
            }
            current.push_str(word);
            words += 1;
        }
        // Preserve paragraph breaks inside the current delta.
        if !current.is_empty() {
            current.push('\n');
        }
    }
    let trimmed = current.trim().to_string();
    if !trimmed.is_empty() {
        deltas.push(trimmed);
    }
    deltas
}

fn build_bounded_ambient_prompt(
    st: &BrainMutableState,
    ctx: &SituationalContext,
    skills: &[SkillSummary],
    max_tokens: usize,
) -> String {
    let max_chars = max_tokens * 4;
    let mut out = String::with_capacity(2048);
    out.push_str(&format!(
        "[CTX] mode={:?} granola={}\n",
        ctx.mode, ctx.granola_active
    ));
    if st.conversation_state.revision > 0 {
        out.push_str(&format!(
            "[CONV_STATE] long_term_theme=\"{}\" stability={:?} anchors=[{}]\n",
            st.conversation_state.long_term_theme,
            st.conversation_state.theme_stability,
            st.conversation_state.long_term_anchors.join(", "),
        ));
    }
    let max_eps = st.tuning.recent_episode_summaries_max;
    if max_eps > 0 && !st.recent_episode_summaries.is_empty() {
        // Recent compacted cold-horizon episodes keep evicted context reachable
        // at constant prompt cost (`SPEC-04` §4, `REQ-BRN-06`).
        out.push_str("[EPISODES] ");
        for ep in st.recent_episode_summaries.iter().rev().take(max_eps).rev() {
            out.push_str(&format!("\"{}\"; ", ep.as_str()));
        }
        out.push('\n');
    }
    if !skills.is_empty() {
        out.push_str("[SKILLS] ");
        for s in skills.iter().take(8) {
            out.push_str(&format!("{}:{}; ", s.id, truncate_words(&s.description, 8)));
        }
        out.push('\n');
    }
    // Keep the MOST RECENT suffix of the hot window that fits within `max_chars`
    // (then emit in chronological order) so tighter token budgets always retain
    // the latest words spoken instead of dropping them.
    let mut selected_lines: Vec<String> = Vec::new();
    let mut used = out.len();
    for (rev_idx, u) in st.hot_window.iter().rev().enumerate() {
        let prefix = if rev_idx == 0 {
            "[UTT][LATEST]"
        } else {
            "[UTT]"
        };
        let line = format!("{prefix} {}: {}\n", u.speaker_tag, u.text.as_str());
        if used + line.len() > max_chars && !selected_lines.is_empty() {
            break;
        }
        used += line.len();
        selected_lines.push(line);
    }
    for line in selected_lines.into_iter().rev() {
        out.push_str(&line);
    }
    out
}

fn format_context_badge(ctx: &SituationalContext) -> String {
    match ctx.mode {
        ContextMode::InMeetingMuted => "Meet · Muted".to_string(),
        ContextMode::InMeetingUnmuted => "Meet · Live".to_string(),
        ContextMode::MeetingUpcoming => "Meeting Soon".to_string(),
        ContextMode::MeetingWrapUp => "Wrap-Up".to_string(),
        ContextMode::SoloAmbient => "Solo · Ambient".to_string(),
    }
}

/// Extracts lowercased significant content tokens (len >= 3, stop-word filtered)
/// for deterministic overlap comparison between short-term pivots and the
/// anchored long-term theme.
fn significant_theme_tokens(text: &str) -> Vec<String> {
    const STOP: &[&str] = &[
        "the", "and", "for", "with", "that", "this", "from", "have", "about", "into", "just",
        "your", "what", "when", "where", "they", "them", "been", "were", "will", "would", "could",
        "should", "need", "want", "like", "make", "sure", "some", "more", "very", "also", "then",
        "than", "here", "there", "you", "you're", "are", "was", "not", "but", "can", "let", "our",
        "let's", "that's", "it's", "don't", "can't", "won't", "we're", "i'm", "there's", "here's",
        "what's", "we'll", "i'll", "now", "well", "okay", "yeah", "think", "know", "going",
        "really", "actually", "wait", "next", "starts", "start", "plan", "review",
    ];
    let mut tokens = Vec::new();
    for raw in text.split(|c: char| !c.is_alphanumeric() && c != '\'') {
        let t = raw.trim_matches('\'').to_ascii_lowercase();
        if t.len() >= 3 && !STOP.contains(&t.as_str()) && !tokens.contains(&t) {
            tokens.push(t);
        }
    }
    tokens
}

/// Returns `true` when `candidate` remains within the same overarching theme as
/// `current_theme` / `anchors` (exact normalized match or shared anchor/content tokens).
fn topics_share_theme(current_theme: &str, anchors: &[String], candidate: &str) -> bool {
    if normalize_reel_text(current_theme) == normalize_reel_text(candidate) {
        return true;
    }
    let cand_tokens = significant_theme_tokens(candidate);
    if cand_tokens.is_empty() {
        return true;
    }
    let mut theme_tokens = significant_theme_tokens(current_theme);
    for a in anchors {
        for tok in significant_theme_tokens(a) {
            if !theme_tokens.contains(&tok) {
                theme_tokens.push(tok);
            }
        }
    }
    let shared = cand_tokens
        .iter()
        .filter(|t| theme_tokens.contains(*t))
        .count();
    shared > 0
}

/// Updates the dual-horizon [`ConversationState`] (immediate short-term topic,
/// hysteresis-stabilized long-term overarching theme, decaying anchor salience,
/// and optional System-1 embedding cosine drift) using `SpeechGuard`-sanitized
/// text (`REQ-GRD-01`, `SPEC-04`).
#[allow(clippy::too_many_arguments)]
fn resolve_conversation_state(
    st: &mut BrainMutableState,
    guard: &SpeechGuard,
    short_candidate: &str,
    long_candidate: &str,
    intent: &str,
    key_insight: &str,
    active_provider: &str,
    latest_embedding: Option<&[f32]>,
    batch_entities: &[String],
    now_ms: i64,
) -> Option<ConversationState> {
    let safe_short = guard
        .sanitize_outbound(&enforce_word_cap(short_candidate, 14))
        .as_str()
        .to_string();
    let safe_long = guard
        .sanitize_outbound(&enforce_word_cap(long_candidate, 14))
        .as_str()
        .to_string();
    let safe_intent = guard
        .sanitize_outbound(&enforce_word_cap(intent, 3))
        .as_str()
        .to_ascii_lowercase();
    let safe_insight = guard
        .sanitize_outbound(&enforce_word_cap(key_insight, 22))
        .as_str()
        .to_string();
    if safe_short.is_empty() {
        return None;
    }

    // Compute System-1 semantic similarity against the established long-term
    // theme centroid (if embeddings are enabled and a centroid exists).
    let semantic_sim: Option<f32> = match (latest_embedding, st.theme_centroid.as_deref()) {
        (Some(vec), Some(centroid)) => Some(cosine_similarity(vec, centroid)),
        _ => None,
    };

    // 1. Decay existing entity salience and reinforce entities mentioned in this batch.
    for (_, weight) in st.entity_salience.values_mut() {
        *weight *= 0.85;
    }
    let mut safe_short_entities = Vec::new();
    for ent in batch_entities {
        let clean = guard.sanitize_outbound(ent).as_str().trim().to_string();
        if clean.is_empty() {
            continue;
        }
        let key = clean.to_ascii_lowercase();
        let entry = st
            .entity_salience
            .entry(key)
            .or_insert_with(|| (clean.clone(), 0.0));
        entry.1 = (entry.1 + 1.0).min(12.0);
        if safe_short_entities.len() < 5
            && !safe_short_entities
                .iter()
                .any(|e: &String| e.eq_ignore_ascii_case(&clean))
        {
            safe_short_entities.push(clean);
        }
    }
    st.entity_salience.retain(|_, (_, w)| *w >= 0.25);

    let mut ranked_anchors: Vec<(String, f32)> = st.entity_salience.values().cloned().collect();
    ranked_anchors.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.0.cmp(&b.0))
    });
    let next_anchors: Vec<String> = ranked_anchors
        .into_iter()
        .take(5)
        .map(|(label, _)| label)
        .collect();

    // 2. Update short-term topic immediately on material change.
    let drift_threshold = st.tuning.embedding_drift_threshold();
    let cs = &mut st.conversation_state;
    if cs.revision > 0
        && !cs.short_term_topic.is_empty()
        && normalize_reel_text(&cs.short_term_topic) != normalize_reel_text(&safe_short)
    {
        let prev = cs.short_term_topic.clone();
        cs.recent_topics.push(prev);
        while cs.recent_topics.len() > 5 {
            cs.recent_topics.remove(0);
        }
    }
    cs.short_term_topic = safe_short;
    cs.short_term_entities = safe_short_entities;
    cs.short_term_updated_at_ms = now_ms;
    cs.long_term_anchors = next_anchors;
    if !safe_intent.is_empty() {
        cs.conversation_intent = safe_intent;
    }
    if !safe_insight.is_empty() {
        cs.key_insight = safe_insight;
    }
    if !active_provider.is_empty() {
        cs.active_provider = active_provider.to_string();
    }
    cs.theme_similarity_pct = semantic_sim.map(|s| (s * 100.0).round().clamp(0.0, 100.0) as u8);

    // 3. Resolve long-term theme with System-1 embedding drift + dwell-time +
    // shift-confirmation hysteresis.
    let effective_long = if safe_long.is_empty() {
        cs.short_term_topic.clone()
    } else {
        safe_long
    };

    let mut promoted_new_theme = false;
    let mut stayed_on_theme = false;

    match cs.theme_stability {
        ThemeStability::Idle => {
            cs.long_term_theme = effective_long;
            cs.theme_stability = ThemeStability::Forming;
            cs.candidate_theme = None;
            cs.candidate_confirmations = 0;
            cs.long_term_updated_at_ms = now_ms;
            promoted_new_theme = true;
        }
        ThemeStability::Forming | ThemeStability::Anchored | ThemeStability::Shifting => {
            let lexical_same = topics_share_theme(&cs.long_term_theme, &[], &effective_long)
                && topics_share_theme(&cs.long_term_theme, &[], &cs.short_term_topic);
            // When System-1 embeddings are active, use semantic cosine similarity
            // as the primary continuity signal so synonym/pronoun-heavy speech stays
            // anchored while genuine semantic shifts trigger cleanly even if a model
            // echoes an old keyword.
            let stays_on_theme = match semantic_sim {
                Some(sim) => {
                    sim >= drift_threshold
                        || (sim >= (drift_threshold - 0.08).max(0.20) && lexical_same)
                }
                None => lexical_same,
            };

            if stays_on_theme {
                cs.theme_stability = ThemeStability::Anchored;
                cs.candidate_theme = None;
                cs.candidate_confirmations = 0;
                stayed_on_theme = true;
            } else {
                // Divergent topic/theme: accumulate shift confirmations.
                let continues_candidate = cs
                    .candidate_theme
                    .as_deref()
                    .map(|c| topics_share_theme(c, &[], &effective_long))
                    .unwrap_or(false);
                if continues_candidate {
                    cs.candidate_confirmations = cs.candidate_confirmations.saturating_add(1);
                    cs.candidate_theme = Some(effective_long.clone());
                } else {
                    cs.candidate_theme = Some(effective_long.clone());
                    cs.candidate_confirmations = 1;
                }

                let min_dwell_ms = (st.tuning.long_term_theme_min_dwell_secs as i64) * 1_000;
                let required_confirmations = st.tuning.long_term_theme_confirmations.max(1);
                let dwell_elapsed = now_ms - cs.long_term_updated_at_ms >= min_dwell_ms;
                let confirmations_met = cs.candidate_confirmations >= required_confirmations;

                if confirmations_met && (dwell_elapsed || cs.theme_stability == ThemeStability::Forming) {
                    let prev_theme = cs.long_term_theme.clone();
                    if !prev_theme.is_empty()
                        && normalize_reel_text(&prev_theme) != normalize_reel_text(&effective_long)
                    {
                        cs.prior_themes.push(prev_theme);
                        while cs.prior_themes.len() > 5 {
                            cs.prior_themes.remove(0);
                        }
                    }
                    cs.long_term_theme = effective_long;
                    cs.theme_stability = ThemeStability::Anchored;
                    cs.candidate_theme = None;
                    cs.candidate_confirmations = 0;
                    cs.long_term_updated_at_ms = now_ms;
                    promoted_new_theme = true;
                } else {
                    cs.theme_stability = ThemeStability::Shifting;
                }
            }
        }
    }

    cs.revision = cs.revision.saturating_add(1);
    let updated = cs.clone();

    // Update System-1 theme centroid outside the `cs` borrow.
    if let Some(vec) = latest_embedding {
        if promoted_new_theme || st.theme_centroid.is_none() {
            st.theme_centroid = Some(normalize_vec(vec));
        } else if stayed_on_theme {
            if let Some(old) = st.theme_centroid.as_deref() {
                st.theme_centroid = Some(blend_centroid(old, vec, 0.25));
            }
        }
    }

    Some(updated)
}

/// Measures what fraction of `summary`'s words appear as contiguous verbatim
/// 3-gram runs copied from `source_utterances` (`0.0` = fully synthesized,
/// `1.0` = pure verbatim echo). Used by `mimir-eval` to penalize unhelpful
/// transcript copying.
pub fn verbatim_copy_ratio(summary: &str, source_utterances: &[&str]) -> f32 {
    let sum_words: Vec<String> = summary
        .split_whitespace()
        .map(|w| {
            w.trim_matches(|c: char| !c.is_alphanumeric())
                .to_ascii_lowercase()
        })
        .filter(|w| !w.is_empty())
        .collect();
    if sum_words.len() < 3 {
        return 0.0;
    }
    let joined_src = source_utterances
        .iter()
        .map(|s| {
            s.split_whitespace()
                .map(|w| {
                    w.trim_matches(|c: char| !c.is_alphanumeric())
                        .to_ascii_lowercase()
                })
                .filter(|w| !w.is_empty())
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect::<Vec<_>>()
        .join(" ");
    let mut copied = 0usize;
    let total = sum_words.len() - 2;
    for win in sum_words.windows(3) {
        let trigram = win.join(" ");
        if joined_src.contains(&trigram) {
            copied += 1;
        }
    }
    copied as f32 / total as f32
}

pub fn enforce_word_cap(s: &str, max_words: usize) -> String {
    truncate_words(s, max_words)
}

/// Normalizes reel/topic/entity text (case-insensitive, whitespace-collapsed,
/// punctuation-trimmed) so minor LLM output deltas do not spam ADHD Context
/// Reel updates or duplicate warm-window entities (`SPEC-04` §6 anti-flicker).
fn normalize_reel_text(s: &str) -> String {
    s.split_whitespace()
        .map(|w| {
            w.trim_matches(|c: char| c.is_ascii_punctuation())
                .to_ascii_lowercase()
        })
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn truncate_words(s: &str, max_words: usize) -> String {
    let words: Vec<&str> = s.split_whitespace().collect();
    if words.len() <= max_words {
        words.join(" ")
    } else {
        format!("{}…", words[..max_words].join(" "))
    }
}

fn extract_capitalized_entities(s: &str) -> Vec<String> {
    let mut entities = Vec::new();
    for word in s.split_whitespace() {
        let clean = word.trim_matches(|c: char| c.is_ascii_punctuation());
        if clean.len() >= 4
            && clean
                .chars()
                .next()
                .map(|c| c.is_ascii_uppercase())
                .unwrap_or(false)
            && !matches!(
                clean,
                "Let's" | "Lets" | "What" | "When" | "Where" | "This" | "That" | "Mimir" | "Yeah"
            )
            && !entities.iter().any(|e: &String| e.eq_ignore_ascii_case(clean))
        {
            entities.push(clean.to_string());
        }
    }
    entities.truncate(3);
    entities
}

#[cfg(test)]
mod tests {
    use super::*;
    use mimir_actions::{PolicyGate, RecordingActionExecutor};
    use mimir_core::config::ActionsConfig;
    use mimir_core::MimirStore;
    use mimir_skills::SkillRegistry;

    fn make_brain() -> (SlidingWindowBrain, Arc<LlmRouter>, Arc<SpeechGuard>, EventBus) {
        let bus = EventBus::default();
        let store = MimirStore::open_in_memory().unwrap();
        let guard = Arc::new(SpeechGuard::default());
        let reg = Arc::new(SkillRegistry::new());
        let gate = Arc::new(PolicyGate::new(
            ActionsConfig::default(),
            Arc::new(RecordingActionExecutor::default()),
            store,
            bus.clone(),
        ));
        let runner = Arc::new(SkillRunner::new(
            reg,
            gate,
            Vec::new(),
            guard.clone(),
            bus.clone(),
        ));
        let router = Arc::new(LlmRouter::new(
            Arc::new(LocalHeuristicLlmProvider),
            Arc::new(LocalHeuristicLlmProvider),
        ));
        let brain = SlidingWindowBrain::new(
            BrainConfig::default(),
            router.clone(),
            runner,
            Vec::new(),
            guard.clone(),
            bus.clone(),
        );
        (brain, router, guard, bus)
    }

    #[tokio::test]
    async fn zero_silence_spend_coalescing_bounded_window_and_adhd_reel_ac012_ac013_ac014_ac015() {
        let (brain, router, guard, _bus) = make_brain();
        let ctx = SituationalContext::default();

        // AC-012: 5 minutes of quiet ticks with no speech -> ZERO LLM calls!
        for t in (0..300_000).step_by(5_000) {
            brain.on_quiet_tick(&ctx, &[], t).await.unwrap();
        }
        assert_eq!(router.total_calls(), 0);

        // AC-013: 5 short MeetingSpeech utterances within 3 seconds coalesce into 1 ambient call on quiet tick!
        for i in 0..5 {
            let txt = guard.sanitize_outbound(&format!("Reviewing Panther Lake milestone {i}"));
            brain
                .ingest_utterance(
                    UtteranceId::new(),
                    txt,
                    false,
                    AddressingClass::MeetingSpeech,
                    20,
                    &ctx,
                    &[],
                    1_000 + i * 400,
                )
                .await
                .unwrap();
        }
        assert_eq!(router.total_calls(), 0); // Still buffered before 4s quiet window!
        brain.on_quiet_tick(&ctx, &[], 7_500).await.unwrap();
        assert_eq!(router.total_calls(), 1);

        let reel1 = brain.current_adhd_reel();
        assert_eq!(reel1.revision, 1);
        assert!(reel1.right_now.split_whitespace().count() <= 16);

        // AC-015: Anti-flicker hysteresis blocks visual jitter < 8s later, then rolls `right_now` into `where_we_came_from` after 8s!
        let txt_next = guard.sanitize_outbound("Switching to Q3 OpenShift cluster sizing");
        brain
            .ingest_utterance(
                UtteranceId::new(),
                txt_next.clone(),
                false,
                AddressingClass::MeetingSpeech,
                20,
                &ctx,
                &[],
                9_000,
            )
            .await
            .unwrap();
        brain.on_quiet_tick(&ctx, &[], 13_500).await.unwrap(); // Only 6s after 7_500 -> hysteresis holds!
        assert_eq!(brain.current_adhd_reel().revision, 1);

        brain
            .ingest_utterance(
                UtteranceId::new(),
                txt_next,
                false,
                AddressingClass::MeetingSpeech,
                20,
                &ctx,
                &[],
                14_000,
            )
            .await
            .unwrap();
        brain.on_quiet_tick(&ctx, &[], 19_000).await.unwrap(); // > 8s elapsed -> transitions cleanly!
        let reel2 = brain.current_adhd_reel();
        assert_eq!(reel2.revision, 2);
        assert_eq!(reel2.where_we_came_from, reel1.right_now);
        assert!(reel2.right_now.contains("OpenShift"));

        // AC-014: 2-hour simulated meeting (240 utterances) stays strictly <= 2,500 context tokens!
        for step in 0..240i64 {
            let t = 30_000 + step * 30_000;
            let long_utt = guard.sanitize_outbound(
                "Discussing architecture trade-offs across Apple Silicon, Linux PipeWire, and Android AAudio runtime targets.",
            );
            brain
                .ingest_utterance(
                    UtteranceId::new(),
                    long_utt,
                    false,
                    AddressingClass::MeetingSpeech,
                    20,
                    &ctx,
                    &[],
                    t,
                )
                .await
                .unwrap();
            brain.on_quiet_tick(&ctx, &[], t + 5_000).await.unwrap();
        }
        assert!(brain.last_prompt_token_estimate() <= 2_500);
    }

    /// AC-044 (`REQ-BRN-08`): an evolving statement including mid-thought
    /// self-correction emits monotonic `BlockRefined` updates
    /// (`Forming` -> `Refining` -> `Settled`) with `GuardedText` summaries
    /// anchored by `utterance_ids`, degrading cleanly to the deterministic
    /// `LocalHeuristicLlmProvider` offline (zero cloud keys configured).
    #[tokio::test]
    async fn progressive_block_summary_forming_refining_settled_ac044() {
        let (brain, router, guard, bus) = make_brain();
        let ctx = SituationalContext::default();
        let mut rx = bus.subscribe();

        // Two same-mode utterances within the 4.0 s coalescing window; the
        // second self-corrects mid-thought ("Tuesday ... actually no, October fifth").
        brain
            .ingest_utterance(
                UtteranceId::new(),
                guard.sanitize_outbound("Let's keep the dry run on Tuesday afternoon"),
                false,
                AddressingClass::MeetingSpeech,
                20,
                &ctx,
                &[],
                1_000,
            )
            .await
            .unwrap();
        brain
            .ingest_utterance(
                UtteranceId::new(),
                guard.sanitize_outbound("actually no, push it to October fifth so the rack arrives"),
                false,
                AddressingClass::MeetingSpeech,
                20,
                &ctx,
                &[],
                3_000,
            )
            .await
            .unwrap();

        let mut events = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            events.push(ev);
        }
        let refined: Vec<(String, Vec<UtteranceId>, String, BlockRefinementState, u64)> = events
            .into_iter()
            .filter_map(|ev| match ev {
                MimirEvent::Brain(BrainEvent::BlockRefined {
                    block_id,
                    utterance_ids,
                    running_summary,
                    state,
                    revision,
                }) => Some((
                    block_id,
                    utterance_ids,
                    running_summary.as_str().to_string(),
                    state,
                    revision,
                )),
                _ => None,
            })
            .collect();

        assert_eq!(refined.len(), 2, "Forming + self-correcting Refining");
        // Same living block, monotonic revisions, monotonic state machine.
        assert_eq!(refined[0].0, refined[1].0);
        assert_eq!(refined[0].3, BlockRefinementState::Forming);
        assert_eq!(refined[1].3, BlockRefinementState::Refining);
        assert!(refined[1].4 > refined[0].4, "revisions must be monotonic");
        // Both utterances anchor the block chronologically.
        assert_eq!(refined[1].1.len(), 2);
        // The self-correcting digest reflects the corrected intent, not the
        // stale "Tuesday" prefix (deterministic LocalHeuristicLlmProvider path).
        assert!(refined[1].2.starts_with("Revised: "));
        assert!(refined[1].2.contains("October fifth"));
        assert!(!refined[1].2.contains("Tuesday"));

        // Quiet tick -> Tier-1 ambient pass refreshes the inset summary
        // (still Refining), then the statement settles. Still NO extra LLM
        // call beyond the single ambient batch pass (AC-013 batching intact).
        let calls_before = router.total_calls();
        assert_eq!(calls_before, 0, "ingestion makes zero LLM calls");
        brain.on_quiet_tick(&ctx, &[], 8_000).await.unwrap();
        assert_eq!(router.total_calls(), 1, "exactly one ambient pass");

        let mut after_flush = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            after_flush.push(ev);
        }
        let states: Vec<BlockRefinementState> = after_flush
            .into_iter()
            .filter_map(|ev| match ev {
                MimirEvent::Brain(BrainEvent::BlockRefined { state, .. }) => Some(state),
                _ => None,
            })
            .collect();
        assert_eq!(
            states,
            vec![
                BlockRefinementState::Refining,
                BlockRefinementState::Settled
            ],
            "quiet tick refines then settles"
        );

        // A second quiet tick with no speech settles nothing more and spends
        // zero LLM calls (`AC-012`).
        brain.on_quiet_tick(&ctx, &[], 15_000).await.unwrap();
        assert_eq!(router.total_calls(), 1);
        let mut drained = 0;
        while let Ok(_ev) = rx.try_recv() {
            drained += 1;
        }
        assert_eq!(drained, 0, "no duplicate Settled events");
    }

    /// `REQ-BRN-08`: a later statement in a different mode (or after a
    /// `>= 4.0 s` pause) settles the previous block and opens a new one; the
    /// `InterpretationNote` and `ContextItemsSurfaced` events carry the
    /// originating `utterance_ids` anchors.
    #[tokio::test]
    async fn mode_shift_advances_blocks_and_anchors_notes_and_context_ac044_req_brn08() {
        let (brain, _router, guard, bus) = make_brain();
        let ctx = SituationalContext::default();
        let mut rx = bus.subscribe();

        brain
            .ingest_utterance(
                UtteranceId::new(),
                guard.sanitize_outbound("Aligning the Panther Lake QBR with Q3 enablement"),
                false,
                AddressingClass::MeetingSpeech,
                20,
                &ctx,
                &[],
                1_000,
            )
            .await
            .unwrap();
        // Muted-aside mode shift -> new block, old block settles.
        brain
            .ingest_utterance(
                UtteranceId::new(),
                guard.sanitize_outbound("Mimir, pull up the enablement spreadsheet"),
                false,
                AddressingClass::DirectToMimir,
                95,
                &ctx,
                &[],
                2_000,
            )
            .await
            .unwrap();
        brain.flush_ambient_batch(&ctx, &[], 3_000, true).await.unwrap();

        let mut block_ids = Vec::new();
        let mut note_anchors = 0usize;
        let mut direct_context_anchors = 0usize;
        while let Ok(ev) = rx.try_recv() {
            match ev {
                MimirEvent::Brain(BrainEvent::BlockRefined { block_id, .. }) => {
                    block_ids.push(block_id);
                }
                MimirEvent::Brain(BrainEvent::InterpretationNote { utterance_ids, .. }) => {
                    assert!(!utterance_ids.is_empty(), "note must carry anchors");
                    note_anchors += 1;
                }
                MimirEvent::Brain(BrainEvent::ContextItemsSurfaced { utterance_ids, .. }) => {
                    assert!(!utterance_ids.is_empty(), "chips must carry anchors");
                    direct_context_anchors += 1;
                }
                _ => {}
            }
        }
        assert!(note_anchors >= 1, "ambient InterpretationNote anchored");
        assert_eq!(direct_context_anchors, 0, "no connectors configured");
        // Meeting block forms, then settles when the mode shifts; the direct
        // request opens a fresh to-mimir block on the rail.
        assert_eq!(block_ids.len(), 3);
        assert_eq!(block_ids[0], block_ids[1], "same block forms then settles");
        assert_ne!(block_ids[1], block_ids[2], "mode shift opens a new block");
    }

    /// `AC-043` (`REQ-UI-11`): word-chunked stream deltas concatenate back to
    /// the original reply (no lost inter-word spaces, paragraph breaks kept).
    #[test]
    fn stream_deltas_round_trip_the_reply_text_ac043() {
        let markdown = "Panther Lake Q3 alignment is on track for October fifth.\n\nThe rack arrives before the dry run.";
        let deltas = chunk_stream_deltas(markdown);
        assert!(deltas.len() >= 2, "multi-chunk reply streams progressively");
        assert!(
            deltas.iter().all(|d| !d.trim().is_empty()),
            "no empty deltas"
        );
        assert_eq!(deltas.concat(), markdown, "deltas must concatenate to the original");
    }

    struct SlowMockConnector {
        id: &'static str,
        source: mimir_core::ContextSource,
        delay_ms: u64,
        hang: bool,
        title: String,
    }

    #[async_trait::async_trait]
    impl ContextConnector for SlowMockConnector {
        fn id(&self) -> &str {
            self.id
        }

        fn source(&self) -> mimir_core::ContextSource {
            self.source.clone()
        }

        fn is_configured(&self) -> bool {
            true
        }

        async fn health_check(&self) -> mimir_core::ConnectorHealth {
            mimir_core::ConnectorHealth::Healthy
        }

        async fn search(&self, _query: &ContextQuery) -> Result<Vec<ContextItem>> {
            if self.hang {
                std::future::pending::<()>().await;
                unreachable!();
            }
            tokio::time::sleep(std::time::Duration::from_millis(self.delay_ms)).await;
            Ok(vec![ContextItem {
                id: format!("id-{}", self.title),
                source: self.source.clone(),
                title: self.title.clone(),
                snippet: GuardedText::__new_from_speech_guard(
                    format!("Hit from {}", self.title),
                    Vec::new(),
                ),
                updated_at_ms: Some(1_000),
                relevance_score: 0.90,
                open_target: mimir_core::OpenTarget::None,
                metadata: serde_json::json!({}),
            }])
        }

        async fn fetch_detail(&self, _item_id: &str, _max_chars: usize) -> Result<GuardedText> {
            Ok(GuardedText::default())
        }
    }

    #[tokio::test]
    async fn ambient_prefetch_fans_out_connectors_in_parallel_and_survives_slow_connector() {
        let bus = EventBus::new(128);
        let mut rx = bus.subscribe();
        let store = MimirStore::open_in_memory().unwrap();
        let guard = Arc::new(SpeechGuard::default());
        let policy = Arc::new(PolicyGate::new(
            ActionsConfig::default(),
            Arc::new(RecordingActionExecutor::default()),
            store,
            bus.clone(),
        ));
        let connectors: Vec<Arc<dyn ContextConnector>> = vec![
            Arc::new(SlowMockConnector {
                id: "obsidian",
                source: mimir_core::ContextSource::Obsidian,
                delay_ms: 150,
                hang: false,
                title: "Obsidian Note".to_string(),
            }),
            Arc::new(SlowMockConnector {
                id: "gmail",
                source: mimir_core::ContextSource::Gmail,
                delay_ms: 150,
                hang: false,
                title: "Gmail Thread".to_string(),
            }),
            Arc::new(SlowMockConnector {
                id: "slmrs",
                source: mimir_core::ContextSource::Slmrs,
                delay_ms: 0,
                hang: true,
                title: "Hanging Connector".to_string(),
            }),
        ];
        let skill_runner = Arc::new(SkillRunner::new(
            Arc::new(SkillRegistry::new()),
            policy,
            connectors.clone(),
            guard.clone(),
            bus.clone(),
        ));
        let router = Arc::new(LlmRouter::new(
            Arc::new(LocalHeuristicLlmProvider),
            Arc::new(LocalHeuristicLlmProvider),
        ));
        let cfg = BrainConfig {
            batch_word_threshold: 4,
            ..BrainConfig::default()
        };
        let brain = SlidingWindowBrain::new(cfg, router, skill_runner, connectors, guard.clone(), bus);

        let t0 = std::time::Instant::now();
        let res = tokio::time::timeout(
            std::time::Duration::from_millis(3_200),
            brain.ingest_utterance(
                UtteranceId::new(),
                guard.sanitize_outbound("Checking Panther Lake Kubernetes cluster status today"),
                false,
                AddressingClass::SoloSpeech,
                90,
                &SituationalContext::default(),
                &[],
                50_000,
            ),
        )
        .await;
        assert!(
            res.is_ok(),
            "ambient prefetch must bound hanging connectors and not stall (elapsed {:?})",
            t0.elapsed()
        );
        res.unwrap().unwrap();

        let mut surfaced_titles = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            if let MimirEvent::Brain(BrainEvent::ContextItemsSurfaced { items, .. }) = ev {
                for item in items {
                    surfaced_titles.push(item.title);
                }
            }
        }
        assert!(
            surfaced_titles.iter().any(|t| t == "Obsidian Note")
                && surfaced_titles.iter().any(|t| t == "Gmail Thread"),
            "healthy connectors must still surface despite hanging sibling: {surfaced_titles:?}"
        );
    }

    #[tokio::test]
    async fn background_prefetch_does_not_block_subsequent_utterance_or_direct_ask() {
        let bus = EventBus::new(128);
        let mut rx = bus.subscribe();
        let store = MimirStore::open_in_memory().unwrap();
        let guard = Arc::new(SpeechGuard::default());
        let policy = Arc::new(PolicyGate::new(
            ActionsConfig::default(),
            Arc::new(RecordingActionExecutor::default()),
            store,
            bus.clone(),
        ));
        let connectors: Vec<Arc<dyn ContextConnector>> = vec![Arc::new(SlowMockConnector {
            id: "slow-gws",
            source: mimir_core::ContextSource::Gmail,
            delay_ms: 450,
            hang: false,
            title: "Delayed Gmail Context".to_string(),
        })];
        let skill_runner = Arc::new(SkillRunner::new(
            Arc::new(SkillRegistry::new()),
            policy,
            connectors.clone(),
            guard.clone(),
            bus.clone(),
        ));
        let router = Arc::new(LlmRouter::new(
            Arc::new(LocalHeuristicLlmProvider),
            Arc::new(LocalHeuristicLlmProvider),
        ));
        let cfg = BrainConfig {
            batch_word_threshold: 4,
            ..BrainConfig::default()
        };
        let brain = SlidingWindowBrain::new(cfg, router, skill_runner, connectors, guard.clone(), bus)
            .with_background_prefetch(true);

        let t0 = std::time::Instant::now();
        brain
            .ingest_utterance(
                UtteranceId::new(),
                guard.sanitize_outbound("Checking Panther Lake deployment status right now"),
                false,
                AddressingClass::SoloSpeech,
                90,
                &SituationalContext::default(),
                &[],
                60_000,
            )
            .await
            .unwrap();
        let elapsed = t0.elapsed();
        assert!(
            elapsed < std::time::Duration::from_millis(200),
            "background prefetch mode must return immediately without awaiting slow connectors (took {elapsed:?})"
        );

        // Background task still surfaces the context cards asynchronously.
        let mut found = false;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(std::time::Duration::from_millis(100), rx.recv()).await {
                Ok(Ok(MimirEvent::Brain(BrainEvent::ContextItemsSurfaced { items, .. }))) => {
                    if items.iter().any(|i| i.title == "Delayed Gmail Context") {
                        found = true;
                        break;
                    }
                }
                Ok(Ok(_)) => continue,
                _ => continue,
            }
        }
        assert!(found, "background prefetch must still surface context items asynchronously");
    }

    #[tokio::test]
    async fn runtime_brain_tuning_resizes_sliding_window_and_clears_live() {
        let store = MimirStore::open_in_memory().unwrap();
        let bus = EventBus::default();
        let guard = Arc::new(SpeechGuard::default());
        let registry = Arc::new(mimir_skills::SkillRegistry::new());
        let gate = Arc::new(mimir_actions::PolicyGate::new(
            mimir_core::config::ActionsConfig::default(),
            Arc::new(RecordingActionExecutor::default()),
            store.clone(),
            bus.clone(),
        ));
        let runner = Arc::new(SkillRunner::new(
            registry,
            gate,
            Vec::new(),
            guard.clone(),
            bus.clone(),
        ));
        let router = Arc::new(LlmRouter::new(
            Arc::new(LocalHeuristicLlmProvider),
            Arc::new(LocalHeuristicLlmProvider),
        ));
        let brain = SlidingWindowBrain::new(
            BrainConfig::default(),
            router,
            runner,
            Vec::new(),
            guard.clone(),
            bus.clone(),
        );
        let ctx = SituationalContext::default();

        // Ingest 8 utterances spaced 2s apart under default 25-utterance window.
        for i in 1..=8 {
            let text = guard.sanitize_outbound(&format!("Topic {i} note about Project{i}"));
            brain
                .ingest_utterance(
                    UtteranceId::new(),
                    text,
                    false,
                    AddressingClass::SoloSpeech,
                    60,
                    &ctx,
                    &[],
                    i * 2_000,
                )
                .await
                .unwrap();
        }
        assert_eq!(brain.hot_window_len(), 8);

        // Shrink sliding window live to Laser Focus (4 utts, 0 carried-over episodes).
        brain.apply_runtime_tuning(&RuntimeBrainTuning::preset_laser_focus(), 16_000);
        assert_eq!(brain.hot_window_len(), 4);
        assert!(
            brain.recent_episode_summaries().is_empty(),
            "recent_episode_summaries_max=0 must clear episode carry-over"
        );

        // Clearing the context window empties hot/warm/episode state immediately.
        brain.clear_context_window(17_000);
        assert_eq!(brain.hot_window_len(), 0);
        assert!(brain.warm_window_snapshot().active_entities.is_empty());
        assert_eq!(
            brain.current_conversation_state().theme_stability,
            ThemeStability::Idle
        );
    }

    #[tokio::test]
    async fn dual_horizon_conversation_state_anchors_long_term_theme_across_tangents() {
        let store = MimirStore::open_in_memory().unwrap();
        let bus = EventBus::default();
        let guard = Arc::new(SpeechGuard::default());
        let registry = Arc::new(mimir_skills::SkillRegistry::new());
        let gate = Arc::new(mimir_actions::PolicyGate::new(
            mimir_core::config::ActionsConfig::default(),
            Arc::new(RecordingActionExecutor::default()),
            store.clone(),
            bus.clone(),
        ));
        let runner = Arc::new(SkillRunner::new(
            registry,
            gate,
            Vec::new(),
            guard.clone(),
            bus.clone(),
        ));
        let router = Arc::new(LlmRouter::new(
            Arc::new(LocalHeuristicLlmProvider),
            Arc::new(LocalHeuristicLlmProvider),
        ));
        let cfg = BrainConfig {
            batch_word_threshold: 4,
            long_term_theme_min_dwell_secs: 30,
            long_term_theme_confirmations: 2,
            ..Default::default()
        };
        let brain = SlidingWindowBrain::new(cfg, router, runner, Vec::new(), guard.clone(), bus);
        let ctx = SituationalContext::default();

        // 1. Initial Panther Lake discussion forms and anchors the long-term theme.
        brain
            .ingest_utterance(
                UtteranceId::new(),
                guard.sanitize_outbound("Let's review the Panther Lake enablement schedule."),
                false,
                AddressingClass::SoloSpeech,
                70,
                &ctx,
                &[],
                1_000,
            )
            .await
            .unwrap();
        let s1 = brain.current_conversation_state();
        assert_eq!(s1.theme_stability, ThemeStability::Forming);
        assert!(s1.long_term_theme.contains("Panther Lake"), "s1={s1:?}");

        brain
            .ingest_utterance(
                UtteranceId::new(),
                guard.sanitize_outbound("Panther Lake silicon samples arrive next Monday."),
                false,
                AddressingClass::SoloSpeech,
                70,
                &ctx,
                &[],
                5_000,
            )
            .await
            .unwrap();
        let s2 = brain.current_conversation_state();
        assert_eq!(s2.theme_stability, ThemeStability::Anchored);
        assert!(s2.long_term_theme.contains("Panther Lake"), "s2={s2:?}");

        // 2. Quick off-topic tangent updates short-term topic immediately, while
        // long-term theme stays anchored (Shifting, not hijacked!).
        brain
            .ingest_utterance(
                UtteranceId::new(),
                guard.sanitize_outbound("Wait I need to buy cat food tonight."),
                false,
                AddressingClass::SoloSpeech,
                70,
                &ctx,
                &[],
                12_000,
            )
            .await
            .unwrap();
        let s3 = brain.current_conversation_state();
        assert!(s3.short_term_topic.to_ascii_lowercase().contains("cat food"));
        assert!(
            s3.long_term_theme.contains("Panther Lake"),
            "single tangent must not hijack long-term theme: {s3:?}"
        );
        assert_eq!(s3.theme_stability, ThemeStability::Shifting);

        // 3. Sustained shift to Kubernetes migration after dwell time promotes
        // the new overarching theme and records Panther Lake in prior_themes.
        // Narrow window first so old Panther Lake utterances age out cleanly.
        let mut shift_tuning = brain.current_tuning();
        shift_tuning.hot_window_max_utterances = 2;
        brain.apply_runtime_tuning(&shift_tuning, 40_000);

        brain
            .ingest_utterance(
                UtteranceId::new(),
                guard.sanitize_outbound("Now let's plan the Kubernetes cluster upgrade checklist."),
                false,
                AddressingClass::SoloSpeech,
                70,
                &ctx,
                &[],
                45_000,
            )
            .await
            .unwrap();
        brain
            .ingest_utterance(
                UtteranceId::new(),
                guard.sanitize_outbound("The Kubernetes control plane upgrade starts Friday morning."),
                false,
                AddressingClass::SoloSpeech,
                70,
                &ctx,
                &[],
                50_000,
            )
            .await
            .unwrap();
        let s4 = brain.current_conversation_state();
        assert_eq!(s4.theme_stability, ThemeStability::Anchored);
        assert!(
            s4.long_term_theme.contains("Kubernetes"),
            "sustained Kubernetes discussion should promote long-term theme: {s4:?}"
        );
        assert!(
            s4.prior_themes.iter().any(|t| t.contains("Panther Lake")),
            "previous overarching theme should move to prior_themes: {s4:?}"
        );
    }

    #[tokio::test]
    async fn embedding_drift_anchors_pronouns_and_detects_semantic_shift() {
        struct MockEmbedder;

        #[async_trait]
        impl EmbeddingProvider for MockEmbedder {
            fn id(&self) -> &str {
                "mock-embed"
            }

            async fn embed(&self, text: &str) -> Result<Vec<f32>> {
                let lower = text.to_ascii_lowercase();
                if lower.contains("kubernetes") || lower.contains("helm") {
                    // Orthogonal semantic cluster.
                    Ok(vec![0.0, 1.0, 0.0])
                } else {
                    // Primary cluster (covers both Panther Lake and pronoun follow-ups).
                    Ok(vec![1.0, 0.0, 0.0])
                }
            }
        }

        let (brain, _router, guard, _bus) = make_brain();
        let brain = brain.with_embedder(Arc::new(MockEmbedder));
        let mut tuning = brain.current_tuning();
        tuning.batch_word_threshold = 4;
        tuning.long_term_theme_min_dwell_secs = 20;
        tuning.long_term_theme_confirmations = 2;
        tuning.embedding_drift_threshold_pct = 55;
        brain.apply_runtime_tuning(&tuning, 0);
        let ctx = SituationalContext::default();

        // Turn 1: seed Panther Lake theme and centroid [1, 0, 0].
        brain
            .ingest_utterance(
                UtteranceId::new(),
                guard.sanitize_outbound("Planning the Panther Lake quickstart demo milestones"),
                false,
                AddressingClass::MeetingSpeech,
                15,
                &ctx,
                &[],
                1_000,
            )
            .await
            .unwrap();
        let s1 = brain.current_conversation_state();
        assert_eq!(s1.theme_stability, ThemeStability::Forming);
        assert_eq!(s1.theme_similarity_pct, None);

        // Turn 2: zero lexical overlap ("Fix it before Friday morning"), but
        // embedding cosine similarity is 1.0 -> promotes to Anchored!
        brain
            .ingest_utterance(
                UtteranceId::new(),
                guard.sanitize_outbound("Fix it before Friday morning please"),
                false,
                AddressingClass::MeetingSpeech,
                15,
                &ctx,
                &[],
                10_000,
            )
            .await
            .unwrap();
        let s2 = brain.current_conversation_state();
        assert_eq!(s2.theme_stability, ThemeStability::Anchored);
        assert_eq!(s2.theme_similarity_pct, Some(100));
        assert!(s2.long_term_theme.contains("Panther Lake"));

        // Turn 3: orthogonal embedding [0, 1, 0] -> cosine similarity 0% < 55% -> Shifting!
        brain
            .ingest_utterance(
                UtteranceId::new(),
                guard.sanitize_outbound("Switching to Kubernetes Helm cluster upgrades now"),
                false,
                AddressingClass::MeetingSpeech,
                15,
                &ctx,
                &[],
                30_000,
            )
            .await
            .unwrap();
        let s3 = brain.current_conversation_state();
        assert_eq!(s3.theme_stability, ThemeStability::Shifting);
        assert_eq!(s3.theme_similarity_pct, Some(0));
    }
}

/// Parses structured JSON output from Tier-1 LLMs, tolerating optional markdown
/// code fences or surrounding prose wrapper text.
fn parse_ambient_json(raw: &str) -> Option<AmbientPassOutput> {
    let trimmed = raw.trim();
    if let Ok(parsed) = serde_json::from_str::<AmbientPassOutput>(trimmed) {
        return Some(parsed);
    }
    let unfenced = trimmed
        .strip_prefix("```json")
        .or_else(|| trimmed.strip_prefix("```JSON"))
        .or_else(|| trimmed.strip_prefix("```"))
        .map(str::trim)
        .and_then(|s| s.strip_suffix("```"))
        .map(str::trim)
        .unwrap_or(trimmed);
    if let Ok(parsed) = serde_json::from_str::<AmbientPassOutput>(unfenced) {
        return Some(parsed);
    }
    let start = unfenced.find('{')?;
    let end = unfenced.rfind('}')?;
    if end > start {
        serde_json::from_str::<AmbientPassOutput>(&unfenced[start..=end]).ok()
    } else {
        None
    }
}

/// Fans out a single ambient topic query across all configured connectors
/// concurrently, enforcing [`AMBIENT_PREFETCH_CONNECTOR_TIMEOUT_MS`] per
/// connector so one slow source never delays sibling results.
async fn prefetch_topic_parallel(
    connectors: &[Arc<dyn ContextConnector>],
    guard: &SpeechGuard,
    query: &str,
    ctx: &SituationalContext,
) -> Vec<ContextItem> {
    let attendees = ctx
        .active_meeting
        .as_ref()
        .map(|m| m.attendees.clone())
        .unwrap_or_default();
    let cq = Arc::new(ContextQuery {
        query_text: guard.sanitize_outbound(query),
        entities: vec![query.to_string()],
        attendees,
        account_profile: None,
        max_results: 3,
        mode: RetrievalMode::AmbientPrefetch,
        recency_days: Some(30),
    });

    let mut tasks = tokio::task::JoinSet::new();
    let per_conn_timeout = std::time::Duration::from_millis(AMBIENT_PREFETCH_CONNECTOR_TIMEOUT_MS);
    for conn in connectors {
        if !conn.is_configured() {
            continue;
        }
        let conn = conn.clone();
        let cq = cq.clone();
        tasks.spawn(async move {
            match tokio::time::timeout(per_conn_timeout, conn.search(&cq)).await {
                Ok(Ok(mut res)) => {
                    // Enforce ambient relevance floor >= 0.70 (`SPEC-05` §5).
                    res.retain(|item| item.relevance_score >= 0.70);
                    res
                }
                Ok(Err(_)) | Err(_) => Vec::new(),
            }
        });
    }

    let mut hits = Vec::new();
    while let Some(joined) = tasks.join_next().await {
        if let Ok(mut res) = joined {
            hits.append(&mut res);
        }
    }
    hits.sort_by(|a, b| {
        b.relevance_score
            .partial_cmp(&a.relevance_score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    hits.truncate(3);
    hits
}

/// Executes multiple anchored ambient prefetch queries concurrently and
/// publishes each non-empty `ContextItemsSurfaced` batch as soon as it lands.
async fn run_parallel_prefetches(
    connectors: Vec<Arc<dyn ContextConnector>>,
    guard: Arc<SpeechGuard>,
    bus: EventBus,
    ctx: SituationalContext,
    prefetches: Vec<(String, Vec<UtteranceId>)>,
) {
    let mut query_tasks = tokio::task::JoinSet::new();
    for (q, anchors) in prefetches {
        let connectors = connectors.clone();
        let guard = guard.clone();
        let ctx = ctx.clone();
        let bus = bus.clone();
        query_tasks.spawn(async move {
            let items = prefetch_topic_parallel(&connectors, &guard, &q, &ctx).await;
            if !items.is_empty() {
                bus.publish(MimirEvent::Brain(BrainEvent::ContextItemsSurfaced {
                    topic: q,
                    utterance_ids: anchors,
                    items,
                }));
            }
        });
    }
    while query_tasks.join_next().await.is_some() {}
}

#[cfg(test)]
mod llm_mock_tests;
