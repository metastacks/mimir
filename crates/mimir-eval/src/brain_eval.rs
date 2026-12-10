//! Dual-horizon Conversation State evaluation harness (`brain-watch`, `brain-sweep`,
//! `export-dialogue`) for benchmarking short-term topic + long-term theme inference
//! across strategies (heuristic, local Ollama SLM, hybrid System-1 embedding drift,
//! and cloud Gemini Flash) and sliding-window tuning grids (`SPEC-04`, `SPEC-12`).

use anyhow::{bail, Context, Result};
use mimir_actions::{PolicyGate, RecordingActionExecutor};
use mimir_brain::{
    verbatim_copy_ratio, EmbeddingProvider, GeminiLlmProvider, LlmRouter,
    LocalHeuristicLlmProvider, OllamaEmbeddingProvider, OllamaLlmProvider, SlidingWindowBrain,
};
use mimir_core::config::{ActionsConfig, BrainConfig, RuntimeBrainTuning};
use mimir_core::{
    AddressingClass, EventBus, LlmProvider, MimirStore, SituationalContext, ThemeStability,
    UtteranceId,
};
use mimir_guard::SpeechGuard;
use mimir_skills::{SkillRegistry, SkillRunner};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

/// One timestamped turn in a streaming dialogue evaluation fixture (`eval/dialogues/*.toml`).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DialogueTurn {
    /// Simulated timestamp in milliseconds from start of session.
    pub ts_ms: i64,
    /// Spoken text (sanitized through `SpeechGuard` before ingestion).
    pub text: String,
    /// Ground-truth overarching long-term theme active during this turn.
    pub expected_theme: String,
    /// Keywords/phrases expected in either `long_term_theme` or `long_term_anchors`.
    #[serde(default)]
    pub expected_theme_keywords: Vec<String>,
    /// Keywords/entities expected in `short_term_topic` / `short_term_entities`.
    #[serde(default)]
    pub expected_short_keywords: Vec<String>,
    /// True when this turn is a brief off-topic tangent/aside that should update
    /// short-term topic WITHOUT hijacking `long_term_theme`.
    #[serde(default)]
    pub is_tangent: bool,
    /// True on the first turn of a genuine overarching theme shift.
    #[serde(default)]
    pub theme_shift_here: bool,
}

/// Annotated multi-horizon streaming dialogue fixture.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DialogueFixture {
    pub id: String,
    pub description: String,
    pub turns: Vec<DialogueTurn>,
}

/// Strategy profile under evaluation.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BrainStrategySpec {
    /// Human-readable label (e.g. `"S0-heuristic"`, `"S2-ollama-llama3.2:3b"`, `"S3-hybrid-llama3.2:3b"`).
    pub name: String,
    /// `"heuristic" | "ollama" | "gemini"`
    pub llm_kind: String,
    /// Model name (e.g. `"llama3.2:3b"`, `"gemini-2.5-flash"`).
    pub model: String,
    /// Ollama HTTP endpoint (default `http://127.0.0.1:11434`).
    pub ollama_endpoint: String,
    /// Optional System-1 embedding model (e.g. `"qwen3-embedding:0.6b"`).
    pub embedding_model: Option<String>,
    /// Sliding window & dual-horizon tuning parameters.
    pub tuning: RuntimeBrainTuning,
}

impl BrainStrategySpec {
    pub fn from_name(
        strategy: &str,
        model_override: Option<&str>,
        embed_override: Option<&str>,
        tuning: RuntimeBrainTuning,
    ) -> Result<Self> {
        let endpoint = std::env::var("OLLAMA_ENDPOINT")
            .unwrap_or_else(|_| "http://127.0.0.1:11434".to_string());
        match strategy {
            "S0" | "S0-heuristic" | "heuristic" => Ok(Self {
                name: "S0-heuristic".to_string(),
                llm_kind: "heuristic".to_string(),
                model: "local-heuristic".to_string(),
                ollama_endpoint: endpoint,
                embedding_model: None,
                tuning,
            }),
            "S1" | "S1-embed-heuristic" | "embed-heuristic" => {
                let emb = embed_override.unwrap_or("qwen3-embedding:0.6b").to_string();
                Ok(Self {
                    name: format!("S1-embed-heuristic({emb})"),
                    llm_kind: "heuristic".to_string(),
                    model: "local-heuristic".to_string(),
                    ollama_endpoint: endpoint,
                    embedding_model: Some(emb),
                    tuning,
                })
            }
            "S2" | "S2-ollama" | "ollama" => {
                let model = model_override.unwrap_or("llama3.2:3b").to_string();
                Ok(Self {
                    name: format!("S2-ollama({model})"),
                    llm_kind: "ollama".to_string(),
                    model,
                    ollama_endpoint: endpoint,
                    embedding_model: None,
                    tuning,
                })
            }
            "S3" | "S3-hybrid" | "hybrid" => {
                let model = model_override.unwrap_or("llama3.2:3b").to_string();
                let emb = embed_override.unwrap_or("qwen3-embedding:0.6b").to_string();
                Ok(Self {
                    name: format!("S3-hybrid({model}+{emb})"),
                    llm_kind: "ollama".to_string(),
                    model,
                    ollama_endpoint: endpoint,
                    embedding_model: Some(emb),
                    tuning,
                })
            }
            "S4" | "S4-gemini" | "gemini" => {
                let model = model_override.unwrap_or("gemini-2.5-flash").to_string();
                let emb = embed_override.map(str::to_string);
                let suffix = emb
                    .as_deref()
                    .map(|e| format!("+{e}"))
                    .unwrap_or_default();
                Ok(Self {
                    name: format!("S4-gemini({model}{suffix})"),
                    llm_kind: "gemini".to_string(),
                    model,
                    ollama_endpoint: endpoint,
                    embedding_model: emb,
                    tuning,
                })
            }
            other => bail!(
                "unknown strategy '{other}' (expected S0-heuristic | S1-embed-heuristic | S2-ollama | S3-hybrid | S4-gemini)"
            ),
        }
    }
}

/// Snapshot emitted after every turn so you can watch the stream of iterations.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TurnTrace {
    pub turn_idx: usize,
    pub ts_ms: i64,
    pub utterance: String,
    pub expected_theme: String,
    pub is_tangent: bool,
    pub theme_shift_here: bool,
    pub short_term_topic: String,
    pub long_term_theme: String,
    pub theme_stability: String,
    pub conversation_intent: String,
    pub key_insight: String,
    pub long_term_anchors: Vec<String>,
    pub theme_similarity_pct: Option<u8>,
    pub active_provider: String,
    pub theme_changed: bool,
    pub theme_matched_expected: bool,
    pub short_keyword_hit: bool,
    pub verbatim_copy_ratio: f32,
    pub pass_latency_ms: u64,
    pub hot_window_len: usize,
    pub prompt_tokens_est: usize,
    pub total_llm_calls: u64,
}

/// Coupled scorecard for a single `(dialogue, strategy)` run.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BrainEvalScorecard {
    pub dialogue_id: String,
    pub strategy: String,
    pub turns: usize,
    pub llm_calls: u64,
    pub fallback_calls: u64,
    /// Fraction of annotated tangents where `long_term_theme` stayed on the overarching theme.
    pub tangent_immunity_rate: f64,
    /// Fraction of non-tangent turns where `long_term_theme` matched ground-truth theme keywords.
    pub theme_accuracy_rate: f64,
    /// WindowDiff (`k = 2`) over predicted vs true long-term theme shift boundaries (lower is better).
    pub theme_window_diff: f64,
    /// Mean turns after a true shift before `long_term_theme` reflects the new theme.
    pub theme_shift_latency_turns: f64,
    /// Fraction of annotated turns where short-term topic/entities captured expected short keywords.
    pub short_term_recall: f64,
    /// Mean contiguous 3-gram verbatim copy ratio of `short_term_topic` / `key_insight` vs raw transcript (lower = better abstraction).
    pub mean_verbatim_copy_ratio: f64,
    pub p50_latency_ms: u64,
    pub p95_latency_ms: u64,
    /// Composite score (0..100) balancing accuracy, tangent immunity, boundary sharpness, and non-verbatim abstraction.
    pub composite_score: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BrainRunResult {
    pub scorecard: BrainEvalScorecard,
    pub tuning: RuntimeBrainTuning,
    pub trace: Vec<TurnTrace>,
}

pub fn load_dialogue_fixture(path: &Path) -> Result<DialogueFixture> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("reading dialogue fixture {}", path.display()))?;
    toml::from_str(&raw).with_context(|| format!("parsing dialogue fixture {}", path.display()))
}

pub fn load_all_dialogue_fixtures(dir: &Path) -> Result<Vec<DialogueFixture>> {
    let mut paths: Vec<PathBuf> = std::fs::read_dir(dir)
        .with_context(|| format!("reading dialogues dir {}", dir.display()))?
        .filter_map(|e| e.ok().map(|x| x.path()))
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("toml"))
        .collect();
    paths.sort();
    if paths.is_empty() {
        bail!("no *.toml dialogue fixtures found in {}", dir.display());
    }
    paths.iter().map(|p| load_dialogue_fixture(p)).collect()
}

fn contains_any_keyword(haystack: &str, keywords: &[String]) -> bool {
    if keywords.is_empty() {
        return true;
    }
    let lower = haystack.to_ascii_lowercase();
    keywords
        .iter()
        .any(|kw| !kw.trim().is_empty() && lower.contains(&kw.trim().to_ascii_lowercase()))
}

/// Standard `WindowDiff` metric (`Pevzner & Hearst`) over binary boundary arrays
/// (`0.0` = perfect boundary alignment, `1.0` = maximal error).
pub fn window_diff(reference_shifts: &[bool], predicted_shifts: &[bool], k: usize) -> f64 {
    let n = reference_shifts.len().min(predicted_shifts.len());
    let k = k.max(1);
    if n <= k {
        return 0.0;
    }
    let mut mismatches = 0usize;
    let windows = n - k;
    for i in 0..windows {
        let r: usize = reference_shifts[i + 1..=i + k].iter().filter(|&&b| b).count();
        let p: usize = predicted_shifts[i + 1..=i + k].iter().filter(|&&b| b).count();
        if r != p {
            mismatches += 1;
        }
    }
    (mismatches as f64 / windows as f64 * 10_000.0).round() / 10_000.0
}

fn percentile_u64(sorted: &[u64], pct: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let idx = (((sorted.len() - 1) as f64) * pct).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

/// Executes one dialogue fixture turn-by-turn through the production `SlidingWindowBrain`.
pub async fn run_dialogue_eval(
    fixture: &DialogueFixture,
    spec: &BrainStrategySpec,
    print_live: bool,
) -> Result<BrainRunResult> {
    let store = MimirStore::open_in_memory()?;
    let bus = EventBus::new(1024);
    let guard = Arc::new(SpeechGuard::default());
    let registry = Arc::new(SkillRegistry::new());
    let gate = Arc::new(PolicyGate::new(
        ActionsConfig::default(),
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

    let primary: Arc<dyn LlmProvider> = match spec.llm_kind.as_str() {
        "ollama" => Arc::new(
            OllamaLlmProvider::new(spec.ollama_endpoint.clone(), spec.model.clone())
                .with_json_schema(OllamaLlmProvider::ambient_state_json_schema()),
        ),
        "gemini" => Arc::new(GeminiLlmProvider::new(spec.model.clone())),
        _ => Arc::new(LocalHeuristicLlmProvider),
    };
    let router = Arc::new(LlmRouter::with_fallback(
        primary.clone(),
        primary,
        Arc::new(LocalHeuristicLlmProvider),
    ));

    let mut cfg = BrainConfig::default();
    let clean = spec.tuning.sanitized();
    cfg.max_hot_window_utterances = clean.hot_window_max_utterances;
    cfg.hot_window_max_age_secs = clean.hot_window_max_age_secs;
    cfg.max_context_tokens = clean.max_context_tokens;
    cfg.recent_episode_summaries_max = clean.recent_episode_summaries_max;
    cfg.batch_quiet_window_ms = clean.batch_quiet_window_ms;
    cfg.batch_word_threshold = clean.batch_word_threshold;
    cfg.batch_max_staleness_ms = clean.batch_max_staleness_ms;
    cfg.block_coalesce_window_ms = clean.block_coalesce_window_ms;
    cfg.adhd_reel_min_update_interval_ms = clean.adhd_reel_min_update_interval_ms;
    cfg.prefetch_cooldown_secs = clean.prefetch_cooldown_secs;
    cfg.long_term_theme_min_dwell_secs = clean.long_term_theme_min_dwell_secs;
    cfg.long_term_theme_confirmations = clean.long_term_theme_confirmations;
    cfg.embedding_drift_threshold_pct = clean.embedding_drift_threshold_pct;

    let mut brain = SlidingWindowBrain::new(
        cfg,
        router.clone(),
        runner,
        Vec::new(),
        guard.clone(),
        bus.clone(),
    )
    .with_store(store);
    if let Some(ref emb_model) = spec.embedding_model {
        let embedder: Arc<dyn EmbeddingProvider> = Arc::new(OllamaEmbeddingProvider::new(
            spec.ollama_endpoint.clone(),
            emb_model.clone(),
        ));
        brain = brain.with_embedder(embedder);
    }

    let ctx = SituationalContext::default();
    let mut trace: Vec<TurnTrace> = Vec::with_capacity(fixture.turns.len());
    let mut prev_theme = String::new();
    let mut latencies_ms: Vec<u64> = Vec::new();
    let mut recent_raw_texts: Vec<String> = Vec::new();

    if print_live {
        println!(
            "\n=== brain-watch: {} | strategy={} ===",
            fixture.id, spec.name
        );
        println!(
            "    tuning: hot_utts={} age={}s eps={} quiet={}ms words={} dwell={}s conf={} drift={}%",
            clean.hot_window_max_utterances,
            clean.hot_window_max_age_secs,
            clean.recent_episode_summaries_max,
            clean.batch_quiet_window_ms,
            clean.batch_word_threshold,
            clean.long_term_theme_min_dwell_secs,
            clean.long_term_theme_confirmations,
            clean.embedding_drift_threshold_pct
        );
    }

    for (idx, turn) in fixture.turns.iter().enumerate() {
        let guarded = guard.sanitize_outbound(&turn.text);
        let calls_before = router.total_calls();
        let t0 = Instant::now();

        brain
            .ingest_utterance(
                UtteranceId::new(),
                guarded,
                false,
                AddressingClass::SoloSpeech,
                70,
                &ctx,
                &[],
                turn.ts_ms,
            )
            .await?;

        // Simulate quiet-pause flush when the gap to the next turn (or end of stream)
        // meets or exceeds `batch_quiet_window_ms`, just like `mimird`'s product tick.
        let next_ts = fixture
            .turns
            .get(idx + 1)
            .map(|t| t.ts_ms)
            .unwrap_or(turn.ts_ms + clean.batch_quiet_window_ms as i64 + 1_000);
        let gap_ms = (next_ts - turn.ts_ms).max(0) as u64;
        if gap_ms >= clean.batch_quiet_window_ms {
            let tick_at = turn.ts_ms + clean.batch_quiet_window_ms as i64;
            let _ = brain.on_quiet_tick(&ctx, &[], tick_at).await?;
        }

        let elapsed_ms = t0.elapsed().as_millis() as u64;
        let calls_after = router.total_calls();
        if calls_after > calls_before {
            latencies_ms.push(elapsed_ms);
        }

        recent_raw_texts.push(turn.text.clone());
        if recent_raw_texts.len() > 4 {
            recent_raw_texts.remove(0);
        }
        let src_refs: Vec<&str> = recent_raw_texts.iter().map(String::as_str).collect();

        let cs = brain.current_conversation_state();
        let theme_changed =
            cs.theme_stability != ThemeStability::Idle && !prev_theme.is_empty() && cs.long_term_theme != prev_theme;
        if cs.theme_stability != ThemeStability::Idle {
            prev_theme = cs.long_term_theme.clone();
        }

        let theme_haystack = format!(
            "{} {} {}",
            cs.long_term_theme,
            cs.long_term_anchors.join(" "),
            cs.key_insight
        );
        let expected_theme_kws: Vec<String> = if !turn.expected_theme_keywords.is_empty() {
            turn.expected_theme_keywords.clone()
        } else {
            turn.expected_theme
                .split_whitespace()
                .filter(|w| w.len() >= 4)
                .map(str::to_string)
                .collect()
        };
        let theme_matched = cs.theme_stability != ThemeStability::Idle
            && contains_any_keyword(&theme_haystack, &expected_theme_kws);

        let short_haystack = format!(
            "{} {} {}",
            cs.short_term_topic,
            cs.short_term_entities.join(" "),
            cs.key_insight
        );
        let short_hit = contains_any_keyword(&short_haystack, &turn.expected_short_keywords);

        let eval_summary = if !cs.key_insight.is_empty() {
            format!("{} {}", cs.short_term_topic, cs.key_insight)
        } else {
            cs.short_term_topic.clone()
        };
        let copy_ratio = verbatim_copy_ratio(&eval_summary, &src_refs);

        let stab_str = format!("{:?}", cs.theme_stability);
        let row = TurnTrace {
            turn_idx: idx + 1,
            ts_ms: turn.ts_ms,
            utterance: turn.text.clone(),
            expected_theme: turn.expected_theme.clone(),
            is_tangent: turn.is_tangent,
            theme_shift_here: turn.theme_shift_here,
            short_term_topic: cs.short_term_topic.clone(),
            long_term_theme: cs.long_term_theme.clone(),
            theme_stability: stab_str.clone(),
            conversation_intent: cs.conversation_intent.clone(),
            key_insight: cs.key_insight.clone(),
            long_term_anchors: cs.long_term_anchors.clone(),
            theme_similarity_pct: cs.theme_similarity_pct,
            active_provider: cs.active_provider.clone(),
            theme_changed,
            theme_matched_expected: theme_matched,
            short_keyword_hit: short_hit,
            verbatim_copy_ratio: copy_ratio,
            pass_latency_ms: elapsed_ms,
            hot_window_len: brain.hot_window_len(),
            prompt_tokens_est: brain.last_prompt_token_estimate(),
            total_llm_calls: calls_after,
        };

        if print_live {
            let tag = if turn.is_tangent {
                "[TANGENT]"
            } else if turn.theme_shift_here {
                "[SHIFT!] "
            } else {
                "         "
            };
            let sim_str = row
                .theme_similarity_pct
                .map(|p| format!("sim={p:2}%"))
                .unwrap_or_else(|| "sim= --".to_string());
            println!(
                "  #{:02} {:>5.1}s {} \"{}\"",
                row.turn_idx,
                row.ts_ms as f64 / 1000.0,
                tag,
                row.utterance
            );
            println!(
                "      🏛 THEME: {:<38} [{:<8}] {} | match={}",
                row.long_term_theme,
                row.theme_stability,
                sim_str,
                if row.theme_matched_expected { "✓" } else { "✗" }
            );
            println!(
                "      🧭 NOW  : {:<38} (intent={} copy={:.2} {}ms via {})",
                row.short_term_topic,
                if row.conversation_intent.is_empty() { "-" } else { &row.conversation_intent },
                row.verbatim_copy_ratio,
                row.pass_latency_ms,
                if row.active_provider.is_empty() { "-" } else { &row.active_provider }
            );
            if !row.key_insight.is_empty() {
                println!("      ✦ INSIGHT: {}", row.key_insight);
            }
        }

        trace.push(row);
    }

    // Compute coupled metrics.
    let tangent_turns: Vec<&TurnTrace> = trace.iter().filter(|t| t.is_tangent).collect();
    let tangent_immunity = if tangent_turns.is_empty() {
        1.0
    } else {
        let held = tangent_turns
            .iter()
            .filter(|t| t.theme_matched_expected && !t.theme_changed)
            .count();
        held as f64 / tangent_turns.len() as f64
    };

    let non_tangent: Vec<&TurnTrace> = trace.iter().filter(|t| !t.is_tangent).collect();
    let theme_accuracy = if non_tangent.is_empty() {
        0.0
    } else {
        let ok = non_tangent.iter().filter(|t| t.theme_matched_expected).count();
        ok as f64 / non_tangent.len() as f64
    };

    let ref_shifts: Vec<bool> = trace.iter().map(|t| t.theme_shift_here).collect();
    let pred_shifts: Vec<bool> = trace.iter().map(|t| t.theme_changed).collect();
    let wd = window_diff(&ref_shifts, &pred_shifts, 2);

    // Theme shift latency: for each true shift turn, how many turns until theme matches new expected theme.
    let mut shift_latencies: Vec<f64> = Vec::new();
    for (i, t) in trace.iter().enumerate() {
        if t.theme_shift_here {
            let mut found = None;
            for (offset, later) in trace[i..].iter().enumerate() {
                if later.expected_theme != t.expected_theme {
                    break;
                }
                if later.theme_matched_expected {
                    found = Some(offset as f64);
                    break;
                }
            }
            shift_latencies.push(found.unwrap_or(6.0));
        }
    }
    let mean_shift_latency = if shift_latencies.is_empty() {
        0.0
    } else {
        shift_latencies.iter().sum::<f64>() / shift_latencies.len() as f64
    };

    let short_recall = if trace.is_empty() {
        0.0
    } else {
        trace.iter().filter(|t| t.short_keyword_hit).count() as f64 / trace.len() as f64
    };

    let mean_copy = if trace.is_empty() {
        0.0
    } else {
        trace.iter().map(|t| f64::from(t.verbatim_copy_ratio)).sum::<f64>() / trace.len() as f64
    };

    latencies_ms.sort_unstable();
    let p50 = percentile_u64(&latencies_ms, 0.50);
    let p95 = percentile_u64(&latencies_ms, 0.95);

    // Composite 0..100 score: rewards theme accuracy (30), tangent immunity (25),
    // short-term recall (20), non-verbatim abstraction (15), boundary WindowDiff (10).
    let composite = (theme_accuracy * 30.0
        + tangent_immunity * 25.0
        + short_recall * 20.0
        + (1.0 - mean_copy).clamp(0.0, 1.0) * 15.0
        + (1.0 - wd).clamp(0.0, 1.0) * 10.0)
        .clamp(0.0, 100.0);

    let round4 = |x: f64| (x * 10_000.0).round() / 10_000.0;
    let scorecard = BrainEvalScorecard {
        dialogue_id: fixture.id.clone(),
        strategy: spec.name.clone(),
        turns: trace.len(),
        llm_calls: router.total_calls(),
        fallback_calls: router.fallback_calls.load(std::sync::atomic::Ordering::Relaxed),
        tangent_immunity_rate: round4(tangent_immunity),
        theme_accuracy_rate: round4(theme_accuracy),
        theme_window_diff: round4(wd),
        theme_shift_latency_turns: round4(mean_shift_latency),
        short_term_recall: round4(short_recall),
        mean_verbatim_copy_ratio: round4(mean_copy),
        p50_latency_ms: p50,
        p95_latency_ms: p95,
        composite_score: (composite * 100.0).round() / 100.0,
    };

    if print_live {
        println!(
            "==> Scorecard [{}]: composite={:.1}/100 | theme_acc={:.2} | tangent_imm={:.2} | WD={:.3} | shift_lat={:.1}t | short_rec={:.2} | copy={:.2} | p50={}ms p95={}ms calls={} (fb={})",
            scorecard.strategy,
            scorecard.composite_score,
            scorecard.theme_accuracy_rate,
            scorecard.tangent_immunity_rate,
            scorecard.theme_window_diff,
            scorecard.theme_shift_latency_turns,
            scorecard.short_term_recall,
            scorecard.mean_verbatim_copy_ratio,
            scorecard.p50_latency_ms,
            scorecard.p95_latency_ms,
            scorecard.llm_calls,
            scorecard.fallback_calls
        );
    }

    Ok(BrainRunResult {
        scorecard,
        tuning: clean,
        trace,
    })
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Renders a self-contained dark-mode HTML comparison report showing the ranked
/// leaderboard and turn-by-turn dual-horizon evolution across runs.
pub fn render_html_report(results: &[BrainRunResult]) -> String {
    let mut html = String::with_capacity(16_384);
    html.push_str(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8"/>
<title>Mimir Dual-Horizon Conversation State Benchmark</title>
<style>
  body { font-family: -apple-system, BlinkMacSystemFont, 'SF Pro Text', sans-serif; background: #0f172a; color: #e2e8f0; margin: 24px; line-height: 1.45; }
  h1, h2 { color: #f8fafc; margin-bottom: 8px; }
  table { width: 100%; border-collapse: collapse; margin: 14px 0 28px; font-size: 13px; }
  th, td { border: 1px solid #334155; padding: 8px 10px; text-align: left; vertical-align: top; }
  th { background: #1e293b; color: #94a3b8; font-weight: 600; }
  tr:nth-child(even) { background: rgba(30,41,59,0.45); }
  .pill { display: inline-block; padding: 2px 7px; border-radius: 999px; font-size: 11px; font-family: ui-monospace, monospace; }
  .ok { background: rgba(16,185,129,0.2); color: #6ee7b7; }
  .warn { background: rgba(245,158,11,0.2); color: #fcd34d; }
  .bad { background: rgba(239,68,68,0.2); color: #fca5a5; }
  .theme { color: #ddd6fe; font-weight: 600; }
  .now { color: #f8fafc; }
  .insight { color: #7dd3fc; font-size: 12px; }
  .mono { font-family: ui-monospace, SFMono-Regular, Menlo, monospace; font-size: 12px; }
</style>
</head>
<body>
<h1>Mimir Dual-Horizon Conversation State Eval Report</h1>
<h2>Ranked Leaderboard</h2>
<table>
<thead><tr>
  <th>Dialogue</th><th>Strategy</th><th>Composite</th><th>Theme Acc</th><th>Tangent Imm</th>
  <th>WindowDiff</th><th>Shift Lat</th><th>Short Recall</th><th>Copy Ratio</th><th>p50 / p95</th><th>Calls (FB)</th>
</tr></thead><tbody>
"#,
    );

    let mut ranked: Vec<&BrainRunResult> = results.iter().collect();
    ranked.sort_by(|a, b| {
        b.scorecard
            .composite_score
            .partial_cmp(&a.scorecard.composite_score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    for r in &ranked {
        let s = &r.scorecard;
        let score_cls = if s.composite_score >= 80.0 {
            "ok"
        } else if s.composite_score >= 60.0 {
            "warn"
        } else {
            "bad"
        };
        html.push_str(&format!(
            "<tr><td>{}</td><td class='mono'>{}</td><td><span class='pill {score_cls}'>{:.1}</span></td>\
             <td>{:.0}%</td><td>{:.0}%</td><td>{:.3}</td><td>{:.1}t</td><td>{:.0}%</td>\
             <td>{:.2}</td><td class='mono'>{} / {} ms</td><td class='mono'>{} ({})</td></tr>\n",
            html_escape(&s.dialogue_id),
            html_escape(&s.strategy),
            s.composite_score,
            s.theme_accuracy_rate * 100.0,
            s.tangent_immunity_rate * 100.0,
            s.theme_window_diff,
            s.theme_shift_latency_turns,
            s.short_term_recall * 100.0,
            s.mean_verbatim_copy_ratio,
            s.p50_latency_ms,
            s.p95_latency_ms,
            s.llm_calls,
            s.fallback_calls
        ));
    }
    html.push_str("</tbody></table>\n");

    for r in results {
        html.push_str(&format!(
            "<h2>Stream Trace: {} &mdash; <span class='mono'>{}</span></h2>\n\
             <table><thead><tr><th>#</th><th>Utterance</th><th>🏛 Long-Term Theme</th><th>🧭 Short-Term &amp; Insight</th><th>Signals</th></tr></thead><tbody>\n",
            html_escape(&r.scorecard.dialogue_id),
            html_escape(&r.scorecard.strategy),
        ));
        for t in &r.trace {
            let tag = if t.is_tangent {
                "<span class='pill warn'>TANGENT</span> "
            } else if t.theme_shift_here {
                "<span class='pill ok'>SHIFT</span> "
            } else {
                ""
            };
            let match_pill = if t.theme_matched_expected {
                "<span class='pill ok'>✓</span>"
            } else {
                "<span class='pill bad'>✗</span>"
            };
            let sim_str = t
                .theme_similarity_pct
                .map(|p| format!("sim {p}%"))
                .unwrap_or_else(|| "sim --".to_string());
            html.push_str(&format!(
                "<tr><td class='mono'>#{:02}<br/>{:.1}s</td>\
                 <td>{tag}{}<br/><span class='mono' style='color:#64748b'>expected: {}</span></td>\
                 <td><span class='theme'>{}</span> {}<br/><span class='pill'>{}</span> <span class='mono'>{}</span></td>\
                 <td><span class='now'>{}</span><br/><span class='insight'>{}</span></td>\
                 <td class='mono'>copy {:.2}<br/>{} ms<br/>{}</td></tr>\n",
                t.turn_idx,
                t.ts_ms as f64 / 1000.0,
                html_escape(&t.utterance),
                html_escape(&t.expected_theme),
                html_escape(&t.long_term_theme),
                match_pill,
                html_escape(&t.theme_stability),
                sim_str,
                html_escape(&t.short_term_topic),
                html_escape(&t.key_insight),
                t.verbatim_copy_ratio,
                t.pass_latency_ms,
                html_escape(&t.active_provider),
            ));
        }
        html.push_str("</tbody></table>\n");
    }

    html.push_str("</body></html>\n");
    html
}

/// Exports recent guarded utterances from a local `mimir.db` SQLite database
/// into an editable `DialogueFixture` TOML file (double-sanitized through
/// `SpeechGuard` so secrets can never enter eval fixtures).
pub fn export_dialogue_from_db(db_path: &Path, limit: usize, out_path: &Path) -> Result<usize> {
    let store = MimirStore::open(db_path)
        .with_context(|| format!("opening SQLite store {}", db_path.display()))?;
    let rows = store.recent_utterances(limit.max(1))?;
    let guard = SpeechGuard::default();
    let base_ts = rows.first().map(|r| r.started_at_ms).unwrap_or(0);
    let mut turns = Vec::with_capacity(rows.len());
    for row in rows {
        let safe = guard.sanitize_outbound(row.guarded_text.as_str());
        let text = safe.as_str().trim().to_string();
        if text.is_empty() {
            continue;
        }
        turns.push(DialogueTurn {
            ts_ms: (row.started_at_ms - base_ts).max(0),
            text,
            expected_theme: "TODO: annotate overarching theme".to_string(),
            expected_theme_keywords: Vec::new(),
            expected_short_keywords: Vec::new(),
            is_tangent: false,
            theme_shift_here: false,
        });
    }
    let fixture = DialogueFixture {
        id: "exported_session".to_string(),
        description: format!("Sanitized session exported from {}", db_path.display()),
        turns,
    };
    if let Some(parent) = out_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let toml_text = toml::to_string_pretty(&fixture)?;
    std::fs::write(out_path, toml_text)?;
    Ok(fixture.turns.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_diff_zero_on_exact_match_and_nonzero_on_missed_shift() {
        let r = vec![false, false, false, true, false, false, false];
        assert_eq!(window_diff(&r, &r, 2), 0.0);
        let missed = vec![false; r.len()];
        assert!(window_diff(&r, &missed, 2) > 0.0);
    }

    #[tokio::test]
    async fn heuristic_baseline_replays_all_dialogue_fixtures_cleanly() {
        let root = crate::find_repo_root().expect("repo root");
        let dir = root.join("eval/dialogues");
        if !dir.is_dir() {
            return;
        }
        let fixtures = load_all_dialogue_fixtures(&dir).expect("load dialogue fixtures");
        assert!(!fixtures.is_empty());
        let spec = BrainStrategySpec::from_name(
            "S0-heuristic",
            None,
            None,
            RuntimeBrainTuning {
                batch_word_threshold: 4,
                ..Default::default()
            },
        )
        .unwrap();
        for f in &fixtures {
            let res = run_dialogue_eval(f, &spec, false).await.unwrap();
            assert_eq!(res.trace.len(), f.turns.len());
            assert!(res.scorecard.composite_score >= 0.0);
        }
    }
}
