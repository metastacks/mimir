use anyhow::Result;
use async_trait::async_trait;
use mimir_core::{
    ConnectorHealth, ContextConnector, ContextItem, ContextQuery, ContextSource, GuardedText,
    MimirStore, OpenTarget,
};
use mimir_guard::SpeechGuard;
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Local Obsidian vault indexer (`notify` + SQLite FTS5 `< 50 ms` offline search, `AC-016`).
/// Explicitly avoids `obsidian-mcp` per `SPEC-05` & `ADR-006`.
pub struct ObsidianVaultConnector {
    vault_roots: Vec<PathBuf>,
    store: MimirStore,
    guard: Arc<SpeechGuard>,
}

impl ObsidianVaultConnector {
    pub fn new(vault_roots: Vec<PathBuf>, store: MimirStore, guard: Arc<SpeechGuard>) -> Self {
        Self {
            vault_roots,
            store,
            guard,
        }
    }

    pub fn index_all_vaults(&self) -> Result<usize> {
        let mut updated = 0usize;
        for vault in &self.vault_roots {
            if vault.is_dir() {
                updated += self.index_directory_recursive(vault, vault)?;
            }
        }
        Ok(updated)
    }

    pub fn index_single_file(&self, vault_root: &Path, file_path: &Path) -> Result<bool> {
        if file_path.extension().and_then(|e| e.to_str()) != Some("md") || !file_path.is_file() {
            return Ok(false);
        }
        let Ok(rel) = file_path.strip_prefix(vault_root) else {
            return Ok(false);
        };
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        if rel_str.starts_with('.') || rel_str.contains("/.") {
            return Ok(false);
        }

        let content = std::fs::read_to_string(file_path)?;
        let hash = hex::encode(Sha256::digest(content.as_bytes()));
        let vault_name = vault_root
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("Vault");
        let title = extract_note_title(file_path, &content);
        let tags = extract_frontmatter_tags(&content);
        let updated_at_ms = std::fs::metadata(file_path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);

        let note_id = format!("{vault_name}:{rel_str}");
        self.store.upsert_obsidian_note(
            &note_id,
            vault_name,
            &rel_str,
            file_path,
            &title,
            &tags,
            &content,
            &hash,
            updated_at_ms,
        )
    }

    /// Starts a live `notify` filesystem watcher so edits reflect immediately (`AC-016`).
    pub fn start_watcher(self: &Arc<Self>) -> Result<RecommendedWatcher> {
        let this = Arc::clone(self);
        let mut watcher = notify::recommended_watcher(move |res: notify::Result<Event>| {
            if let Ok(event) = res {
                for p in event.paths {
                    for root in &this.vault_roots {
                        if p.starts_with(root) {
                            let _ = this.index_single_file(root, &p);
                        }
                    }
                }
            }
        })?;

        for root in &self.vault_roots {
            if root.is_dir() {
                watcher.watch(root, RecursiveMode::Recursive)?;
            }
        }
        Ok(watcher)
    }

    fn index_directory_recursive(&self, vault_root: &Path, cur: &Path) -> Result<usize> {
        let mut count = 0usize;
        for entry in std::fs::read_dir(cur)? {
            let entry = entry?;
            let path = entry.path();
            let name = entry.file_name();
            let name_s = name.to_string_lossy();
            if name_s.starts_with('.') {
                continue; // Ignore `.obsidian`, `.trash`, `.git`
            }
            if path.is_dir() {
                count += self.index_directory_recursive(vault_root, &path)?;
            } else if path.extension().and_then(|e| e.to_str()) == Some("md")
                && self.index_single_file(vault_root, &path)?
            {
                count += 1;
            }
        }
        Ok(count)
    }
}

pub fn format_obsidian_deep_link(vault_name: &str, rel_path: &str) -> String {
    let without_ext = rel_path.strip_suffix(".md").unwrap_or(rel_path);
    format!(
        "obsidian://open?vault={}&file={}",
        urlencoding::encode(vault_name),
        urlencoding::encode(without_ext)
    )
}

fn extract_note_title(path: &Path, content: &str) -> String {
    for line in content.lines().take(25) {
        if let Some(h1) = line.strip_prefix("# ") {
            let t = h1.trim();
            if !t.is_empty() {
                return t.to_string();
            }
        }
    }
    path.file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Untitled")
        .to_string()
}

fn extract_frontmatter_tags(content: &str) -> String {
    if let Some(rest) = content.strip_prefix("---\n") {
        if let Some(end) = rest.find("\n---") {
            let fm = &rest[..end];
            let mut tags = Vec::new();
            for line in fm.lines() {
                let t = line.trim();
                if let Some(val) = t.strip_prefix("tags:") {
                    tags.push(val.trim().to_string());
                } else if let Some(item) = t.strip_prefix("- ") {
                    tags.push(item.trim().to_string());
                }
            }
            return tags.join(" ");
        }
    }
    String::new()
}

#[async_trait]
impl ContextConnector for ObsidianVaultConnector {
    fn id(&self) -> &str {
        "obsidian"
    }

    fn source(&self) -> ContextSource {
        ContextSource::Obsidian
    }

    fn is_configured(&self) -> bool {
        !self.vault_roots.is_empty()
    }

    async fn health_check(&self) -> ConnectorHealth {
        if self.vault_roots.iter().any(|p| p.is_dir()) {
            ConnectorHealth::Healthy
        } else {
            ConnectorHealth::Unconfigured
        }
    }

    async fn search(&self, query: &ContextQuery) -> Result<Vec<ContextItem>> {
        let store = self.store.clone();
        let query_str = query.query_text.as_str().to_string();
        let max_results = query.max_results.max(1);
        let hits = tokio::task::spawn_blocking(move || {
            store.search_obsidian_fts(&query_str, max_results)
        })
        .await
        .map_err(|e| anyhow::anyhow!("obsidian FTS task failed: {e}"))??;
        let mut out = Vec::with_capacity(hits.len());
        for (idx, h) in hits.into_iter().enumerate() {
            let deep_link = format_obsidian_deep_link(&h.vault_name, &h.rel_path);
            let bounded: String = h.snippet.chars().take(360).collect();
            let score = (0.94 - (idx as f32 * 0.06)).clamp(0.72, 0.96);
            out.push(ContextItem {
                id: h.note_id,
                source: ContextSource::Obsidian,
                title: h.title,
                snippet: self.guard.sanitize_outbound(&bounded),
                updated_at_ms: Some(h.updated_at_ms),
                relevance_score: score,
                open_target: OpenTarget::AppDeepLink(deep_link.clone()),
                metadata: serde_json::json!({
                    "vault": h.vault_name,
                    "rel_path": h.rel_path,
                    "full_path": h.full_path,
                    "obsidian_uri": deep_link,
                }),
            });
        }
        Ok(out)
    }

    async fn fetch_detail(&self, item_id: &str, max_chars: usize) -> Result<GuardedText> {
        let store = self.store.clone();
        let item_id = item_id.to_string();
        let content_opt = tokio::task::spawn_blocking(move || -> Result<Option<String>> {
            let hits = store.search_obsidian_fts(&item_id, 1)?;
            if let Some(first) = hits.first() {
                let content = std::fs::read_to_string(&first.full_path).unwrap_or_default();
                let bounded: String = content.chars().take(max_chars).collect();
                Ok(Some(bounded))
            } else {
                Ok(None)
            }
        })
        .await
        .map_err(|e| anyhow::anyhow!("obsidian detail task failed: {e}"))??;
        if let Some(bounded) = content_opt {
            return Ok(self.guard.sanitize_outbound(&bounded));
        }
        Ok(self.guard.sanitize_outbound(""))
    }
}
