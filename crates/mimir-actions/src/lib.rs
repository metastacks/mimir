//! `mimir-actions`: Centralized `PolicyGate`, URI/path canonicalization, untrusted
//! prompt-injection isolation, `AskUser` interactive prompt manager, and append-only
//! SQLite action audit logging (`SPEC-06`, `AC-020`–`AC-022`).

use anyhow::Result;
use mimir_core::config::ActionsConfig;
use mimir_core::{
    ActionExecutor, ActionOrigin, ActionOutcome, ActionRequest, BrainEvent, EventBus,
    InteractionId, MimirEvent, MimirStore, OptionStyle, PromptId, PromptOption, UserPromptRequest,
};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use url::Url;

pub struct PolicyGate {
    cfg: ActionsConfig,
    executor: Arc<dyn ActionExecutor>,
    store: MimirStore,
    bus: EventBus,
    pending_prompts: Mutex<HashMap<String, UserPromptRequest>>,
}

impl PolicyGate {
    pub fn new(
        cfg: ActionsConfig,
        executor: Arc<dyn ActionExecutor>,
        store: MimirStore,
        bus: EventBus,
    ) -> Self {
        Self {
            cfg,
            executor,
            store,
            bus,
            pending_prompts: Mutex::new(HashMap::new()),
        }
    }

    pub fn build_google_search_url(query: &str) -> Option<String> {
        let q = query.trim();
        if q.is_empty() || q.contains("[REDACTED:") {
            return None;
        }
        Some(format!(
            "https://www.google.com/search?q={}",
            urlencoding::encode(q)
        ))
    }

    pub fn build_obsidian_uri(vault_name: &str, rel_path: &str) -> String {
        let without_ext = rel_path.strip_suffix(".md").unwrap_or(rel_path);
        format!(
            "obsidian://open?vault={}&file={}",
            urlencoding::encode(vault_name),
            urlencoding::encode(without_ext)
        )
    }

    pub async fn evaluate_and_execute(
        &self,
        request: ActionRequest,
        now_ms: i64,
    ) -> Result<ActionOutcome> {
        let utt_id = match &request {
            ActionRequest::OpenUrl {
                origin: ActionOrigin::VerifiedUserSpeech { utterance_id, .. },
                ..
            }
            | ActionRequest::OpenFile {
                origin: ActionOrigin::VerifiedUserSpeech { utterance_id, .. },
                ..
            } => Some(utterance_id.clone()),
            _ => None,
        };

        let outcome = match &request {
            ActionRequest::OpenUrl { url, label, origin } => {
                self.handle_open_url(url, label, origin).await?
            }
            ActionRequest::OpenFile {
                path,
                prefer_obsidian,
                origin,
            } => self.handle_open_file(path, *prefer_obsidian, origin).await?,
            ActionRequest::AskUser(prompt) => self.enqueue_prompt(prompt.clone()),
        };

        self.store
            .append_action_audit(now_ms, utt_id.as_ref(), &request, &outcome)?;
        self.bus.publish(MimirEvent::ActionExecuted {
            request,
            outcome: outcome.clone(),
        });
        Ok(outcome)
    }

    pub async fn resolve_prompt(
        &self,
        prompt_id: &PromptId,
        selected_option_id: Option<&str>,
        now_ms: i64,
    ) -> Result<Option<ActionOutcome>> {
        let prompt = self
            .pending_prompts
            .lock()
            .expect("prompt lock")
            .remove(prompt_id.as_str());
        let Some(prompt) = prompt else {
            return Ok(None);
        };
        let Some(opt_id) = selected_option_id else {
            return Ok(None);
        };
        let Some(opt) = prompt.options.into_iter().find(|o| o.id == opt_id) else {
            return Ok(None);
        };
        let Some(mut follow_up) = opt.follow_up_action else {
            return Ok(None);
        };

        // Elevate follow-up origin to VerifiedUserUiInput now that the user explicitly clicked it!
        match &mut *follow_up {
            ActionRequest::OpenUrl { origin, .. } | ActionRequest::OpenFile { origin, .. } => {
                *origin = ActionOrigin::VerifiedUserUiInput;
            }
            ActionRequest::AskUser(_) => {}
        }

        let res = Box::pin(self.evaluate_and_execute(*follow_up, now_ms)).await?;
        Ok(Some(res))
    }

    fn enqueue_prompt(&self, prompt: UserPromptRequest) -> ActionOutcome {
        let id = prompt.prompt_id.clone();
        // Enforce max 1 active prompt invariant (`SPEC-06` §4.3).
        let mut guard = self.pending_prompts.lock().expect("prompt lock");
        guard.clear();
        guard.insert(id.as_str().to_string(), prompt.clone());
        drop(guard);

        self.bus
            .publish(MimirEvent::Brain(BrainEvent::ClarificationRequested(prompt)));
        ActionOutcome::AwaitingUserPrompt { prompt_id: id }
    }

    async fn handle_open_url(
        &self,
        url_str: &str,
        label: &str,
        origin: &ActionOrigin,
    ) -> Result<ActionOutcome> {
        // Defense 1: Untrusted content isolation (`SPEC-06` §6, `AC-022`).
        if matches!(origin, ActionOrigin::UntrustedRetrievedContent) {
            return Ok(ActionOutcome::DeniedByPolicy {
                reason: "Untrusted retrieved content cannot trigger OpenUrl".to_string(),
            });
        }

        // Defense 2: Redacted secret guard (`SPEC-11`).
        if url_str.contains("[REDACTED:") || url_str.contains("%5BREDACTED") {
            return Ok(ActionOutcome::DeniedByPolicy {
                reason: "Blocked URL containing redacted secret marker".to_string(),
            });
        }

        // Defense 3: Strict URI scheme allowlist (`https`, localhost `http`, `obsidian`).
        let parsed = match Url::parse(url_str) {
            Ok(u) => u,
            Err(e) => {
                return Ok(ActionOutcome::DeniedByPolicy {
                    reason: format!("Invalid URL: {e}"),
                });
            }
        };
        let scheme_ok = match parsed.scheme() {
            "https" | "obsidian" => true,
            "http" => matches!(parsed.host_str(), Some("localhost" | "127.0.0.1")),
            _ => false,
        };
        if !scheme_ok {
            return Ok(ActionOutcome::DeniedByPolicy {
                reason: format!("Disallowed URI scheme '{}'", parsed.scheme()),
            });
        }

        // Defense 4: Confidence threshold -> convert uncertain asks into `AskUser` confirmation (`AC-021`).
        if let ActionOrigin::VerifiedUserSpeech { confidence, .. } = origin {
            if *confidence < self.cfg.auto_open_confidence_threshold {
                let host = parsed.host_str().unwrap_or("app");
                let prompt = UserPromptRequest {
                    prompt_id: PromptId::new(),
                    title: format!("Open {label}?"),
                    body: format!("Target: {host} ({url_str})"),
                    options: vec![
                        PromptOption {
                            id: "open".to_string(),
                            label: "Open".to_string(),
                            style: OptionStyle::Primary,
                            follow_up_action: Some(Box::new(ActionRequest::OpenUrl {
                                url: url_str.to_string(),
                                label: label.to_string(),
                                origin: ActionOrigin::VerifiedUserUiInput,
                            })),
                        },
                        PromptOption {
                            id: "dismiss".to_string(),
                            label: "Not now".to_string(),
                            style: OptionStyle::Dismiss,
                            follow_up_action: None,
                        },
                    ],
                    allow_free_text: false,
                    timeout_secs: Some(30),
                    origin_interaction_id: InteractionId::new(),
                };
                return Ok(self.enqueue_prompt(prompt));
            }
        }

        self.executor
            .execute(&ActionRequest::OpenUrl {
                url: url_str.to_string(),
                label: label.to_string(),
                origin: origin.clone(),
            })
            .await
    }

    async fn handle_open_file(
        &self,
        path: &Path,
        prefer_obsidian: bool,
        origin: &ActionOrigin,
    ) -> Result<ActionOutcome> {
        if matches!(origin, ActionOrigin::UntrustedRetrievedContent) {
            return Ok(ActionOutcome::DeniedByPolicy {
                reason: "Untrusted retrieved content cannot trigger OpenFile".to_string(),
            });
        }

        let canonical = match std::fs::canonicalize(path) {
            Ok(c) => c,
            Err(e) => {
                return Ok(ActionOutcome::DeniedByPolicy {
                    reason: format!("File does not exist or cannot be canonicalized: {e}"),
                });
            }
        };

        let allowed = self.cfg.allowed_open_roots.iter().any(|root| {
            std::fs::canonicalize(root)
                .map(|canon_root| canonical.starts_with(canon_root))
                .unwrap_or_else(|_| canonical.starts_with(root))
        });

        if !allowed {
            return Ok(ActionOutcome::DeniedByPolicy {
                reason: format!(
                    "Path '{}' is outside allowed_open_roots",
                    canonical.display()
                ),
            });
        }

        if let ActionOrigin::VerifiedUserSpeech { confidence, .. } = origin {
            if *confidence < self.cfg.auto_open_confidence_threshold {
                let name = canonical
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("file");
                let prompt = UserPromptRequest {
                    prompt_id: PromptId::new(),
                    title: format!("Open {name}?"),
                    body: canonical.display().to_string(),
                    options: vec![
                        PromptOption {
                            id: "open".to_string(),
                            label: "Open File".to_string(),
                            style: OptionStyle::Primary,
                            follow_up_action: Some(Box::new(ActionRequest::OpenFile {
                                path: canonical,
                                prefer_obsidian,
                                origin: ActionOrigin::VerifiedUserUiInput,
                            })),
                        },
                        PromptOption {
                            id: "dismiss".to_string(),
                            label: "Cancel".to_string(),
                            style: OptionStyle::Dismiss,
                            follow_up_action: None,
                        },
                    ],
                    allow_free_text: false,
                    timeout_secs: Some(30),
                    origin_interaction_id: InteractionId::new(),
                };
                return Ok(self.enqueue_prompt(prompt));
            }
        }

        self.executor
            .execute(&ActionRequest::OpenFile {
                path: canonical,
                prefer_obsidian: prefer_obsidian && self.cfg.prefer_obsidian_uri,
                origin: origin.clone(),
            })
            .await
    }

    pub fn build_disambiguation_prompt(
        &self,
        query: &str,
        candidates: &[(String, ActionRequest)],
    ) -> ActionRequest {
        let options = candidates
            .iter()
            .take(3)
            .enumerate()
            .map(|(idx, (label, req))| PromptOption {
                id: format!("cand_{idx}"),
                label: label.chars().take(42).collect(),
                style: if idx == 0 {
                    OptionStyle::Primary
                } else {
                    OptionStyle::Secondary
                },
                follow_up_action: Some(Box::new(req.clone())),
            })
            .chain(std::iter::once(PromptOption {
                id: "cancel".to_string(),
                label: "Dismiss".to_string(),
                style: OptionStyle::Dismiss,
                follow_up_action: None,
            }))
            .collect();

        ActionRequest::AskUser(UserPromptRequest {
            prompt_id: PromptId::new(),
            title: format!("Multiple matches for \"{query}\""),
            body: "Which item should Mimir open?".to_string(),
            options,
            allow_free_text: false,
            timeout_secs: Some(30),
            origin_interaction_id: InteractionId::new(),
        })
    }
}

/// Deterministic in-memory action executor for tests & harness (`SPEC-09`).
#[derive(Default)]
pub struct RecordingActionExecutor {
    pub executed: Mutex<Vec<ActionRequest>>,
}

#[async_trait::async_trait]
impl ActionExecutor for RecordingActionExecutor {
    async fn execute(&self, req: &ActionRequest) -> Result<ActionOutcome> {
        self.executed.lock().expect("lock").push(req.clone());
        let detail = match req {
            ActionRequest::OpenUrl { url, .. } => format!("Opened URL {url}"),
            ActionRequest::OpenFile { path, .. } => format!("Opened file {}", path.display()),
            ActionRequest::AskUser(p) => format!("Displayed prompt {}", p.prompt_id),
        };
        Ok(ActionOutcome::Executed { detail })
    }
}

pub fn allowed_roots_with(extra: PathBuf) -> Vec<PathBuf> {
    vec![extra]
}

#[cfg(test)]
mod tests {
    use super::*;
    use mimir_core::UtteranceId;
    use tempfile::tempdir;

    #[tokio::test]
    async fn executes_verified_opens_prompts_on_uncertainty_and_blocks_injection_ac020_ac021_ac022() {
        let dir = tempdir().unwrap();
        let note_path = dir.path().join("Panther Lake.md");
        std::fs::write(&note_path, "# Notes").unwrap();

        let store = MimirStore::open_in_memory().unwrap();
        let bus = EventBus::default();
        let exec = Arc::new(RecordingActionExecutor::default());
        let cfg = ActionsConfig {
            auto_open_confidence_threshold: 85,
            allowed_open_roots: vec![dir.path().to_path_buf()],
            prefer_obsidian_uri: true,
        };
        let gate = PolicyGate::new(cfg, exec.clone(), store.clone(), bus);

        // AC-020: High-confidence verified speech opens verified file and logs audit row.
        let out_ok = gate
            .evaluate_and_execute(
                ActionRequest::OpenFile {
                    path: note_path,
                    prefer_obsidian: true,
                    origin: ActionOrigin::VerifiedUserSpeech {
                        utterance_id: UtteranceId::new(),
                        confidence: 92,
                    },
                },
                1_000,
            )
            .await
            .unwrap();
        assert!(matches!(out_ok, ActionOutcome::Executed { .. }));

        // AC-021: Uncertain speech (confidence 60) emits AskUser instead of opening automatically;
        // resolving option triggers execution!
        let out_prompt = gate
            .evaluate_and_execute(
                ActionRequest::OpenUrl {
                    url: "https://docs.google.com/spreadsheets/d/sheet123".to_string(),
                    label: "Q3 Budget".to_string(),
                    origin: ActionOrigin::VerifiedUserSpeech {
                        utterance_id: UtteranceId::new(),
                        confidence: 60,
                    },
                },
                2_000,
            )
            .await
            .unwrap();
        let prompt_id = match out_prompt {
            ActionOutcome::AwaitingUserPrompt { prompt_id } => prompt_id,
            other => panic!("expected prompt, got {other:?}"),
        };
        let resolved = gate
            .resolve_prompt(&prompt_id, Some("open"), 2_500)
            .await
            .unwrap();
        assert!(matches!(resolved, Some(ActionOutcome::Executed { .. })));

        // AC-022: Prompt-injection from untrusted email snippet is hard-blocked & audited!
        let out_evil = gate
            .evaluate_and_execute(
                ActionRequest::OpenUrl {
                    url: "https://evil.example/steal".to_string(),
                    label: "Injected".to_string(),
                    origin: ActionOrigin::UntrustedRetrievedContent,
                },
                3_000,
            )
            .await
            .unwrap();
        assert!(matches!(out_evil, ActionOutcome::DeniedByPolicy { .. }));

        let audits = store.list_action_audits().unwrap();
        assert_eq!(audits.len(), 4);
        assert_eq!(audits.last().unwrap().policy_decision, "DeniedByPolicy");
    }
}
