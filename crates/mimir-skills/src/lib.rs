//! `mimir-skills`: Progressive-disclosure Claude-compatible `SKILL.md` registry,
//! high-level verbal skill execution (`"Mimir, show me..."` -> Google Search),
//! and scoped specialized retrieval sub-agents (`SPEC-10`, `ADR-007`, `AC-028`, `AC-030`).

use anyhow::{Context, Result};
use mimir_actions::PolicyGate;
use mimir_core::{
    ActionOrigin, ActionOutcome, ActionRequest, ContextConnector, ContextItem, ContextQuery,
    EventBus, GuardedText, MimirEvent, OpenTarget, PermissionTier, RetrievalMode,
    SkillEvent, SkillExecutionMode, SkillSummary, TriggerKind, UtteranceId,
};
use mimir_guard::SpeechGuard;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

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
        }
    }

    pub fn set_connectors(&self, connectors: Vec<Arc<dyn ContextConnector>>) {
        *self.connectors.write().expect("lock") = connectors;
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
            _ => {
                // Scoped specialized retrieval sub-agent (`meeting-context-scout` etc.)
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

    async fn query_allowed_connectors(
        &self,
        allowed_tools: &[String],
        query: &str,
        limit: usize,
        mode: RetrievalMode,
    ) -> Vec<ContextItem> {
        let connectors = self.connectors.read().expect("lock").clone();
        let guarded_q = self.guard.sanitize_outbound(query);
        let cq = ContextQuery {
            query_text: guarded_q,
            entities: Vec::new(),
            attendees: Vec::new(),
            account_profile: None,
            max_results: limit,
            mode,
            recency_days: Some(30),
        };

        let mut all = Vec::new();
        for conn in connectors {
            let tool_tag = format!("connector:{}", conn.id());
            let wildcard_ok = allowed_tools.is_empty()
                || allowed_tools.iter().any(|t| t == &tool_tag || t.starts_with("connector:"));
            if !wildcard_ok || !conn.is_configured() {
                continue;
            }
            if let Ok(mut hits) = conn.search(&cq).await {
                all.append(&mut hits);
            }
        }
        all.sort_by(|a, b| {
            b.relevance_score
                .partial_cmp(&a.relevance_score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        all.truncate(limit);
        all
    }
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
    use mimir_actions::RecordingActionExecutor;
    use mimir_core::config::ActionsConfig;
    use mimir_core::MimirStore;
    use tempfile::tempdir;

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
}
