//! `mimir-skills`: Progressive-disclosure Claude-compatible `SKILL.md` registry,
//! high-level verbal skill execution (`"Mimir, show me..."` -> Google Search),
//! the parallel read-only `meeting-context-scout` sub-agent fan-out, and the
//! guarded `"Mimir, remember..."` -> `slmrs` voice-note skill
//! (`SPEC-10`, `ADR-007`, `AC-028`, `AC-030`).

use anyhow::{Context, Result};
use mimir_actions::PolicyGate;
use mimir_core::{
    ActionOrigin, ActionOutcome, ActionRequest, BrainEvent, ContextConnector, ContextItem,
    ContextQuery, EventBus, EventId, GuardedText, MimirEvent, OpenTarget, PermissionTier,
    RetrievalMode, SkillEvent, SkillExecutionMode, SkillSummary, TriggerKind, UtteranceId,
};
use mimir_guard::SpeechGuard;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::process::Command;
use tokio::task::JoinSet;

/// Default per-connector timeout budget for parallel skill fan-outs (`REQ-SKL-06`).
/// Because the fan-out is concurrent, this keeps the whole scout well inside the
/// 8-second sub-agent ceiling (`SPEC-10` §6).
const DEFAULT_CONNECTOR_TIMEOUT_MS: u64 = 2_500;

/// Hard kill-on-timeout budget for the external `slmrs remember` invocation (`REQ-SKL-07`).
const SLMRS_REMEMBER_TIMEOUT_MS: u64 = 3_000;

/// Fixed `--tags` value stamping every Mimir voice-note saved through `slmrs`.
const SLMRS_VOICE_NOTE_TAGS: &str = "source:mimir,type:voice-note";

/// `DeniedByPolicy` reason used when a remember request carries redacted secrets.
const REMEMBER_REDACTED_REFUSAL: &str =
    "Note text contains redacted secret material (SPEC-11); refusing to persist to slmrs";

#[derive(Clone, Debug)]
struct SkillRecord {
    summary: SkillSummary,
    allowed_tools: Vec<String>,
    source_path: Option<PathBuf>,
    inline_markdown: Option<String>,
}

/// Hydrated skill loaded ONLY when matched or explicitly invoked (`REQ-SKL-01`, `AC-030`).
#[derive(Clone, Debug)]
pub struct HydratedSkill {
    pub summary: SkillSummary,
    pub allowed_tools: Vec<String>,
    pub instructions_markdown: String,
}

pub struct SkillRegistry {
    skills: RwLock<HashMap<String, SkillRecord>>,
    hydration_count: std::sync::atomic::AtomicUsize,
}

impl Default for SkillRegistry {
    fn default() -> Self {
        let reg = Self {
            skills: RwLock::new(HashMap::new()),
            hydration_count: std::sync::atomic::AtomicUsize::new(0),
        };
        reg.register_builtin_mvp_skills();
        reg
    }
}

impl SkillRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register_builtin_mvp_skills(&self) {
        let builtins = [
            (
                SkillSummary {
                    id: "show-me-web-search".to_string(),
                    name: "show-me-web-search".to_string(),
                    description: "Opens local browser to Google Search results when asked 'show me', 'look up', or 'google' a topic.".to_string(),
                    voice_triggers: vec![
                        "show me {query}".to_string(),
                        "search for {query}".to_string(),
                        "look up {query}".to_string(),
                        "google {query}".to_string(),
                        "search google for {query}".to_string(),
                        "pull up search results for {query}".to_string(),
                    ],
                    execution_mode: SkillExecutionMode::FastAction,
                    permission_tier: PermissionTier::Tier1LocalOpen,
                },
                vec!["builtin:open_url".to_string()],
                "# Show Me Web Search\nOpen `https://www.google.com/search?q=<encoded>` in browser.",
            ),
            (
                SkillSummary {
                    id: "open-workspace-or-note".to_string(),
                    name: "open-workspace-or-note".to_string(),
                    description: "Finds and opens a Google Sheet, Doc, Gmail thread, or Obsidian note.".to_string(),
                    voice_triggers: vec![
                        "open {query}".to_string(),
                        "pull up {query}".to_string(),
                        "bring up {query}".to_string(),
                    ],
                    execution_mode: SkillExecutionMode::FastAction,
                    permission_tier: PermissionTier::Tier1LocalOpen,
                },
                vec![
                    "connector:google-workspace".to_string(),
                    "connector:obsidian".to_string(),
                    "connector:granola".to_string(),
                    "builtin:open_url".to_string(),
                    "builtin:open_file".to_string(),
                ],
                "# Open Workspace or Note\nSearch connectors and open unambiguous match or prompt picker.",
            ),
            (
                SkillSummary {
                    id: "meeting-context-scout".to_string(),
                    name: "meeting-context-scout".to_string(),
                    description: "Retrieves and summarizes context across Google Workspace, Granola, Obsidian, and slmrs.".to_string(),
                    voice_triggers: vec![
                        "what context do we have on {query}".to_string(),
                        "catch me up on {query}".to_string(),
                        "check my notes on {query}".to_string(),
                    ],
                    execution_mode: SkillExecutionMode::SpecializedAgent,
                    permission_tier: PermissionTier::Tier0Read,
                },
                vec![
                    "connector:google-workspace".to_string(),
                    "connector:granola".to_string(),
                    "connector:obsidian".to_string(),
                    "connector:slmrs".to_string(),
                ],
                "# Meeting Context Scout\nFan out across read-only connectors and return top 1-3 items.",
            ),
            (
                SkillSummary {
                    id: "remember-note".to_string(),
                    name: "remember-note".to_string(),
                    description: "Saves a guarded note to slmrs persistent memory when asked 'Mimir, remember ...' or 'save a note that ...'.".to_string(),
                    voice_triggers: vec![
                        "remember that {query}".to_string(),
                        "remember {query}".to_string(),
                        "save a note that {query}".to_string(),
                        "save a note {query}".to_string(),
                        "make a note that {query}".to_string(),
                    ],
                    execution_mode: SkillExecutionMode::FastAction,
                    permission_tier: PermissionTier::Tier1LocalOpen,
                },
                vec!["connector:slmrs".to_string()],
                "# Remember Note\nPersist the guarded note text via `slmrs remember <note> --tags source:mimir,type:voice-note` (fixed argv, zero shell). NEVER persist redacted secret material.",
            ),
        ];

        let mut map = self.skills.write().expect("skills lock");
        for (summary, allowed_tools, md) in builtins {
            map.insert(
                summary.id.clone(),
                SkillRecord {
                    summary,
                    allowed_tools,
                    source_path: None,
                    inline_markdown: Some(md.to_string()),
                },
            );
        }
    }

    /// Scans a directory containing `<skill-name>/SKILL.md` files (`REQ-SKL-01`).
    /// Only compact frontmatter metadata is stored in memory; Markdown body stays on disk until hydrated!
    pub fn load_skills_dir(&self, dir: &Path, external_suggest_only: bool) -> Result<usize> {
        if !dir.exists() {
            return Ok(0);
        }
        let mut loaded = 0usize;
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let skill_md = entry.path().join("SKILL.md");
            if !skill_md.is_file() {
                continue;
            }
            if let Ok(rec) = parse_skill_md_header_only(&skill_md, external_suggest_only) {
                self.skills
                    .write()
                    .expect("skills lock")
                    .insert(rec.summary.id.clone(), rec);
                loaded += 1;
            }
        }
        Ok(loaded)
    }

    /// Returns ONLY compact summaries for the ambient sliding window (`AC-030`).
    pub fn compact_catalog(&self) -> Vec<SkillSummary> {
        let mut out: Vec<SkillSummary> = self
            .skills
            .read()
            .expect("skills lock")
            .values()
            .map(|r| r.summary.clone())
            .collect();
        out.sort_by(|a, b| a.id.cmp(&b.id));
        out
    }

    pub fn hydration_count(&self) -> usize {
        self.hydration_count
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Lazy-hydrates the full `SKILL.md` body ONLY when matched (`AC-030`).
    pub fn hydrate(&self, skill_id: &str) -> Result<Option<HydratedSkill>> {
        let rec = self
            .skills
            .read()
            .expect("skills lock")
            .get(skill_id)
            .cloned();
        let Some(rec) = rec else {
            return Ok(None);
        };
        self.hydration_count
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let md = if let Some(path) = &rec.source_path {
            let raw = std::fs::read_to_string(path)
                .with_context(|| format!("hydrating SKILL.md at {}", path.display()))?;
            split_frontmatter(&raw).1.to_string()
        } else {
            rec.inline_markdown.unwrap_or_default()
        };
        Ok(Some(HydratedSkill {
            summary: rec.summary,
            allowed_tools: rec.allowed_tools,
            instructions_markdown: md,
        }))
    }
}

fn parse_skill_md_header_only(path: &Path, force_suggest_only: bool) -> Result<SkillRecord> {
    let raw = std::fs::read_to_string(path)?;
    let (fm, _body) = split_frontmatter(&raw);
    let mut name = path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|s| s.to_str())
        .unwrap_or("skill")
        .to_string();
    let mut description = String::new();
    let mut voice_triggers = Vec::new();
    let mut allowed_tools = Vec::new();
    let mut exec_mode = if force_suggest_only {
        SkillExecutionMode::SuggestOnly
    } else {
        SkillExecutionMode::SpecializedAgent
    };
    let mut perm_tier = PermissionTier::Tier0Read;

    let mut in_voice_triggers = false;
    let mut in_allowed_tools = false;
    for line in fm.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("name:") {
            name = rest.trim().trim_matches('"').trim_matches('\'').to_string();
            in_voice_triggers = false;
            in_allowed_tools = false;
        } else if let Some(rest) = trimmed.strip_prefix("description:") {
            description = rest
                .trim()
                .trim_matches('"')
                .trim_matches('\'')
                .chars()
                .take(180)
                .collect();
            in_voice_triggers = false;
            in_allowed_tools = false;
        } else if let Some(rest) = trimmed.strip_prefix("execution_mode:") {
            if !force_suggest_only {
                let v = rest.split('#').next().unwrap_or("").trim().trim_matches('"');
                exec_mode = match v {
                    "fast_action" => SkillExecutionMode::FastAction,
                    "suggest_only" => SkillExecutionMode::SuggestOnly,
                    _ => SkillExecutionMode::SpecializedAgent,
                };
            }
        } else if let Some(rest) = trimmed.strip_prefix("permission_tier:") {
            let v = rest.split('#').next().unwrap_or("").trim().trim_matches('"');
            perm_tier = match v {
                "tier1_local_open" => PermissionTier::Tier1LocalOpen,
                "tier2_interactive" => PermissionTier::Tier2Interactive,
                "tier3_mutating" => PermissionTier::Tier3MutatingBlockedInMvp,
                _ => PermissionTier::Tier0Read,
            };
        } else if trimmed == "voice_triggers:" {
            in_voice_triggers = true;
            in_allowed_tools = false;
        } else if trimmed == "allowed_tools:" {
            in_allowed_tools = true;
            in_voice_triggers = false;
        } else if let Some(item) = trimmed.strip_prefix("- ") {
            let val = item.trim().trim_matches('"').trim_matches('\'').to_string();
            if in_voice_triggers {
                voice_triggers.push(val);
            } else if in_allowed_tools {
                allowed_tools.push(val);
            }
        } else if trimmed.ends_with(':') {
            in_voice_triggers = false;
            in_allowed_tools = false;
        }
    }

    Ok(SkillRecord {
        summary: SkillSummary {
            id: name.clone(),
            name,
            description,
            voice_triggers,
            execution_mode: exec_mode,
            permission_tier: perm_tier,
        },
        allowed_tools,
        source_path: Some(path.to_path_buf()),
        inline_markdown: None,
    })
}

fn split_frontmatter(md: &str) -> (&str, &str) {
    if let Some(rest) = md.strip_prefix("---\n") {
        if let Some(end_idx) = rest.find("\n---") {
            let fm = &rest[..end_idx];
            let body = &rest[(end_idx + 4)..];
            return (fm, body.trim_start());
        }
    }
    ("", md)
}

/// Executes matched verbal skills and scoped sub-agents (`SPEC-10`).
pub struct SkillRunner {
    registry: Arc<SkillRegistry>,
    policy_gate: Arc<PolicyGate>,
    connectors: RwLock<Vec<Arc<dyn ContextConnector>>>,
    guard: Arc<SpeechGuard>,
    bus: EventBus,
    /// Per-connector timeout budget (ms) for parallel fan-outs (`REQ-SKL-06`).
    connector_timeout_ms: RwLock<u64>,
    /// Explicit `slmrs` binary override; `None` falls back to a live `PATH` scan (`REQ-SKL-07`).
    slmrs_binary_override: RwLock<Option<PathBuf>>,
}

impl SkillRunner {
    pub fn new(
        registry: Arc<SkillRegistry>,
        policy_gate: Arc<PolicyGate>,
        connectors: Vec<Arc<dyn ContextConnector>>,
        guard: Arc<SpeechGuard>,
        bus: EventBus,
    ) -> Self {
        Self {
            registry,
            policy_gate,
            connectors: RwLock::new(connectors),
            guard,
            bus,
            connector_timeout_ms: RwLock::new(DEFAULT_CONNECTOR_TIMEOUT_MS),
            slmrs_binary_override: RwLock::new(None),
        }
    }

    pub fn set_connectors(&self, connectors: Vec<Arc<dyn ContextConnector>>) {
        *self.connectors.write().expect("lock") = connectors;
    }

    /// Overrides the per-connector timeout budget for parallel fan-outs (`REQ-SKL-06`).
    /// Useful for embedding hosts and tests; clamped to a minimum of 1 ms.
    pub fn set_connector_timeout_ms(&self, timeout_ms: u64) {
        *self.connector_timeout_ms.write().expect("lock") = timeout_ms.max(1);
    }

    /// Overrides the `slmrs` binary used by the `remember-note` skill (`REQ-SKL-07`).
    /// `None` restores the default live `PATH` scan; useful for tests and embedding hosts.
    pub fn set_slmrs_binary_override(&self, path: Option<PathBuf>) {
        *self.slmrs_binary_override.write().expect("lock") = path;
    }

    /// Attempts to match & execute a spoken/typed direct request against registered skills.
    pub async fn try_execute_utterance(
        &self,
        utterance_id: Option<&UtteranceId>,
        guarded: &GuardedText,
        confidence: u8,
        now_ms: i64,
    ) -> Result<Option<(HydratedSkill, Option<ActionOutcome>, Vec<ContextItem>)>> {
        let stripped = strip_wake_prefix(guarded.as_str());
        let catalog = self.registry.compact_catalog();

        let mut matched: Option<(String, String)> = None;
        for skill in &catalog {
            if let Some(q) = extract_trigger_query(stripped, &skill.voice_triggers) {
                matched = Some((skill.id.clone(), q));
                break;
            }
        }

        let Some((skill_id, raw_query)) = matched else {
            return Ok(None);
        };

        let Some(hydrated) = self.registry.hydrate(&skill_id)? else {
            return Ok(None);
        };

        self.bus.publish(MimirEvent::Skill(SkillEvent::SkillMatched {
            utterance_id: utterance_id.cloned(),
            skill_id: skill_id.clone(),
            trigger_kind: TriggerKind::VoiceExplicit,
            extracted_query: Some(raw_query.clone()),
        }));

        let origin = match utterance_id {
            Some(u) => ActionOrigin::VerifiedUserSpeech {
                utterance_id: u.clone(),
                confidence,
            },
            None => ActionOrigin::VerifiedUserUiInput,
        };

        match skill_id.as_str() {
            "show-me-web-search" => {
                let Some(search_url) = PolicyGate::build_google_search_url(&raw_query) else {
                    let outcome = ActionOutcome::DeniedByPolicy {
                        reason: "Empty or redacted web search query".to_string(),
                    };
                    return Ok(Some((hydrated, Some(outcome), Vec::new())));
                };
                let outcome = self
                    .policy_gate
                    .evaluate_and_execute(
                        ActionRequest::OpenUrl {
                            url: search_url.clone(),
                            label: format!("Google Search: {raw_query}"),
                            origin,
                        },
                        now_ms,
                    )
                    .await?;

                self.bus
                    .publish(MimirEvent::Skill(SkillEvent::SkillCompleted {
                        skill_id,
                        summary: format!("Opened Google Search for \"{raw_query}\""),
                        action_outcome: Some(outcome.clone()),
                    }));
                Ok(Some((hydrated, Some(outcome), Vec::new())))
            }
            "open-workspace-or-note" => {
                let cleaned = clean_doc_query(&raw_query);
                let items = self
                    .query_allowed_connectors(&hydrated.allowed_tools, &cleaned, 5, RetrievalMode::DirectUserQuery)
                    .await;
                let actionable: Vec<(String, ActionRequest)> = items
                    .iter()
                    .filter_map(|item| match &item.open_target {
                        OpenTarget::Url(u) | OpenTarget::AppDeepLink(u) => Some((
                            item.title.clone(),
                            ActionRequest::OpenUrl {
                                url: u.clone(),
                                label: item.title.clone(),
                                origin: origin.clone(),
                            },
                        )),
                        OpenTarget::LocalFile(p) => Some((
                            item.title.clone(),
                            ActionRequest::OpenFile {
                                path: p.clone(),
                                prefer_obsidian: true,
                                origin: origin.clone(),
                            },
                        )),
                        OpenTarget::None => None,
                    })
                    .collect();

                let outcome = match actionable.len() {
                    0 => None,
                    1 => Some(
                        self.policy_gate
                            .evaluate_and_execute(actionable[0].1.clone(), now_ms)
                            .await?,
                    ),
                    _ => {
                        let ask = self
                            .policy_gate
                            .build_disambiguation_prompt(&cleaned, &actionable);
                        Some(self.policy_gate.evaluate_and_execute(ask, now_ms).await?)
                    }
                };

                self.bus
                    .publish(MimirEvent::Skill(SkillEvent::SkillCompleted {
                        skill_id,
                        summary: format!("Matched {} workspace/note items for \"{cleaned}\"", items.len()),
                        action_outcome: outcome.clone(),
                    }));
                Ok(Some((hydrated, outcome, items)))
            }
            "remember-note" => {
                // Guarded "Mimir, remember ..." handler (`REQ-SKL-07`).
                let (outcome, skill_summary) =
                    self.run_remember_note(guarded, &raw_query, now_ms).await;
                self.bus
                    .publish(MimirEvent::Skill(SkillEvent::SkillCompleted {
                        skill_id,
                        summary: skill_summary,
                        action_outcome: outcome.clone(),
                    }));
                Ok(Some((hydrated, outcome, Vec::new())))
            }
            "meeting-context-scout" => {
                // Parallel read-only sub-agent fan-out (`REQ-SKL-06`).
                let items = self
                    .run_scout_sub_agent(&raw_query, &hydrated.allowed_tools)
                    .await;
                self.bus
                    .publish(MimirEvent::Skill(SkillEvent::SkillCompleted {
                        skill_id,
                        summary: format!("Retrieved {} context items for \"{raw_query}\"", items.len()),
                        action_outcome: None,
                    }));
                Ok(Some((hydrated, None, items)))
            }
            _ => {
                // Scoped specialized retrieval sub-agent (generic specialized skills).
                let items = self
                    .query_allowed_connectors(
                        &hydrated.allowed_tools,
                        &raw_query,
                        3,
                        RetrievalMode::DirectUserQuery,
                    )
                    .await;
                self.bus
                    .publish(MimirEvent::Skill(SkillEvent::SkillCompleted {
                        skill_id,
                        summary: format!("Retrieved {} context items for \"{raw_query}\"", items.len()),
                        action_outcome: None,
                    }));
                Ok(Some((hydrated, None, items)))
            }
        }
    }

    /// Concurrent read-only fan-out across every configured connector allowed by
    /// `allowed_tools`, each search bounded by its own `tokio::time::timeout`
    /// (`REQ-SKL-06`). Connector errors and timeouts degrade to empty results so a
    /// single slow/hung source can never stall the sub-agent.
    async fn fan_out_connectors(
        &self,
        allowed_tools: &[String],
        query: &str,
        limit: usize,
        mode: RetrievalMode,
        timeout_ms: u64,
    ) -> Vec<ContextItem> {
        let connectors = self.connectors.read().expect("lock").clone();
        let cq = ContextQuery {
            query_text: self.guard.sanitize_outbound(query),
            entities: Vec::new(),
            attendees: Vec::new(),
            account_profile: None,
            max_results: limit,
            mode,
            recency_days: Some(30),
        };

        let timeout = Duration::from_millis(timeout_ms.max(1));
        let mut tasks = JoinSet::new();
        for conn in connectors {
            let tool_tag = format!("connector:{}", conn.id());
            let wildcard_ok = allowed_tools.is_empty()
                || allowed_tools
                    .iter()
                    .any(|t| t == &tool_tag || t.starts_with("connector:"));
            if !wildcard_ok || !conn.is_configured() {
                continue;
            }
            let cq = cq.clone();
            tasks.spawn(async move {
                match tokio::time::timeout(timeout, conn.search(&cq)).await {
                    Ok(Ok(hits)) => hits,
                    Ok(Err(_)) | Err(_) => Vec::new(),
                }
            });
        }

        let mut all = Vec::new();
        while let Some(joined) = tasks.join_next().await {
            if let Ok(hits) = joined {
                all.extend(hits);
            }
        }
        all
    }

    /// Sequential-compatible ranked query used by generic specialized skills:
    /// concurrent fan-out, deterministic `relevance_score` ranking, truncation.
    async fn query_allowed_connectors(
        &self,
        allowed_tools: &[String],
        query: &str,
        limit: usize,
        mode: RetrievalMode,
    ) -> Vec<ContextItem> {
        let timeout_ms = *self.connector_timeout_ms.read().expect("lock");
        let mut all = self
            .fan_out_connectors(allowed_tools, query, limit, mode, timeout_ms)
            .await;
        sort_context_items_by_relevance(&mut all);
        all.truncate(limit);
        all
    }

    /// Parallel read-only `meeting-context-scout` sub-agent (`REQ-SKL-06`):
    /// fans out across all configured connectors concurrently (each bounded by a
    /// per-connector `tokio::time::timeout`), deduplicates merged hits by URL/title
    /// keeping the highest `relevance_score` representative, ranks by
    /// `relevance_score` descending, and surfaces the top cards directly as
    /// `BrainEvent::ContextItemsSurfaced`. (The HUD deduplicates cards by item id,
    /// so upstream re-emission of the same items stays idempotent.)
    async fn run_scout_sub_agent(
        &self,
        raw_query: &str,
        allowed_tools: &[String],
    ) -> Vec<ContextItem> {
        let timeout_ms = *self.connector_timeout_ms.read().expect("lock");
        let hits = self
            .fan_out_connectors(
                allowed_tools,
                raw_query,
                3,
                RetrievalMode::DirectUserQuery,
                timeout_ms,
            )
            .await;
        let items = dedup_and_rank_context_items(hits, 3);
        if !items.is_empty() {
            self.bus
                .publish(MimirEvent::Brain(BrainEvent::ContextItemsSurfaced {
                    topic: raw_query.to_string(),
                    utterance_ids: Vec::new(),
                    items: items.clone(),
                }));
        }
        items
    }

    /// Guarded handler for the `remember-note` skill (`REQ-SKL-07`, `SPEC-11`).
    ///
    /// NEVER persists redacted/quarantined secret material. When the `slmrs`
    /// binary is resolvable it is invoked with a fixed argv vector (zero shell)
    /// under a 3-second kill-on-timeout budget, and the outcome is confirmed via
    /// `BrainEvent::InterpretationNote`. A missing or failing `slmrs` binary is a
    /// soft degradation — the skill must never hard-fail.
    async fn run_remember_note(
        &self,
        guarded: &GuardedText,
        raw_query: &str,
        now_ms: i64,
    ) -> (Option<ActionOutcome>, String) {
        // SPEC-11 hard refusal: redacted / quarantined secrets never reach slmrs.
        if let Some(reason) = remember_note_refusal_reason(guarded, raw_query) {
            return (
                Some(ActionOutcome::DeniedByPolicy {
                    reason: reason.to_string(),
                }),
                "Refused to save note containing redacted secret material".to_string(),
            );
        }

        // Re-screen through the guard chokepoint so the persisted note text is
        // GuardedText-derived on every path (`REQ-GRD-01`).
        let guarded_note = self.guard.sanitize_outbound(raw_query);
        let note_text = guarded_note.as_str().trim().to_string();

        let status = match self.resolve_slmrs_binary() {
            Some(binary) => invoke_slmrs_remember(&binary, &note_text).await,
            None => SlmrsRememberStatus::NotInstalled,
        };
        let summary = remember_status_summary(status, &note_text);

        self.bus
            .publish(MimirEvent::Brain(BrainEvent::InterpretationNote {
                id: EventId::new(),
                timestamp_ms: now_ms,
                utterance_ids: Vec::new(),
                summary: summary.clone(),
                extracted_entities: Vec::new(),
                triggered_searches: Vec::new(),
            }));

        (None, summary)
    }

    /// Resolves the `slmrs` binary: explicit override first, then a live `PATH` scan.
    fn resolve_slmrs_binary(&self) -> Option<PathBuf> {
        if let Some(override_path) = self.slmrs_binary_override.read().expect("lock").clone() {
            return Some(override_path);
        }
        find_executable_on_path("slmrs")
    }
}

/// Outcome of a guarded `slmrs remember` invocation (`REQ-SKL-07`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SlmrsRememberStatus {
    /// `slmrs` exited 0 — the memory was persisted.
    Saved,
    /// No `slmrs` binary on `PATH` — soft skip, never a failure.
    NotInstalled,
    /// `slmrs` was found but exited non-zero, failed to spawn, or timed out.
    Failed,
}

/// Fixed argv vector for `slmrs remember` — discrete OS `execve` arguments with
/// zero shell interpolation (`SPEC-05`, `AC-029`).
fn slmrs_remember_argv(note_text: &str) -> Vec<String> {
    vec![
        "remember".to_string(),
        note_text.to_string(),
        "--tags".to_string(),
        SLMRS_VOICE_NOTE_TAGS.to_string(),
    ]
}

/// Executes `slmrs remember <note> --tags source:mimir,type:voice-note` via fixed
/// argv under a 3-second kill-on-timeout budget. Spawn errors and timeouts are
/// soft failures, never hard errors (`REQ-SKL-07`).
async fn invoke_slmrs_remember(binary: &Path, note_text: &str) -> SlmrsRememberStatus {
    let mut command = Command::new(binary);
    command
        .args(slmrs_remember_argv(note_text))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    match tokio::time::timeout(
        Duration::from_millis(SLMRS_REMEMBER_TIMEOUT_MS),
        command.status(),
    )
    .await
    {
        Ok(Ok(status)) if status.success() => SlmrsRememberStatus::Saved,
        Ok(Ok(_)) | Ok(Err(_)) | Err(_) => SlmrsRememberStatus::Failed,
    }
}

/// Human-readable interpretation summary for each soft `slmrs` outcome.
fn remember_status_summary(status: SlmrsRememberStatus, note_text: &str) -> String {
    match status {
        SlmrsRememberStatus::Saved => format!("Saved to slmrs memory: {note_text}"),
        SlmrsRememberStatus::NotInstalled => format!(
            "slmrs is not installed on PATH; note not persisted: {note_text}"
        ),
        SlmrsRememberStatus::Failed => {
            format!("slmrs remember failed; note not persisted: {note_text}")
        }
    }
}

/// Returns `Some(reason)` when a remember request must be refused because the
/// guarded utterance carries redacted/quarantined secret material (`SPEC-11`).
fn remember_note_refusal_reason(guarded: &GuardedText, note_text: &str) -> Option<&'static str> {
    if guarded.has_redactions() || note_text.contains("[REDACTED:") {
        Some(REMEMBER_REDACTED_REFUSAL)
    } else {
        None
    }
}

/// Deterministic ranking: `relevance_score` descending with item id ascending as
/// the tiebreaker, so concurrent completion order can never reshuffle results.
fn sort_context_items_by_relevance(items: &mut [ContextItem]) {
    items.sort_by(|a, b| {
        b.relevance_score
            .partial_cmp(&a.relevance_score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.id.cmp(&b.id))
    });
}

/// Deduplication key for merged scout hits (`REQ-SKL-06`): the open target
/// (URL / deep link / local file) when present, otherwise the normalized title.
fn context_item_dedup_key(item: &ContextItem) -> String {
    match &item.open_target {
        OpenTarget::Url(url) | OpenTarget::AppDeepLink(url) => format!("url:{url}"),
        OpenTarget::LocalFile(path) => format!("file:{}", path.display()),
        OpenTarget::None => format!("title:{}", item.title.trim().to_ascii_lowercase()),
    }
}

/// Ranks by `relevance_score` (descending), deduplicates by URL/title keeping the
/// highest-scored representative, and truncates to the top `limit` items.
fn dedup_and_rank_context_items(mut items: Vec<ContextItem>, limit: usize) -> Vec<ContextItem> {
    sort_context_items_by_relevance(&mut items);
    let mut seen: HashSet<String> = HashSet::with_capacity(items.len());
    items.retain(|item| seen.insert(context_item_dedup_key(item)));
    items.truncate(limit);
    items
}

/// Scans the process `PATH` for an executable file named `name` (`REQ-SKL-07`).
fn find_executable_on_path(name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    find_executable_in_paths(name, std::env::split_paths(&path_var))
}

/// Scans explicit directories for an executable file named `name` (test & embed friendly).
fn find_executable_in_paths<I>(name: &str, paths: I) -> Option<PathBuf>
where
    I: IntoIterator<Item = PathBuf>,
{
    paths
        .into_iter()
        .map(|dir| dir.join(name))
        .find(|candidate| is_executable_file(candidate))
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    match std::fs::metadata(path) {
        Ok(meta) => meta.is_file() && (meta.permissions().mode() & 0o111) != 0,
        Err(_) => false,
    }
}

#[cfg(not(unix))]
fn is_executable_file(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|meta| meta.is_file())
}

fn strip_wake_prefix(s: &str) -> &str {
    let mut cur = s
        .trim()
        .trim_start_matches(|c: char| c.is_ascii_punctuation() || c.is_whitespace());
    let lower = cur.to_ascii_lowercase();
    for wake in [
        "hey mimir",
        "ok mimir",
        "okay mimir",
        "and mimir",
        "and mira",
        "hey mira",
        "mimir",
        "minmir",
        "memir",
        "meemir",
        "mamira",
        "mamiira",
        "mimer",
        "mira",
        "mirror",
    ] {
        if let Some(after) = lower.strip_prefix(wake) {
            if after.is_empty()
                || after.starts_with(|c: char| c.is_whitespace() || c.is_ascii_punctuation())
            {
                let rest = &cur[wake.len()..];
                cur = rest.trim_start_matches(|c: char| c.is_ascii_punctuation() || c.is_whitespace());
                break;
            }
        }
    }
    let lower_post = cur.to_ascii_lowercase();
    for filler in [
        "can you please ",
        "could you please ",
        "would you please ",
        "can you ",
        "could you ",
        "would you ",
        "please ",
    ] {
        if lower_post.starts_with(filler) {
            cur = cur[filler.len()..].trim_start();
            break;
        }
    }
    cur
}

fn extract_trigger_query(text: &str, patterns: &[String]) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    for pat in patterns {
        let pat_lower = pat.to_ascii_lowercase();
        let prefix = pat_lower
            .split("{query}")
            .next()
            .unwrap_or(&pat_lower)
            .trim();
        if !prefix.is_empty() && lower.starts_with(prefix) {
            let raw_tail = text[prefix.len()..]
                .trim()
                .trim_end_matches(['.', '?', '!']);
            if !raw_tail.is_empty() {
                return Some(raw_tail.to_string());
            }
        }
    }
    None
}

fn clean_doc_query(q: &str) -> String {
    let mut s = q.trim();
    for article in ["the ", "that ", "my ", "our "] {
        if s.to_ascii_lowercase().starts_with(article) {
            s = &s[article.len()..];
            break;
        }
    }
    s.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use mimir_actions::RecordingActionExecutor;
    use mimir_core::config::ActionsConfig;
    use mimir_core::{ConnectorHealth, ContextSource, MimirStore};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant;
    use tempfile::tempdir;

    /// Builds a `SkillRunner` wired to an in-memory store, recording executor, and
    /// the built-in skill registry (no disk `skills/` directory required).
    fn make_runner(
        connectors: Vec<Arc<dyn ContextConnector>>,
        guard: Arc<SpeechGuard>,
    ) -> (SkillRunner, Arc<SkillRegistry>, EventBus) {
        let bus = EventBus::default();
        let store = MimirStore::open_in_memory().unwrap();
        let exec = Arc::new(RecordingActionExecutor::default());
        let gate = Arc::new(PolicyGate::new(
            ActionsConfig::default(),
            exec,
            store,
            bus.clone(),
        ));
        let reg = Arc::new(SkillRegistry::new());
        let runner = SkillRunner::new(reg.clone(), gate, connectors, guard, bus.clone());
        (runner, reg, bus)
    }

    /// Configurable mock `ContextConnector` for parallel fan-out tests. Tracks the
    /// number of concurrently in-flight `search` calls to prove concurrency.
    struct FanoutProbe {
        probe_id: &'static str,
        items: Vec<ContextItem>,
        delay_ms: u64,
        hang: bool,
        configured: bool,
        in_flight: Arc<AtomicUsize>,
        peak_in_flight: Arc<AtomicUsize>,
    }

    impl FanoutProbe {
        fn new(
            probe_id: &'static str,
            items: Vec<ContextItem>,
            in_flight: Arc<AtomicUsize>,
            peak_in_flight: Arc<AtomicUsize>,
        ) -> Self {
            Self {
                probe_id,
                items,
                delay_ms: 0,
                hang: false,
                configured: true,
                in_flight,
                peak_in_flight,
            }
        }

        fn with_delay_ms(mut self, delay_ms: u64) -> Self {
            self.delay_ms = delay_ms;
            self
        }

        fn hanging(mut self) -> Self {
            self.hang = true;
            self
        }

        fn unconfigured(mut self) -> Self {
            self.configured = false;
            self
        }
    }

    #[async_trait]
    impl ContextConnector for FanoutProbe {
        fn id(&self) -> &str {
            self.probe_id
        }

        fn source(&self) -> ContextSource {
            ContextSource::Slmrs
        }

        fn is_configured(&self) -> bool {
            self.configured
        }

        async fn health_check(&self) -> ConnectorHealth {
            ConnectorHealth::Healthy
        }

        async fn search(&self, _query: &ContextQuery) -> Result<Vec<ContextItem>> {
            let now_in_flight = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak_in_flight.fetch_max(now_in_flight, Ordering::SeqCst);
            if self.hang {
                std::future::pending::<()>().await;
                unreachable!("a hanging probe never resolves");
            }
            if self.delay_ms > 0 {
                tokio::time::sleep(Duration::from_millis(self.delay_ms)).await;
            }
            self.in_flight.fetch_sub(1, Ordering::SeqCst);
            Ok(self.items.clone())
        }

        async fn fetch_detail(&self, _item_id: &str, _max_chars: usize) -> Result<GuardedText> {
            anyhow::bail!("fetch_detail is not exercised by these tests")
        }
    }

    /// Builds a `ContextItem`; `url` becomes an `AppDeepLink` open target so
    /// URL-deduplication can be exercised without network access.
    fn probe_item(
        guard: &SpeechGuard,
        id: &str,
        title: &str,
        url: Option<&str>,
        score: f32,
    ) -> ContextItem {
        ContextItem {
            id: id.to_string(),
            source: ContextSource::Slmrs,
            title: title.to_string(),
            snippet: guard.sanitize_outbound(&format!("snippet for {title}")),
            updated_at_ms: None,
            relevance_score: score,
            open_target: match url {
                Some(u) => OpenTarget::AppDeepLink(u.to_string()),
                None => OpenTarget::None,
            },
            metadata: serde_json::json!({ "probe": id }),
        }
    }

    /// Copies the platform `true` binary (always exits 0) to `dest`, yielding a
    /// fake `slmrs` executable without any shell script fixture.
    fn copy_true_binary(dest: &Path) -> Option<()> {
        for candidate in ["/bin/true", "/usr/bin/true"] {
            let src = Path::new(candidate);
            if src.is_file() {
                std::fs::copy(src, dest).ok()?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let mut perms = std::fs::metadata(dest).ok()?.permissions();
                    perms.set_mode(0o755);
                    std::fs::set_permissions(dest, perms).ok()?;
                }
                return Some(());
            }
        }
        None
    }

    #[tokio::test]
    async fn progressive_disclosure_and_show_me_google_search_ac028_ac030() {
        let dir = tempdir().unwrap();
        // Create 20 external SKILL.md files (`AC-030`).
        for idx in 0..20 {
            let sdir = dir.path().join(format!("skill-{idx}"));
            std::fs::create_dir_all(&sdir).unwrap();
            std::fs::write(
                sdir.join("SKILL.md"),
                format!(
                    "---\nname: extra-skill-{idx}\ndescription: Skill {idx} short summary\n---\n\n# Huge Body\n{}",
                    "Detailed instructions ".repeat(100)
                ),
            )
            .unwrap();
        }

        let reg = Arc::new(SkillRegistry::new());
        let count = reg.load_skills_dir(dir.path(), true).unwrap();
        assert_eq!(count, 20);

        // AC-030: Listing compact catalog hydrates 0 full SKILL.md files!
        let catalog = reg.compact_catalog();
        assert!(catalog.len() >= 23);
        assert_eq!(reg.hydration_count(), 0);

        // AC-028: "Mimir, show me Rust Dioxus Blitz benchmarks" opens Google Search URL!
        let store = MimirStore::open_in_memory().unwrap();
        let bus = EventBus::default();
        let exec = Arc::new(RecordingActionExecutor::default());
        let gate = Arc::new(PolicyGate::new(
            ActionsConfig::default(),
            exec.clone(),
            store,
            bus.clone(),
        ));
        let guard = Arc::new(SpeechGuard::default());
        let runner = SkillRunner::new(reg.clone(), gate, Vec::new(), guard.clone(), bus);

        let utt_id = UtteranceId::new();
        let spoken = guard.sanitize_outbound("Mimir, show me Rust Dioxus Blitz benchmarks.");
        let res = runner
            .try_execute_utterance(Some(&utt_id), &spoken, 95, 5_000)
            .await
            .unwrap()
            .expect("skill matched");

        assert_eq!(res.0.summary.id, "show-me-web-search");
        assert_eq!(reg.hydration_count(), 1); // Hydrated ONLY the 1 matched skill!
        {
            let executed = exec.executed.lock().unwrap();
            assert_eq!(executed.len(), 1);
            match &executed[0] {
                ActionRequest::OpenUrl { url, .. } => {
                    assert_eq!(
                        url,
                        "https://www.google.com/search?q=Rust%20Dioxus%20Blitz%20benchmarks"
                    );
                }
                other => panic!("expected OpenUrl, got {other:?}"),
            }
        }

        // Real-world Whisper phonetic transcriptions ("Minmir, ...", "and Mira, can you search for ...")
        let spoken_phonetic =
            guard.sanitize_outbound("and Mira, can you search for Wichita, Kansas?");
        let res2 = runner
            .try_execute_utterance(Some(&utt_id), &spoken_phonetic, 95, 6_000)
            .await
            .unwrap()
            .expect("phonetic wake + polite search matched");
        assert_eq!(res2.0.summary.id, "show-me-web-search");
    }

    #[tokio::test]
    async fn parallel_scout_fanout_dedup_rank_and_surfaced_event() {
        let guard = Arc::new(SpeechGuard::default());
        let in_flight = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));

        // obs-1 and gran-1 share the same deep-link URL; gran-2 and slm-1 share the
        // same title with no open target. Both dedup dimensions must collapse.
        let obsidian = FanoutProbe::new(
            "obsidian",
            vec![
                probe_item(&guard, "obs-1", "Panther Lake QBR", Some("obsidian://open?vault=HQ&file=Panther"), 0.62),
                probe_item(&guard, "obs-2", "Enablement Notes", Some("obsidian://open?vault=HQ&file=Enablement"), 0.90),
            ],
            in_flight.clone(),
            peak.clone(),
        )
        .with_delay_ms(100);
        let granola = FanoutProbe::new(
            "granola",
            vec![
                probe_item(&guard, "gran-1", "Panther Lake QBR recap", Some("obsidian://open?vault=HQ&file=Panther"), 0.95),
                probe_item(&guard, "gran-2", "Standup Transcript", None, 0.80),
            ],
            in_flight.clone(),
            peak.clone(),
        )
        .with_delay_ms(100);
        let slmrs = FanoutProbe::new(
            "slmrs",
            vec![probe_item(&guard, "slm-1", "Standup Transcript", None, 0.75)],
            in_flight.clone(),
            peak.clone(),
        )
        .with_delay_ms(100);
        let skipped = FanoutProbe::new(
            "unconfigured-source",
            vec![probe_item(&guard, "off-1", "Must never surface", None, 0.99)],
            in_flight.clone(),
            peak.clone(),
        )
        .unconfigured();

        let (runner, reg, bus) = make_runner(
            vec![
                Arc::new(obsidian),
                Arc::new(granola),
                Arc::new(slmrs),
                Arc::new(skipped),
            ],
            guard.clone(),
        );
        let mut rx = bus.subscribe();

        let utt_id = UtteranceId::new();
        let spoken =
            guard.sanitize_outbound("Mimir, what context do we have on the Panther Lake server rack");
        let res = runner
            .try_execute_utterance(Some(&utt_id), &spoken, 95, 5_000)
            .await
            .unwrap()
            .expect("meeting-context-scout should match");

        assert_eq!(res.0.summary.id, "meeting-context-scout");
        assert!(reg.hydration_count() >= 1);

        // Ranked top-3 after URL dedup (gran-1 beat obs-1 on the same deep link),
        // title dedup (gran-2 beat slm-1), and truncation; off-1 never joined.
        let items = res.2;
        assert_eq!(
            items.iter().map(|i| i.id.as_str()).collect::<Vec<_>>(),
            vec!["gran-1", "obs-2", "gran-2"]
        );

        // Parallel fan-out proof: all three configured probes were in flight at the
        // same time (a sequential loop could only ever show a peak of 1).
        assert!(
            peak.load(Ordering::SeqCst) >= 2,
            "expected concurrent in-flight searches, peak was {}",
            peak.load(Ordering::SeqCst)
        );

        // The scout sub-agent surfaced its own cards as BrainEvent::ContextItemsSurfaced.
        let mut surfaced_events = 0;
        while let Ok(ev) = rx.try_recv() {
            if let MimirEvent::Brain(BrainEvent::ContextItemsSurfaced { topic, items: ev_items, .. }) = ev {
                surfaced_events += 1;
                assert_eq!(topic, "the Panther Lake server rack");
                assert_eq!(
                    ev_items.iter().map(|i| i.id.as_str()).collect::<Vec<_>>(),
                    vec!["gran-1", "obs-2", "gran-2"]
                );
            }
        }
        assert_eq!(surfaced_events, 1, "scout must emit ContextItemsSurfaced exactly once");
    }

    #[tokio::test]
    async fn scout_fanout_survives_hanging_connector_with_per_connector_timeout() {
        let guard = Arc::new(SpeechGuard::default());
        let in_flight = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));

        let hanging = FanoutProbe::new("hanging-granola", Vec::new(), in_flight.clone(), peak.clone())
            .hanging();
        let fast = FanoutProbe::new(
            "slmrs",
            vec![probe_item(&guard, "fast-1", "Server rack order status", None, 0.88)],
            in_flight,
            peak,
        );

        let (runner, _reg, _bus) =
            make_runner(vec![Arc::new(hanging), Arc::new(fast)], guard.clone());
        runner.set_connector_timeout_ms(150);

        let utt_id = UtteranceId::new();
        let spoken = guard.sanitize_outbound("Mimir, catch me up on the rack order");
        let t0 = Instant::now();
        let res = runner
            .try_execute_utterance(Some(&utt_id), &spoken, 95, 5_000)
            .await
            .unwrap()
            .expect("scout should match despite a hanging connector");
        let elapsed = t0.elapsed();

        assert_eq!(res.0.summary.id, "meeting-context-scout");
        assert_eq!(res.2.len(), 1);
        assert_eq!(res.2[0].id, "fast-1");

        // The hanging connector was cut off by its per-connector timeout instead of
        // stalling the sub-agent forever: the fan-out waited ~exactly its budget.
        assert!(elapsed >= Duration::from_millis(150));
        assert!(elapsed < Duration::from_secs(5));
    }

    #[test]
    fn remember_note_trigger_extraction_variants() {
        let reg = SkillRegistry::new();
        let triggers = reg
            .compact_catalog()
            .into_iter()
            .find(|s| s.id == "remember-note")
            .expect("remember-note builtin must be registered")
            .voice_triggers;
        assert!(!triggers.is_empty());

        let cases = [
            (
                "Mimir, remember that the deploy window opens Saturday morning",
                "the deploy window opens Saturday morning",
            ),
            (
                "Mimir, remember the API sandbox rotates keys weekly",
                "the API sandbox rotates keys weekly",
            ),
            (
                "Mimir, save a note that Q3 planning starts Monday",
                "Q3 planning starts Monday",
            ),
            (
                "Okay Mimir, save a note the rack ships Friday",
                "the rack ships Friday",
            ),
            ("remember that lunch is at noon", "lunch is at noon"),
            (
                "Mimir, please make a note that the build is flaky",
                "the build is flaky",
            ),
        ];
        for (spoken, expected_query) in cases {
            let stripped = strip_wake_prefix(spoken);
            let extracted = extract_trigger_query(stripped, &triggers)
                .unwrap_or_else(|| panic!("no remember-note trigger matched: {spoken}"));
            assert_eq!(extracted, expected_query);
        }

        // Empty queries and unrelated utterances must not match.
        assert!(extract_trigger_query(strip_wake_prefix("Mimir, remember"), &triggers).is_none());
        assert!(extract_trigger_query(strip_wake_prefix("what time is it"), &triggers).is_none());
        assert!(
            extract_trigger_query(strip_wake_prefix("Mimir, show me Rust docs"), &triggers)
                .is_none()
        );
    }

    #[test]
    fn remember_note_refusal_predicate_flags_redacted_material() {
        let guard = SpeechGuard::default();
        let clean = guard.sanitize_outbound("the deploy window opens Saturday morning");
        assert!(!clean.has_redactions());
        assert!(
            remember_note_refusal_reason(&clean, "the deploy window opens Saturday morning")
                .is_none()
        );

        let redacted = guard.sanitize_final("Mimir, remember my password is hunter2 rules", 0).text;
        assert!(redacted.has_redactions());
        assert!(redacted.as_str().contains("[REDACTED:PASSWORD]"));
        assert!(
            remember_note_refusal_reason(&redacted, "my password is [REDACTED:PASSWORD]").is_some()
        );

        // A marker smuggled into otherwise clean text is also refused.
        assert!(
            remember_note_refusal_reason(&clean, "innocuous [REDACTED:PIN] tail").is_some()
        );
    }

    #[test]
    fn slmrs_remember_uses_fixed_argv_with_voice_note_tags() {
        let argv = slmrs_remember_argv("the deploy window opens Saturday morning");
        assert_eq!(
            argv,
            [
                "remember",
                "the deploy window opens Saturday morning",
                "--tags",
                "source:mimir,type:voice-note",
            ]
        );
    }

    #[test]
    fn remember_status_summary_wording_covers_all_soft_outcomes() {
        assert_eq!(
            remember_status_summary(SlmrsRememberStatus::Saved, "note text"),
            "Saved to slmrs memory: note text"
        );
        assert!(remember_status_summary(SlmrsRememberStatus::NotInstalled, "note text")
            .contains("not installed"));
        assert!(
            remember_status_summary(SlmrsRememberStatus::Failed, "note text")
                .contains("not persisted")
        );
    }

    #[test]
    fn finds_slmrs_executables_and_skips_non_executable_files() {
        let tmp = tempdir().unwrap();
        let bin = tmp.path().join("slmrs");
        copy_true_binary(&bin).expect("a `true` binary must exist on this platform");
        assert_eq!(
            find_executable_in_paths("slmrs", [tmp.path().to_path_buf()]),
            Some(bin)
        );

        #[cfg(unix)]
        {
            let plain = tmp.path().join("not-executable");
            std::fs::write(&plain, "data").unwrap();
            assert_eq!(
                find_executable_in_paths("not-executable", [tmp.path().to_path_buf()]),
                None
            );
        }

        // Empty search space -> no binary.
        assert_eq!(
            find_executable_in_paths("slmrs", Vec::<PathBuf>::new()),
            None
        );
    }

    #[tokio::test]
    async fn remember_note_saves_via_slmrs_and_emits_interpretation_note() {
        let guard = Arc::new(SpeechGuard::default());
        let (runner, _reg, bus) = make_runner(Vec::new(), guard.clone());
        let mut rx = bus.subscribe();

        // Fake `slmrs` binary that always exits 0 (fixed-argv execve, zero shell).
        let tmp = tempdir().unwrap();
        let fake_slmrs = tmp.path().join("slmrs");
        copy_true_binary(&fake_slmrs).expect("a `true` binary must exist on this platform");
        runner.set_slmrs_binary_override(Some(fake_slmrs));

        let utt_id = UtteranceId::new();
        let spoken =
            guard.sanitize_outbound("Mimir, remember that the deploy window opens Saturday morning");
        let res = runner
            .try_execute_utterance(Some(&utt_id), &spoken, 95, 7_000)
            .await
            .unwrap()
            .expect("remember-note should match");

        assert_eq!(res.0.summary.id, "remember-note");
        assert!(res.1.is_none(), "a successful save is not a policy outcome");
        assert!(res.2.is_empty(), "remember-note surfaces no context items");

        let mut saw_confirmation = false;
        let mut saw_pill = false;
        while let Ok(ev) = rx.try_recv() {
            match ev {
                MimirEvent::Brain(BrainEvent::InterpretationNote { summary, .. }) => {
                    assert!(
                        summary.contains(
                            "Saved to slmrs memory: the deploy window opens Saturday morning"
                        ),
                        "unexpected interpretation note: {summary}"
                    );
                    saw_confirmation = true;
                }
                MimirEvent::Skill(SkillEvent::SkillCompleted { skill_id, .. }) => {
                    assert_eq!(skill_id, "remember-note");
                    saw_pill = true;
                }
                _ => {}
            }
        }
        assert!(saw_confirmation, "must emit InterpretationNote confirming the save");
        assert!(saw_pill, "must emit a SkillCompleted pill");
    }

    #[tokio::test]
    async fn remember_note_refuses_redacted_secrets_without_invoking_slmrs() {
        let guard = Arc::new(SpeechGuard::default());
        let (runner, _reg, bus) = make_runner(Vec::new(), guard.clone());
        let mut rx = bus.subscribe();

        // If the refusal guard failed, this exit-0 fake binary WOULD report a saved
        // memory — the assertions below prove the save branch was never entered.
        let tmp = tempdir().unwrap();
        let fake_slmrs = tmp.path().join("slmrs");
        copy_true_binary(&fake_slmrs).expect("a `true` binary must exist on this platform");
        runner.set_slmrs_binary_override(Some(fake_slmrs));

        let utt_id = UtteranceId::new();
        let verdict = guard.sanitize_final("Mimir, remember my password is hunter2 rules", 10_000);
        assert!(verdict.text.has_redactions());

        let res = runner
            .try_execute_utterance(Some(&utt_id), &verdict.text, 95, 12_000)
            .await
            .unwrap()
            .expect("remember-note should still match the trigger");

        assert_eq!(res.0.summary.id, "remember-note");
        match &res.1 {
            Some(ActionOutcome::DeniedByPolicy { reason }) => {
                assert!(reason.contains("redacted"), "unexpected reason: {reason}");
            }
            other => panic!("expected DeniedByPolicy refusal, got {other:?}"),
        }

        // The save-confirmation InterpretationNote only exists on the non-refusal
        // branch, so its absence proves slmrs was never invoked.
        let mut refusal_pill = false;
        while let Ok(ev) = rx.try_recv() {
            match ev {
                MimirEvent::Brain(BrainEvent::InterpretationNote { summary, .. }) => {
                    panic!("refusal path must not emit a save note, got: {summary}");
                }
                MimirEvent::Skill(SkillEvent::SkillCompleted { skill_id, summary, .. }) => {
                    assert_eq!(skill_id, "remember-note");
                    assert!(summary.contains("Refused"), "unexpected summary: {summary}");
                    refusal_pill = true;
                }
                _ => {}
            }
        }
        assert!(refusal_pill);
    }

    #[tokio::test]
    async fn remember_note_never_fails_when_slmrs_binary_is_broken_or_missing() {
        let guard = Arc::new(SpeechGuard::default());
        let (runner, _reg, bus) = make_runner(Vec::new(), guard.clone());
        let mut rx = bus.subscribe();

        // 1. Overridden binary that does not exist -> spawn error is a soft failure.
        runner.set_slmrs_binary_override(Some(PathBuf::from("/nonexistent/mimir-test/slmrs")));

        let utt_id = UtteranceId::new();
        let spoken = guard.sanitize_outbound("Mimir, remember that the standby node drains first");
        let res = runner
            .try_execute_utterance(Some(&utt_id), &spoken, 95, 6_000)
            .await
            .unwrap()
            .expect("remember-note should match");

        assert_eq!(res.0.summary.id, "remember-note");
        assert!(res.1.is_none(), "a missing binary must never fail the skill");

        let mut saw_note = false;
        while let Ok(ev) = rx.try_recv() {
            if let MimirEvent::Brain(BrainEvent::InterpretationNote { summary, .. }) = ev {
                assert!(summary.contains("not persisted"), "unexpected note: {summary}");
                saw_note = true;
            }
        }
        assert!(saw_note);

        // 2. Default PATH resolution (no `slmrs` installed on PATH in CI/sandboxes):
        //    the skill still completes and reports the note text, whatever the wording.
        runner.set_slmrs_binary_override(None);
        let spoken_again = guard.sanitize_outbound("Mimir, remember that the backup window moves");
        let res2 = runner
            .try_execute_utterance(Some(&utt_id), &spoken_again, 95, 8_000)
            .await
            .unwrap()
            .expect("remember-note should match on the default PATH path");
        assert_eq!(res2.0.summary.id, "remember-note");
        assert!(res2.1.is_none());

        let mut saw_note2 = false;
        while let Ok(ev) = rx.try_recv() {
            if let MimirEvent::Brain(BrainEvent::InterpretationNote { summary, .. }) = ev {
                assert!(summary.contains("the backup window moves"), "note: {summary}");
                saw_note2 = true;
            }
        }
        assert!(saw_note2);
    }
}
